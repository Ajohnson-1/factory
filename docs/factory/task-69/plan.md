<!-- factory task 69 · plan-hash 1fb14ccd969389f6293ca71a32a037925c3f67335174027d48f00949a8e572e6 · tier Tier3 -->

# Add yolo-mode plan auto-approval and silent Discord packets

## Plan

# Complete the yolo+packets WIP: rebase onto master, fix the one clippy violation, gates green

## Context

The WIP is operator commit `8750fac` (branch `factory/task-69`, local+origin), parented exactly on `85bdb7b`: 1474 insertions / 15 files, two owner-directed efforts from 2026-12-16:

1. **YOLO mode** — `[settings] yolo_mode` in config/repos.toml; the daemon walk auto-approves `AwaitingPlanApproval` rows via `yolo_approve` → `store.approve_plan` (actor `yolo`, the same single-transaction path `factory approve` uses: approvals row + `PlanApproved` under the canonical key — 8A §4 `(id,hash)` binding intact); the interactive CLI skips its approval prompt; `factory status` prints the raised flag; 12A + SKILL.md + config comments updated.
2. **Discord packet redesign** — SILENT embeds (no `content`/`allowed_mentions` — the 2026-12-16 ping-off directive), decision-first titles/bodies (Problem/Solution), SVG packet diagrams (new factory-discord `src/diagram.rs`, multipart upload via client.rs `request_multipart`/`post_message_with_file`), store-side subject lines (`first_line`, `packet_subject`, `trigger_rollup`, escalation one-liners), answer-packet enrichment (title+body; `enrich_answer_packet` now takes a title), one security packet per episode (funnel suppression + retire of pending escalated packets), 14A §3/§9 updated.

Trilium context applied: omp-memory raw_memories.md (2026-12-16 session — yolo semantics, kill-switch behavior, ping-off directive, the `post_payload_never_mentions_operators` test to keep, human gates remain); notes/factory task-44 + task-48 (shared CARGO_TARGET_DIR cross-contamination). Full evidence + recipe filed at notes/factory `T0feFPEEwGNt`.

## Verified state (planner evidence, cargo 1.100.0, scratch clones)

| Gate | Pristine WIP (85bdb7b base) | Rebased on master + patches |
|---|---|---|
| `cargo fmt --all -- --check` | exit 0 | exit 0 |
| `cargo clippy --workspace --all-targets -- -Dwarnings` | FAIL, 1 violation | exit 0 |
| `cargo test --workspace --all-targets` | 600 passed / 0 failed | 708 passed / 0 failed (13 binaries) |

- The single clippy violation (the known one): `clippy::to_string_in_format_args` at crates/factory-discord/src/client.rs:139:24 — `payload.to_string()` in the multipart `format!`; `serde_json::Value` implements `Display`. No other findings workspace-wide (verified on both the pristine tree and the master-rebased tree incl. the foreman crates).
- master moved during planning (437e108 → 7f0d9db, foreman P0/P1/P2; the host commits directly to local master — moving base). Rebasing `8750fac` onto both states: exactly 3 conflict files, all purely additive, identical shape.
- The rebased tree was verified green end-to-end (reference run: 7f0d9db base + WIP + patches, fmt/clippy/test all exit 0, 708/0, dedicated CARGO_TARGET_DIR).
- One false-red observed: the shared /tmp/omp-target target dir produced a phantom `E0432: could not find cleanup in factory_exec` on a consistent tree — the documented contamination; a dedicated target dir rebuilt clean.
- Spec completeness checked against the implementation: the YOLO paragraph lives in 12A §2 (Event vocabulary — where `PlanApproved` is specified); §10 (the task/commit-message reference) is escalation summaries — unrelated; do NOT move the paragraph. 14A §3/§9 packet sections match the implementation exactly (diagram kinds: plan = scope-by-area bars, security = trigger-class bars, escalated = options boxes, answer = flow boxes; the rollup line format matches the spec example verbatim). No doc gaps found.

## Plan

