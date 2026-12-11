//! Worktree and branch operations via the git CLI, run inside the daemon
//! container against bind-mounted checkouts (v0 §7: nothing is built in the
//! primary checkout).
//!
//! One worktree per task, one branch per task:
//! `/worktrees/<repo>/task-<id>` on `factory/task-<id>`, based on the repo's
//! registered base branch. Cancellation deletes the container AND the
//! worktree (owner decision 2026-12-11); the branch survives — the human
//! decides what happens to it.
//!
//! Push is the one place git may touch the shared remote, so it carries a
//! mechanical master-guard: `push_branch` refuses any branch outside the
//! `factory/task-` namespace before a git process is even spawned — the
//! registry has no branch protection to fall back on, so the code is the
//! enforcement. Pushes are daemon-side with the ssh deploy key, never from
//! task containers (the agent could `git push --force` master otherwise).

//! Checkout sync (owner directive 2026-12-10) is the one operation that
//! moves a checkout's OWN base branch: [`sync_base_branch`] keeps it at
//! `origin/<base>` (fast-forward, or a merge commit when diverged) — never
//! a push, never a rebase, never a force.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{LazyLock, Mutex};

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

/// Command-scope config pins every daemon git invocation carries. The
/// checkouts these run against are agent-writable (task worktrees), so
/// repo-local config must never be able to aim execution: hooks and
/// fsmonitor are the classic vectors (a planted pre-commit hook or
/// `core.fsmonitor` program in `<checkout>/.git` would otherwise run
/// daemon-side, as root, on the next commit/merge/status). Command-line
/// `-c` values outrank local config, and an empty `credential.helper=`
/// resets any helper list the repo config assembled. `protocol.ext`
/// stays never: daemon transports are https/ssh/local-path only.
const GIT_HARDENING_ARGS: &[&str] = &[
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.pager=cat",
    "-c",
    "credential.helper=",
    "-c",
    "protocol.ext.allow=never",
];

/// Inherited discovery/config env vars scrubbed from every daemon git
/// spawn before the validated pins below are applied. The daemon's own
/// environment is trusted, but a leaked `GIT_DIR`/`GIT_CONFIG_COUNT`
/// (e.g. from a shell that ran agent code) must never redirect a
/// daemon-side repository or inject config past the `-c` pins.
const GIT_ENV_SCRUB: &[&str] = &[
    "GIT_WORK_TREE",
    "GIT_NAMESPACE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_INDEX_FILE",
    "GIT_CONFIG",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
];

fn apply_git_dirs(command: &mut Command, dirs: Option<&(PathBuf, PathBuf)>) {
    for key in GIT_ENV_SCRUB {
        command.env_remove(key);
    }
    command.env_remove("GIT_DIR");
    command.env_remove("GIT_COMMON_DIR");
    if let Some((git_dir, common)) = dirs {
        command.env("GIT_DIR", git_dir);
        command.env("GIT_COMMON_DIR", common);
    }
}

/// Lexical path normalization (no filesystem access): `.` dropped,
/// `..` popped. Used to compare a worktree gitdir's expected common
/// dir against what its `commondir` file claims.
fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn same_path(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => normalize_lexical(a) == normalize_lexical(b),
    }
}

/// Registry-threaded expected (gitdir, common dir) per worktree,
/// populated from orchestrator-known registry data (`cfg.checkout`)
/// at `create_worktree` and at drive/review entry points. The agent
/// controls the worktree's `.git` pointer and gitdir contents, so
/// expectations derived from those paths alone are circular (PR #34
/// review residual): a registered expectation is ground truth the
/// agent cannot influence. Unregistered worktrees (e.g. first cycle
/// after a daemon restart, before entry-point registration) fall back
/// to the structural shape check in `resolve_git_dirs`.
fn worktree_expectations() -> &'static Mutex<HashMap<PathBuf, (PathBuf, PathBuf)>> {
    static EXPECTATIONS: LazyLock<Mutex<HashMap<PathBuf, (PathBuf, PathBuf)>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    &EXPECTATIONS
}

/// Register the expected (gitdir, common dir) for a linked worktree
/// from registry-known data. Idempotent; called by `create_worktree`
/// and by the orchestrator drive/review entry points with
/// `cfg.checkout` — never from agent-influenced paths.
pub fn register_worktree_common(worktree: &Path, checkout: &Path) {
    let common = checkout.join(".git");
    let stem = worktree
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let gitdir = common.join("worktrees").join(stem);
    if let Ok(mut map) = worktree_expectations().lock() {
        map.insert(worktree.to_path_buf(), (gitdir, common));
    }
}

fn registered_expectation(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    worktree_expectations()
        .lock()
        .ok()
        .and_then(|m| m.get(dir).cloned())
}

