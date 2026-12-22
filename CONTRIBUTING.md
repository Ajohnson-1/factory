# Contributing

This repo is built by humans and agents together. The rules below bind
everyone — factory task containers, foreman diagnosis runs, host omp
sessions, and human contributors alike. There are no exceptions.

## master is protected: pull only

`master` is a protected branch. Never commit to it and never push to it —
pull/fetch from it only. A direct write to `master` is a policy violation
even when the change is correct: the branch exists so every change
arrives reviewable.

## Work happens on a branch, in a worktree

Every change starts as a feature branch in its own worktree — never in a
checkout of `master`:

```sh
git fetch origin
git worktree add ~/factory-worktrees/<repo>/<topic> -b <topic> origin/master
```

- One topic per branch/worktree; base it on `origin/master`, never on a
  stale local `master`.
- Keep the worktree until the PR merges, then `git worktree remove <path>`
  (the branch survives).
- Factory tasks get this for free: the daemon creates the worktree and the
  `factory/task-<N>` branch for every task row. Work driven outside the
  task queue (host sessions, humans) follows the same shape by hand.

## Finished work lands as a PR

Push the branch and open a pull request against `master` — the PR is the
only door. CI (`policy-recheck` and the repo's checks) and the review loop
gate it; merges stay human. Task PRs additionally carry their plan/evidence
links, a `Protected paths:` declaration when the diff touches protected
paths, and a §9 visual under `pr-assets/`.