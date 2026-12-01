//! GitHub integration (octocrab wired in Milestone 1).
//!
//! Token model (review P0 + v0 §9/§11): each task gets a short-lived,
//! repo-scoped token that can push its own `factory/task-<id>` branch and
//! open/update its PR. It cannot push the base branch, cannot merge, cannot
//! change settings. Branch protection makes "only the human merges" a
//! server-side fact, not a factory promise.
//!
//! The M1 flow is synchronous end to end, so the API here is synchronous:
//! [`GitHub::create_pr`] builds a private tokio runtime around the async
//! octocrab call rather than forcing every caller (and the CLI) to become
//! async for one HTTP request.

use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Everything review/CI judgment is bound to: the PR and its exact head.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrHead {
    pub number: u64,
    pub head_sha: String,
}

/// One CI check on a commit (8A §3 CI gate input), observed as a GitHub
/// Actions job (see [`GitHub::list_check_runs`]). `status` is the raw
/// GitHub state (`queued`/`in_progress`/`completed`); `conclusion` only
/// carries meaning once completed (`success`/`failure`/...).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRun {
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub details_url: Option<String>,
}

/// PR state as the merge observer and head reconciler need it (12A):
/// the PR number, the head the review verdicts bind to, whether GitHub
/// reports it merged, and the merge commit sha when it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrState {
    pub number: u64,
    pub head_sha: String,
    pub merged: bool,
    pub merge_sha: Option<String>,
}

#[derive(Debug, Error)]
pub enum GhError {
    #[error("github api: {0}")]
    Api(String),
    #[error("io: {0}")]
    Io(String),
}

/// Repo-scoped GitHub client. Holds only the token; the octocrab client is
/// built per call so nothing async outlives the hidden runtime.
pub struct GitHub {
    token: String,
}

impl GitHub {
    pub fn from_token(token: String) -> Self {
        Self { token }
    }

