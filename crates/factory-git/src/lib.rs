//! Worktree and branch operations via the git CLI, run inside the daemon
//! container against bind-mounted checkouts (v0 §7: nothing is built in the
//! primary checkout).
//!
//! One worktree per task, one branch per task:
//! `/worktrees/<repo>/task-<id>` on `factory/task-<id>`, based on the repo's
//! registered base branch. Cancellation deletes the container but keeps the
//! worktree (the human decides what happens to the branch).
//!
//! Push is the one place git may touch the shared remote, so it carries a
//! mechanical master-guard: `push_branch` refuses any branch outside the
//! `factory/task-` namespace before a git process is even spawned — the
//! registry has no branch protection to fall back on, so the code is the
//! enforcement. Pushes are daemon-side with the ssh deploy key, never from
//! task containers (the agent could `git push --force` master otherwise).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("git {cmd}: {stderr}")]
    Failed { cmd: String, stderr: String },
    #[error("bad ref: {0}")]
    Ref(String),
}

/// The only branch namespace the factory is allowed to push (master-guard).
const GUARD_PREFIX: &str = "factory/task-";

pub fn worktree_path(worktrees_root: &str, repo: &str, task_id: u64) -> PathBuf {
    PathBuf::from(worktrees_root)
        .join(repo)
        .join(format!("task-{task_id}"))
}

pub fn branch_name(task_id: u64) -> String {
    format!("factory/task-{task_id}")
}

/// Run `git -C dir <args>`, returning trimmed-ready stdout on success.
/// Stdin is closed so git can never block waiting for a credential prompt.
pub fn git_workdir(dir: &Path, args: &[&str]) -> Result<String, GitError> {
    run_git(dir, args, None)
}