### 1. Branch construction
- Branch from current master HEAD (record the SHA; if it moved past 7f0d9db, re-verify the conflict set — the shape was stable across 437e108 and 7f0d9db).
- Apply the WIP: `git cherry-pick 8750fac` (equivalently `git rebase --onto master 85bdb7b`), resolving exactly three conflicts:
  1. **crates/factory-core/src/repo.rs** (5 hunks) — master adds the `pr_cap` field and `Settings` literals, the WIP adds `yolo_mode`; keep BOTH in every hunk (struct field, `load_settings` fallback, three test literals). Result: Settings keeps self_modification, max_parallel_tasks, pr_cap, yolo_mode.
  2. **crates/factory-orchestrator/src/worker.rs** (1 hunk) — the `registry_settings` Settings literal: keep both `pr_cap: None,` and `yolo_mode: false,`.
  3. **crates/factory-discord/src/embed.rs** (1 hunk) — keep the WIP signature `post_payload(row: &NotificationRow, with_image: bool)`; merge the doc comment: master's shared-shape/foreman-cluster note, then the WIP SILENT-embed paragraph.
- Everything else auto-merges (verified: bridge.rs, client.rs, diagram.rs, flow.rs, sqlite.rs, cli/main.rs, non-conflicting repo.rs regions, both specs, SKILL.md, gap report).

### 2. Two patches (the only code edits)
1. **client.rs:139** (clippy fix): replace `payload.to_string(),` with `payload,` in the multipart `format!` args. No `#[allow]`.
2. **diagram.rs header** (review polish): drop the authoring-process NOTE (lines 5-7 — the section-sign-placeholder/edit-pipeline story) and fix the mangled reference `(14A <3)` → `(14A §3)`. Grep-verified as the only authoring artifact in the diff.

### 3. Commit
- Single commit on master: `Add yolo-mode plan auto-approval and silent Discord packets` (orchestrator owns branch/commit/PR mechanics).

### 4. Gates (dedicated CARGO_TARGET_DIR)
- `cargo fmt --all -- --check` → exit 0.
- `cargo clippy --workspace --all-targets -- -Dwarnings` → exit 0.
- `cargo test --workspace --all-targets` → exit 0, 0 failed (~708 passed at 2026-12-18 master; count moves with master). These are the factory repo's own `checks` from config/repos.toml. If a phantom compile error appears, re-run once before investigating (stale-target FALSE-RED, task-44/48 notes). Clean scratch target dirs afterward — host root disk is at ~91%.

### 5. PR body
- Must contain a `Protected paths:` marker followed by all five patterns below — `scripts/check_pr_policy.py` (CI policy recheck) reads globs from the BASE commit registry and fails on undeclared matches. The WIP does not change the protected_paths list itself.

## Files (15, the WIP's scope, unchanged)
- config/repos.toml — `[settings] yolo_mode = true` + owner-directive comment (ships enabled: directive live, kill switch documented)
- .omp/skills/factory/SKILL.md — yolo paragraph
- crates/factory-cli/src/main.rs — run_task prompt skip, status yolo line + test
- crates/factory-core/src/repo.rs — Settings.yolo_mode + default/typo test
- crates/factory-discord/src/{bridge,client,diagram,embed,lib}.rs — SILENT payloads, diagrams, multipart client, diagram wiring
- crates/factory-orchestrator/src/{flow,worker}.rs — yolo_approve, walk hook, answer-packet enrichment
- crates/factory-store/src/sqlite.rs — first_line/packet_subject/trigger_rollup, enrich_answer_packet(title), security dedup/retire + tests
- docs/specs/12A-orchestration-recovery.md, docs/specs/14A-discord-bridge.md — spec updates (verified complete)
- research/software-factory-talk-gap-report-2026-12-14.md — ships as-is

## Test strategy
- No new tests: the WIP ships 12 pinning tests, all verified passing — yolo_mode_defaults_off_parses_true_and_rejects_typos, yolo_approve_records_actor_yolo_and_noops_when_nothing_pending, yolo_mode_auto_approves_parked_plan_rows, cmd_status_prints_yolo_line_when_enabled, post_payload_never_mentions_operators, drain_security_packet_with_diagram_posts, security_finding_escalation_posts_one_packet_not_two, security_scan_retires_pending_escalated_packet, bar_chart_scales_and_labels, labels_are_xml_escaped, flow_and_options_render_steps, security_diagram_counts_classes. The gate re-runs are the verification.