    /// Reads the token from a file (the `--token-file` path; files beat env
    /// vars inside containers — no `/proc/<pid>/environ` leak). Trims the
    /// trailing newline every editor adds.
    pub fn from_token_file(path: &Path) -> Result<Self, GhError> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| GhError::Io(format!("{}: {e}", path.display())))?;
        Ok(Self {
            token: text.trim().to_string(),
        })
    }

    /// Opens PR head→base; returns number + head sha as GitHub sees it.
    /// The sha is what later review/CI judgment binds to, so a response
    /// missing it is an API failure, never a default.
    pub fn create_pr(
        &self,
        owner: &str,
        repo: &str,
        title: &str,
        head: &str,
        base: &str,
        body: &str,
    ) -> Result<PrHead, GhError> {
        let runtime = tokio::runtime::Runtime::new()
            .map_err(|e| GhError::Api(format!("tokio runtime: {e}")))?;
        runtime.block_on(self.create_pr_async(owner, repo, title, head, base, body))
    }

    async fn create_pr_async(
        &self,
        owner: &str,
        repo: &str,
        title: &str,
        head: &str,
        base: &str,
        body: &str,
    ) -> Result<PrHead, GhError> {
        let octo = octocrab::Octocrab::builder()
            .personal_token(self.token.clone())
            .build()
            .map_err(|e| GhError::Api(e.to_string()))?;
        let payload = serde_json::json!({
            "title": title,
            "head": head,
            "base": base,
            "body": body,
        });
        let resp: serde_json::Value = octo
            .post(format!("/repos/{owner}/{repo}/pulls"), Some(&payload))
            .await
            .map_err(|e| GhError::Api(e.to_string()))?;
        map_pr_head(&resp)
    }

    /// Looks for an already-open PR from `head_branch`, the idempotence
    /// lookup the M2 worker replays need: adopt the existing PR instead of
    /// opening a duplicate. `GET /repos/{owner}/{repo}/pulls` filtered to
    /// open state and this head (`{owner}:{branch}`, the fork-qualified
    /// form GitHub matches on). Empty result => `None`; a found entry maps
    /// number + head sha exactly like [`GitHub::create_pr`].
    pub fn find_open_pr(
        &self,
        owner: &str,
        repo: &str,
        head_branch: &str,
    ) -> Result<Option<PrHead>, GhError> {
        let runtime = tokio::runtime::Runtime::new()
            .map_err(|e| GhError::Api(format!("tokio runtime: {e}")))?;
        runtime.block_on(self.find_open_pr_async(owner, repo, head_branch))
    }

    async fn find_open_pr_async(
        &self,
        owner: &str,
        repo: &str,
        head_branch: &str,
    ) -> Result<Option<PrHead>, GhError> {
        let octo = octocrab::Octocrab::builder()
            .personal_token(self.token.clone())
            .build()
            .map_err(|e| GhError::Api(e.to_string()))?;
        let query = serde_json::json!({
            "state": "open",
            "head": format!("{owner}:{head_branch}"),
        });
        let resp: serde_json::Value = octo
            .get(format!("/repos/{owner}/{repo}/pulls"), Some(&query))
            .await
            .map_err(|e| GhError::Api(e.to_string()))?;
        first_pr_head(&resp)
    }

    /// Every check GitHub reports for `sha` (8A §3 CI gate input), read
    /// through the Actions API instead of `GET .../commits/{sha}/check-runs`
    /// (which answers 403 "Resource not accessible by personal access
    /// token" for this fine-grained PAT — it lacks the Checks permission,
    /// while the Actions permission is granted). Actions jobs carry the
    /// exact display names the registry pins as `required_checks` and the
    /// same `status`/`conclusion` vocabulary as check runs, so the job list
    /// is a drop-in observation source: `GET .../actions/runs?head_sha={sha}`
    /// to find every workflow run for the commit (push and pull_request
    /// events both matter), then `GET .../actions/runs/{id}/jobs` per run.
    /// Both lists page at 100 per page; a full page means more may follow,
    /// so keep incrementing `page` until a page comes back short. The
    /// result is deduplicated by job name, newest attempt (highest run id)
    /// wins, so the store's (task, head, name) UPSERT sees one stable row
    /// per check.
    pub fn list_check_runs(
        &self,
        owner: &str,
        repo: &str,
        sha: &str,
    ) -> Result<Vec<CheckRun>, GhError> {
        let runtime = tokio::runtime::Runtime::new()
            .map_err(|e| GhError::Api(format!("tokio runtime: {e}")))?;
        runtime.block_on(self.list_check_runs_async(owner, repo, sha))
    }

    async fn list_check_runs_async(
        &self,
        owner: &str,
        repo: &str,
        sha: &str,
    ) -> Result<Vec<CheckRun>, GhError> {
        let octo = octocrab::Octocrab::builder()
            .personal_token(self.token.clone())
            .build()
            .map_err(|e| GhError::Api(e.to_string()))?;
        // Every workflow run for this sha, all workflows and all events
        // (push and pull_request both trigger the required checks).
        let mut run_ids: Vec<u64> = Vec::new();
        let mut page: u64 = 1;
        loop {
            let query = serde_json::json!({ "head_sha": sha, "per_page": 100, "page": page });
            let resp: serde_json::Value = octo
                .get(format!("/repos/{owner}/{repo}/actions/runs"), Some(&query))
                .await
                .map_err(|e| GhError::Api(e.to_string()))?;
            let batch = map_workflow_run_ids(&resp)?;
            // A short page is the last page; a full one promises more.
            let full = batch.len() == 100;
            run_ids.extend(batch);
            if !full {
                break;
            }
            page += 1;
        }
        // Every job of every run, tagged with its run id so a later
        // re-attempt (higher run id) of the same job name can supersede
        // the earlier one deterministically.
        let mut tagged: Vec<(u64, CheckRun)> = Vec::new();
        for run_id in run_ids {
            let mut page: u64 = 1;
            loop {
                let query = serde_json::json!({ "per_page": 100, "page": page });
                let resp: serde_json::Value = octo
                    .get(
                        format!("/repos/{owner}/{repo}/actions/runs/{run_id}/jobs"),
                        Some(&query),
                    )
                    .await
                    .map_err(|e| GhError::Api(e.to_string()))?;
                let batch = map_jobs(run_id, &resp)?;
                let full = batch.len() == 100;
                tagged.extend(batch.into_iter().map(|job| (run_id, job)));
                if !full {
                    break;
                }
                page += 1;
            }
        }
        Ok(resolve_latest_jobs(tagged))
    }

    /// The PR for `head_branch` in any state (`state=all`; M3 must see
    /// merged PRs, [`GitHub::find_open_pr`]'s open-only filter hides them).
    /// Merge observer + head reconciliation: merged => `merge_sha` is the
    /// merge commit, unmerged => watch `head_sha` (12A Merged row). First
    /// entry or `None` (branch has no PR yet).
    pub fn pr_for_branch(
        &self,
        owner: &str,
        repo: &str,
        head_branch: &str,
    ) -> Result<Option<PrState>, GhError> {
        let runtime = tokio::runtime::Runtime::new()
            .map_err(|e| GhError::Api(format!("tokio runtime: {e}")))?;
        runtime.block_on(self.pr_for_branch_async(owner, repo, head_branch))
    }

    async fn pr_for_branch_async(
        &self,
        owner: &str,
        repo: &str,
        head_branch: &str,
    ) -> Result<Option<PrState>, GhError> {
        let octo = octocrab::Octocrab::builder()
            .personal_token(self.token.clone())
            .build()
            .map_err(|e| GhError::Api(e.to_string()))?;
        let query = serde_json::json!({
            "state": "all",
            "head": format!("{owner}:{head_branch}"),
        });
        let resp: serde_json::Value = octo
            .get(format!("/repos/{owner}/{repo}/pulls"), Some(&query))
            .await
            .map_err(|e| GhError::Api(e.to_string()))?;
        map_pr_state(&resp)
    }

    /// Issue comment on the PR (escalation packets, merge-ready
    /// presentation — 8A §1.7/§5). Replies thread under the same issue
    /// number the PR was opened with.
    pub fn post_comment(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u64,
        body: &str,
    ) -> Result<(), GhError> {
        let runtime = tokio::runtime::Runtime::new()
            .map_err(|e| GhError::Api(format!("tokio runtime: {e}")))?;
        runtime.block_on(self.post_comment_async(owner, repo, pr_number, body))
    }

    async fn post_comment_async(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u64,
        body: &str,
    ) -> Result<(), GhError> {
        let octo = octocrab::Octocrab::builder()
            .personal_token(self.token.clone())
            .build()
            .map_err(|e| GhError::Api(e.to_string()))?;
        let payload = serde_json::json!({ "body": body });
        // Only the HTTP outcome matters; the reply body (the created
        // comment) is read as a value and dropped.
        let _: serde_json::Value = octo
            .post(
                format!("/repos/{owner}/{repo}/issues/{pr_number}/comments"),
                Some(&payload),
            )
            .await
            .map_err(|e| GhError::Api(e.to_string()))?;
        Ok(())
    }
}

