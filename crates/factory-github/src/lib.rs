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

/// One GitHub Actions check run on a commit (8A §3 CI gate input). `status`
/// is the raw GitHub state (`queued`/`in_progress`/`completed`); `conclusion`
/// only carries meaning once completed (`success`/`failure`/...).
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

    /// Every check run GitHub reports for `sha` (8A §3 CI gate input).
    /// `GET /repos/{owner}/{repo}/commits/{sha}/check-runs`, 100 per page;
    /// GitHub's list response carries `more_total` (runs beyond this page),
    /// so keep paging with `page=2..` until a page runs dry.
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
        let mut runs = Vec::new();
        let mut page: u64 = 1;
        loop {
            let query = serde_json::json!({ "per_page": 100, "page": page });
            let resp: serde_json::Value = octo
                .get(
                    format!("/repos/{owner}/{repo}/commits/{sha}/check-runs"),
                    Some(&query),
                )
                .await
                .map_err(|e| GhError::Api(e.to_string()))?;
            let batch = map_check_runs(&resp)?;
            // Exhausted when `more_total` is absent or zero, or the page
            // came back empty despite what `more_total` promised.
            let more = resp.get("more_total").and_then(|v| v.as_u64());
            let empty = batch.is_empty();
            runs.extend(batch);
            if empty || more.is_none_or(|m| m == 0) {
                return Ok(runs);
            }
            page += 1;
        }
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

/// The check-runs list response of `GET .../commits/{sha}/check-runs`:
/// every entry mapped, name + status both mandatory (a response missing
/// either is an API failure, never a default — a check the CI gate cannot
/// name is a check it cannot require). `conclusion`/`details_url` are
/// genuinely optional (absent while queued) => `None`. A missing or
/// non-array `check_runs` is an API failure.
fn map_check_runs(resp: &serde_json::Value) -> Result<Vec<CheckRun>, GhError> {
    let list = resp
        .get("check_runs")
        .and_then(|v| v.as_array())
        .ok_or_else(|| GhError::Api("check-runs response has no check_runs array".to_string()))?;
    list.iter().map(map_check_run).collect()
}

fn map_check_run(entry: &serde_json::Value) -> Result<CheckRun, GhError> {
    let name = entry
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| GhError::Api("check run missing name".to_string()))?;
    let status = entry
        .get("status")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| GhError::Api(format!("check run {name} missing status")))?;
    Ok(CheckRun {
        name,
        status,
        conclusion: entry
            .get("conclusion")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        details_url: entry
            .get("details_url")
            .and_then(|v| v.as_str())
            .map(str::to_string),
    })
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
/// (mandatory — the merge observer must not guess) and `merge_commit_sha`,
/// optional even when merged (GitHub omits it until the merge commit exists;
/// never defaulted, the caller treats `None` as "merged, sha unknown").
fn map_pr_entry(entry: &serde_json::Value) -> Result<PrState, GhError> {
    let PrHead { number, head_sha } = map_pr_head(entry)?;
    let merged = entry
        .get("merged")
        .and_then(|v| v.as_bool())
        .ok_or_else(|| GhError::Api(format!("pull {number} response missing merged")))?;
    Ok(PrState {
        number,
        head_sha,
        merged,
        merge_sha: entry
            .get("merge_commit_sha")
            .and_then(|v| v.as_str())
            .map(str::to_string),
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
    fn map_check_runs_maps_valid_two_entry_payload() {
        let resp = serde_json::json!({
            "total_count": 2,
            "check_runs": [
                {"name": "fmt + clippy + test", "status": "completed",
                 "conclusion": "success",
                 "details_url": "https://github.com/o/r/actions/runs/1"},
                {"name": "floorplan matches the code (AGENT.MD §10)",
                 "status": "queued"},
            ],
        });
        assert_eq!(
            map_check_runs(&resp).unwrap(),
            vec![
                CheckRun {
                    name: "fmt + clippy + test".into(),
                    status: "completed".into(),
                    conclusion: Some("success".into()),
                    details_url: Some("https://github.com/o/r/actions/runs/1".into()),
                },
                CheckRun {
                    name: "floorplan matches the code (AGENT.MD §10)".into(),
                    status: "queued".into(),
                    conclusion: None,
                    details_url: None,
                },
            ]
        );
    }

    #[test]
    fn map_check_runs_non_array_check_runs_is_api_error() {
        // missing key, and a key that is not an array, both fail — never an empty vec
        for bad in [
            serde_json::json!({"total_count": 0}),
            serde_json::json!({"check_runs": {"message": "Not Found"}}),
        ] {
            assert!(
                matches!(map_check_runs(&bad), Err(GhError::Api(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn map_check_runs_missing_name_is_api_error() {
        let resp = serde_json::json!({
            "check_runs": [{"status": "completed", "conclusion": "success"}],
        });
        assert!(matches!(map_check_runs(&resp), Err(GhError::Api(_))));
        // status is mandatory too
        let resp = serde_json::json!({
            "check_runs": [{"name": "fmt + clippy + test"}],
        });
        assert!(matches!(map_check_runs(&resp), Err(GhError::Api(_))));
    }

    #[test]
    fn map_pr_state_merged_with_merge_sha() {
        let resp = serde_json::json!([
            {"number": 7, "merged": true, "merge_commit_sha": "m456",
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
            {"number": 7, "merged": true, "merge_commit_sha": null,
             "head": {"sha": "abc123"}},
        ]);
        let s = map_pr_state(&resp).unwrap().unwrap();
        assert!(s.merged);
        assert_eq!(s.merge_sha, None);
    }

    #[test]
    fn map_pr_state_unmerged_reports_head() {
        let resp = serde_json::json!([
            {"number": 9, "merged": false, "merge_commit_sha": null,
             "head": {"sha": "head9"}},
            {"number": 8, "merged": true, "merge_commit_sha": "old",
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
        // non-array body, and missing mandatory fields: never defaults
        for bad in [
            serde_json::json!({"message": "Not Found"}),
            serde_json::json!([{"merged": false, "head": {"sha": "a"}}]),
            serde_json::json!([{"number": 1, "merged": false, "head": {}}]),
            serde_json::json!([{"number": 1, "head": {"sha": "a"}}]),
        ] {
            assert!(matches!(map_pr_state(&bad), Err(GhError::Api(_))), "{bad}");
        }
    }
}
