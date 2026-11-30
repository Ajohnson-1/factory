//! Worktree and branch operations via the git CLI, run inside the daemon
//! container against bind-mounted checkouts (v0 §7: nothing is built in the
//! primary checkout).
//!
//! One worktree per task, one branch per task:
//! `/worktrees/<repo>/task-<id>` on `factory/task-<id>`, based on the repo's
//! registered base branch. Cancellation deletes the container but keeps the
//! worktree (the human decides what happens to the branch).

use std::path::PathBuf;

pub fn worktree_path(worktrees_root: &str, repo: &str, task_id: u64) -> PathBuf {
    PathBuf::from(worktrees_root).join(repo).join(format!("task-{task_id}"))
}

pub fn branch_name(task_id: u64) -> String {
    format!("factory/task-{task_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_is_one_worktree_and_branch_per_task() {
        assert_eq!(worktree_path("/worktrees", "discordmod", 7), PathBuf::from("/worktrees/discordmod/task-7"));
        assert_eq!(branch_name(7), "factory/task-7");
    }
}
