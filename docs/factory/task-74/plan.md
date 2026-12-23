<!-- factory task 74 · plan-hash 04efd62a7f12bdf115df0ab0803e14844c0ba3a76f1b75ba71460c6758060cf7 · tier Tier3 -->

# Retain CAP_DAC_OVERRIDE on rw-worktree launches to unblock git commits

## Plan

# Fix the task-container git-provisioning wall (task 74)

## 1. Context — the wall, verified

Task implementer containers cannot write the task worktree or create git commits, blocking the autonomy loop (tasks complete work but cannot land it; the established workaround is host-side landing). Trilium context applied: notes/factory `1Yr7Q518zb5C` (2026-12-22 forensics; task 74 assignment), `plans/foreman-plan-2026-12-18.md` (repo `plans/` + Trilium `2krXfYLgHQpd`) — its risk table already routed this: "the repair itself ships as a normal task" — and the 2026-12-16 handoff cluster (`docs/factory/task-{53,56,58,60,61,65,66,67,68,73}/evidence.md`, notes/factory task-47 handoff `AY9NC4lSOHwi`).

Mechanism (verified forensics, not inference):

- Host docker runs userns-remap: task container `/proc/1/uid_map` = `0 100000 65536` (container uid 0 ↔ host uid 100000+). Every factory container is remapped the same way — the daemon's git carries `-c safe.directory=*` precisely because "the daemon runs as root against host checkouts owned by another uid" (`crates/factory-git/src/lib.rs` `run_git`).
- `docker_args` launches every task container with `--cap-drop ALL --security-opt no-new-privileges:true` → CapEff=0 (task evidence: `CapEff 0000000000000000`).
- The worktree + git subtrees are bind-mounted rw but owned by host uid 1000 (`factory:docker`, 755/644 — the operator's clone; daemon-created paths that `scripts/root_file_watchdog.sh` reclaims land at host 101000 → container view `1000:996`). The container process (host uid ≥100000, CapEff=0) falls into the "other" DAC class → every write denied: `test -w /work` fails; `git add`/`commit` → "insufficient permission for adding an object to repository database".
- The daemon (factory service, compose.yaml) does NOT cap-drop: CapEff=`a80435fb` (includes DAC_OVERRIDE, CHOWN, FOWNER) → writes the same paths fine (creates worktrees, commits record docs, pushes). That asymmetry is the whole wall.
- Note what already works: daemon-created paths (`.git/worktrees/task-N`, `refs/heads/factory/task-N` — task-60 evidence `0:0` writable) and the cargo cache volumes (task-73's in-container `cargo test` wrote through `/tmp/omp-target` with CapEff=0). The wall is specifically the bind-mounted host paths owned by uid 1000.

## 2. Decision — option (a): retain CAP_DAC_OVERRIDE, scoped to rw-worktree launches

`docker_args` gains one predicate: a spec with `worktree_readonly: false` launches with `--cap-drop ALL --cap-add DAC_OVERRIDE`; every other launch keeps `--cap-drop ALL` alone (CapEff=0).

Why this predicate: it is the launch shape that must write. The role table is already correct and pinned by code/tests — implementer (`flow.rs` ~1150) and bash checks (`check_spec` ~1199) are the ONLY rw-worktree shapes; planner (~1105), correctness/security/maintainability reviewers (`review.rs` 1634/1739), user-testing (~1739 + assert 4200), pr-agent (`pr_agent.rs:180`), foreman diagnosis (`diagnosis.rs:405`) are all `worktree_readonly: true`. The capability rides the shape with zero per-role wiring and cannot drift: a role that is ro today stays CapEff=0; a future rw role gets the cap it needs by construction. `docker_args` is the single argv source (verified: only `DockerSandbox::run` + tests call it), so the predicate lives in one place.

### Isolation delta (explicit — the security-review artifact)

| Launch shape | Before | After |
| --- | --- | --- |
| ro-worktree (planner, reviewers, user-testing, pr-agent, foreman diagnosis/qa) | CapEff=0 | **unchanged** — CapEff=0 |
| rw-worktree (implementer, bash checks) | CapEff=0 — the wall: every uid-1000 path on an rw mount DAC-denied | CapEff={DAC_OVERRIDE} only. `--cap-drop ALL` stays; FOWNER, CHOWN, SETUID/SETGID, NET_*, SYS_ADMIN, MKNOD … stay dropped; `no-new-privileges:true`, seccomp, memory/cpus/pids limits unchanged |
| Writable set (rw launches) | only rw-mount paths owned by the container-mapped uid (daemon-created: per-task gitdir, task refs, `/agent` scratch) | **all rw-mounted paths regardless of owner**: `/work` (the task's own worktree), the four RW git subtrees (`.git/objects`, `refs/heads/factory`, `logs/refs/heads/factory`, own `.git/worktrees/task-N` — the PR #34 design surface the wall had accidentally blocked), `/agent` scratch + `/agent/memories`, cargo cache volumes |
| MS_RDONLY mounts (checkout RO base, `/skills`, `/review-guide`) | read-only | **unchanged** — capabilities do not override a read-only mount (overriding needs a remount with CAP_SYS_ADMIN in the mount's userns — never granted) |
| FORBIDDEN_CONTAINER_PATHS, host_path_sensitive, env allowlist/scrub, credential rules, egress firewall, network policy, hardlink guard | unchanged | unchanged |

Precedent: the daemon has run DAC_OVERRIDE across this exact remap against these exact paths since inception — (a) extends a proven, field-operated combination to the one launch shape that needs it. It is also the minimal capability that unlocks the wall: no other single capability grants write access to another uid's files, and the denied operation (openat/write on a uid-1000 file) is exactly what DAC_OVERRIDE bypasses.

Named residuals (for the security reviewer):

- **R1 — cross-task git-internals surface.** Concurrent tasks on one repo (`max_parallel_tasks = 4`) can write/delete each other's in-flight objects/refs via the RW subtrees. Bounded: objects are content-addressed (garbage is inert unless referenced); a moved ref is caught by frozen-SHA verify + review; the blast radius is one task's in-flight work, recoverable by re-dispatch. This is the surface PR #34 already mounted RW for the implementer — the wall had blocked the reviewed design; (a) restores it. Option (b) shares this surface identically.
- **R2 — hardlink write-through to `.git/config`.** The existing guard (`DockerSandbox::run`, factory-exec lib.rs ~730-789) refuses a launch when `.git/config` is already hardlinked (nlink>1 — cap-independent, unchanged) or when its owner/mode would let container root hardlink it. Under DAC_OVERRIDE the mode arm's premise needs re-checking: `protected_hardlinks` blocks a hardlink of a file the caller does not own via its ownership/CAP_FOWNER arm — FOWNER stays dropped, capabilities are namespaced (the container never holds CAP_FOWNER in the init userns), and `.git/config` (1000:996 644) is not owned by container root, so DAC_OVERRIDE does not unlock that arm. **The probe (§5) verifies this empirically on the host before merge** (expected `HARDLINK-BLOCKED`); `HARDLINK-ALLOWED` is a named escalation branch: do not merge this PR — redesign under option (c). The guard's code is unchanged in this PR; its verdict on live configs (644) is identical before and after.
- **R3 — `/agent/memories` + cache volumes become writable as designed.** The memories root is the human-approved rw mount (11A §2, 2026-12-11) the wall had broken; its content is heuristic context only, never policy (11A §2 privilege row), and traces are redacted (§6). Cache volumes are empirically already writable (task-73) — no volume change.

### Considered and rejected

- **(b) chown the per-task mounts into the remapped range (100000).** Rejected: (1) a new daemon-side host-state mutation on every launch (chown step + fail-closed partial-failure class); (2) ownership-return lifecycle — host uid 1000 loses write to the worktree, and operator git ops + checkout-sync expect factory ownership; (3) `root_file_watchdog.sh` reclaims exactly these files (daemon-created host 100000+ appears as uid 0 inside the remapped watchdog container → `-user root` matches → `chown 1000:996`) — (b) fights the watchdog every minute unless the watchdog is also changed (scope growth); (4) the same cross-task git surface as (a) — no isolation win; (5) does not fix the shared non-per-task rw mounts (`/agent/memories` stays denied); (6) no precedent — nothing in the system chowns into the remapped range today.
- **(c) daemon-side git helper (agent stages in scratch; daemon applies/commits/pushes).** Rejected for this task: the largest workflow change — every agent tool, prompt, and the drive flow assume `/work` is the repo (omp `--cwd /work`, make gates, frozen-SHA review, fix-batch re-entry); a scratch-stage + daemon-apply redesign spans factory-orchestrator + factory-agent + prompts and adds a new daemon surface (apply/conflict/re-apply per check cycle) — more protected code than the fix itself. Its isolation advantage over (a) is real but second-order (R1 is bounded and was the reviewed design). **Designated fallback**: if the probe's R2 branch fires (HARDLINK-ALLOWED) or the security reviewer rejects the (a) delta, this is the redesign path.
- **(d) change the host docker remap / run tasks without userns.** Rejected per the task constraint: weakens containment beyond the documented, reviewed delta (AGENTS.md #4 / 11A); the remap is a host-wide docker setting; the owner has not accepted the weakening. Recorded as considered-and-rejected.

## 3. Changes

| File | Change |
| --- | --- |
| `crates/factory-exec/src/lib.rs` | `docker_args`: emit `--cap-add DAC_OVERRIDE` iff `!spec.worktree_readonly`, right after the `--cap-drop ALL` pair, with a comment carrying the delta (wall mechanism, daemon precedent, what stays dropped, MS_RDONLY unaffected, probe pointer). Tests: update `docker_args_maps_the_full_launch_argv` + `docker_args_carry_hardening_and_mount_order` (rw spec now carries the pair); new `capability_follows_the_rw_worktree_shape` (rw → both flags; ro → cap-drop ALL only, no `--cap-add`; both keep no-new-privileges + limits; a ro mount keeps its `:ro` suffix in the same argv). Hardlink-guard code + its two tests unchanged. |
| `crates/factory-agent/src/lib.rs` | New shape test (test-only; `build_spec`/`OmpLaunch` unchanged): implementer-shaped `OmpLaunch` → `build_spec` → `docker_args` carries `--cap-add DAC_OVERRIDE`; planner-shaped launch (`worktree_readonly=true`) carries none. |
| `docs/specs/11A-execution-security.md` | §2 enforcement table: new "Capabilities" row (or extend Filesystem + Privilege-escalation rows) with the delta substance. §3 launch mechanics: the capability bullet (which launches, which cap, what stays dropped, MS_RDONLY unaffected, probe pointer). §5 hardlink paragraph (~140-151): the cap-aware analysis (R2) + probe evidence pointer. |
| `scripts/git_provisioning_probe.sh` | New host probe (§5). |
| `plans/foreman-plan-2026-12-18.md` | Repair record: the git-provisioning cluster is repaired by task 74 (date, what shipped, probe + canary pointers). |
| `docs/factory/task-74/{plan,evidence}.md` | Record docs per convention (plan-hash header comment). |
| `pr-assets/git-provisioning/cap-delta.svg` | §9 visual: before/after capability + mount-write delta. |
| Trilium (MCP, not the repo) | Append the repair record to the plans/foreman-plan note (`2krXfYLgHQpd`); new notes/factory record note (delta + probe + canary procedure + evidence); new follow-up note (§7). |

Unchanged (verified, out of scope): `spec_violations`, the hardlink guard, egress, env scrub, `compose.yaml`, `root_file_watchdog.sh`, every role shape, `factory-orchestrator` (no code change — the predicate reads the existing `worktree_readonly` field; `effective_spec` preview keeps showing that field, the cap follows it deterministically), Makefile, `config/repos.toml`.

## 4. Test strategy (tests are the contract — AGENTS.md #5)

Failing-then-green, in-container. The implementer container has cargo but no docker/make (task-73 precedent: run `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -Dwarnings`, `cargo fmt --all -- --check` directly, with the env-pinned `CARGO_TARGET_DIR=/tmp/omp-target`; if the shared volume shows stale-rlib/ownership hazards, fall back to a fresh `CARGO_TARGET_DIR` under /tmp — task-69 precedent):

1. Red first: update the two existing argv tests + add the new factory-exec/factory-agent tests against current code → they fail (no `--cap-add` today).
2. Implement the predicate → green.
3. Regression: full `cargo test --workspace` stays green (spec_violations / skills-mount / hardlink-guard / egress / credential-env suites unchanged — 30 factory-exec + 61 factory-agent tests today); clippy `-Dwarnings`; fmt check.
4. Probe script ships `bash -n` clean.

What unit tests cannot prove (no docker in the task container — FORBIDDEN path): live kernel/docker behavior. That is the probe + canary's job (§5) — the plan states the split explicitly rather than faking it in CI.

## 5. Live-proof plan (operator-run; the plan defines it)

The implementer ships the probe + procedure; the operator executes (the task container has no docker socket). The probe reproduces the real launch shape on a throwaway fixture: a host-user-owned "clone" (the uid-1000 wall condition) + a worktree created by a remapped helper container (the daemon's creation path, carrying the same `-c safe.directory=*` pin the daemon's `run_git` carries), mounted exactly like `checkout_store_mounts` + the `/work` rule (worktree rw at `/work`; checkout ro at its host path; the four RW git subtrees rw).

`scripts/git_provisioning_probe.sh` assertions:

1. **Positive run** (`--cap-drop ALL --cap-add DAC_OVERRIDE` + `no-new-privileges:true`, the new shape): `CapEff` diagnostic printed (expect the DAC_OVERRIDE bit only); `test -w /work` true; in-container `git add` + `git commit` exit 0 (git pinned `-c safe.directory=*` to isolate the DAC question from git's uid-ownership check — the wall is a DAC problem, and the daemon's own git carries the same pin); a write to the ro-mounted checkout path denied; `ln .git/config → .git/objects/` **blocked** (R2; ALLOWED → probe exits non-zero + escalation message).
2. **Negative control** (same, no `--cap-add`): wall check fails (`test -w /work` false, commit fails) — a probe that cannot detect the wall is worthless.
3. Exit 0 iff all expected outcomes hold; fixture under `mktemp -d`, cleaned on exit; runs as the host user via the sanctioned docker path (host = docker only).

Post-merge sequence (named so nothing is implicit):

1. `make daemon` — image rebuild + daemon restart (the daemon bakes factory-exec; the fix takes effect only here).
2. `make sync-trilium` — docs upkeep loop (the 11A change alters documented facts; skill upkeep rule).
3. Run the probe on the host as the factory user → record the output in the task-74 Trilium note.
4. Canary: re-run a previously blocked task (the task-73 prompt) or a minimal canary via `make cli ARGS='run "…" --repo factory'` → the implementer lands commit + push + PR with zero host-side git intervention → record it. This is acceptance criterion 8's proof.
5. Close the foreman cluster (foreman-journal / Trilium record).

Pre-merge gate: the operator runs the probe against the PR branch before merge (the PR ships the script); a red probe blocks merge — the named R2/A1 escalation branches fire here. Security ack + human merge are unchanged by yolo mode (`config/repos.toml`: "Security acks and human merge are unchanged").

## 6. Assumptions (the approval gate reviews these)

- **A1**: `--cap-drop ALL --cap-add DAC_OVERRIDE` yields CapEff={DAC_OVERRIDE} under docker/runc (the standard drop-ALL+add idiom). The probe asserts CapEff + a functional commit; if the flag order misbehaves (CapEff=0), the recorded remedy is an explicit drop-list (docker's default set minus DAC_OVERRIDE) — not pre-chosen.
- **A2**: the host's `protected_hardlinks` blocks hardlinks of non-owned files even under DAC_OVERRIDE (the ownership/CAP_FOWNER model the guard's own comment encodes). The probe asserts; HARDLINK-ALLOWED → do not merge → redesign under (c).
- **A3**: the role table is complete and correct as it stands (implementer + checks rw; everything else ro) — pinned by existing code/tests; this PR changes no role shape.
- **A4**: the implementer cannot run docker from a task container → the live proof is operator-run; the implementer ships the probe + procedure + record.
- **A5**: the fix takes effect only after the daemon image rebuild + restart.
- **A6**: the watchdog's ownership churn does not block the fix (DAC_OVERRIDE is ownership-agnostic); `root_file_watchdog.sh` is unchanged.

## 7. Follow-up (filed, NOT bundled — per the task constraint)

The docs-only PR merge guard (task 73's insidious failure mode): a blocked/failed implementer still yields a mergeable docs-only PR because the drive tail synthesizes record docs (plan.md/evidence.md) and commits/pushes/opens the PR. Guard: refuse to open a PR whose diff is record-docs-only, or when the implementer verdict is blocked/failed. Filed as a Trilium note + task proposal; separate concern.

## 8. Diagram

```mermaid
flowchart TB
  subgraph BEFORE["Before — the wall (every task container)"]
    A["task container<br/>remapped root (host uid >=100000)<br/>--cap-drop ALL -> CapEff=0"]
    B["/work + RW git subtrees<br/>rw-mounted, host uid 1000-owned"]
    A -- "DAC other class -> every write denied<br/>git commit impossible" --> B
    C["daemon<br/>CapEff=a80435fb (DAC_OVERRIDE)"] -- "writes fine (precedent)" --> B
  end
  subgraph AFTER["After — rw-worktree launches only"]
    D["implementer + bash checks<br/>--cap-drop ALL --cap-add DAC_OVERRIDE<br/>CapEff={DAC_OVERRIDE} only"]
    E["rw mounts, any owner<br/>/work + 4 git subtrees + /agent + caches"]
    D -- "DAC override -> writes succeed" --> E
    F["planner / reviewers / pr-agent / diagnosis<br/>worktree_readonly=true -> CapEff=0 unchanged"]
    G["MS_RDONLY mounts (checkout base, /skills, /review-guide)<br/>capabilities cannot override a read-only mount"]
  end
```

## 9. Protected paths

This PR touches protected paths (factory registry entry): `crates/factory-exec/**`, `crates/factory-agent/**`, `docs/specs/**`, `scripts/**`. The PR body carries the `Protected paths:` marker (enforced by `scripts/check_pr_policy.py` + the daemon gate); tier3 full scrutiny; the isolation delta (§2) is the security-review artifact; security ack + human merge unchanged by yolo mode.

## Scope

- `crates/factory-exec/src/lib.rs`
- `crates/factory-agent/src/lib.rs`
- `docs/specs/11A-execution-security.md`
- `scripts/git_provisioning_probe.sh`
- `plans/foreman-plan-2026-12-18.md`
- `docs/factory/task-74/**`
- `pr-assets/git-provisioning/**`

## Protected paths declared

- `crates/factory-exec/**`
- `crates/factory-agent/**`
- `docs/specs/**`
- `scripts/**`

## Acceptance criteria

- docker_args emits --cap-drop ALL and --cap-add DAC_OVERRIDE for every spec with worktree_readonly=false, and emits --cap-drop ALL without any --cap-add for every spec with worktree_readonly=true; --security-opt no-new-privileges:true and the memory/cpu/pids limits are unchanged for every launch.
- The capability predicate leaves mount flags untouched: :ro mounts (checkout RO base, /skills, /review-guide) keep their :ro suffix in docker_args argv even when --cap-add DAC_OVERRIDE is emitted for the same spec.
- factory-agent shape tests pin the end-to-end wiring: an implementer-shaped OmpLaunch through build_spec yields a TaskSpec whose docker_args carries --cap-add DAC_OVERRIDE, and a planner-shaped launch (worktree_readonly=true) carries no --cap-add.
- The existing hardlink-guard tests and the spec_violations / skills-mount / egress / credential-env suites stay green with the capability change.
- scripts/git_provisioning_probe.sh exists, passes bash -n, and implements the host probe: new cap shape -> CapEff diagnostic, test -w /work true, in-container git add + git commit exit 0, a write to the ro-mounted checkout path denied, a hardlink of .git/config into the RW .git/objects subtree blocked (non-zero exit + escalation message if allowed), and a no---cap-add negative control fails the wall check.
- docs/specs/11A-execution-security.md carries the capability delta in the same change (launch-mechanics section states which launches retain which capability and what stays dropped; the hardlink-guard paragraph carries the cap-aware analysis), and plans/foreman-plan-2026-12-18.md marks the git-provisioning cluster repaired by task 74.
- The PR carries the §9 visual under pr-assets/, the record docs docs/factory/task-74/plan.md and docs/factory/task-74/evidence.md, and a 'Protected paths:' marker declaring crates/factory-exec/**, crates/factory-agent/**, docs/specs/**, scripts/**.
- Post-merge live proof (operator step defined by the plan): the probe passes on the host against the new launch shape, and a canary task re-run lands commit + push + PR without host-side git intervention; the evidence is recorded in the task-74 Trilium note.

## Criterion checks

- docker_args emits --cap-drop ALL and --cap-add DAC_OVERRIDE for every spec with worktree_readonly=false, and emits --cap-drop ALL without any --cap-add for every spec with worktree_readonly=true; --security-opt no-new-privileges:true and the memory/cpu/pids limits are unchanged for every launch.
  check: cargo test -p factory-exec
- The capability predicate leaves mount flags untouched: :ro mounts (checkout RO base, /skills, /review-guide) keep their :ro suffix in docker_args argv even when --cap-add DAC_OVERRIDE is emitted for the same spec.
  check: cargo test -p factory-exec
- factory-agent shape tests pin the end-to-end wiring: an implementer-shaped OmpLaunch through build_spec yields a TaskSpec whose docker_args carries --cap-add DAC_OVERRIDE, and a planner-shaped launch (worktree_readonly=true) carries no --cap-add.
  check: cargo test -p factory-agent
- The existing hardlink-guard tests and the spec_violations / skills-mount / egress / credential-env suites stay green with the capability change.
  check: cargo test -p factory-exec
- scripts/git_provisioning_probe.sh exists, passes bash -n, and implements the host probe: new cap shape -> CapEff diagnostic, test -w /work true, in-container git add + git commit exit 0, a write to the ro-mounted checkout path denied, a hardlink of .git/config into the RW .git/objects subtree blocked (non-zero exit + escalation message if allowed), and a no---cap-add negative control fails the wall check.
  check: bash -n scripts/git_provisioning_probe.sh && test -f scripts/git_provisioning_probe.sh && grep -q DAC_OVERRIDE scripts/git_provisioning_probe.sh
- docs/specs/11A-execution-security.md carries the capability delta in the same change (launch-mechanics section states which launches retain which capability and what stays dropped; the hardlink-guard paragraph carries the cap-aware analysis), and plans/foreman-plan-2026-12-18.md marks the git-provisioning cluster repaired by task 74.
  check: grep -q DAC_OVERRIDE docs/specs/11A-execution-security.md && grep -qE "task 74|repaired" plans/foreman-plan-2026-12-18.md
- The PR carries the §9 visual under pr-assets/, the record docs docs/factory/task-74/plan.md and docs/factory/task-74/evidence.md, and a 'Protected paths:' marker declaring crates/factory-exec/**, crates/factory-agent/**, docs/specs/**, scripts/**.
  check: test -f docs/factory/task-74/plan.md && test -f docs/factory/task-74/evidence.md && ls pr-assets/git-provisioning/*.svg