/// The shared pull-object mapping: number + head sha, both mandatory (a
/// response missing either is an API failure, never a default).
fn map_pr_head(resp: &serde_json::Value) -> Result<PrHead, GhError> {
    let number = resp
        .get("number")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| GhError::Api("pull response missing number".to_string()))?;
    let head_sha = resp
        .get("head")
        .and_then(|h| h.get("sha"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| GhError::Api("pull response missing head.sha".to_string()))?;
    Ok(PrHead { number, head_sha })
}

/// The list response of `GET .../pulls`: the first entry if any, mapped
/// through [`map_pr_head`]; an empty array is `None` (no open PR, the
/// caller creates one). A non-array body is an API failure.
fn first_pr_head(resp: &serde_json::Value) -> Result<Option<PrHead>, GhError> {
    let list = resp
        .as_array()
        .ok_or_else(|| GhError::Api("pulls list response is not an array".to_string()))?;
    list.first().map(map_pr_head).transpose()
}

/// The workflow-run list response of `GET .../actions/runs?head_sha=...`:
/// every run's `id`, mandatory (a run GitHub cannot identify cannot be
/// queried for jobs, so a response missing it is an API failure, never a
/// default). A missing or non-array `workflow_runs` is an API failure.
fn map_workflow_run_ids(resp: &serde_json::Value) -> Result<Vec<u64>, GhError> {
    let list = resp
        .get("workflow_runs")
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            GhError::Api("workflow-runs response has no workflow_runs array".to_string())
        })?;
    list.iter()
        .map(|run| {
            run.get("id")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| GhError::Api("workflow run missing id".to_string()))
        })
        .collect()
}