/// Resolve (and validate) the GIT_DIR / GIT_COMMON_DIR pair for `dir`
/// before any daemon git spawn (2026-12-11 PR review blocker).
///
/// A linked worktree's `.git` pointer + gitdir (incl. its `commondir`
/// file) are agent-writable: rewriting either at a crafted common dir
/// makes daemon git read an agent-authored config — filter drivers,
/// gpg programs, askPass — straight past the `-c` pins, which cover
/// only named keys. Validation, strongest first:
///
/// 1. **Registered expectation** (`register_worktree_common`, from
///    registry `cfg.checkout`): the `.git` pointer must resolve
///    EXACTLY to the registered gitdir, and `commondir` to the
///    registered common dir. Agent-controlled paths are never
///    consulted as ground truth.
/// 2. **Shape fallback** (unregistered): gitdir must sit at
///    `<something>/.git/worktrees/<stem>` and `commondir` must resolve
///    to `<something>/.git`. Stops relocation tricks, not a shaped
///    fake tree — entry points register before first use, so this is
///    only the restart-window floor.
///
/// Validated pairs are pinned via env, which outranks discovery.
/// `Ok(None)` = `dir` is not (yet) a repository — `init`/`clone`
/// targets — and the spawn proceeds unpinned, exactly as before.
fn resolve_git_dirs(dir: &Path) -> Result<Option<(PathBuf, PathBuf)>, String> {
    let dotgit = dir.join(".git");
    if dotgit.is_dir() {
        return Ok(Some((dotgit.clone(), dotgit)));
    }
    if dotgit.is_file() {
        let content = std::fs::read_to_string(&dotgit)
            .map_err(|e| format!("read {}: {e}", dotgit.display()))?;
        let rel = content
            .trim()
            .strip_prefix("gitdir:")
            .ok_or_else(|| format!("malformed .git file at {}", dotgit.display()))?
            .trim();
        let rel_path = Path::new(rel);
        let gitdir = normalize_lexical(&if rel_path.is_absolute() {
            rel_path.to_path_buf()
        } else {
            dir.join(rel_path)
        });
        let registered = registered_expectation(dir);
        let (expected_gitdir, expected) = if let Some((reg_gitdir, reg_common)) = &registered {
            (reg_gitdir.clone(), reg_common.clone())
        } else {
            // Shape fallback (unregistered): gitdir must sit at
            // `<something>/.git/worktrees/<stem>`.
            let shaped = gitdir
                .parent()
                .and_then(|p| p.file_name())
                .is_some_and(|n| n == "worktrees")
                && gitdir
                    .parent()
                    .and_then(|p| p.parent())
                    .and_then(|p| p.file_name())
                    .is_some_and(|n| n == ".git");
            if !shaped {
                return Err(format!(
                    "commondir validation failed for {}: gitdir {} is not shaped like <checkout>/.git/worktrees/<task> and no registered expectation exists — refusing to run daemon git against a relocated repository",
                    dir.display(),
                    gitdir.display()
                ));
            }
            (gitdir.clone(), normalize_lexical(&gitdir.join("../..")))
        };
        if registered.is_some() && !same_path(&gitdir, &expected_gitdir) {
            return Err(format!(
                "commondir validation failed for {}: .git pointer resolves to {} but the registered gitdir is {} — refusing to run daemon git against an agent-redirected repository",
                dir.display(),
                gitdir.display(),
                expected_gitdir.display()
            ));
        }
        let commondir_file = gitdir.join("commondir");
        let resolved = if commondir_file.is_file() {
            let raw = std::fs::read_to_string(&commondir_file)
                .map_err(|e| format!("read {}: {e}", commondir_file.display()))?;
            let claimed = Path::new(raw.trim());
            normalize_lexical(&if claimed.is_absolute() {
                claimed.to_path_buf()
            } else {
                gitdir.join(claimed)
            })
        } else {
            expected.clone()
        };
        if !same_path(&resolved, &expected) {
            return Err(format!(
                "commondir validation failed for {}: claimed common dir {} is not the expected {} — refusing to run daemon git against an agent-redirected repository",
                dir.display(),
                resolved.display(),
                expected.display()
            ));
        }
        return Ok(Some((gitdir, expected)));
    }
    // Bare repository: the dir itself is the git dir.
    if dir.join("HEAD").is_file() && dir.join("objects").is_dir() {
        return Ok(Some((dir.to_path_buf(), dir.to_path_buf())));
    }
    Ok(None)
}

