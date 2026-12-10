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

use std::path::{Path, PathBuf};

use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

mod pr_image;

pub use pr_image::{host_pr_image, resolve_gist_token, OctoGist, PrImageAsset};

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
    /// GitHub's `state` field: a closed, UNMERGED PR is dead — the watch
    /// parks instead of waiting on it forever (12A §9). A merged PR is
    /// also `closed` on GitHub; `merged` remains the merge signal.
    pub closed: bool,
    pub merge_sha: Option<String>,
}

/// One commit landed on the default branch, as the M5 outcome watcher
/// senses it: sha, committer date, the full message, and `files` — the
/// paths it touched (exact repo-relative paths, same vocabulary as
/// [`GitHub::pr_changed_files`]). Serialize/Deserialize so the event and
/// registry layers can round-trip it; callers never build it by hand —
/// [`GitHub::commits_since`] produces it (sha/date/message from the commit
/// list, `files` filled per commit from the detail fetch documented there).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitInfo {
    pub sha: String,
    pub date: DateTime<Utc>,
    pub message: String,
    pub files: Vec<String>,
}

#[derive(Debug, Error)]
pub enum GhError {
    #[error("github api: {0}")]
    Api(String),
    #[error("io: {0}")]
    Io(String),
}

/// Render an octocrab error WITH its source chain. `octocrab::Error`'s
/// variants display only the variant name alone — the `GitHub` variant
/// (any non-2xx response) prints `"GitHub"` while the HTTP status, URL,
/// and API message sit behind `source`. `map_err(|e| e.to_string())`
/// leaked a useless `"github api: GitHub"` fault line (observed live on
/// an outcome probe); walking the chain recovers the real reason.
fn api_err(e: impl std::error::Error) -> String {
    let mut msg = e.to_string();
    let mut src: Option<&(dyn std::error::Error + 'static)> = e.source();
    while let Some(s) = src {
        msg.push_str(": ");
        msg.push_str(&s.to_string());
        src = s.source();
    }
    msg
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
            .map_err(|e| GhError::Api(api_err(e)))?;
        let payload = serde_json::json!({
            "title": title,
            "head": head,
            "base": base,
            "body": body,
        });
        let resp: serde_json::Value = octo
            .post(format!("/repos/{owner}/{repo}/pulls"), Some(&payload))
            .await
            .map_err(|e| GhError::Api(api_err(e)))?;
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
            .map_err(|e| GhError::Api(api_err(e)))?;
        let query = serde_json::json!({
            "state": "open",
            "head": format!("{owner}:{head_branch}"),
        });
        let resp: serde_json::Value = octo
            .get(format!("/repos/{owner}/{repo}/pulls"), Some(&query))
            .await
            .map_err(|e| GhError::Api(api_err(e)))?;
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
            .map_err(|e| GhError::Api(api_err(e)))?;
        // Every workflow run for this sha, all workflows and all events
        // (push and pull_request both trigger the required checks).
        let mut run_ids: Vec<u64> = Vec::new();
        let mut page: u64 = 1;
        loop {
            let query = serde_json::json!({ "head_sha": sha, "per_page": 100, "page": page });
            let resp: serde_json::Value = octo
                .get(format!("/repos/{owner}/{repo}/actions/runs"), Some(&query))
                .await
                .map_err(|e| GhError::Api(api_err(e)))?;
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
                    .map_err(|e| GhError::Api(api_err(e)))?;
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
            .map_err(|e| GhError::Api(api_err(e)))?;
        let query = serde_json::json!({
            "state": "all",
            "head": format!("{owner}:{head_branch}"),
        });
        let resp: serde_json::Value = octo
            .get(format!("/repos/{owner}/{repo}/pulls"), Some(&query))
            .await
            .map_err(|e| GhError::Api(api_err(e)))?;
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
            .map_err(|e| GhError::Api(api_err(e)))?;
        let payload = serde_json::json!({ "body": body });
        // Only the HTTP outcome matters; the reply body (the created
        // comment) is read as a value and dropped.
        let _: serde_json::Value = octo
            .post(
                format!("/repos/{owner}/{repo}/issues/{pr_number}/comments"),
                Some(&payload),
            )
            .await
            .map_err(|e| GhError::Api(api_err(e)))?;
        Ok(())
    }

    /// Every path the PR touched (`GET /repos/{owner}/{repo}/pulls/
    /// {pr_number}/files`), the watched set the M5 outcome watcher
    /// intersects later commits against (exact paths, same vocabulary as
    /// [`CommitInfo::files`]). Unlike the Checks API, which answers 403
    /// for this token (see [`GitHub::list_check_runs`]), plain REST
    /// pull-files is squarely inside the granted surface. Same pagination
    /// discipline as every list here: `per_page=100`, keep incrementing
    /// `page` until a page comes back short — a merged PR can touch more
    /// than one page of files and a truncated set silently hides the
    /// regression that lands on the dropped path.
    pub fn pr_changed_files(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u64,
    ) -> Result<Vec<String>, GhError> {
        let runtime = tokio::runtime::Runtime::new()
            .map_err(|e| GhError::Api(format!("tokio runtime: {e}")))?;
        runtime.block_on(self.pr_changed_files_async(owner, repo, pr_number))
    }

    async fn pr_changed_files_async(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u64,
    ) -> Result<Vec<String>, GhError> {
        let octo = octocrab::Octocrab::builder()
            .personal_token(self.token.clone())
            .build()
            .map_err(|e| GhError::Api(api_err(e)))?;
        let mut paths: Vec<String> = Vec::new();
        let mut page: u64 = 1;
        loop {
            let query = serde_json::json!({ "per_page": 100, "page": page });
            let resp: serde_json::Value = octo
                .get(
                    format!("/repos/{owner}/{repo}/pulls/{pr_number}/files"),
                    Some(&query),
                )
                .await
                .map_err(|e| GhError::Api(api_err(e)))?;
            let batch = map_pr_file_names(&resp)?;
            // A short page is the last page; a full one promises more.
            let full = batch.len() == 100;
            paths.extend(batch);
            if !full {
                break;
            }
            page += 1;
        }
        Ok(paths)
    }

    /// Every commit on the default branch since `since`
    /// (`GET /repos/{owner}/{repo}/commits?since={since rfc3339 Z}&per_page=100`,
    /// no `sha` parameter so GitHub lists from the default branch head;
    /// `since` is inclusive of commits dated exactly at it — the merge
    /// commit itself lands at `merged_at`, and calling with
    /// `since = merged_at` keeps its sha visible for revert matching in
    /// [`detect_outcome_regression`]). Paginated `page`-by-page until a
    /// short page, same rule as every list here.
    ///
    /// N+1 cost, stated honestly: the list shape carries sha, message and
    /// committer date but NO touched paths, so each listed commit is
    /// fetched once more (`GET /repos/{owner}/{repo}/commits/{sha}`,
    /// `per_page=100`) to populate [`CommitInfo::files`]. That is one
    /// extra request per commit, bounded by the watch window's commit
    /// count (post-merge activity on a factory repo is a handful of
    /// commits per `outcome_watch_days` window, never thousands). The
    /// detail's file list is itself one page of at most 100 entries: a
    /// commit touching more files reports only its first page, so a path
    /// beyond entry 100 can hide an intersection — accepted for a
    /// window-bounded heuristic.
    pub fn commits_since(
        &self,
        owner: &str,
        repo: &str,
        since: DateTime<Utc>,
    ) -> Result<Vec<CommitInfo>, GhError> {
        let runtime = tokio::runtime::Runtime::new()
            .map_err(|e| GhError::Api(format!("tokio runtime: {e}")))?;
        runtime.block_on(self.commits_since_async(owner, repo, since))
    }

    async fn commits_since_async(
        &self,
        owner: &str,
        repo: &str,
        since: DateTime<Utc>,
    ) -> Result<Vec<CommitInfo>, GhError> {
        let octo = octocrab::Octocrab::builder()
            .personal_token(self.token.clone())
            .build()
            .map_err(|e| GhError::Api(api_err(e)))?;
        // GitHub takes ISO 8601; the `Z` second-precision form is what the
        // API echoes back, so send exactly that.
        let since_arg = since.to_rfc3339_opts(SecondsFormat::Secs, true);
        let mut commits: Vec<CommitInfo> = Vec::new();
        let mut page: u64 = 1;
        loop {
            let query = serde_json::json!({
                "since": since_arg,
                "per_page": 100,
                "page": page,
            });
            let resp: serde_json::Value = octo
                .get(format!("/repos/{owner}/{repo}/commits"), Some(&query))
                .await
                .map_err(|e| GhError::Api(api_err(e)))?;
            let batch = map_commit_list_entries(&resp)?;
            // A short page is the last page; a full one promises more.
            let full = batch.len() == 100;
            commits.extend(batch);
            if !full {
                break;
            }
            page += 1;
        }
        // Fill `files` per commit: the N+1 pass the doc-comment prices.
        for commit in &mut commits {
            let query = serde_json::json!({ "per_page": 100 });
            let resp: serde_json::Value = octo
                .get(
                    format!("/repos/{owner}/{repo}/commits/{}", commit.sha),
                    Some(&query),
                )
                .await
                .map_err(|e| GhError::Api(api_err(e)))?;
            commit.files = map_commit_files(&resp)?;
        }
        Ok(commits)
    }
}

/// One per-launch token mint (11A §5, M4): the daemon writes a copy of the
/// repo-scoped registry credential to a mode-0400 file, bind-mounted into
/// exactly one task container, and tracks it in `Store::insert_token_mint`.
/// Minting is a FILE COPY, not a scoped
/// server-side token: the fine-grained PAT cannot mint children, so TTL +
/// file-delete revoke is the honest client-side model (11A deviation,
/// recorded; server-side revocation needs a GitHub App). TTL is capped by
/// the caller at the task tier's `Budget::wall_clock_secs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenMint {
    /// Launch identity the mint belongs to (`factory-task<id>-<role>-<seq>`):
    /// one credential per launch, the file stem.
    pub launch: String,
    /// `tokens_dir/<launch>.token`, mode 0400.
    pub file: PathBuf,
    pub minted_at: DateTime<Utc>,
    /// `minted_at + ttl_secs`; the store row mirrors both for audit.
    pub expires_at: DateTime<Utc>,
}