fn run_git(dir: &Path, args: &[&str], ssh_cmd: Option<&str>) -> Result<String, GitError> {
    let cmd = format!("git -C {} {}", dir.display(), args.join(" "));
    let mut command = Command::new("git");
    command
        // The daemon runs as root against host checkouts owned by another
        // uid; git's ownership guard would reject every call. The wildcard
        // is scoped to this one invocation - the daemon only ever targets
        // paths its registry config names.
        .arg("-c")
        .arg("safe.directory=*")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(ssh) = ssh_cmd {
        command.env("GIT_SSH_COMMAND", ssh);
    }
    let out = command.output().map_err(|e| GitError::Failed {
        cmd: cmd.clone(),
        stderr: e.to_string(),
    })?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(GitError::Failed {
            cmd,
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

/// Refresh `origin/*` in the primary checkout from an EXPLICIT url before
/// any branch point is cut. Daemon fetches never rely on the remote name
/// or user-level git config: the checkout's `origin` may be a plain https
/// URL (host rewrites are invisible inside containers) and the container
/// has no https credential at all. A local-path `url` works too — those
/// remotes ignore `ssh_cmd`.
pub fn fetch_url(checkout: &Path, url: &str, ssh_cmd: Option<&str>) -> Result<(), GitError> {
    run_git(
        checkout,
        &["fetch", url, "+refs/heads/*:refs/remotes/origin/*"],
        ssh_cmd,
    )
    .map(|_| ())
}

/// The one ssh identity shape the daemon uses for every wire transport.
fn ssh_identity(key_path: &Path, known_hosts: &Path) -> String {
    format!(
        "ssh -i {} -o UserKnownHostsFile={} -o IdentitiesOnly=yes",
        key_path.display(),
        known_hosts.display()
    )
}

/// Deploy-key fetch, the mirror of [`push_branch`]'s identity.
pub fn fetch_ssh(
    checkout: &Path,
    ssh_url: &str,
    key_path: &Path,
    known_hosts: &Path,
) -> Result<(), GitError> {
    fetch_url(
        checkout,
        ssh_url,
        Some(&ssh_identity(key_path, known_hosts)),
    )
}

/// `git worktree add -b factory/task-<id> --no-track <root>/<repo>/task-<id>
/// origin/<base>` in the primary checkout. An existing worktree directory or
/// branch is an error (task ids are not recycled; a collision means the
/// orchestrator is confused, not that it should clobber).
pub fn create_worktree(
    checkout: &Path,
    worktrees_root: &Path,
    repo: &str,
    task_id: u64,
    base_branch: &str,
) -> Result<PathBuf, GitError> {
    let root = worktrees_root.display().to_string();
    let path = worktree_path(&root, repo, task_id);
    let branch = branch_name(task_id);
    let planned = format!("worktree add {repo} task-{task_id}");
    if path.exists() {
        return Err(GitError::Failed {
            cmd: planned,
            stderr: format!("worktree path already exists: {}", path.display()),
        });
    }
    if !git_workdir(checkout, &["branch", "--list", &branch])?
        .trim()
        .is_empty()
    {
        return Err(GitError::Failed {
            cmd: planned,
            stderr: format!("branch already exists: {branch}"),
        });
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| GitError::Failed {
            cmd: planned.clone(),
            stderr: format!("cannot create {}: {e}", parent.display()),
        })?;
    }
    git_workdir(
        checkout,
        &[
            "worktree",
            "add",
            "-b",
            &branch,
            "--no-track",
            &path.to_string_lossy(),
            &format!("origin/{base_branch}"),
        ],
    )?;
    Ok(path)
}

/// Freeze a worktree at one exact commit: `git -C <wt> checkout --force
/// --detach <sha>` (M3 review rounds: reviewers inspect exactly the frozen
/// SHA and nothing else, 8A §1). `--force` discards whatever dirty state a
/// prior attempt left; `--detach` moves no branch.
pub fn checkout_detached(worktree: &Path, sha: &str) -> Result<(), GitError> {
    git_workdir(worktree, &["checkout", "--force", "--detach", sha]).map(|_| ())
}

pub fn head_sha(worktree: &Path) -> Result<String, GitError> {
    Ok(git_workdir(worktree, &["rev-parse", "HEAD"])?
        .trim()
        .to_string())
}

/// Stage everything and commit; an already-clean worktree (e.g. after checks
/// re-ran on an identical tree) is not an error — it returns the current sha.
pub fn commit_all(worktree: &Path, message: &str) -> Result<String, GitError> {
    git_workdir(worktree, &["add", "-A"])?;
    if git_workdir(worktree, &["status", "--porcelain"])?
        .trim()
        .is_empty()
    {
        return head_sha(worktree);
    }
    git_workdir(worktree, &["commit", "-m", message])?;
    head_sha(worktree)
}

/// Files this task's commits touch, against the merge-base with the base
/// branch (what the scope-drift check compares to `protected_paths`).
pub fn touched_paths(worktree: &Path, base_branch: &str) -> Result<Vec<String>, GitError> {
    let out = git_workdir(
        worktree,
        &[
            "diff",
            "--name-only",
            &format!("origin/{base_branch}...HEAD"),
        ],
    )?;
    Ok(out
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect())
}

/// Unguarded push primitive: caller supplies the exact refspec. `ssh_cmd`
/// becomes `GIT_SSH_COMMAND` when set (local-path remotes ignore it).
pub fn push_ref(
    worktree: &Path,
    remote: &str,
    refspec: &str,
    ssh_cmd: Option<&str>,
) -> Result<(), GitError> {
    run_git(worktree, &["push", remote, refspec], ssh_cmd).map(|_| ())
}

/// Daemon-side push with the ssh deploy key. The branch guard runs before any
/// git process spawns: anything not in the `factory/task-` namespace fails
/// with [`GitError::Ref`] without touching the repo or the remote.
pub fn push_branch(
    worktree: &Path,
    ssh_url: &str,
    key_path: &Path,
    known_hosts: &Path,
    branch: &str,
) -> Result<(), GitError> {
    if !branch.starts_with(GUARD_PREFIX) {
        return Err(GitError::Ref(branch.to_string()));
    }
    let ssh_cmd = ssh_identity(key_path, known_hosts);
    push_ref(
        worktree,
        ssh_url,
        &format!("HEAD:refs/heads/{branch}"),
        Some(&ssh_cmd),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn layout_is_one_worktree_and_branch_per_task() {
        assert_eq!(
            worktree_path("/worktrees", "discordmod", 7),
            PathBuf::from("/worktrees/discordmod/task-7")
        );
        assert_eq!(branch_name(7), "factory/task-7");
    }

    static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(0);

    /// Fresh temp root (std only; `tempfile` would be an external dep).
    fn scratch(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let n = SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "factory-git-{}-{n}-{nanos}-{tag}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        git_workdir(dir, args).unwrap_or_else(|e| panic!("git {} failed: {e}", args.join(" ")))
    }

    /// bare remote (master) + seeded clone under one scratch root.
    fn fixture(tag: &str) -> PathBuf {
        let root = scratch(tag);
        let remote = root.join("remote");
        std::fs::create_dir_all(&remote).unwrap();
        git(&remote, &["init", "--bare", "--initial-branch=master"]);
        let seed = root.join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        git(&seed, &["init", "--initial-branch=master"]);
        git(&seed, &["config", "user.name", "Factory Test"]);
        git(&seed, &["config", "user.email", "factory-test@localhost"]);
        std::fs::write(seed.join("README.md"), "seed\n").unwrap();
        git(&seed, &["add", "-A"]);
        git(&seed, &["commit", "-m", "seed"]);
        git(&seed, &["push", remote.to_str().unwrap(), "master"]);
        git(&root, &["clone", remote.to_str().unwrap(), "repo"]);
        // clones don't inherit the seed's local identity; worktrees share the
        // checkout's config, so set it there (the daemon image does the same).
        git(&root.join("repo"), &["config", "user.name", "Factory Test"]);
        git(
            &root.join("repo"),
            &["config", "user.email", "factory-test@localhost"],
        );
        root
    }

    #[test]
    fn full_workflow_against_local_bare_remote() {
        let root = fixture("workflow");
        let repo = root.join("repo");
        let remote = root.join("remote");
        let wt_root = root.join("worktrees");

        fetch_url(&repo, remote.to_str().unwrap(), None).unwrap();
        let wt = create_worktree(&repo, &wt_root, "testrepo", 7, "master").unwrap();
        assert_eq!(
            wt,
            worktree_path(&wt_root.display().to_string(), "testrepo", 7)
        );
        assert_eq!(
            git(&wt, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
            "factory/task-7"
        );
        // collision on the same task id ⇒ Err, nothing clobbered
        assert!(create_worktree(&repo, &wt_root, "testrepo", 7, "master").is_err());

        std::fs::write(wt.join("hello.txt"), "hi\n").unwrap();
        let sha = commit_all(&wt, "task 7: hello").unwrap();
        assert_eq!(sha, head_sha(&wt).unwrap());
        assert_eq!(sha.len(), 40);
        assert_eq!(
            touched_paths(&wt, "master").unwrap(),
            vec!["hello.txt".to_string()]
        );
        // already clean ⇒ no empty commit, same sha
        assert_eq!(commit_all(&wt, "noop").unwrap(), sha);

        push_ref(
            &wt,
            remote.to_str().unwrap(),
            "HEAD:refs/heads/factory/task-7",
            None,
        )
        .unwrap();
        assert_eq!(
            git(&remote, &["rev-parse", "refs/heads/factory/task-7"]).trim(),
            sha
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn push_branch_succeeds_for_factory_namespace() {
        let root = fixture("pushbranch");
        let repo = root.join("repo");
        let remote = root.join("remote");
        let wt = create_worktree(&repo, &root.join("worktrees"), "testrepo", 8, "master").unwrap();
        std::fs::write(wt.join("fix.rs"), "fn f() {}\n").unwrap();
        let sha = commit_all(&wt, "task 8: fix").unwrap();
        // local-path transport never spawns ssh; the key paths are unused
        push_branch(
            &wt,
            remote.to_str().unwrap(),
            &root.join("nokey"),
            &root.join("nokh"),
            "factory/task-8",
        )
        .unwrap();
        assert_eq!(
            git(&remote, &["rev-parse", "refs/heads/factory/task-8"]).trim(),
            sha
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn push_branch_refuses_anything_outside_the_namespace_before_spawning_git() {
        // paths that are not a repo and not a remote at all: the guard must
        // reject via GitError::Ref without ever invoking git (a Failed error
        // would prove a git process ran).
        let fake_wt = scratch("guard");
        for bad in ["master", "feature/x", ""] {
            let err = push_branch(
                &fake_wt,
                "/nonexistent/remote.git",
                Path::new("/nonexistent/key"),
                Path::new("/nonexistent/known_hosts"),
                bad,
            )
            .unwrap_err();
            assert!(
                matches!(err, GitError::Ref(_)),
                "push_branch accepted {bad:?}: {err}"
            );
        }
        let _ = std::fs::remove_dir_all(&fake_wt);
    }
}