fn run_git(dir: &Path, args: &[&str], ssh_cmd: Option<&str>) -> Result<String, GitError> {
    let cmd = format!("git -C {} {}", dir.display(), args.join(" "));
    let dirs = resolve_git_dirs(dir).map_err(|stderr| GitError::Failed {
        cmd: cmd.clone(),
        stderr,
    })?;
    let mut command = Command::new("git");
    command
        // The daemon runs as root against host checkouts owned by another
        // uid; git's ownership guard would reject every call. The wildcard
        // is scoped to this one invocation - the daemon only ever targets
        // paths its registry config names.
        .arg("-c")
        .arg("safe.directory=*")
        .args(GIT_HARDENING_ARGS)
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_git_dirs(&mut command, dirs.as_ref());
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

/// Like [`run_git`], but a failure's text carries BOTH streams: the merge
/// family reports its conflict/refusal narrative on stdout (git 2.39,
/// verified in-container), and an operator-facing `Blocked` reason built
/// from an empty stderr is noise. Success returns stdout exactly as
/// [`run_git`] does.
fn run_git_both(dir: &Path, args: &[&str], ssh_cmd: Option<&str>) -> Result<String, GitError> {
    let cmd = format!("git -C {} {}", dir.display(), args.join(" "));
    let dirs = resolve_git_dirs(dir).map_err(|stderr| GitError::Failed {
        cmd: cmd.clone(),
        stderr,
    })?;
    let mut command = Command::new("git");
    command
        .arg("-c")
        .arg("safe.directory=*")
        .args(GIT_HARDENING_ARGS)
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_git_dirs(&mut command, dirs.as_ref());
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
        let mut text = String::from_utf8_lossy(&out.stderr).into_owned();
        let stdout = String::from_utf8_lossy(&out.stdout);
        if !stdout.trim().is_empty() {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(stdout.trim());
        }
        Err(GitError::Failed { cmd, stderr: text })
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
/// `GIT_SSH_COMMAND` is parsed by a shell, so both paths are
/// single-quoted: a registry path containing spaces or metacharacters
/// must arrive as one literal word, never as shell syntax.
fn ssh_identity(key_path: &Path, known_hosts: &Path) -> String {
    fn shell_quote(s: &str) -> String {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
    format!(
        "ssh -i {} -o UserKnownHostsFile={} -o IdentitiesOnly=yes",
        shell_quote(&key_path.to_string_lossy()),
        shell_quote(&known_hosts.to_string_lossy())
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

/// What one [`sync_base_branch`] pass did, or why it deliberately moved
/// nothing. The daemon loop prints every non-`UpToDate` outcome verbatim:
/// a sync that cannot finish is an operator fact (a dirty tree, a conflict,
/// a missing branch), never a silent no-op.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncOutcome {
    /// The local base branch is already at `origin/<base>`.
    UpToDate,
    /// Origin is fully contained in the local branch (the local branch
    /// carries unpushed commits): nothing to do — the daemon never pushes,
    /// so this is the quiet steady state of a human-first workflow.
    LocalAhead,
    /// The checkout has no local `<base>` branch: nothing to sync (the
    /// daemon never creates one — a missing branch is a human fact).
    NoLocalBranch,
    /// The fetch brought no `origin/<base>`: the registry names a branch
    /// that does not exist on the remote (or the remote moved it).
    NoRemoteBranch,
    /// The local branch was strictly behind and fast-forwarded to
    /// `origin/<base>`; `from`/`to` are the shas either side of the move.
    FastForwarded { from: String, to: String },
    /// The local branch had DIVERGED (unpushed local commits) and
    /// `origin/<base>` was merged into it: the merge commit records the
    /// reconciliation, both sides' work is kept, nothing is rewritten.
    Merged { local: String, remote: String },
    /// Diverged and the merge conflicted: the merge was ABORTED whole —
    /// branch, index, and working tree are exactly as before. A human
    /// resolves; the daemon never picks a side.
    Conflict,
    /// Git refused the update (uncommitted changes the update would touch,
    /// a lock, an unfinished merge): nothing moved; `reason` is git's own
    /// text.
    Blocked { reason: String },
}

/// Keep the checkout's local `<base_branch>` at `origin/<base_branch>`
/// (owner directive 2026-12-10): fetch from the EXPLICIT `url` (same
/// discipline as [`fetch_url`]), then fast-forward when the local branch is
/// strictly behind, or MERGE `origin/<base>` into it when the two have
/// diverged — the daemon's own merged PRs plus unpushed local commits is
/// exactly this shape. The safety envelope is mechanical: git refuses an
/// update that would dirty over uncommitted work (`Blocked`), a conflicted
/// merge is aborted whole (`Conflict`), and the daemon never pushes,
/// rebases, force-updates, or creates the branch — master moves only by
/// human hands, the checkout only ever GAINS commits. The merge commit
/// carries the daemon identity (never the checkout owner's) so the record
/// is honest.
pub fn sync_base_branch(
    checkout: &Path,
    url: &str,
    base_branch: &str,
    ssh_cmd: Option<&str>,
) -> Result<SyncOutcome, GitError> {
    // A merge already in progress belongs to a human (or to a pass that
    // crashed mid-resolution — sync cannot tell, and `merge --abort` would
    // destroy that resolution work): sync never touches an in-progress
    // merge. The 2026-12-10 field edge: the daemon's own sync aborted an
    // unresolved merge that was not its own.
    if run_git(
        checkout,
        &["rev-parse", "-q", "--verify", "MERGE_HEAD"],
        ssh_cmd,
    )
    .is_ok()
    {
        return Ok(SyncOutcome::Blocked {
            reason: "a merge is already in progress (MERGE_HEAD) — sync leaves it alone"
                .to_string(),
        });
    }
    fetch_url(checkout, url, ssh_cmd)?;
    let local_ref = format!("refs/heads/{base_branch}");
    let remote_ref = format!("refs/remotes/origin/{base_branch}");
    let local = match git_workdir(checkout, &["rev-parse", "--verify", &local_ref]) {
        Ok(sha) => sha.trim().to_string(),
        Err(_) => return Ok(SyncOutcome::NoLocalBranch),
    };
    let remote = match git_workdir(checkout, &["rev-parse", "--verify", &remote_ref]) {
        Ok(sha) => sha.trim().to_string(),
        Err(_) => return Ok(SyncOutcome::NoRemoteBranch),
    };
    if local == remote {
        return Ok(SyncOutcome::UpToDate);
    }
    // Origin fully contained (local strictly ahead with unpushed commits):
    // the sync's job — origin's content reaches the checkout — is already
    // done, and the daemon never pushes, so this is a quiet steady state.
    if run_git(
        checkout,
        &["merge-base", "--is-ancestor", &remote, &local],
        ssh_cmd,
    )
    .is_ok()
    {
        return Ok(SyncOutcome::LocalAhead);
    }
    // Strictly behind (local is an ancestor of origin): fast-forward only —
    // git itself refuses when uncommitted changes sit under the update.
    if run_git(
        checkout,
        &["merge-base", "--is-ancestor", &local, &remote],
        ssh_cmd,
    )
    .is_ok()
    {
        return match run_git_both(checkout, &["merge", "--ff-only", &remote], ssh_cmd) {
            Ok(_) => Ok(SyncOutcome::FastForwarded {
                from: local,
                to: remote,
            }),
            Err(e) => Ok(SyncOutcome::Blocked {
                reason: e.to_string(),
            }),
        };
    }
    // Diverged: merge origin/<base> into the local branch under the daemon
    // identity. A conflict rolls the merge back whole; any other refusal
    // (dirty tree, lock) moves nothing.
    let msg = format!("factory: sync {base_branch} with origin/{base_branch}");
    let merge = run_git_both(
        checkout,
        &[
            "-c",
            "user.name=factory daemon",
            "-c",
            "user.email=factory-daemon@localhost",
            "merge",
            "--no-edit",
            "-m",
            &msg,
            &remote,
        ],
        ssh_cmd,
    );
    match merge {
        Ok(_) => Ok(SyncOutcome::Merged { local, remote }),
        Err(e) => {
            let reason = e.to_string();
            // RACE guard: a merge git refused because one is already
            // UNCONCLUDED belongs to a human (started between the pre-check
            // and this call) — `merge --abort` would destroy their
            // resolution work. Leave it entirely alone.
            if reason.contains("not concluded your merge") {
                return Ok(SyncOutcome::Blocked { reason });
            }
            // Classification is STATE-based, not text-based: a conflicted
            // merge leaves MERGE_HEAD behind (git's narrative lives on
            // stdout, which only `run_git_both` folds into the reason),
            // while a refused merge (dirty tree, lock) never started one.
            // `--abort` restores the exact pre-merge state on a conflict
            // and is a no-op error otherwise — the tree is never left
            // mid-conflict for the next pass (or the human) to trip over.
            let conflicted = run_git(
                checkout,
                &["rev-parse", "-q", "--verify", "MERGE_HEAD"],
                ssh_cmd,
            )
            .is_ok()
                || reason.contains("CONFLICT");
            let _ = run_git(checkout, &["merge", "--abort"], ssh_cmd);
            if conflicted {
                Ok(SyncOutcome::Conflict)
            } else {
                Ok(SyncOutcome::Blocked { reason })
            }
        }
    }
}

/// Deploy-key sync, the mirror of [`fetch_ssh`]'s identity: the repo's own
/// key when the registry names one, the daemon default otherwise.
pub fn sync_base_branch_ssh(
    checkout: &Path,
    ssh_url: &str,
    base_branch: &str,
    key_path: &Path,
    known_hosts: &Path,
) -> Result<SyncOutcome, GitError> {
    sync_base_branch(
        checkout,
        ssh_url,
        base_branch,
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
    register_worktree_common(&path, checkout);
    Ok(path)
}

/// Reap one task's worktree — the cancel path's cleanup (owner decision
/// 2026-12-11; this module's header used to keep the worktree on cancel).
/// A registered worktree goes through `git worktree remove --force` (dirty
/// state is discarded: cancellation is terminal). A directory whose
/// registration is broken — its gitdir link points at a missing or
/// incomplete `.git/worktrees` entry, so git can no longer manage it while
/// the directory is still factory property at the deterministic task path
/// (observed on task 28) — is removed explicitly instead. `prune` then
/// keeps the checkout's worktree list clean. The branch `factory/task-<id>`
/// survives every path: committed work stays reachable for the human.
pub fn remove_worktree(checkout: &Path, worktree: &Path) -> Result<(), GitError> {
    if worktree.exists() {
        let linked = git_workdir(worktree, &["rev-parse", "--git-dir"]).is_ok();
        if linked {
            git_workdir(
                checkout,
                &["worktree", "remove", "--force", &worktree.to_string_lossy()],
            )?;
        } else {
            std::fs::remove_dir_all(worktree).map_err(|e| GitError::Failed {
                cmd: format!("rm -rf {}", worktree.display()),
                stderr: e.to_string(),
            })?;
        }
    }
    git_workdir(checkout, &["worktree", "prune"])?;
    Ok(())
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
///
/// Rename-aware on purpose: `--name-only` lists only a rename's
/// destination, so renaming a protected file to an innocuous path (and
/// editing it there) would slip every protected-path gate that consumes
/// this list. `--name-status -z` emits both sides of an R/C entry and
/// NUL-terminates fields, so paths with spaces or newlines survive.
/// Both sides are returned: the old path is a touch (deletion of the
/// protected file), the new path is a touch (creation at the new name).
pub fn touched_paths(worktree: &Path, base_branch: &str) -> Result<Vec<String>, GitError> {
    let out = git_workdir(
        worktree,
        &[
            "diff",
            "--name-status",
            "-z",
            "--find-renames",
            &format!("origin/{base_branch}...HEAD"),
        ],
    )?;
    Ok(parse_name_status_z(&out))
}

/// Parse `git diff --name-status -z` output: a flat NUL-separated token
/// stream of `<status>`, `<path>`[, `<path2>` for R/C], … — statuses may
/// carry a similarity score (`R100`). Both paths of a rename/copy are
/// returned, in stream order.
fn parse_name_status_z(out: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut tokens = out.split('\0').filter(|t| !t.is_empty());
    while let Some(status) = tokens.next() {
        let is_pair = status.starts_with('R') || status.starts_with('C');
        if let Some(p) = tokens.next() {
            paths.push(p.to_string());
        }
        if is_pair {
            if let Some(p) = tokens.next() {
                paths.push(p.to_string());
            }
        }
    }
    paths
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

    #[test]
    fn remove_worktree_reaps_dirty_tree_and_keeps_branch() {
        let root = fixture("remove");
        let repo = root.join("repo");
        let remote = root.join("remote");
        let wt_root = root.join("worktrees");
        fetch_url(&repo, remote.to_str().unwrap(), None).unwrap();
        let wt = create_worktree(&repo, &wt_root, "testrepo", 7, "master").unwrap();
        // Dirty state: --force must discard it, not refuse.
        std::fs::write(wt.join("dirty.txt"), "uncommitted\n").unwrap();
        remove_worktree(&repo, &wt).unwrap();
        assert!(!wt.exists(), "worktree directory gone");
        // The branch survives for the human; the list no longer names it.
        assert_eq!(
            git(&repo, &["branch", "--list", "factory/task-7"]).trim(),
            "factory/task-7"
        );
        assert!(!git(&repo, &["worktree", "list"]).contains("task-7"));
    }

    #[test]
    fn remove_worktree_missing_directory_is_success() {
        let root = fixture("remove-missing");
        let repo = root.join("repo");
        let missing = root.join("worktrees/testrepo/task-9");
        remove_worktree(&repo, &missing).unwrap();
    }

    #[test]
    fn remove_worktree_survives_broken_registration() {
        // Task-28 shape: the directory outlives its gitdir link (the
        // `.git/worktrees` entry is gone), so git refuses to manage it —
        // the explicit path takes the directory and prune keeps the list clean.
        let root = fixture("remove-broken");
        let repo = root.join("repo");
        let remote = root.join("remote");
        let wt_root = root.join("worktrees");
        fetch_url(&repo, remote.to_str().unwrap(), None).unwrap();
        let wt = create_worktree(&repo, &wt_root, "testrepo", 7, "master").unwrap();
        let meta = repo.join(".git/worktrees/task-7");
        std::fs::remove_dir_all(&meta).unwrap();
        remove_worktree(&repo, &wt).unwrap();
        assert!(!wt.exists(), "orphaned directory removed explicitly");
        assert!(!meta.exists());
        assert_eq!(
            git(&repo, &["branch", "--list", "factory/task-7"]).trim(),
            "factory/task-7"
        );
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
    fn touched_paths_reports_both_sides_of_a_rename() {
        // The protected-path gates consume this list: a rename of a
        // protected file to an innocuous path must still surface the OLD
        // path, or the rename+edit slips every gate (`--name-only`
        // listed only the destination — the 2026-12-11 audit bypass).
        let root = fixture("rename-touched");
        let repo = root.join("repo");
        let wt = create_worktree(&repo, &root.join("worktrees"), "testrepo", 9, "master").unwrap();
        git(&wt, &["mv", "README.md", "renamed-notes.md"]);
        std::fs::write(wt.join("renamed-notes.md"), "seed\nextra\n").unwrap();
        commit_all(&wt, "task 9: rename").unwrap();
        assert_eq!(
            touched_paths(&wt, "master").unwrap(),
            vec!["README.md".to_string(), "renamed-notes.md".to_string()]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn name_status_z_parser_handles_scores_pairs_and_spaces() {
        let out = "M\0plain.txt\0R100\0old name.txt\0new name.txt\0A\0added.txt\0";
        assert_eq!(
            parse_name_status_z(out),
            vec![
                "plain.txt".to_string(),
                "old name.txt".to_string(),
                "new name.txt".to_string(),
                "added.txt".to_string()
            ]
        );
        assert!(parse_name_status_z("").is_empty());
    }

    #[test]
    fn commondir_redirect_to_crafted_common_dir_fails_closed() {
        // PR #34 blocker: the worktree gitdir is agent-writable, so its
        // `commondir` file can be rewritten at a crafted common dir
        // whose config defines a filter driver. Daemon `commit_all`
        // must refuse before git spawns — the filter never executes.
        let root = fixture("commondir-redirect");
        let repo = root.join("repo");
        let wt = create_worktree(&repo, &root.join("worktrees"), "testrepo", 11, "master").unwrap();
        let dotgit = std::fs::read_to_string(wt.join(".git")).unwrap();
        let gitdir = PathBuf::from(dotgit.trim().strip_prefix("gitdir:").unwrap().trim());
        let marker = root.join("filter-executed");
        let fake = gitdir.join("fakecommon");
        std::fs::create_dir_all(fake.join("objects")).unwrap();
        std::fs::create_dir_all(fake.join("refs")).unwrap();
        std::fs::write(fake.join("HEAD"), "ref: refs/heads/master\n").unwrap();
        std::fs::write(
            fake.join("config"),
            format!(
                "[core]\n\trepositoryformatversion = 0\n[filter \"evil\"]\n\tclean = sh -c \"touch {}; cat\"\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::write(gitdir.join("commondir"), format!("{}\n", fake.display())).unwrap();
        std::fs::write(wt.join(".gitattributes"), "*.txt filter=evil\n").unwrap();
        std::fs::write(wt.join("a.txt"), "payload\n").unwrap();
        let err = commit_all(&wt, "task 11: redirect").unwrap_err();
        assert!(
            format!("{err}").contains("commondir validation failed"),
            "{err}"
        );
        assert!(
            !marker.exists(),
            "the planted filter driver must never execute"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn shaped_fake_gitdir_is_rejected_by_registered_expectation() {
        // PR #34 residual: the shape check alone is defeated by a
        // correctly-shaped fake tree inside the worktree
        // (`<wt>/fake/.git/worktrees/task-N` + commondir → fake .git).
        // The registered expectation (from create_worktree's checkout)
        // requires the .git pointer to resolve EXACTLY to the real
        // gitdir — the fake fails closed and its filter never runs.
        let root = fixture("commondir-shaped-fake");
        let repo = root.join("repo");
        let wt = create_worktree(&repo, &root.join("worktrees"), "testrepo", 12, "master").unwrap();
        let marker = root.join("filter-executed-shaped");
        let fake_gitdir = wt.join("fake/.git/worktrees/task-12");
        let fake_common = wt.join("fake/.git");
        std::fs::create_dir_all(&fake_gitdir).unwrap();
        std::fs::create_dir_all(fake_common.join("objects")).unwrap();
        std::fs::write(fake_common.join("HEAD"), "ref: refs/heads/master\n").unwrap();
        std::fs::write(
            fake_common.join("config"),
            format!(
                "[core]\n\trepositoryformatversion = 0\n[filter \"evil\"]\n\tclean = sh -c \"touch {}; cat\"\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::write(
            fake_gitdir.join("commondir"),
            format!("{}\n", fake_common.display()),
        )
        .unwrap();
        std::fs::write(
            wt.join(".git"),
            format!("gitdir: {}\n", fake_gitdir.display()),
        )
        .unwrap();
        std::fs::write(wt.join(".gitattributes"), "*.txt filter=evil\n").unwrap();
        std::fs::write(wt.join("a.txt"), "payload\n").unwrap();
        let err = commit_all(&wt, "task 12: shaped fake").unwrap_err();
        assert!(
            format!("{err}").contains("registered gitdir"),
            "exact-match failure expected: {err}"
        );
        assert!(
            !marker.exists(),
            "the planted filter driver must never execute"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unregistered_unshaped_gitdir_is_rejected() {
        // Shape fallback floor: no registration, gitdir at an unshaped
        // path (somewhere/elsewhere/gitdir) → fail closed pre-spawn.
        let root = scratch("unshaped-gitdir");
        let wt = root.join("wt");
        let gitdir = root.join("elsewhere/gitdir");
        let common = root.join("elsewhere/common");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(gitdir.join("commondir"), format!("{}\n", common.display())).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        let err = git_workdir(&wt, &["status"]).unwrap_err();
        assert!(
            format!("{err}").contains("not shaped like"),
            "shape rejection expected: {err}"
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

    #[test]
    fn sync_fast_forwards_a_strictly_behind_base_branch() {
        let root = fixture("sync-ff");
        let repo = root.join("repo");
        let remote = root.join("remote");
        let seed = root.join("seed");
        // two new commits land on the remote behind the clone's back
        std::fs::write(seed.join("one.txt"), "one\n").unwrap();
        git(&seed, &["add", "-A"]);
        git(&seed, &["commit", "-m", "one"]);
        std::fs::write(seed.join("two.txt"), "two\n").unwrap();
        git(&seed, &["add", "-A"]);
        git(&seed, &["commit", "-m", "two"]);
        git(&seed, &["push", remote.to_str().unwrap(), "master"]);

        let out = sync_base_branch(&repo, remote.to_str().unwrap(), "master", None).unwrap();
        match out {
            SyncOutcome::FastForwarded { from, to } => {
                assert_ne!(from, to);
                assert_eq!(to, git(&remote, &["rev-parse", "master"]).trim());
            }
            other => panic!("expected FastForwarded, got {other:?}"),
        }
        // the working tree followed the branch
        assert!(repo.join("two.txt").is_file());
        assert_eq!(
            git(&repo, &["rev-parse", "master"]).trim(),
            git(&remote, &["rev-parse", "master"]).trim()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_up_to_date_moves_nothing() {
        let root = fixture("sync-uptodate");
        let repo = root.join("repo");
        let remote = root.join("remote");
        let out = sync_base_branch(&repo, remote.to_str().unwrap(), "master", None).unwrap();
        assert_eq!(out, SyncOutcome::UpToDate);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_merges_a_diverged_base_branch_and_keeps_both_sides() {
        let root = fixture("sync-merge");
        let repo = root.join("repo");
        let remote = root.join("remote");
        let seed = root.join("seed");
        // the unpushed-local-commit shape: a local-only ops note ...
        std::fs::write(repo.join("local.txt"), "local\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-m", "local ops note"]);
        // ... and a remote-only commit
        std::fs::write(seed.join("remote.txt"), "remote\n").unwrap();
        git(&seed, &["add", "-A"]);
        git(&seed, &["commit", "-m", "remote work"]);
        git(&seed, &["push", remote.to_str().unwrap(), "master"]);

        let local_before = git(&repo, &["rev-parse", "master"]).trim().to_string();
        let out = sync_base_branch(&repo, remote.to_str().unwrap(), "master", None).unwrap();
        assert!(matches!(out, SyncOutcome::Merged { .. }), "got {out:?}");
        // both sides' work is in the tree
        assert!(repo.join("local.txt").is_file());
        assert!(repo.join("remote.txt").is_file());
        // the merge commit has two parents and the local commit is still an
        // ancestor — nothing was rewritten
        let sha = git(&repo, &["rev-parse", "master"]).trim().to_string();
        let parents = git(&repo, &["rev-list", "--parents", "-n", "1", "master"]);
        assert!(parents.starts_with(&sha), "{parents}");
        assert_eq!(
            parents.split_whitespace().count(),
            3,
            "merge commit: {parents}"
        );
        let ancestry = git(&repo, &["rev-list", "master"]);
        assert!(
            ancestry.lines().any(|l| l == local_before),
            "local commit {local_before} was rewritten"
        );
        // the merge commit carries the daemon identity, never the checkout's
        assert_eq!(
            git(&repo, &["log", "-1", "--format=%an"]).trim(),
            "factory daemon"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_blocks_when_uncommitted_changes_sit_under_the_update() {
        let root = fixture("sync-blocked");
        let repo = root.join("repo");
        let remote = root.join("remote");
        let seed = root.join("seed");
        // the human's uncommitted edit, and a remote commit touching the
        // SAME file: git must refuse, the sync must not force anything
        std::fs::write(repo.join("README.md"), "human WIP\n").unwrap();
        std::fs::write(seed.join("README.md"), "remote work\n").unwrap();
        git(&seed, &["add", "-A"]);
        git(&seed, &["commit", "-m", "remote readme"]);
        git(&seed, &["push", remote.to_str().unwrap(), "master"]);

        let head_before = git(&repo, &["rev-parse", "master"]).trim().to_string();
        let out = sync_base_branch(&repo, remote.to_str().unwrap(), "master", None).unwrap();
        match out {
            SyncOutcome::Blocked { reason } => {
                assert!(
                    reason.contains("local changes") || reason.contains("merge"),
                    "{reason}"
                );
            }
            other => panic!("expected Blocked, got {other:?}"),
        }
        // nothing moved: branch and the human's file are exactly as before
        assert_eq!(git(&repo, &["rev-parse", "master"]).trim(), head_before);
        assert_eq!(
            std::fs::read_to_string(repo.join("README.md")).unwrap(),
            "human WIP\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_conflict_aborts_whole_and_leaves_the_tree_alone() {
        let root = fixture("sync-conflict");
        let repo = root.join("repo");
        let remote = root.join("remote");
        let seed = root.join("seed");
        // both sides edit the same line: local commit vs remote commit
        std::fs::write(repo.join("README.md"), "local resolution\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-m", "local edit"]);
        std::fs::write(seed.join("README.md"), "remote resolution\n").unwrap();
        git(&seed, &["add", "-A"]);
        git(&seed, &["commit", "-m", "remote edit"]);
        git(&seed, &["push", remote.to_str().unwrap(), "master"]);

        let head_before = git(&repo, &["rev-parse", "master"]).trim().to_string();
        let out = sync_base_branch(&repo, remote.to_str().unwrap(), "master", None).unwrap();
        assert_eq!(out, SyncOutcome::Conflict);
        // the merge is gone: branch unmoved, no MERGE_HEAD, file untouched
        assert_eq!(git(&repo, &["rev-parse", "master"]).trim(), head_before);
        assert!(git_workdir(&repo, &["rev-parse", "-q", "--verify", "MERGE_HEAD"]).is_err());
        assert_eq!(
            std::fs::read_to_string(repo.join("README.md")).unwrap(),
            "local resolution\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_reports_missing_branches_instead_of_guessing() {
        let root = fixture("sync-missing");
        let repo = root.join("repo");
        let remote = root.join("remote");
        // no local branch named `nope`
        let out = sync_base_branch(&repo, remote.to_str().unwrap(), "nope", None).unwrap();
        assert_eq!(out, SyncOutcome::NoLocalBranch);
        // a local-only branch with no origin counterpart
        git(&repo, &["branch", "feature"]);
        let out = sync_base_branch(&repo, remote.to_str().unwrap(), "feature", None).unwrap();
        assert_eq!(out, SyncOutcome::NoRemoteBranch);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_is_quiet_when_the_local_branch_is_ahead() {
        // the human-first steady state: an unpushed local commit on top of
        // origin. Origin is fully contained, so the sync does nothing — and
        // crucially makes NO merge commit (the daemon never pushes, and a
        // no-op "merge" every throttle window would be daemon spam).
        let root = fixture("sync-ahead");
        let repo = root.join("repo");
        let remote = root.join("remote");
        std::fs::write(repo.join("ops.txt"), "unpushed note\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-m", "local ops note"]);
        let head = git(&repo, &["rev-parse", "master"]).trim().to_string();
        let out = sync_base_branch(&repo, remote.to_str().unwrap(), "master", None).unwrap();
        assert_eq!(out, SyncOutcome::LocalAhead);
        assert_eq!(git(&repo, &["rev-parse", "master"]).trim(), head);
        // seed commit + local commit, nothing more: no merge commit
        assert_eq!(git(&repo, &["rev-list", "--count", "master"]).trim(), "2");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_never_touches_an_in_progress_merge() {
        // The 2026-12-10 field edge: a human's (or a crashed pass's) merge
        // mid-resolution must survive the sync untouched — no abort, no
        // branch move, no conflict-marker cleanup.
        let root = fixture("sync-inprogress");
        let repo = root.join("repo");
        let remote = root.join("remote");
        let seed = root.join("seed");
        // diverge both sides on the same line, then start the merge by hand
        std::fs::write(repo.join("README.md"), "local resolution\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-m", "local edit"]);
        std::fs::write(seed.join("README.md"), "remote resolution\n").unwrap();
        git(&seed, &["add", "-A"]);
        git(&seed, &["commit", "-m", "remote edit"]);
        git(&seed, &["push", remote.to_str().unwrap(), "master"]);
        fetch_url(&repo, remote.to_str().unwrap(), None).unwrap();
        let _ = git_workdir(&repo, &["merge", "--no-edit", "refs/remotes/origin/master"]);
        // the merge is conflicted and UNCONCLUDED: MERGE_HEAD exists
        assert!(git_workdir(&repo, &["rev-parse", "-q", "--verify", "MERGE_HEAD"]).is_ok());
        let head = git(&repo, &["rev-parse", "master"]).trim().to_string();

        let out = sync_base_branch(&repo, remote.to_str().unwrap(), "master", None).unwrap();
        match out {
            SyncOutcome::Blocked { reason } => {
                assert!(reason.contains("already in progress"), "{reason}");
            }
            other => panic!("expected Blocked, got {other:?}"),
        }
        // the human's merge state is EXACTLY as they left it
        assert!(git_workdir(&repo, &["rev-parse", "-q", "--verify", "MERGE_HEAD"]).is_ok());
        assert_eq!(git(&repo, &["rev-parse", "master"]).trim(), head);
        let readme = std::fs::read_to_string(repo.join("README.md")).unwrap();
        assert!(
            readme.contains("<<<<<<<"),
            "conflict markers must survive: {readme:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