/// Create `<launch>.token` mode 0400 AT CREATION (M4-review finding 11):
/// `std::fs::write` followed by `set_permissions` left the secret
/// group- and world-readable for the window between the two syscalls, and
/// `factory-exec`'s launch gate refuses a spec whose token file is not
/// exactly 0400 — so the window was both an exposure and a race against
/// its own enforcement. `O_CREAT` with `mode(0o400)` applies the bits in
/// the create itself (umask can only remove bits, never add);
/// `create_new` is required because truncating an EXISTING file never
/// changes its mode. A pre-existing name (an un-revoked leftover from a
/// crash between delete and re-mint) is removed and the create retried
/// once; a second collision is a hostile/odd filesystem, reported loudly.
fn write_token_file(file: &Path, content: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let attempt = |file: &Path| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true).mode(0o400);
        let mut f = opts.open(file)?;
        f.write_all(format!("{content}\n").as_bytes())
    };
    match attempt(file) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            std::fs::remove_file(file)?;
            attempt(file)
        }
        other => other,
    }
}

/// Mint the per-launch credential file (11A §5): `tokens_dir/<launch>.token`,
/// created with mode 0400 (owner read only — the runner user can read the
/// mount, nobody else on the host), content written trimmed plus the
/// trailing newline every editor expects. Refusals are `Api` failures, not
/// writes: a zero TTL is a spec bug (the launch would outlive its token
/// instantly), and empty content would hand the agent a credential that
/// authenticates nothing. `ttl_secs` must fit `i64`.
pub fn mint_token(
    tokens_dir: &Path,
    task_id: u64,
    launch: &str,
    ttl_secs: u64,
    content: &str,
) -> Result<TokenMint, GhError> {
    if ttl_secs == 0 {
        return Err(GhError::Api(format!(
            "mint refused: ttl_secs is 0 (task {task_id} launch {launch})"
        )));
    }
    let content = content.trim();
    if content.is_empty() {
        return Err(GhError::Api(format!(
            "mint refused: empty token content (task {task_id} launch {launch})"
        )));
    }
    std::fs::create_dir_all(tokens_dir)
        .map_err(|e| GhError::Io(format!("{}: {e}", tokens_dir.display())))?;
    let file = tokens_dir.join(format!("{launch}.token"));
    write_token_file(&file, content)
        .map_err(|e| GhError::Io(format!("{}: {e}", file.display())))?;
    let ttl = TimeDelta::try_seconds(
        i64::try_from(ttl_secs)
            .map_err(|_| GhError::Api(format!("mint refused: ttl {ttl_secs} out of range")))?,
    )
    .ok_or_else(|| GhError::Api(format!("mint refused: ttl {ttl_secs} out of range")))?;
    let minted_at = Utc::now();
    Ok(TokenMint {
        launch: launch.to_string(),
        file,
        minted_at,
        expires_at: minted_at + ttl,
    })
}