## Assumptions
- The branch is rebased onto current master rather than left on 85bdb7b: a PR from the stale base conflicts at merge time (demonstrated: the same 3 files). The rebase was verified green at both master states.
- yolo_mode = true ships in the committed config (owner directive live; memory records live verification on task 63). Flipping false restores the per-plan human gate; no restart (settings re-read every tick).
- The YOLO doc stays in 12A §2 (correct home); the section-10 reference in the task/commit message is imprecise, not a gap.
- The client.rs fix and diagram.rs header cleanup are the only code edits, in scope as review-readiness polish.
- The host's uncommitted WIP in /work (task-43 planning-budget fix: worker.rs + 14A hunks) is out of scope; if it lands on master first, its hunks are in different regions (additive, same resolution style).
- Deploy (new daemon image / docker cp of the registry) and `make sync-trilium` after spec edits are operator follow-ups, not implementer gates.

## Out of scope
- No reimplementation of either effort; no changes to security-ack or human-merge paths (verified untouched in the diff); no protected_paths registry changes; no new dependencies (diagram.rs is pure std).

## Scope

- `config/repos.toml`
- `.omp/skills/factory/SKILL.md`
- `crates/factory-cli/src/main.rs`
- `crates/factory-core/src/repo.rs`
- `crates/factory-discord/src/**`
- `crates/factory-orchestrator/src/flow.rs`
- `crates/factory-orchestrator/src/worker.rs`
- `crates/factory-store/src/sqlite.rs`
- `docs/specs/12A-orchestration-recovery.md`
- `docs/specs/14A-discord-bridge.md`
- `research/software-factory-talk-gap-report-2026-12-14.md`

## Protected paths declared

- `config/repos.toml`
- `docs/specs/**`
- `crates/factory-core/**`
- `crates/factory-orchestrator/**`
- `crates/factory-store/**`

## Acceptance criteria

- Final branch (current master HEAD + WIP + two patches) passes `cargo fmt --all -- --check` with exit 0.
- `cargo clippy --workspace --all-targets -- -Dwarnings` exits 0 — the to_string_in_format_args violation at crates/factory-discord/src/client.rs:139 fixed by passing `payload` directly, no #[allow] attribute.
- `cargo test --workspace --all-targets` exits 0 with 0 failures (~708 passed at 2026-12-18 master; count moves with master), run under a dedicated CARGO_TARGET_DIR.
- Final diff against master touches exactly 15 files: config/repos.toml; .omp/skills/factory/SKILL.md; crates/factory-cli/src/main.rs; crates/factory-core/src/repo.rs; crates/factory-discord/src/{bridge,client,diagram,embed,lib}.rs; crates/factory-orchestrator/src/{flow,worker}.rs; crates/factory-store/src/sqlite.rs; docs/specs/12A-orchestration-recovery.md; docs/specs/14A-discord-bridge.md; research/software-factory-talk-gap-report-2026-12-14.md.
- factory-core Settings carries all four knobs (self_modification, max_parallel_tasks, pr_cap, yolo_mode) and embed.rs post_payload keeps the two-arg (row, with_image) signature with the merged doc comment.
- The 12 WIP pinning tests pass by name: yolo_mode_defaults_off_parses_true_and_rejects_typos, yolo_approve_records_actor_yolo_and_noops_when_nothing_pending, yolo_mode_auto_approves_parked_plan_rows, cmd_status_prints_yolo_line_when_enabled, post_payload_never_mentions_operators, drain_security_packet_with_diagram_posts, security_finding_escalation_posts_one_packet_not_two, security_scan_retires_pending_escalated_packet, bar_chart_scales_and_labels, labels_are_xml_escaped, flow_and_options_render_steps, security_diagram_counts_classes.
- config/repos.toml ships [settings] yolo_mode = true with the owner-directive comment; no security-ack or human-merge path is modified.
- crates/factory-discord/src/diagram.rs header carries no authoring-process NOTE and reads (14A §3).
- PR body contains a `Protected paths:` marker followed by all five declared patterns: config/repos.toml, docs/specs/**, crates/factory-core/**, crates/factory-orchestrator/**, crates/factory-store/** (required by scripts/check_pr_policy.py).

## Scope extension (approved drift)

- `crates/factory-store/src/settings.rs`
- `pr-assets/yolo-packets/yolo-packets.svg`
- `skills/factory/SKILL.md`