/// The jobs list response of `GET .../actions/runs/{run_id}/jobs`: every
/// job mapped to a [`CheckRun`] — Actions job names are the check names the
/// CI gate requires, verbatim. `name` + `status` both mandatory (a check
/// the CI gate cannot name is a check it cannot require; the error names
/// the job's `id` when GitHub provides one). `conclusion`/`html_url` are
/// genuinely optional (`conclusion` is `null` until the job completes) =>
/// `None`. A missing or non-array `jobs` is an API failure.
fn map_jobs(run_id: u64, resp: &serde_json::Value) -> Result<Vec<CheckRun>, GhError> {
    let list = resp
        .get("jobs")
        .and_then(|v| v.as_array())
        .ok_or_else(|| GhError::Api(format!("jobs response for run {run_id} has no jobs array")))?;
    list.iter().map(|job| map_job(run_id, job)).collect()
}

fn map_job(run_id: u64, entry: &serde_json::Value) -> Result<CheckRun, GhError> {
    // The job's own id goes into error messages so a malformed response
    // names the offending job; absent, the run id is the next best locator.
    let locator = match entry.get("id").and_then(|v| v.as_u64()) {
        Some(id) => format!("job {id} (run {run_id})"),
        None => format!("job in run {run_id}"),
    };
    let name = entry
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| GhError::Api(format!("{locator} missing name")))?;
    let status = entry
        .get("status")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| GhError::Api(format!("{locator} {name} missing status")))?;
    Ok(CheckRun {
        name,
        status,
        conclusion: entry
            .get("conclusion")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        details_url: entry
            .get("html_url")
            .and_then(|v| v.as_str())
            .map(str::to_string),
    })
}

/// One row per job name out of every (run id, job) pair, deterministically:
/// sort by (name, run id), and where several runs of the same sha re-attempt
/// the same job name, the highest run id (newest attempt) wins. The store's
/// UPSERT keys on (task, head, name), so this ordering must be stable across
/// polls; output is sorted by name.
fn resolve_latest_jobs(tagged: Vec<(u64, CheckRun)>) -> Vec<CheckRun> {
    let mut tagged = tagged;
    tagged.sort_by(|a, b| a.1.name.cmp(&b.1.name).then(a.0.cmp(&b.0)));
    let mut latest: Vec<CheckRun> = Vec::new();
    for (_run_id, job) in tagged {
        match latest.last_mut() {
            // Same name as the previous entry => this one has the higher
            // run id (the sort guarantees it), so it supersedes.
            Some(prev) if prev.name == job.name => *prev = job,
            _ => latest.push(job),
        }
    }
    latest
}

/// The list response of `GET .../pulls?state=all&head=...`: the first entry
/// if any, mapped through [`map_pr_entry`]; an empty array is `None` (no PR
/// for the branch). A non-array body is an API failure — same shape rule as
/// [`first_pr_head`].
fn map_pr_state(resp: &serde_json::Value) -> Result<Option<PrState>, GhError> {
    let list = resp
        .as_array()
        .ok_or_else(|| GhError::Api("pulls list response is not an array".to_string()))?;
    list.first().map(map_pr_entry).transpose()
}