/// Revoke the mint by deleting its file (11A §5): the mounted path is gone,
/// so the agent loses the credential at the next read; the caller stamps the
/// store row with `Store::revoke_token_mint`. Already-deleted is success —
/// revoke runs on every terminal/park path and re-running must be harmless.
pub fn revoke(mint: &TokenMint) -> Result<(), GhError> {
    match std::fs::remove_file(&mint.file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        r => r.map_err(|e| GhError::Io(format!("{}: {e}", mint.file.display()))),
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
/// `closed` follows the same never-guess rule from the entry's `state`
/// field: a closed-unmerged PR is dead and the watch parks on it (12A §9)
/// instead of waiting forever — guessing `open` here is exactly the task-4
/// failure (7 days of `merge_ready` against a PR closed on GitHub).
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
    let closed = match entry.get("state").and_then(|v| v.as_str()) {
        Some("open") => false,
        Some("closed") => true,
        _ => {
            return Err(GhError::Api(format!(
                "pull {number} response missing or unknown state"
            )));
        }
    };
    Ok(PrState {
        number,
        head_sha,
        merged,
        closed,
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

/// One page of the PR-files list response of
/// `GET .../pulls/{n}/files`: every touched path (the entry's
/// `filename`). A non-array body is an API failure (same shape rule as
/// [`first_pr_head`]); an entry missing `filename` is an API failure —
/// the outcome watcher intersects on exact paths and cannot watch a
/// pathless entry, so no defaults.
fn map_pr_file_names(resp: &serde_json::Value) -> Result<Vec<String>, GhError> {
    let list = resp
        .as_array()
        .ok_or_else(|| GhError::Api("pull-files response is not an array".to_string()))?;
    list.iter()
        .map(|entry| {
            entry
                .get("filename")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .ok_or_else(|| GhError::Api("pull-file entry missing filename".to_string()))
        })
        .collect()
}

/// The commit list response of `GET .../commits?since=...`: every entry
/// mapped to a [`CommitInfo`] with EMPTY `files` — the list shape carries
/// no touched paths; [`GitHub::commits_since`] fills them per commit from
/// the detail response via [`map_commit_files`]. `sha` mandatory (the
/// watcher reports regressions by sha), `commit.message` mandatory (a
/// commit it cannot summarize it cannot report), and
/// `commit.committer.date` mandatory and RFC 3339-parseable (the window
/// and the post-merge ordering are judged on it) — a response missing any
/// is an API failure, never a default. The committer date, not the author
/// date: on a merge-commit history the committer date is when the commit
/// actually landed on the default branch.
fn map_commit_list_entries(resp: &serde_json::Value) -> Result<Vec<CommitInfo>, GhError> {
    let list = resp
        .as_array()
        .ok_or_else(|| GhError::Api("commits list response is not an array".to_string()))?;
    list.iter().map(map_commit_list_entry).collect()
}

fn map_commit_list_entry(entry: &serde_json::Value) -> Result<CommitInfo, GhError> {
    let sha = entry
        .get("sha")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| GhError::Api("commit list entry missing sha".to_string()))?;
    let commit = entry.get("commit");
    let message = commit
        .and_then(|c| c.get("message"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| GhError::Api(format!("commit {sha} missing commit.message")))?;
    let raw_date = commit
        .and_then(|c| c.get("committer"))
        .and_then(|c| c.get("date"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| GhError::Api(format!("commit {sha} missing commit.committer.date")))?;
    let date = DateTime::parse_from_rfc3339(raw_date)
        .map_err(|e| {
            GhError::Api(format!(
                "commit {sha} has unparseable date {raw_date:?}: {e}"
            ))
        })?
        .with_timezone(&Utc);
    Ok(CommitInfo {
        sha,
        date,
        message,
        files: Vec::new(),
    })
}

/// The `files` array of the commit detail response
/// (`GET .../commits/{sha}`): every touched path (`filename`). A MISSING
/// `files` key is an empty vec, not an error: GitHub omits the key
/// entirely for a parentless commit (the repository's root commit — the
/// one entry a wide window can legitimately hit whose touched paths are
/// nothing). A present-but-non-array `files`, and an entry missing
/// `filename`, are API failures — no defaults on the paths the outcome
/// watcher intersects.
fn map_commit_files(resp: &serde_json::Value) -> Result<Vec<String>, GhError> {
    let list = match resp.get("files") {
        None => return Ok(Vec::new()),
        Some(v) => v
            .as_array()
            .ok_or_else(|| GhError::Api("commit detail files is not an array".to_string()))?,
    };
    list.iter()
        .map(|entry| {
            entry
                .get("filename")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .ok_or_else(|| GhError::Api("commit file entry missing filename".to_string()))
        })
        .collect()
}

/// A candidate commit is a REVERT (not just a follow-up fix) when its
/// first message line starts with `Revert ` — GitHub's own revert title
/// — and its message body carries GitHub's own revert trailer
/// `This reverts commit <sha>` naming one of the shas in `landed_shas`
/// (the commits the watcher was given: the merge commit / landed squash
/// / rebased head — any sha GitHub can name in a revert of work that
/// reached this branch). Substring match, case-insensitive on both sides:
/// the trailer rides mid-body, and shas are lowercase hex by construction.
/// A `Revert `-titled commit whose trailer names a sha outside
/// `landed_shas` (a revert reaching across branches, or a hand-written
/// message citing the pre-merge head sha) is NOT classified as a revert —
/// it still counts, as a follow-up fix.
fn is_revert_of_landed(commit: &CommitInfo, landed_shas: &[String]) -> bool {
    let first_line = commit.message.lines().next().unwrap_or("");
    if !first_line.starts_with("Revert ") {
        return false;
    }
    let lower = commit.message.to_lowercase();
    landed_shas
        .iter()
        .any(|sha| lower.contains(&format!("this reverts commit {sha}")))
}

/// The M5 outcome watcher's pure decision, no I/O: given the merged PR's
/// changed paths ([`GitHub::pr_changed_files`]), its merge time, the
/// watch window, every commit that landed on the default branch since
/// ([`GitHub::commits_since`], `files` populated — call with
/// `since = merged_at` so the merge commit's own sha is present for
/// revert matching), and `now`, report the regression the repo shows as
/// `(offending_sha, one-line summary)`, or `None` when the outcome is
/// clean.
///
/// Rules, in order:
/// * window: `now` STRICTLY more than `watch_days` past `merged_at`
///   closes the watch (exactly `watch_days` still watches) => `None`.
///   A `watch_days` too large for `TimeDelta` is an open-ended window.
/// * candidates: commits with `date` strictly after `merged_at` (the
///   merge commit itself, dated `merged_at`, never indicts its own PR)
///   whose `files` intersect `pr_files` on an EXACT path — a commit that
///   did not touch the PR's work cannot have regressed it;
/// * classification: `Revert `-titled naming a landed sha (see
///   is_revert_of_landed) => `revert`, anything else => `follow-up fix`;
/// * the offender is the candidate with the newest `date`; equal dates
///   tie-break to the FIRST such entry in input order, so the verdict is
///   deterministic across polls of a list GitHub already returns
///   newest-first.
///
/// Summary is one line, exactly:
/// `revert {sha7}: {first line} touching {k} of the PR's files` (or
/// `follow-up fix …`), `sha7` the sha's first 7 chars, `k` the count of
/// the commit's files intersecting `pr_files`. That string rides straight
/// into `TaskEvent::OutcomeRegression`'s payload.
pub fn detect_outcome_regression(
    pr_files: &[String],
    merged_at: DateTime<Utc>,
    watch_days: i64,
    commits: &[CommitInfo],
    now: DateTime<Utc>,
) -> Option<(String, String)> {
    if TimeDelta::try_days(watch_days)
        .is_some_and(|window| now.signed_duration_since(merged_at) > window)
    {
        return None;
    }
    let landed_shas: Vec<String> = commits.iter().map(|c| c.sha.to_lowercase()).collect();
    let mut best: Option<(&CommitInfo, bool, usize)> = None;
    for commit in commits {
        if commit.date <= merged_at {
            continue;
        }
        let k = commit
            .files
            .iter()
            .filter(|f| pr_files.iter().any(|p| p == *f))
            .count();
        if k == 0 {
            continue;
        }
        let newer = match best {
            None => true,
            Some((prev, _, _)) => commit.date > prev.date,
        };
        if newer {
            best = Some((commit, is_revert_of_landed(commit, &landed_shas), k));
        }
    }
    let (commit, revert, k) = best?;
    let sha7: String = commit.sha.chars().take(7).collect();
    let first_line = commit.message.lines().next().unwrap_or("");
    let kind = if revert { "revert" } else { "follow-up fix" };
    Some((
        commit.sha.clone(),
        format!("{kind} {sha7}: {first_line} touching {k} of the PR's files"),
    ))
}

/// The record-doc directory for a task on its task branch: the approved
/// plan (`plan.md`) and the implementation evidence (`evidence.md`) live
/// here, committed with the task's work. The PR body LINKS to these docs
/// instead of carrying their text — the body is the human surface, the
/// docs are the durable record agents and humans both read.
pub fn task_docs_dir(task_id: u64) -> String {
    format!("docs/factory/task-{task_id}")
}

/// The scope-exempt prefix the record docs live under: factory metadata
/// committed with every task, never scope drift. A CONSTANT in the
/// orchestrator's drift check, never planner-declared — an agent cannot
/// widen its own scope by naming a path inside it.
pub const RECORD_DOCS_SCOPE: &str = "docs/factory/**";

/// Proxy-safe raw URL for a file committed on the task branch.
/// `raw.githubusercontent.com` is a HARD FAIL on a private repo (the image
/// proxy fetches without auth); `github.com/.../raw/<ref>/...` rides the
/// proxy and renders.
pub fn task_raw_url(owner: &str, repo: &str, git_ref: &str, path: &str) -> String {
    format!("https://github.com/{owner}/{repo}/raw/{git_ref}/{path}")
}

/// One record doc: the repo-relative display path a human reads, and the
/// blob URL it links to. A RELATIVE link in a PR body resolves against
/// the BASE branch, where the task's docs do not exist yet — the link
/// must be absolute against the task branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocLink {
    pub path: String,
    pub url: String,
}

/// The task's two record docs, linked from the PR body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskDocs {
    pub plan: DocLink,
    pub evidence: DocLink,
}

pub fn task_doc_links(owner: &str, repo: &str, git_ref: &str, task_id: u64) -> TaskDocs {
    let dir = task_docs_dir(task_id);
    let blob =
        |file: &str| format!("https://github.com/{owner}/{repo}/blob/{git_ref}/{dir}/{file}");
    TaskDocs {
        plan: DocLink {
            path: format!("{dir}/plan.md"),
            url: blob("plan.md"),
        },
        evidence: DocLink {
            path: format!("{dir}/evidence.md"),
            url: blob("evidence.md"),
        },
    }
}

/// One rendered visual-evidence item for a PR body / evidence doc.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum PrVisual {
    /// A mermaid diagram (fenced source — GitHub renders mermaid
    /// natively on PR pages).
    Mermaid { source: String },
    /// An image committed on the task branch, referenced by its
    /// proxy-safe raw URL ([`task_raw_url`]).
    Image {
        url: String,
        caption: Option<String>,
    },
}

/// The shared visual-evidence renderer: mermaid blocks and inline images
/// as markdown. [`pr_body`] and the orchestrator's evidence doc render
/// through it, so both carry identical visuals.
pub fn render_visuals(visuals: &[PrVisual]) -> String {
    let mut out = String::new();
    for v in visuals {
        match v {
            PrVisual::Mermaid { source } => {
                out.push_str(&format!("```mermaid\n{}\n```\n\n", source.trim_end()));
            }
            PrVisual::Image { url, caption } => {
                // Alt text: single line, `]` escaped (it would close the
                // alt attribute early).
                let alt = caption
                    .as_deref()
                    .unwrap_or("visual evidence")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .replace(']', "\\]");
                out.push_str(&format!("![{alt}]({url})\n\n"));
            }
        }
    }
    out
}

/// The PR body: HUMAN-FIRST. One image at the top (the `pr-images` shape
/// rule: inline `![...]()` required, `raw.githubusercontent.com` a hard
/// fail — private repo, the proxy fetches without auth): the §9 gist
/// screenshot, which the flow prepends as the first visual (the gist raw
/// URL, revision hash pinned, is the only image form that renders in a
/// private-repo PR body, and §9 fails the drive without a committed
/// asset — a production body always carries a real image; the placeholder
/// svg only anchors a visuals-less body, i.e. tests), the title and a
/// one-line summary, links
/// to the task's record docs ([`TaskDocs`] — the full plan and evidence
/// live THERE, committed on the branch, never in this body), the plan
/// hash, the CI-facing declaration line, the visual evidence, and the
/// checklist naming exactly the repo's own gate checks so the human
/// reviewer confirms the same things CI does.
///
/// The `Protected paths:` line is the layer-3 contract (13A §2): the CI
/// judge (`scripts/check_pr_policy.py`) demands the marker PLUS every
/// matched glob as a substring after it. The approved row's
/// `protected_path_decls` (the same data the daemon's in-process gate
/// judges with, 11A §3) ride verbatim — empty means `none`, and any
/// protected touch then fails CI, which is the honest verdict: nothing
/// was declared.
///
/// `checklist` is the repo's own gate list — `RepoConfig::pr_checklist()`
/// (round-2 item 10): DiscordMod's floorplan rules used to be hardcoded
/// here and rode every factory PR as fiction.
pub fn pr_body(
    title: &str,
    summary_line: &str,
    docs: &TaskDocs,
    plan_hash: &str,
    protected_path_decls: &[String],
    checklist: &[String],
    visuals: &[PrVisual],
) -> String {
    let decls = if protected_path_decls.is_empty() {
        "none".to_string()
    } else {
        protected_path_decls.join(", ")
    };
    let items = checklist
        .iter()
        .map(|gate| format!("- [ ] {gate}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut md = String::new();
    // Image FIRST: the visual anchor of a human scanning the PR list. The
    // §9 gist screenshot rides as the first visual (the flow prepends it);
    // the placeholder svg only anchors a body with no visuals at all —
    // production never: §9 fails the drive without an asset.
    if visuals.is_empty() {
        md.push_str("![factory-task](https://github.com/Ajohnson-1/factory/raw/master/images/pr-placeholder.svg)\n\n");
    }
    md.push_str(title.trim());
    md.push('\n');
    let summary = summary_line.trim();
    if !summary.is_empty() {
        md.push('\n');
        md.push_str(summary);
        md.push('\n');
    }
    md.push_str(&format!(
        "\nPlan: [{}]({}) · Evidence: [{}]({}) · plan-hash `{plan_hash}`\n",
        docs.plan.path, docs.plan.url, docs.evidence.path, docs.evidence.url
    ));
    md.push_str(&format!("\nProtected paths: {decls}\n"));
    if !visuals.is_empty() {
        md.push_str("\n### Visual evidence\n\n");
        md.push_str(&render_visuals(visuals));
    }
    md.push_str(&format!("\n### Pre-merge checklist\n\n{items}\n"));
    md
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_docs() -> TaskDocs {
        task_doc_links("o", "R", "factory/task-1", 1)
    }

    #[test]
    fn pr_body_carries_all_gate_artifacts() {
        // The checklist is the caller's repo list (round-2 item 10): here
        // the DiscordMod gates, passed in — the body no longer knows them.
        let gates: Vec<String> = [
            "floorplan matches the code (AGENT.MD §10)",
            "PR details embed images (AGENT.MD §9)",
            "fmt + clippy + test",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let body = pr_body(
            "Add the toggle",
            "Ships it.",
            &test_docs(),
            "abc123",
            &[],
            &gates,
            &[],
        );
        // §3 check names, verbatim.
        assert!(body.contains("floorplan matches the code (AGENT.MD §10)"));
        assert!(body.contains("PR details embed images (AGENT.MD §9)"));
        assert!(body.contains("fmt + clippy + test"));
        // The head-binding hash.
        assert!(body.contains("plan-hash `abc123`"));
        // pr-images gate: inline image syntax present...
        assert!(body.contains("!["));
        // ...and no raw.githubusercontent link (hard fail on the private repo).
        assert!(!body.contains("raw.githubusercontent.com"));
    }

    #[test]
    fn pr_body_checklist_is_the_repos_own_gates() {
        // A factory PR carries factory gates and none of DiscordMod's.
        let body = pr_body(
            "P",
            "E",
            &test_docs(),
            "h",
            &[],
            &["policy-recheck".to_string()],
            &[],
        );
        assert!(body.contains("- [ ] policy-recheck"), "{body}");
        assert!(!body.contains("floorplan"), "{body}");
        assert!(!body.contains("embed images"), "{body}");
    }

    #[test]
    fn pr_body_carries_the_ci_declaration_line() {
        // Layer-3 contract (13A §2): the CI judge splits the body on
        // `Protected paths:` and requires every matched glob as a
        // substring after the marker. Declared globs ride verbatim; an
        // empty decl list says `none` — an undeclared protected touch
        // then FAILS CI (the honest verdict), a declared one passes.
        let declared = pr_body(
            "P",
            "E",
            &test_docs(),
            "h",
            &["crates/factory-orchestrator/**".to_string()],
            &["g".to_string()],
            &[],
        );
        let seg = declared.split("Protected paths:").nth(1).expect("marker");
        assert!(seg.contains("crates/factory-orchestrator/**"), "{declared}");
        let none = pr_body("P", "E", &test_docs(), "h", &[], &["g".to_string()], &[]);
        let seg = none.split("Protected paths:").nth(1).expect("marker");
        assert!(seg.trim_start().starts_with("none"), "{none}");
        // The marker sits before the checklist so both humans and the
        // judge find the declaration above the fold.
        assert!(
            none.find("Protected paths:").unwrap() < none.find("### Pre-merge checklist").unwrap()
        );
    }

    #[test]
    fn pr_body_sections_in_order() {
        // Human-first: image FIRST, then title, summary, doc links +
        // hash, the CI declaration, the checklist. (The old body ended
        // with the image after two document dumps — this is the fix.)
        let body = pr_body(
            "ZZTITLE",
            "ZZSUMMARY",
            &test_docs(),
            "h",
            &[],
            &["g".to_string()],
            &[],
        );
        let at = |s: &str| body.find(s).expect("section missing");
        assert!(body.starts_with("![factory-task]("), "{body}");
        assert!(at("![factory-task](") < at("ZZTITLE"));
        assert!(at("ZZTITLE") < at("ZZSUMMARY"));
        assert!(at("ZZSUMMARY") < at("Plan: ["));
        assert!(at("Plan: [") < at("Protected paths:"));
        assert!(at("Protected paths:") < at("### Pre-merge checklist"));
        // An empty summary omits the paragraph, never an empty line.
        let no_summary = pr_body(
            "ZZTITLE",
            "",
            &test_docs(),
            "h",
            &[],
            &["g".to_string()],
            &[],
        );
        assert!(!no_summary.contains("ZZSUMMARY"));
        assert!(no_summary.contains("ZZTITLE\n\nPlan: ["));
    }

    #[test]
    fn pr_body_carries_no_plan_or_evidence_dump() {
        // The plan and evidence live in the committed record docs; the
        // human body LINKS to them and stays compact.
        let body = pr_body("T", "S", &test_docs(), "h", &[], &["g".to_string()], &[]);
        assert!(!body.contains("## Plan\n"));
        assert!(!body.contains("## Evidence"));
        assert!(body.contains("[docs/factory/task-1/plan.md]("));
        assert!(body.contains("[docs/factory/task-1/evidence.md]("));
        assert!(
            body.len() < 2000,
            "human body must stay compact: {} bytes",
            body.len()
        );
    }

    #[test]
    fn pr_body_renders_visuals_above_the_checklist() {
        let visuals = vec![
            PrVisual::Mermaid {
                source: "graph TD; A-->B".to_string(),
            },
            PrVisual::Image {
                url: "https://github.com/o/R/raw/b/docs/factory/task-1/images/x.png".to_string(),
                caption: Some("the UI".to_string()),
            },
        ];
        let body = pr_body(
            "T",
            "S",
            &test_docs(),
            "h",
            &[],
            &["g".to_string()],
            &visuals,
        );
        assert!(body.contains("### Visual evidence"));
        assert!(body.contains("```mermaid\ngraph TD; A-->B\n```"));
        assert!(body
            .contains("![the UI](https://github.com/o/R/raw/b/docs/factory/task-1/images/x.png)"));
        assert!(
            body.find("### Visual evidence").unwrap()
                < body.find("### Pre-merge checklist").unwrap()
        );
        // No raw.githubusercontent link (hard fail on the private repo).
        assert!(!body.contains("raw.githubusercontent.com"));
    }

    #[test]
    fn pr_body_gist_visual_anchors_the_top_without_placeholder() {
        // §9 in the human-first shape (merge resolution A, 2026-12-10):
        // the gist screenshot — revision-pinned raw URL, the only image
        // form that renders in a private-repo PR body — rides as the first
        // visual, rendered in the Visual evidence section above the
        // checklist. The placeholder anchors only a visuals-less body.
        let visuals = vec![PrVisual::Image {
            url: "https://gist.githubusercontent.com/factory/abc123/raw/def456/shot.svg"
                .to_string(),
            caption: Some("the observable result".to_string()),
        }];
        let body = pr_body(
            "T",
            "S",
            &test_docs(),
            "h",
            &[],
            &["g".to_string()],
            &visuals,
        );
        assert!(
            body.contains(
                "![the observable result](https://gist.githubusercontent.com/factory/abc123/raw/def456/shot.svg)"
            ),
            "{body}"
        );
        // pr-images gate: no raw.githubusercontent link (hard fail).
        assert!(!body.contains("raw.githubusercontent.com"));
        // The image rides above the checklist (the body's anchor).
        assert!(
            body.find("### Visual evidence").unwrap()
                < body.find("### Pre-merge checklist").unwrap()
        );
        // The placeholder is gone from any body that carries a visual.
        assert!(!body.contains("pr-placeholder"), "{body}");
        // A visuals-less body still anchors with the placeholder (the
        // test-only path: §9 fails the drive without an asset).
        let bare = pr_body("T", "S", &test_docs(), "h", &[], &["g".to_string()], &[]);
        assert!(bare.starts_with("![factory-task]("), "{bare}");
    }

    #[test]
    fn render_visuals_empty_and_alt_escaping() {
        assert_eq!(render_visuals(&[]), "");
        let v = vec![PrVisual::Image {
            url: "u".to_string(),
            caption: Some("a ] b\nc".to_string()),
        }];
        let out = render_visuals(&v);
        // Caption collapses to one line; `]` escaped (it would close the
        // alt attribute early).
        assert!(out.contains("![a \\] b c](u)"), "{out}");
    }

    #[test]
    fn task_doc_links_and_raw_url_shape() {
        let d = task_doc_links("o", "R", "factory/task-9", 9);
        assert_eq!(d.plan.path, "docs/factory/task-9/plan.md");
        assert_eq!(
            d.plan.url,
            "https://github.com/o/R/blob/factory/task-9/docs/factory/task-9/plan.md"
        );
        assert_eq!(d.evidence.path, "docs/factory/task-9/evidence.md");
        assert_eq!(
            task_raw_url("o", "R", "b", "docs/factory/task-9/images/x.png"),
            "https://github.com/o/R/raw/b/docs/factory/task-9/images/x.png"
        );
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

    #[derive(Debug)]
    struct ChainInner;
    impl std::fmt::Display for ChainInner {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("HTTP 404 Not Found: GET /repos/x/y/commits")
        }
    }
    impl std::error::Error for ChainInner {}

    #[derive(Debug)]
    struct ChainOuter;
    impl std::fmt::Display for ChainOuter {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            // Exactly what octocrab 0.54's `Error::GitHub` variant prints
            // alone: the variant name, nothing else.
            f.write_str("GitHub")
        }
    }
    impl std::error::Error for ChainOuter {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&ChainInner)
        }
    }

    #[test]
    fn api_err_renders_the_source_chain_the_variant_name_hides() {
        // The live fault line was `github api: GitHub` — variant name only.
        // The chain walk must recover the nested reason.
        assert_eq!(
            api_err(ChainOuter),
            "GitHub: HTTP 404 Not Found: GET /repos/x/y/commits"
        );
        assert_eq!(
            api_err(ChainInner),
            "HTTP 404 Not Found: GET /repos/x/y/commits"
        );
    }

    #[test]
    fn token_file_missing_is_io_error_not_panic() {
        let gh = GitHub::from_token_file(Path::new("/nonexistent/factory-test-token"));
        assert!(matches!(gh, Err(GhError::Io(_))));
    }

    /// Throwaway mint dir per test; cleaned at the end of the test body.
    fn mint_dir(tag: &str) -> PathBuf {
        let mut dir = std::env::temp_dir();
        dir.push(format!("factory-github-mint-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn mint_writes_owner_only_file_with_trimmed_content() {
        let dir = mint_dir("write");
        let mint = mint_token(
            &dir,
            9,
            "factory-task9-implementer-1",
            3600,
            "  ghp_secretvalue123 \n",
        )
        .expect("mint");
        assert_eq!(
            mint.file,
            dir.join("factory-task9-implementer-1.token"),
            "file is <launch>.token in tokens_dir"
        );
        assert_eq!(
            std::fs::read_to_string(&mint.file).unwrap(),
            "ghp_secretvalue123\n",
            "trimmed content plus one trailing newline"
        );
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&mint.file).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o7777,
            0o400,
            "owner read only, no writes, no set bits"
        );
        assert_eq!(
            (mint.expires_at - mint.minted_at).num_seconds(),
            3600,
            "expires_at is minted_at + ttl"
        );
        assert!(mint.minted_at <= Utc::now(), "minted_at is a real UTC now");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mint_replaces_a_stale_leftover_at_mode_owner_only() {
        // M4-review finding 11, collision branch: a crash between revoke
        // and re-mint leaves `<launch>.token` behind; truncating it would
        // KEEP its old (loose) mode, which the exec launch gate refuses.
        // The mint must replace it and end at exactly 0400.
        use std::os::unix::fs::PermissionsExt;
        let dir = mint_dir("stale");
        std::fs::create_dir_all(&dir).unwrap();
        let stale = dir.join("factory-task7-implementer-1.token");
        std::fs::write(&stale, "ghp_oldleakedvalue\n").unwrap();
        std::fs::set_permissions(&stale, std::fs::Permissions::from_mode(0o664)).unwrap();
        let mint = mint_token(
            &dir,
            7,
            "factory-task7-implementer-1",
            600,
            "ghp_fresh123456",
        )
        .expect("mint over stale leftover");
        assert_eq!(
            std::fs::read_to_string(&mint.file).unwrap(),
            "ghp_fresh123456\n"
        );
        assert_eq!(
            std::fs::metadata(&mint.file).unwrap().permissions().mode() & 0o7777,
            0o400,
            "leftover mode replaced at creation, not truncated through"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mint_refuses_zero_ttl_without_writing() {
        let dir = mint_dir("ttl0");
        let err = mint_token(
            &dir,
            1,
            "factory-task1-implementer-1",
            0,
            "ghp_secretvalue123",
        )
        .unwrap_err();
        assert!(
            matches!(&err, GhError::Api(m) if m.starts_with("mint refused:")),
            "{err}"
        );
        assert!(
            !dir.join("factory-task1-implementer-1.token").exists(),
            "refusal writes no credential"
        );
    }

    #[test]
    fn mint_refuses_empty_content() {
        let dir = mint_dir("empty");
        let err = mint_token(&dir, 1, "factory-task1-implementer-1", 60, " \n\t ").unwrap_err();
        assert!(
            matches!(&err, GhError::Api(m) if m.starts_with("mint refused:")),
            "{err}"
        );
        assert!(
            !dir.join("factory-task1-implementer-1.token").exists(),
            "refusal writes no credential"
        );
    }

    #[test]
    fn revoke_deletes_file_and_missing_is_ok() {
        let dir = mint_dir("revoke");
        let mint = mint_token(
            &dir,
            2,
            "factory-task2-implementer-1",
            60,
            "ghp_secretvalue123",
        )
        .expect("mint");
        revoke(&mint).expect("revoke");
        assert!(!mint.file.exists(), "revoke removes the credential file");
        revoke(&mint).expect("re-revoke is idempotent");
        std::fs::remove_dir_all(&dir).unwrap();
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
            {"number": 7, "state": "closed", "merged_at": "2026-12-01T02:22:28Z", "merge_commit_sha": "m456",
             "head": {"sha": "abc123"}},
        ]);
        assert_eq!(
            map_pr_state(&resp).unwrap(),
            Some(PrState {
                number: 7,
                head_sha: "abc123".into(),
                merged: true,
                closed: true,
                merge_sha: Some("m456".into()),
            })
        );
    }

    #[test]
    fn map_pr_state_merged_without_merge_sha_is_none_sha() {
        let resp = serde_json::json!([
            {"number": 7, "state": "closed", "merged_at": "2026-12-01T02:22:28Z", "merge_commit_sha": null,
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
            {"number": 9, "state": "open", "merged_at": null, "merge_commit_sha": "testmerge",
             "head": {"sha": "head9"}},
            {"number": 8, "state": "closed", "merged_at": "2026-12-01T02:22:28Z", "merge_commit_sha": "old",
             "head": {"sha": "stale"}},
        ]);
        assert_eq!(
            map_pr_state(&resp).unwrap(),
            Some(PrState {
                number: 9,
                head_sha: "head9".into(),
                merged: false,
                closed: false,
                merge_sha: None,
            })
        );
    }

    #[test]
    fn map_pr_state_closed_unmerged_is_closed_not_open() {
        // The task-4 shape: closed on GitHub, never merged (`state:
        // closed` + `merged_at: null`). The watch must see `closed` —
        // treating a dead PR as open is what parked task 4 in
        // AwaitingMerge for 7 days while the board said merge_ready.
        let resp = serde_json::json!([
            {"number": 19, "state": "closed", "merged_at": null, "merge_commit_sha": null,
             "head": {"sha": "4158df6"}},
        ]);
        let s = map_pr_state(&resp).unwrap().unwrap();
        assert!(s.closed, "closed-unmerged must report closed");
        assert!(!s.merged);
        assert_eq!(s.merge_sha, None);
    }

    #[test]
    fn map_pr_state_missing_state_is_a_shape_failure() {
        // Never guess open-vs-closed: a response without `state` is a
        // shape failure, the same rule `merged_at` follows.
        let resp = serde_json::json!([
            {"number": 7, "merged_at": null, "merge_commit_sha": null,
             "head": {"sha": "abc123"}},
        ]);
        assert!(map_pr_state(&resp).is_err());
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

    // ---- M5 outcome watcher: fixtures + detector ----------------------

    fn ts(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn paths(v: &[&str]) -> Vec<String> {
        v.iter().map(|p| p.to_string()).collect()
    }

    fn cinfo(sha: &str, date: &str, message: &str, files: &[&str]) -> CommitInfo {
        CommitInfo {
            sha: sha.into(),
            date: ts(date),
            message: message.into(),
            files: paths(files),
        }
    }

    #[test]
    fn map_pr_file_names_maps_filenames() {
        let resp = serde_json::json!([
            {"sha": "a1", "filename": "crates/factory-github/src/lib.rs", "status": "modified"},
            {"sha": "a2", "filename": "docs/AGENT.md", "status": "added"},
        ]);
        assert_eq!(
            map_pr_file_names(&resp).unwrap(),
            paths(&["crates/factory-github/src/lib.rs", "docs/AGENT.md"])
        );
        // an empty array is a real answer (PR with no files listed)
        assert_eq!(
            map_pr_file_names(&serde_json::json!([])).unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn map_pr_file_names_shape_errors_are_api_errors() {
        // non-array body and a filename-less entry: never defaults.
        for bad in [
            serde_json::json!({"message": "Not Found"}),
            serde_json::json!([{"sha": "a1", "status": "modified"}]),
        ] {
            assert!(
                matches!(map_pr_file_names(&bad), Err(GhError::Api(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn commits_list_fixture_maps_and_detail_fixture_fills_files() {
        // Canned GET /repos/{o}/{r}/commits?since=... body: the list shape
        // carries sha + commit.message + committer date, NO paths.
        let list = serde_json::json!([
            {"sha": "fix0001", "commit": {"message": "fix: watch window off-by-one\n\nbody",
                "author": {"name": "rex", "date": "2026-12-01T09:00:00Z"},
                "committer": {"name": "GitHub", "date": "2026-12-01T10:00:00Z"}}},
            {"sha": "merge01", "commit": {"message": "feat: outcome watcher (#12)",
                "committer": {"date": "2026-12-01T00:00:00Z"}}},
        ]);
        let mut commits = map_commit_list_entries(&list).unwrap();
        assert_eq!(commits[0].sha, "fix0001");
        assert_eq!(commits[0].date, ts("2026-12-01T10:00:00Z")); // committer, not author
        assert_eq!(commits[0].message, "fix: watch window off-by-one\n\nbody");
        assert!(commits[0].files.is_empty()); // the list has no paths
                                              // Canned GET .../commits/{sha} detail body -> paths land in files.
        let detail = serde_json::json!({
            "sha": "fix0001",
            "files": [{"filename": "crates/factory-github/src/lib.rs", "additions": 3},
                      {"filename": "docs/AGENT.md", "additions": 1}],
        });
        commits[0].files = map_commit_files(&detail).unwrap();
        assert_eq!(
            commits[0],
            cinfo(
                "fix0001",
                "2026-12-01T10:00:00Z",
                "fix: watch window off-by-one\n\nbody",
                &["crates/factory-github/src/lib.rs", "docs/AGENT.md"],
            )
        );
    }

    #[test]
    fn map_commit_list_entries_shape_errors_are_api_errors() {
        for bad in [
            // non-array body
            serde_json::json!({"message": "Not Found"}),
            // missing sha
            serde_json::json!([
                {"commit": {"message": "x", "committer": {"date": "2026-12-01T00:00:00Z"}}}
            ]),
            // missing message
            serde_json::json!([
                {"sha": "a", "commit": {"committer": {"date": "2026-12-01T00:00:00Z"}}}
            ]),
            // missing committer date
            serde_json::json!([{"sha": "a", "commit": {"message": "x"}}]),
            // unparseable date
            serde_json::json!([
                {"sha": "a", "commit": {"message": "x", "committer": {"date": "yesterday"}}}
            ]),
        ] {
            assert!(
                matches!(map_commit_list_entries(&bad), Err(GhError::Api(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn map_commit_files_maps_paths_root_commit_is_empty() {
        let resp = serde_json::json!({"sha": "a", "files": [{"filename": "src/a.rs"}]});
        assert_eq!(map_commit_files(&resp).unwrap(), paths(&["src/a.rs"]));
        // GitHub omits `files` entirely for a parentless (root) commit:
        // legitimately zero touched paths, not a shape failure.
        assert_eq!(
            map_commit_files(&serde_json::json!({"sha": "root"})).unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn map_commit_files_shape_errors_are_api_errors() {
        for bad in [
            serde_json::json!({"sha": "a", "files": {"message": "Not Found"}}),
            serde_json::json!({"sha": "a", "files": [{"status": "added"}]}),
        ] {
            assert!(
                matches!(map_commit_files(&bad), Err(GhError::Api(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn detector_revert_of_landed_sha_reports_revert_with_exact_summary() {
        let merged_at = ts("2026-12-01T00:00:00Z");
        let commits = vec![
            // GitHub returns newest-first: the revert, then the merge
            // commit it names (dated exactly merged_at).
            cinfo(
                "rev2222bb",
                "2026-12-02T09:00:00Z",
                "Revert \"feat: outcome watcher (#12)\"\n\nThis reverts commit merge01.\n",
                &["src/a.rs", "src/b.rs"],
            ),
            cinfo(
                "merge01",
                "2026-12-01T00:00:00Z",
                "feat: outcome watcher (#12)",
                &["src/a.rs", "src/b.rs"],
            ),
        ];
        assert_eq!(
            detect_outcome_regression(
                &paths(&["src/a.rs", "src/b.rs"]),
                merged_at,
                7,
                &commits,
                ts("2026-12-03T00:00:00Z"),
            ),
            Some((
                "rev2222bb".into(),
                "revert rev2222: Revert \"feat: outcome watcher (#12)\" touching 2 of the PR's files".into(),
            ))
        );
    }

    #[test]
    fn detector_followup_fix_reports_with_exact_summary() {
        let merged_at = ts("2026-12-01T00:00:00Z");
        let commits = vec![cinfo(
            "fix0007zz",
            "2026-12-02T11:30:00Z",
            "fix: watch window off-by-one\n\nthe boundary poll skipped day 7",
            &["src/a.rs", "src/unrelated.rs"],
        )];
        assert_eq!(
            detect_outcome_regression(
                &paths(&["src/a.rs", "src/b.rs"]),
                merged_at,
                7,
                &commits,
                ts("2026-12-02T12:00:00Z"),
            ),
            Some((
                "fix0007zz".into(),
                "follow-up fix fix0007: fix: watch window off-by-one touching 1 of the PR's files"
                    .into(),
            ))
        );
    }

    #[test]
    fn detector_no_intersection_is_none() {
        let commits = vec![cinfo(
            "other01",
            "2026-12-02T09:00:00Z",
            "chore: bump deps",
            &["src/c.rs"], // shares no path with the PR
        )];
        assert_eq!(
            detect_outcome_regression(
                &paths(&["src/a.rs", "src/b.rs"]),
                ts("2026-12-01T00:00:00Z"),
                7,
                &commits,
                ts("2026-12-03T00:00:00Z"),
            ),
            None
        );
    }

    #[test]
    fn detector_commits_at_or_before_merge_never_indict() {
        let merged_at = ts("2026-12-01T00:00:00Z");
        // A commit BEFORE the merge touching the PR's files (its own
        // pre-merge history), and the merge commit itself dated exactly
        // merged_at: neither is post-merge activity.
        let commits = vec![
            cinfo(
                "merge01",
                "2026-12-01T00:00:00Z",
                "feat: x (#12)",
                &["src/a.rs"],
            ),
            cinfo("pre0001", "2026-11-30T23:00:00Z", "wip", &["src/a.rs"]),
        ];
        assert_eq!(
            detect_outcome_regression(
                &paths(&["src/a.rs"]),
                merged_at,
                7,
                &commits,
                ts("2026-12-03T00:00:00Z"),
            ),
            None
        );
    }

    #[test]
    fn detector_window_closed_at_watch_days_plus_one() {
        let merged_at = ts("2026-12-01T00:00:00Z");
        let commits = vec![cinfo(
            "fix0007",
            "2026-12-02T09:00:00Z",
            "fix: broke it again",
            &["src/a.rs"],
        )];
        // now = merged_at + (watch_days + 1) days: window shut, verdict None.
        assert_eq!(
            detect_outcome_regression(
                &paths(&["src/a.rs"]),
                merged_at,
                7,
                &commits,
                ts("2026-12-09T00:00:00Z"),
            ),
            None
        );
    }

    #[test]
    fn detector_window_open_at_exactly_watch_days() {
        let merged_at = ts("2026-12-01T00:00:00Z");
        let commits = vec![cinfo(
            "fix0007",
            "2026-12-02T09:00:00Z",
            "fix: broke it again",
            &["src/a.rs"],
        )];
        // exactly watch_days elapsed is still inside the window (strict >).
        let hit = detect_outcome_regression(
            &paths(&["src/a.rs"]),
            merged_at,
            7,
            &commits,
            ts("2026-12-08T00:00:00Z"),
        );
        assert_eq!(hit.unwrap().0, "fix0007");
    }

    #[test]
    fn detector_picks_newest_offender_equal_dates_keep_first_input() {
        let merged_at = ts("2026-12-01T00:00:00Z");
        let now = ts("2026-12-08T00:00:00Z");
        // GitHub newest-first order: newest offender wins over the older
        // revert it follows.
        let commits = vec![
            cinfo(
                "fix0007",
                "2026-12-05T00:00:00Z",
                "fix: retry after revert",
                &["src/a.rs"],
            ),
            cinfo(
                "rev2222",
                "2026-12-02T00:00:00Z",
                "Revert \"feat: x\"\n\nThis reverts commit merge01.\n",
                &["src/a.rs"],
            ),
            cinfo("merge01", "2026-12-01T00:00:00Z", "feat: x", &["src/a.rs"]),
        ];
        assert_eq!(
            detect_outcome_regression(&paths(&["src/a.rs"]), merged_at, 7, &commits, now)
                .unwrap()
                .0,
            "fix0007"
        );
        // Equal dates: stable tie-break, FIRST entry in input order wins.
        let tied = vec![
            cinfo(
                "first01",
                "2026-12-03T00:00:00Z",
                "first fix",
                &["src/a.rs"],
            ),
            cinfo(
                "secon01",
                "2026-12-03T00:00:00Z",
                "second fix",
                &["src/a.rs"],
            ),
        ];
        assert_eq!(
            detect_outcome_regression(&paths(&["src/a.rs"]), merged_at, 7, &tied, now)
                .unwrap()
                .0,
            "first01"
        );
    }

    #[test]
    fn detector_revert_title_with_unknown_sha_is_followup_fix() {
        // `Revert `-titled, but its trailer names a sha that is NOT among
        // the commits handed in: not confidently a revert of landed work,
        // so it is reported as the weaker follow-up fix label.
        let merged_at = ts("2026-12-01T00:00:00Z");
        let commits = vec![
            cinfo(
                "rev3333",
                "2026-12-02T00:00:00Z",
                "Revert \"feat: x\"\n\nThis reverts commit dead0000ffffffffffffffffffffffffffff.\n",
                &["src/a.rs"],
            ),
            cinfo("merge01", "2026-12-01T00:00:00Z", "feat: x", &["src/a.rs"]),
        ];
        let (sha, summary) = detect_outcome_regression(
            &paths(&["src/a.rs"]),
            merged_at,
            7,
            &commits,
            ts("2026-12-03T00:00:00Z"),
        )
        .unwrap();
        assert_eq!(sha, "rev3333");
        assert_eq!(
            summary,
            "follow-up fix rev3333: Revert \"feat: x\" touching 1 of the PR's files"
        );
    }
}
