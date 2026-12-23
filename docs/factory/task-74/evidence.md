<!-- factory task 74 · plan-hash 04efd62a7f12bdf115df0ab0803e14844c0ba3a76f1b75ba71460c6758060cf7 -->

# Implementation evidence

## Evidence

Run in the task container (userns-remap uid_map 0 100000 65536, CapEff=0x2, /work writable — the fixed launch shape itself), cwd /work, CARGO_TARGET_DIR=/tmp/omp-target: (1) cargo test --workspace -> TEST_EXIT=0 (full suite, ~115s). (2) cargo test -p factory-exec -p factory-agent -> 'test result: ok. 73 passed; 0 failed' (factory-exec), 'test result: ok. 70 passed; 0 failed' (factory-agent), EXIT=0. (3) Named runs: factory-exec tests::implementer_shape_retains_dac_override / readonly_shape_drops_dac_override / cap_add_leaves_readonly_mount_suffixes_untouched / docker_args_maps_the_full_launch_argv / docker_args_carry_hardening_and_mount_order -> 5 passed, 0 failed; factory-agent tests::implementer_shape_spec_carries_dac_override / planner_shape_spec_drops_dac_override -> 2 passed, 0 failed. (4) cargo fmt --all -- --check -> FMT-OK (no rewrites); cargo clippy --workspace --all-targets -- -Dwarnings -> CLIPPY_EXIT=0, no warnings. (5) bash -n scripts/git_provisioning_probe.sh -> clean; grep DAC_OVERRIDE in probe + 11A + foreman plan ('task 74|repaired') -> all hit; test -f docs/factory/task-74/{plan,evidence}.md -> present; ls pr-assets/git-provisioning/*.svg -> dac-override-shapes.svg. (6) git diff 9524d24 835f109 -> empty (master's squash is tree-identical to the branch commit); git status --porcelain -> empty. (7) git branch -vv: origin/fix/git-provisioning-wall and origin/factory/task-74 both at 9524d24, in sync. Would-not-catch: no docker socket in this container, so unit tests cannot prove live kernel/docker behavior (CapEff under runc, real in-container git commit, protected_hardlinks) — that is the operator-run probe (scripts/git_provisioning_probe.sh, 6/6 PASS recorded 2026-12-22 in Trilium 1Yr7Q518zb5C) plus the post-merge canary (criterion 8), both still pending operator execution after the daemon image rebuild.

## Risk

Blast radius if shipped: only rw-worktree launches (implementer + bash checks) gain CAP_DAC_OVERRIDE — they can write/delete any rw-mounted path regardless of owner: /work, the four RW git subtrees (cross-task git-internals surface R1: concurrent tasks could touch each other's in-flight objects/refs; bounded — objects content-addressed, moved refs caught by frozen-SHA verify, recoverable by re-dispatch; owner accepted 2026-12-22), /agent scratch + /agent/memories (heuristic context only, never policy), cargo cache volumes. All ro-role launches (planner, reviewers, user-testing, pr-agent, foreman diagnosis) keep CapEff=0; MS_RDONLY mounts (checkout RO base, /skills, /review-guide) cannot be overridden by the cap; FOWNER/CHOWN/SETUID/NET_*/SYS_ADMIN stay dropped; no-new-privileges, seccomp, limits, egress firewall, env scrub, spec_violations, hardlink guard unchanged. Worst case: one task corrupts another task's in-flight git objects/refs; no path to host credentials, host paths outside mounts, or the RO git base (hardlink write-through verified blocked under the cap).

## How to revert

Revert the squash merge on master: git revert 835f109 (removes the docker_args predicate, the 7 tests, probe script, docs deltas in one commit; factory-exec lib.rs predicate is the single functional hunk), then rebuild the daemon image (make image / make daemon) for it to take effect — no config flag or feature toggle exists for the capability. Immediate containment without a revert: stopping the factory daemon returns all launches to CapEff=0 (pre-fix behavior; commits blocked again — the wall, not a security regression).

## Visual evidence

```mermaid
graph TB
  subgraph BEFORE["Before - the wall"]
    A["task container<br/>userns-remap, --cap-drop ALL<br/>CapEff=0"]
    B["/work + 4 RW git subtrees<br/>rw-mounted, host uid 1000-owned"]
    A -- "DAC other class: every write denied<br/>git commit impossible" --> B
    C["daemon CapEff=a80435fb<br/>(DAC_OVERRIDE)"] -- "writes fine (precedent)" --> B
  end
  subgraph AFTER["After - rw-worktree launches only"]
    D["implementer + bash checks<br/>--cap-drop ALL --cap-add DAC_OVERRIDE<br/>CapEff={DAC_OVERRIDE} only"]
    E["rw mounts, any owner<br/>/work + git subtrees + /agent + caches"]
    D -- "DAC override: writes succeed" --> E
    F["planner / reviewers / pr-agent / diagnosis<br/>worktree_readonly=true<br/>CapEff=0 unchanged"]
    G["MS_RDONLY mounts (checkout RO base, /skills)<br/>capabilities cannot override a read-only mount"]
  end
```

