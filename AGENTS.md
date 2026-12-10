# AGENTS.md — the factory repo (Rust rewrite)

This repo builds the factory itself: an event-sourced orchestrator that runs
omp agents in disposable docker containers to turn prompts into reviewed,
CI-green PRs. Read `RewritePlan.md` before changing anything architectural.

## Non-negotiables

1. **Host = docker only.** Never install anything on the host; never invoke
   cargo/omp/builds directly — use `make` targets (they shell into containers).
   Never run repo task builds on the host either; those run in task containers.
2. **The orchestrator owns the workflow; agents never decide policy.** State
   transitions are exactly `factory_core::state::apply`; new states/events go
   through the event enum, never side channels.
3. **No Trello, no Node.js.** Anything board-contract or JS-era is legacy; the
   old daemon's history is in git only.
4. **Security is mechanical, not advisory.** `factory-exec::spec_violations`
   and protected-path checks reject launches/PRs regardless of any agent or
   reviewer verdict; the security reviewer escalates, the code enforces.
5. **Tests are the contract.** `factory-core` behavior changes without a
   failing-then-green test don't exist. Tests go in-container via `make test`.

## Where things live

- Lifecycle semantics: `docs/specs/12A-*.md` + `crates/factory-core/src/{event,state}.rs`
- Review/merge semantics: `docs/specs/8A-*.md` + `crates/factory-verify/`
- Sandbox/credentials: `docs/specs/11A-*.md` + `crates/factory-exec/`
- Per-repo facts (build/test commands, protected paths): `docs/onboarding/`
- Reviewer ground truth: `review-guide/`

## Docs & the Obsidian vault

- Repo docs are canonical (`docs/`, `review-guide/`, `plans/`, `research/`,
  `RewritePlan.md`); the Obsidian vault at `~/vault-stack/vault` mirrors
  them and syncs to devices over self-hosted LiveSync (M6).
- When a change alters behavior or documented facts, update the repo doc in
  the same change, then run `make sync-vault push-vault` to refresh the
  vault. The mirror is edit-safe: notes edited on a device are skipped and
  reported, never clobbered; `push-vault` replicates the vault to CouchDB.
- Interactive architecture map: `http://192.168.0.157:4378/` (built with
  the floorplan skill; regenerate after significant code changes).

## Milestones

M0 done (this tree). M1: end-to-end single task → PR on DiscordMod, in-memory
state. M2: SQLite store + orchestrator worker (durable recovery). M3: CI/review
loops. M4: full sandbox enforcement + self-modification. M5: autonomy expansion.
