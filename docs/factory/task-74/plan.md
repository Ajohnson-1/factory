# Task 74 — Close the git-provisioning wall: retain `CAP_DAC_OVERRIDE` on the implementer launch shape

## Problem

Task implementer containers cannot write the task worktree or create git commits. They run
under docker userns-remap (`/proc/1/uid_map` = `0 100000 65536`: container uid 0 ↔ host uid
100000+) launched with `--cap-drop ALL` (CapEff=0). The worktree and the git subtrees are
owned by host uid 1000 (`factory:docker`), so the container process (host uid ≥ 100000) falls
into the "other" permission class and the kernel DAC-denies every write. The implementer can
read the repo and build, but can never `git commit` — the **git-provisioning wall**. This
blocks the factory's core autonomy loop: tasks complete work but cannot land it. The
established workaround has been host-side landing ("the factory's privileged path landed
task-60/61 host-side").

Evidence: task 64 (blocked at commit; work saved to Trilium; landed host-side as PR #82);
task 73 (implementer could not write code; the drive's tail opened a docs-only PR #81);
wave-era tasks 47–68 (same wall); the 2026-12-16 Trilium handoff cluster and the foreman
plan's "git-provisioning cluster" (the repair was always meant to "ship as a normal task").

## Design decision

**Option (a): retain `CAP_DAC_OVERRIDE` on the implementer launch shape** (writable worktree,
`worktree_readonly == false`). The daemon already runs with this capability (CapEff
`a80435fb` includes `cap_dac_override`); the task container was the only launch missing it.
`CAP_DAC_OVERRIDE` restores the agent's write access to the mount set the spec already
declares — it relaxes uid checks *within* the mounts and nothing else.

Alternatives weighed:
- **(b)** chown per-task mounts into the remapped range — breaks host-side access to the
  worktree and still leaves the shared git subtrees writable by every task; rejected.
- **(c)** daemon-side git helper (agent stages, daemon commits/pushes) — strongest isolation
  (the agent never touches git internals), but the largest workflow change and the daemon
  becomes the commit critical path; deferred, not rejected on security grounds.
- **(d)** change the host docker remap / run tasks without userns — rejected (weakens
  isolation, 11A).

## Security analysis (the isolation delta)

- **`:ro` mounts stay read-only.** `CAP_DAC_OVERRIDE` relaxes uid permission checks; it does
  NOT override `MS_RDONLY` (enforced at the mount layer). The main checkout, `/skills`, and
  `/review-guide` keep their `:ro` suffix. Verified empirically and pinned by test.
- **The hardlink guard is unaffected.** The guard refuses a launch when `.git/config` is
  already hardlinked or is hardlinkable by container root. `protected_hardlinks` (=1 on the
  host) keys off **ownership / CAP_FOWNER**, not mere r+w access. `CAP_DAC_OVERRIDE` grants
  r+w but NOT `CAP_FOWNER`, so the write-through-hardlink attack (rewriting the RO git base
  via a hardlink into an RW subtree) stays blocked. The guard's mode-bit pre-check remains
  sound; the kernel remains the runtime backstop. Verified empirically (hardlink BLOCKED
  under DAC_OVERRIDE) and pinned by the probe.
- **Cross-task git surface (accepted tradeoff).** The shared git internals (`.git/objects`,
  `refs/heads/factory`, `logs`) become writable by the implementer. Owner directive
  2026-12-22: accepted. Git objects are content-addressed (corruption detectable), the
  hardlink path to `.git/config` stays blocked, and the isolation-preserving alternatives
  (clone-per-task / daemon helper) were weighed and deferred.
- **Unmounted host paths stay unreachable.** The mount set is the containment boundary; the
  cap only relaxes uid checks within it.

## Implementation

- `factory-exec::docker_args` — emit `--cap-add DAC_OVERRIDE` iff `!spec.worktree_readonly`
  (the implementer shape). The full `--cap-drop ALL` + `no-new-privileges` hardening still
  applies to every launch; the capability predicate leaves all mount flags untouched.
- `factory-agent::build_spec` — already wires `worktree_readonly` from the launch; the shape
  tests pin the end-to-end launch → spec → argv path.
- Tests — factory-exec: cap predicate present (implementer) / absent (readonly), `:ro` suffix
  preserved under the cap, exact-argv updated; factory-agent: implementer shape carries the
  cap, planner shape does not.
- `scripts/git_provisioning_probe.sh` — host-side probe: CapEff diagnostic, `/work` writable,
  in-container `git add` + `git commit` exit 0, `:ro` write denied, hardlink blocked, and the
  no-`--cap-add` negative control still hits the wall.
- Docs — 11A §3 capability-shape bullet + §5 cap-aware hardlink analysis; foreman plan
  git-provisioning cluster marked repaired.

## Acceptance

- The capability predicate leaves mount flags untouched: `:ro` mounts keep their `:ro` suffix
  in `docker_args` argv even when `--cap-add DAC_OVERRIDE` is emitted for the same spec.
  `cargo test -p factory-exec`
- factory-agent shape tests pin the end-to-end wiring: an implementer-shaped `OmpLaunch`
  through `build_spec` yields a `TaskSpec` whose `docker_args` carries `--cap-add
  DAC_OVERRIDE`; a planner-shaped launch (`worktree_readonly=true`) carries no `--cap-add`.
  `cargo test -p factory-agent`
- The existing hardlink-guard tests and the spec_violations / skills-mount / egress /
  credential-env suites stay green with the capability change. `cargo test -p factory-exec`
- `scripts/git_provisioning_probe.sh` exists, passes `bash -n`, and implements the host probe
  (CapEff diagnostic, `test -w /work` true, in-container `git add` + `git commit` exit 0,
  `:ro` write denied, hardlink blocked, no-cap negative control fails the wall check).
- Docs: 11A carries the capability delta; the foreman plan marks the git-provisioning cluster
  repaired by task 74.
- The PR carries the §9 visual under `pr-assets/`, the record docs, and a `Protected paths:`
  marker declaring the protected globs the diff touches.