/// One pull object: number + head sha as in [`map_pr_head`], plus `merged`
/// and `merge_commit_sha`. The PR LIST endpoint `pr_for_branch` reads only
/// carries `merged_at` (a timestamp, or null when unmerged) — the `merged`
/// boolean is exclusive to the single-PR `GET /pulls/{n}` — so `merged` is
/// DERIVED from `merged_at` being present (GitHub sets it exactly on merge).
/// A response missing `merged_at` entirely is a shape failure, never a
/// default (the merge observer must not guess open-vs-merged). `merge_sha`
/// is populated only for a merged PR; GitHub returns a non-null
/// `merge_commit_sha` (a branch test-merge sha) for open PRs too, so it is
/// nulled when unmerged — an open row watches `head_sha`, never a phantom
/// merge commit.
fn map_pr_entry(entry: &serde_json::Value) -> Result<PrState, GhError> {
    let PrHead { number, head_sha } = map_pr_head(entry)?;
    let merged = match entry.get("merged_at") {
        Some(v) => !v.is_null(),
        None => {
            return Err(GhError::Api(format!(
                "pull {number} response missing merged_at"
            )));
        }
    };
    Ok(PrState {
        number,
        head_sha,
        merged,
        merge_sha: if merged {
            entry
                .get("merge_commit_sha")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        } else {
            None
        },
    })
}

