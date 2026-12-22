# Task 74 — Evidence

## The fix

`factory-exec::docker_args` emits `--cap-add DAC_OVERRIDE` iff `!spec.worktree_readonly`
(the implementer / writable-worktree shape). Every launch keeps `--cap-drop ALL` +
`no-new-privileges`; planner/reviewer/diagnosis launches keep the full capability drop. The
capability predicate leaves all mount flags untouched (`:ro` mounts keep their `:ro` suffix).

## Gates (in-container, `factory-runner-rust:local`)

| Gate | Result |
| --- | --- |
| `make fmt` | clean (no rewrites) |
| `make clippy` (`--all-targets -Dwarnings`) | exit 0, no warnings |
| `make test` (`cargo test --workspace`) | exit 0 — 915 passed, 0 failed (incl. 5 new capability tests) |

New tests:
- **factory-exec**: `implementer_shape_retains_dac_override`, `readonly_shape_drops_dac_override`,
  `cap_add_leaves_readonly_mount_suffixes_untouched`; `docker_args_maps_the_full_launch_argv`
  updated for the new flag.
- **factory-agent**: `implementer_shape_spec_carries_dac_override`,
  `planner_shape_spec_drops_dac_override` — end-to-end `OmpLaunch` → `build_spec` → `docker_args`.

## Host probe — `scripts/git_provisioning_probe.sh` (6/6 PASS)

Implementer shape (`--cap-drop ALL --cap-add DAC_OVERRIDE`) against a uid-1000-owned fixture:
- CapEff = `0x2` (DAC_OVERRIDE present)
- `/work` writable; in-container `git add` + `git commit` **exit 0** ← the wall is gone
- `:ro` mount write **DENIED** (MS_RDONLY is not cap-overridable)
- hardlink `.git/config` → RW subtree **BLOCKED**

Negative control (`--cap-drop ALL`, no cap-add):
- CapEff = `0x0`; `/work` DENIED; `git commit` exit 128 (the wall is still present without the cap)

## Security verification (empirical, 2026-12-22, before implementation)

The two properties that make option (a) safe were tested directly against the live docker
userns-remap:
1. `CAP_DAC_OVERRIDE` reaches the uid-1000 worktree (container writes + commit succeed) — the
   fix works under the remap.
2. `protected_hardlinks=1` blocks the `.git/config` hardlink **even with `DAC_OVERRIDE`** — the
   cap grants r+w access but not ownership/CAP_FOWNER, which is what `protected_hardlinks`
   keys off. The write-through-hardlink path to the RO git base stays closed; the existing
   hardlink guard's mode-bit pre-check remains sound and the kernel remains the runtime
   backstop.

`:ro` mounts stay read-only under the cap (MS_RDONLY is enforced at the mount layer).

## Accepted tradeoff

The shared git internals (`.git/objects`, `refs/heads/factory`, `logs`) become writable by the
implementer — a cross-task surface. Owner directive 2026-12-22: accepted. Git objects are
content-addressed (corruption detectable); the hardlink path to `.git/config` stays blocked;
the isolation-preserving alternatives (clone-per-task, daemon-side git helper) were weighed and
deferred (see `docs/factory/task-74/plan.md`).

## After merge + deploy

The registry is image-baked: `yolo_mode`-style config does not apply here, but the launch spec
lives in the daemon image. The fix takes effect for task containers once the daemon folds
forward onto this merge (`make image` + `docker compose up -d`, incl. the `discord` profile).
The next implementer-shaped task launch will carry `--cap-add DAC_OVERRIDE` and be able to
`git commit` its own work — no host-side landing required.