/// The PR body: plan, evidence, the plan hash the implementer was bound to,
/// and a checklist naming exactly the onboarding §3 gate checks so the human
/// reviewer confirms the same three things CI does.
///
/// The trailing image satisfies the `pr-images` shape rule (inline `![...]()`
/// required, `raw.githubusercontent.com` a hard fail — private repo, the
/// proxy fetches without auth). The real committed-PNG pipeline lands with
/// M3; until then this is the placeholder reference.
pub fn pr_body(plan_summary_md: &str, evidence_md: &str, plan_hash: &str) -> String {
    format!(
        "## Plan\n\n{plan_summary_md}\n\n## Evidence\n\n{evidence_md}\n\n\
         plan-hash: {plan_hash}\n\n\
         ### Pre-merge checklist\n\n\
         - [ ] floorplan matches the code (AGENT.MD §10)\n\
         - [ ] PR details embed images (AGENT.MD §9)\n\
         - [ ] fmt + clippy + test\n\n\
         ![factory-task](https://github.com/Ajohnson-1/factory/raw/master/images/pr-placeholder.svg)\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pr_body_carries_all_gate_artifacts() {
        let body = pr_body("PLAN SUMMARY", "EVIDENCE MD", "abc123");
        // §3 check names, verbatim.
        assert!(body.contains("floorplan matches the code (AGENT.MD §10)"));
        assert!(body.contains("PR details embed images (AGENT.MD §9)"));
        assert!(body.contains("fmt + clippy + test"));
        // The head-binding hash.
        assert!(body.contains("plan-hash: abc123"));
        // pr-images gate: inline image syntax present...
        assert!(body.contains("!["));
        // ...and no raw.githubusercontent link (hard fail on the private repo).
        assert!(!body.contains("raw.githubusercontent.com"));
    }

    #[test]
    fn pr_body_sections_in_order() {
        let body = pr_body("S", "E", "h");
        let at = |s: &str| body.find(s).expect("section missing");
        assert!(at("## Plan") < at("## Evidence"));
        assert!(at("## Evidence") < at("plan-hash:"));
        assert!(at("plan-hash:") < at("### Pre-merge checklist"));
        assert!(at("### Pre-merge checklist") < at("!["));
    }

    #[test]
    fn token_file_trims_trailing_newline() {
        let mut path = std::env::temp_dir();
        path.push(format!("factory-github-token-test-{}", std::process::id()));
        std::fs::write(&path, "ghp_abc\n").expect("write token file");
        let gh = GitHub::from_token_file(&path).expect("read token file");
        let _ = std::fs::remove_file(&path);
        assert_eq!(gh.token, "ghp_abc");
    }

    #[test]
    fn token_file_missing_is_io_error_not_panic() {
        let gh = GitHub::from_token_file(Path::new("/nonexistent/factory-test-token"));
        assert!(matches!(gh, Err(GhError::Io(_))));
    }

    #[test]
    fn find_open_pr_empty_list_is_none() {
        assert_eq!(first_pr_head(&serde_json::json!([])).unwrap(), None);
    }

    #[test]
    fn find_open_pr_maps_first_entry_like_create_pr() {
        let resp = serde_json::json!([
            {"number": 42, "head": {"sha": "abc123"}},
            {"number": 41, "head": {"sha": "deadbeef"}},
        ]);
        assert_eq!(
            first_pr_head(&resp).unwrap(),
            Some(PrHead {
                number: 42,
                head_sha: "abc123".into(),
            })
        );
    }

    #[test]
    fn find_open_pr_missing_fields_are_api_errors() {
        // same strictness as create_pr: no defaults on missing number/sha
        for bad in [
            serde_json::json!([{"head": {"sha": "abc"}}]),
            serde_json::json!([{"number": 7, "head": {}}]),
        ] {
            assert!(matches!(first_pr_head(&bad), Err(GhError::Api(_))), "{bad}");
        }
        // non-array body is an API failure, not a silent None
        assert!(matches!(
            first_pr_head(&serde_json::json!({"message": "Not Found"})),
            Err(GhError::Api(_))
        ));
    }

    #[test]
    fn map_workflow_run_ids_maps_valid_payload() {
        let resp = serde_json::json!({
            "total_count": 2,
            "workflow_runs": [
                {"id": 101, "name": "CI", "head_sha": "abc123"},
                {"id": 97, "name": "Release", "head_sha": "abc123"},
            ],
        });
        assert_eq!(map_workflow_run_ids(&resp).unwrap(), vec![101, 97]);
    }

    #[test]
    fn map_workflow_run_ids_missing_fields_are_api_errors() {
        // missing array, non-array, and a run without an id all fail
        for bad in [
            serde_json::json!({"total_count": 0}),
            serde_json::json!({"workflow_runs": {"message": "Not Found"}}),
            serde_json::json!({"workflow_runs": [{"name": "CI"}]}),
        ] {
            assert!(
                matches!(map_workflow_run_ids(&bad), Err(GhError::Api(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn map_jobs_maps_valid_two_job_payload() {
        let resp = serde_json::json!({
            "total_count": 2,
            "jobs": [
                {"id": 5001, "name": "fmt + clippy + test", "status": "completed",
                 "conclusion": "success",
                 "html_url": "https://github.com/o/r/actions/runs/101/job/5001"},
                {"id": 5002, "name": "floorplan matches the code (AGENT.MD §10)",
                 "status": "in_progress", "conclusion": null},
            ],
        });
        assert_eq!(
            map_jobs(101, &resp).unwrap(),
            vec![
                CheckRun {
                    name: "fmt + clippy + test".into(),
                    status: "completed".into(),
                    conclusion: Some("success".into()),
                    details_url: Some("https://github.com/o/r/actions/runs/101/job/5001".into()),
                },
                CheckRun {
                    name: "floorplan matches the code (AGENT.MD §10)".into(),
                    status: "in_progress".into(),
                    conclusion: None,
                    details_url: None,
                },
            ]
        );
    }

    #[test]
    fn map_jobs_non_array_jobs_is_api_error() {
        // missing key, and a key that is not an array, both fail — never an empty vec
        for bad in [
            serde_json::json!({"total_count": 0}),
            serde_json::json!({"jobs": {"message": "Not Found"}}),
        ] {
            assert!(matches!(map_jobs(101, &bad), Err(GhError::Api(_))), "{bad}");
        }
    }

    #[test]
    fn map_jobs_missing_name_or_status_is_api_error_naming_the_job() {
        // name and status are both mandatory; the error names the job's id
        for bad in [
            serde_json::json!({"jobs": [{"id": 5001, "status": "completed"}]}),
            serde_json::json!({"jobs": [{"id": 5001, "name": "fmt + clippy + test"}]}),
        ] {
            let err = map_jobs(101, &bad).unwrap_err();
            assert!(matches!(err, GhError::Api(_)), "{bad}");
            assert!(err.to_string().contains("5001"), "{err}");
        }
    }

    #[test]
    fn resolve_latest_jobs_name_collision_resolves_to_higher_run_id() {
        let job = |name: &str, status: &str, conclusion: Option<&str>| CheckRun {
            name: name.into(),
            status: status.into(),
            conclusion: conclusion.map(str::to_string),
            details_url: None,
        };
        // Out-of-order input: the stale re-attempt (run 97) must lose to
        // the newest attempt (run 101) for the same name, deterministically.
        let resolved = resolve_latest_jobs(vec![
            (97, job("fmt + clippy + test", "completed", Some("failure"))),
            (101, job("other job", "queued", None)),
            (
                101,
                job("fmt + clippy + test", "completed", Some("success")),
            ),
        ]);
        assert_eq!(
            resolved,
            vec![
                job("fmt + clippy + test", "completed", Some("success")),
                job("other job", "queued", None),
            ]
        );
    }

    #[test]
    fn map_pr_state_merged_with_merge_sha() {
        // Real list-endpoint shape: `merged_at` timestamp, NO `merged` bool.
        let resp = serde_json::json!([
            {"number": 7, "merged_at": "2026-12-01T02:22:28Z", "merge_commit_sha": "m456",
             "head": {"sha": "abc123"}},
        ]);
        assert_eq!(
            map_pr_state(&resp).unwrap(),
            Some(PrState {
                number: 7,
                head_sha: "abc123".into(),
                merged: true,
                merge_sha: Some("m456".into()),
            })
        );
    }

    #[test]
    fn map_pr_state_merged_without_merge_sha_is_none_sha() {
        let resp = serde_json::json!([
            {"number": 7, "merged_at": "2026-12-01T02:22:28Z", "merge_commit_sha": null,
             "head": {"sha": "abc123"}},
        ]);
        let s = map_pr_state(&resp).unwrap().unwrap();
        assert!(s.merged);
        assert_eq!(s.merge_sha, None);
    }

    #[test]
    fn map_pr_state_unmerged_reports_head() {
        // `merged_at: null` means open; GitHub still returns a non-null
        // `merge_commit_sha` (branch test-merge) which must NOT leak as a
        // merge sha — an open row watches head_sha.
        let resp = serde_json::json!([
            {"number": 9, "merged_at": null, "merge_commit_sha": "testmerge",
             "head": {"sha": "head9"}},
            {"number": 8, "merged_at": "2026-12-01T02:22:28Z", "merge_commit_sha": "old",
             "head": {"sha": "stale"}},
        ]);
        assert_eq!(
            map_pr_state(&resp).unwrap(),
            Some(PrState {
                number: 9,
                head_sha: "head9".into(),
                merged: false,
                merge_sha: None,
            })
        );
    }

    #[test]
    fn map_pr_state_empty_array_is_none() {
        assert_eq!(map_pr_state(&serde_json::json!([])).unwrap(), None);
    }

    #[test]
    fn map_pr_state_shape_errors_are_api_errors() {
        // non-array body, and missing mandatory fields: never defaults. The
        // last case is the exact regression: the list shape without
        // `merged_at` (the `merged` bool is not a valid substitute).
        for bad in [
            serde_json::json!({"message": "Not Found"}),
            serde_json::json!([{"merged_at": null, "head": {"sha": "a"}}]),
            serde_json::json!([{"number": 1, "merged_at": null, "head": {}}]),
            serde_json::json!([{"number": 1, "merged": true, "head": {"sha": "a"}}]),
        ] {
            assert!(matches!(map_pr_state(&bad), Err(GhError::Api(_))), "{bad}");
        }
    }
}
