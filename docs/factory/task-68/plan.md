<!-- factory task 68 · plan-hash a6a668067a9a0c137c556382afef03788c28061901457569fdaee352efca281c · tier Tier3 -->

# Add the factory web interface: dashboards, actions, settings store

## Plan

# Factory web interface — implementation plan

Implements `plans/web-ui-spec-2026-12-16.md` (commit 036a62e) exactly per the operator decisions Q1–Q10 recorded there. No Node.js, no new external dependencies, plan approval stays human.

## Context (verified in repo, not assumed)

- `Store::open` (crates/factory-store/src/sqlite.rs:372) sets `journal_mode=WAL`, `synchronous=NORMAL`, `busy_timeout=5000`, and every schema is `CREATE TABLE IF NOT EXISTS` — the spec's "readers must tolerate daemon writes (verify, don't assume)" item is **verified true**. The web service opens its own `Store` on the same `factory-home` volume path (`/var/lib/factory/factory.sqlite3`); writes stay short transactions.
- The worker **re-reads `[settings]` from the registry file every tick** (`worker.rs:1709` `registry_settings(&self.config_path)`, ladder `daemon_config_path()` = `$FACTORY_CONFIG` then `/opt/factory/config/repos.toml`). A DB-only settings model would be clobbered by the first tick. Therefore the daemon materializes the **effective** registry/prompts into the container-local baked paths at boot (container layer, never the host); the per-tick re-read then sees effective values with zero orchestrator changes (11A §2 semantics preserved).
- Prompts are read from disk per run (`flow.rs:2912 read_prompt_file(prompts_dir, role)`); the worker's prompts dir ladder is `FACTORY_PROMPTS_DIR` → `/opt/factory/prompts` → `prompts`. Same container-local materialization applies.
- CLI task verbs are the action contract (crates/factory-cli/src/main.rs): `cmd_approve`→`store.approve_plan(id, actor)`; `cmd_answer`→`record_task_answer(id,"",text,actor)` + `record(Answered{actor}, dedup "answer:{id}:{rfc3339}")`; `cmd_takeover`/`cmd_resume`/`cmd_cancel`→`record(HumanTakeover|AgentResume|CancelRequested, "takeover:{id}"|"resume:{id}"|"cancel:{id}")`; `cmd_escalate`→`record(EscalationResume|EscalationAbandon, "escalate:{id}:{rfc3339}")`; `cmd_ack`→`ack_security_escalations(id, actor)` + when state is `Escalated`, `record(EscalationResume, "m3:resume:{id}:{n+1}")`; `cmd_finding`→`reclassify_finding(fid, FindingClass::FalsePositive, actor)`. All go through `store.record` → `factory_core::state::apply` in one transaction; illegal transitions come back as `StoreError::Transition` with nothing written. The web reuses these exact sequences and dedup keys.
- `factory status` aggregates (cmd_status_at, main.rs:775-960) are `outcome_stats`, `merged_counts_since(now-7d)` (target `3*7/7`), `drift_stats`, `overhead_stats` + per-tier threshold resolution from registry knobs — the shared-aggregate refactor below makes "same numbers as factory status" structural.
- `Store` is `Clone` over `Arc<Mutex<Connection>>`; WAL + busy_timeout are documented as the cross-process discipline. Judge reports are committed TSVs (`eval/judge-report-*.tsv`, columns `task_id repo tier state quality plan_accuracy regression_risk verdict rationale`) — parseable; factory-eval scan results are log-only (no file), so they render "no data" per spec.
- Precedents: `factory-discord`/`factory-tui` are crates whose functionality runs as subcommands of the single `factory` binary in separate compose services off `image: factory:local`. CI `recheck.yml` tests only 5 packages (factory-store/tui are NOT in it) — the new crate rides `make test` (full workspace) like its siblings; **no workflow change**.

## Design

### Shape

One new Rust crate `crates/factory-web` (lib, **zero external dependencies beyond the existing workspace set**: factory-core, factory-store, serde_json, chrono) + a `web` subcommand on the existing `factory` binary + compose service `factory-web` running the same image with `command: ["web"]`. This matches the factory-discord/factory-tui precedent: "new Rust HTTP container" = new compose service/container; `Dockerfile`, `Makefile`, and `Cargo.lock` are untouched. HTTP is a strict hand-rolled HTTP/1.1 server over `std::net::TcpListener` (thread-per-connection, `Connection: close`, Content-Length bodies capped at 4 MiB, chunked/TE rejected, malformed → 400). Rationale: the repo rule "no new external dependencies beyond what the workspace can already build in factory-runner-rust:local" + `Cargo.lock` is protected + the surface is small and Caddy-fronted (Caddy handles keep-alive client-side; upstream close is fine). Rejected alternative: axum/hyper (dep-tree risk against the pinned `rust:1-slim-bookworm` digest, lockfile churn on a protected path).

```mermaid
flowchart TB
  C["Caddy edge LXC :443 (TLS+auth, outside git)"] -->|"reverse_proxy, identity header"| W
  subgraph docker host
    subgraph "compose network (factory-web default net)"
      W["factory-web :4380 (expose only, no published port)"]
    end
    subgraph "factory daemon container (host network)"
      D["factory daemon"] -->|"boot: seed ∪ DB overrides → materialize effective + snapshot"| F["/opt/factory/config/repos.toml + /opt/factory/prompts (container-local, ephemeral)"]
    end
    V[("factory-home volume: factory.sqlite3 (WAL, busy_timeout)")]
    W -->|"settings saves, task-action events: factory-store transactions"| V
    D --> V
    W -.->|"reads effective snapshot + pending values"| V
  end
```

### Settings model (Q2/Q3) — new `crates/factory-store/src/settings.rs`

Four additive tables (same idempotent-DDL pattern, appended to `Store::open`'s batch):

- `settings_seed(category, key, value, PRIMARY KEY(category,key))` — baseline revision captured on first boot with an empty store (actor `seed` audit row per key).
- `settings_values(category, key, value, updated_at, updated_by)` — **pending** desired state; stores only operator-changed keys (diff-style; unchanged keys resolve from the baked seed, and the materialized file always carries the full effective document, so re-application is idempotent across container restarts).
- `settings_audit(id, at, actor, category, key, old_value, new_value)` — every save and seed, per spec (key, old, new, actor, timestamp).
- `settings_effective(applied_at, payload_json)` — single latest row: the daemon's boot-time snapshot of what it actually loaded (the honest "effective" source for the UI).

Categories: `global` (`self_modification`, `max_parallel_tasks`), `repo` (key `<repo>.<knob>`), `prompt` (key = file stem), `env` (key = env var name).

API surface of the module:

- `seed_if_empty(store, registry_text, prompt_files) -> Result<()>` — idempotent; both daemon and web may call it (transaction-guarded, one winner).
- `save(store, category, key, value, actor) -> Result<(), SettingsError>` — **validate first; a failed save writes nothing** (AC1). Validation per category:
  - global: values must parse as the `Settings` serde types (bool / u64) — the parser's own invariants.
  - repo: knob ∈ editable set (below) and repo exists in the seed registry; typed parse (u32/f64/u64/JSON string array); then a **full-document re-validation**: apply all current overrides to the seed `RepoConfig`/`Settings` structs, serialize via a local `#[derive(Serialize)] Doc { repos, settings }` wrapper over the public core types, `toml::to_string` → `factory_core::repo::parse_registry` must pass. "Same invariants the parsers enforce" is then structural, not asserted.
  - prompt: non-empty after trim, no NUL; key must exist in the seed set (all `*.md` under the prompts dir except README.md — covers the five `AgentRole::prompt_file` roles plus `qa.md`).
  - env: name matches `^[A-Z][A-Z0-9_]*$`; **rejects secret-shaped names** (case-insensitive contains `token|secret|pass|api_key|_key`) and rejects `FACTORY_DB` (the DB path must never move); value single-line.
- `overlay(store, seed_repos: &mut Vec<RepoConfig>, seed_settings: &mut Settings, seed_prompts: &mut BTreeMap<String,String>) -> Result<Effective>` — **pure core** (no file IO): applies `settings_values` deltas onto the seed structs; returns the effective document + pending-diff info. Tests call this directly (AC2's "restart the loader").
- `record_boot_snapshot(store, effective)` — daemon boot writes `settings_effective`.
- `rollback(store, category, key, to: RollbackTo::Seed | RollbackTo::Audit(i64), actor)` — re-saves the target revision's value through the same validate→audit path (still pending-restart semantics).
- `effective_view(store)` — for the web: snapshot + pending values + seed baseline, so the UI renders **effective vs pending distinctly** and flags keys whose pending ≠ effective.

**Editable per-repo knobs (assumption, flagged for approval):** tuning knobs only — `outcome_watch_days`, `drift_warn_threshold`, `verification_overhead_ratio_max`, `spot_audit_every`, `pr_checklist`. Security/policy fields (`checks`, `required_checks`, `ci_repro`, `reviewers`, `protected_paths`, `env_allowlist`, `registries`, `egress_allow`, `secrets`, `deploy`, identity fields) render **read-only** in the UI: policy edits stay a registry/git change. This is the boring/safe reading of "per-repo knobs"; Q2's "all categories" is about the four categories, not about turning the web into a policy editor.

### Daemon boot overlay (crates/factory-cli, `cmd_daemon`)

New step before `load_registry`, in order:

1. Open the store (existing `open_store`).
2. **Env overrides (category d):** apply saved `env` rows via `std::env::set_var` (single-threaded at this point; edition 2021) **before** anything reads env (`PrAgentCfg::from_env`, `llm_endpoint`, `worker_dir` ladders). Deny-list already enforced at save time. UI labels: "applies at daemon restart (process env); compose-structural values need a service recreation (operator action)".
3. **Seed + overlay + materialize:** `seed_if_empty` from the baked `/opt/factory/config/repos.toml` + `/opt/factory/prompts` (ladders: registry via the existing `registry_path(None)`; prompts dir = `FACTORY_PROMPTS_DIR` → `/opt/factory/prompts` → `prompts`, mirroring the worker's ladder with a comment noting the mirror). Compute `overlay`, then write the effective registry text back to the resolved registry path and the effective prompt files into the prompts dir — **container-local writes only** (image-layer paths; the web service never writes them, and nothing on the host changes). Atomic write = temp file + rename. Then `record_boot_snapshot`.
4. Continue unchanged: `load_registry` → `Worker::new`. The per-tick `[settings]` re-read and every `read_prompt_file` now see effective values; a `docker compose restart` re-materializes from the DB (idempotent merge).

Failure semantics: overlay/seed failure on an existing DB die loudly (consistent with `load_registry`'s die); an empty store with no overrides behaves exactly as today (seed-only == baked file, byte-identical write-back).

Note recorded for docs: host-side `docker cp` registry edits are superseded by the DB overlay at the next daemon restart — that is Q3's intent (toml = bootstrap seed only).

### `factory web` subcommand + `crates/factory-web`

CLI: `factory [--db PATH] web [--port 4380] [--config PATH] [--prompts-dir PATH] [--checkout PATH]` (flags mirror `run`'s ladder style; env `FACTORY_DB` via existing `open_store`). Identity: actor = first value of the header named by env `FACTORY_WEB_ACTOR_HEADER` (default `x-forwarded-user`), else `web` (spec: "the Caddy-authenticated header when present, else web").

Crate modules:

- `server.rs` — the std HTTP/1.1 server (parse method/path/query/headers/Content-Length body; strict rejects; response helper; no keep-alive, no chunked).
- `api.rs` — routing + JSON handlers + actor extraction + error mapping (`StoreError::Transition` → 409, validation → 400, not-found → 404; every error body names the store/validation message verbatim, TUI voice precedent).
- `tasks.rs` — list/detail/action handlers (below).
- `metrics.rs` — dashboard JSON from the shared aggregate (below) + usage + judge + escalations blocks; **every block carries its source query/window label** (spec §1).
- `settings_api.rs` — settings GET/PUT/rollback delegating to `factory_store::settings`.
- `judge.rs` — newest `eval/judge-report-*.tsv` under the ro-mounted checkout: mean quality/plan_accuracy/regression_risk, verdict mix, row count, timestamp from filename, model from rationale (`openjev` when present, else `unknown`); **absence → null ("no data"), never invented numbers**. factory-eval scan results: log-only, not file-backed → "no data" (spec-sanctioned).
- `static/index.html` — one self-contained page (`include_str!`), vanilla JS, **no external assets/CDN** (landing-page convention): four views (Dashboard, Tasks, Completed, Settings), `fetch` polling **every 10 s** (Q8), task detail drawer, action buttons with confirm dialogs + per-state enabled verbs from `factory_core::state::reconciliation_verbs`, settings editor with effective-vs-pending badges, audit history, rollback buttons, and the "pending restart / needs service recreation" labels.

API surface:

- `GET /api/health`
- `GET /api/metrics` — throughput (merged 7d per repo + total + target, `merged_counts_since`), outcomes (`outcome_stats` + watched-days resolution), drift (`drift_stats` vs per-repo threshold), overhead (`overhead_stats` per tier vs resolved ceiling + alert flag), usage (per task `usage()`, by role and by tier via new additive store reads), judge summary, escalations (open list: task/reason/age via new additive `open_escalations()` read) + daemon stop-latch state via new additive non-consuming peek (spec: "if exposed by the store" — `take_stop` consumes, so a read-only `stop_request_peek()` is added).
- `GET /api/tasks?view=current|pending|terminal&repo=&tier=&from=&to=&regressed=&q=` — current = the 8 non-terminal active states; pending = AwaitingPlanApproval/AwaitingAnswer/Escalated/AwaitingMerge (visually separated, AwaitingMerge also appears in current); terminal = Merged/Rejected/Cancelled with the Q10 filters incl. outcome-regressed flag (Merged rows with an `OutcomeRegression` escalation packet) and text search over prompt/PR. Row fields: id, repo, tier, state + age-in-state (latest event `at`), head SHA short (`latest_head`), CI green (`ci_rollup` with the repo's `required_checks`), reviewers approved (`reviewers_approved`), blocking findings (`open_blocking_count`), merge_ready (`factory_verify::readiness`), PR link.
- `GET /api/tasks/{id}` — plan versions + approval state (`plan_versions`, `approved_plan_version`), findings (`findings_all`), verdicts (`verdicts_for`), escalations (`escalations_for`, `latest_escalation`) + outcome-regression packet, run rows with `trace_path` (`runs_for`), answers (`task_answers`), event timeline (`replay`: seq/at/type/fields).
- `POST /api/tasks/{id}/actions` — `{verb, ...}`; mapping mirrors the CLI exactly (table in acceptance section); all writes via the existing transactional store methods — **never ad-hoc SQL to task tables**; illegal transition → 409, nothing written; actor recorded from the identity header.
- `GET /api/settings`, `PUT /api/settings/{category}/{key}`, `POST /api/settings/{category}/{key}/rollback` — as per the settings module; PUT invalid → 400 + zero rows written (AC1 test).

**Action verbs (Q7)** → store sequence (dedup keys identical to CLI):

| verb | sequence |
|---|---|
| approve | `approve_plan(id, actor)` |
| answer | `record_task_answer(id, "", text, actor)` + `record(Answered{actor}, "answer:{id}:{rfc3339}")` |
| cancel | `record(CancelRequested, "cancel:{id}")` — **no worktree reap** (web has no docker/git surface; CLI `factory cancel` owns reaping — documented divergence) |
| takeover | `record(HumanTakeover, "takeover:{id}")` |
| resume | `record(AgentResume, "resume:{id}")` |
| escalate_resume / escalate_abandon | `record(EscalationResume\|EscalationAbandon, "escalate:{id}:{rfc3339}")` |
| ack_security | `ack_security_escalations(id, actor)` + when `Escalated`: `record(EscalationResume, "m3:resume:{id}:{n+1}")` (cmd_ack's exact path) |
| finding_override | `reclassify_finding(fid, FalsePositive, actor)` |

No global `stop` surface (Q7 exclusion); the stop-latch is read-only on the dashboard.

### Shared metrics aggregate (AC1: "same numbers as factory status")

New `crates/factory-store/src/metrics.rs`: `StatusAggregate::compute(store, rows, repos, now)` extracts cmd_status_at's four aggregate blocks verbatim — outcome (regressed/merged + watched-days consensus rule), merged week (7d window, per repo, total, `3*d/7` target), drift per repo, overhead per tier with the knob-consensus threshold + OVERHEAD-ALERT flag. **Refactor `cmd_status_at` to format from it** (output must stay byte-identical; existing CLI status tests pin it), and the web serves the same aggregate. Structural equality, not duplicated logic. Additive store reads: `open_escalations()` (task_id, reason, at for non-terminal tasks), `stop_request_peek()`, `role_usage_totals()`, `tier_usage_totals()` (agent_runs joined to tasks.tier).

### compose.yaml (protected)

```yaml
factory-web:
  image: factory:local
  restart: unless-stopped
  command: ["web"]
  expose: ["4380"]            # network-internal only; NO ports: entry —
                              # LAN-direct access is impossible by construction (Q9/AC3)
  environment:
    FACTORY_DB: /var/lib/factory/factory.sqlite3
  volumes:
    - factory-home:/var/lib/factory                       # path-identical to the daemon
    - ${HOME}/factory:${HOME}/factory:ro                   # judge reports (eval/*.tsv), read-only
```

Default compose network (the repo's first bridge-network service; daemon/discord/eval stay `network_mode: host`). Caddy upstream snippet documented in `docs/web-ui.md` + PR body, incl. the identity-header hygiene note (Caddy must strip inbound copies of `x-forwarded-user` before setting its own) and the topology note: today's edge Caddy runs native on the edge LXC, so reaching a non-published compose-network container is an operator cutover step (same-host edge or an operator-approved delivery); the repo-side guarantee is that nothing is published. The caddy-edge plan's "factory excluded (no UI)" line is superseded by this service.

### Docs (AC5, same change)

- New `docs/web-ui.md`: launch/compose service, port 4380 internal-only, Caddy site-block snippet + auth/header hygiene, the four UI areas, settings effective-vs-pending semantics (restart-apply only; env = daemon-restart; compose-structural = operator recreation), action-verb table incl. the cancel-reap divergence, judge/eval data sources, security notes (actor identity, secret-shaped env names rejected, web never writes toml/prompts/host files).
- `README.md`: one-line pointer under the ops surface.
- `make sync-trilium` mirrors `docs/` → `factory-docs/` (scripts/sync_trilium.py confirmed): it needs the docker socket, which task containers don't have — **run on the host after merge, noted in the PR body** (documented deviation from the literal AC wording; the docs themselves land in the same change).

## Files to touch

| Path | Change |
|---|---|
| `crates/factory-web/` (new: Cargo.toml, src/{lib,server,api,tasks,metrics,settings_api,judge}.rs, static/index.html) | the service |
| `crates/factory-store/src/settings.rs` (new) | settings tables/seed/save/overlay/rollback/effective_view |
| `crates/factory-store/src/metrics.rs` (new) | StatusAggregate + additive reads (open_escalations, stop_request_peek, role/tier usage totals) |
| `crates/factory-store/src/sqlite.rs` | append new DDL constants to `Store::open` batch; additive read methods |
| `crates/factory-store/src/lib.rs` | module exports |
| `crates/factory-cli/src/main.rs` | `web` subcommand; `cmd_daemon` boot overlay (env overrides → seed → overlay → materialize → snapshot); cmd_status_at refactor to StatusAggregate |
| `Cargo.toml` | workspace member `crates/factory-web` (protected) |
| `compose.yaml` | `factory-web` service (protected) |
| `docs/web-ui.md` (new), `README.md` | docs |

Not touched: Dockerfile, Makefile, Cargo.lock (zero new deps), .github/**, config/repos.toml, prompts/, crates/factory-core, crates/factory-orchestrator, crates/factory-verify, crates/factory-tui.

## Test strategy (all via `make test`, in-container; AGENTS.md rule 5)

factory-store::settings:
1. **Seed→save→audit→overlay round-trip (AC1/AC2):** empty store + sample registry/prompt files → `seed_if_empty` (baseline rows + seed audit) → `save(global, max_parallel_tasks, 7)` → `overlay` → effective = 7; **run overlay a second time ("restart the loader") and read back the same effective value; assert the seed toml text is byte-unchanged**; audit row carries old/new/actor.
2. **Validation rejection writes nothing (AC1):** bad `max_parallel_tasks` (non-u64), unknown repo knob, unknown global key, empty prompt, secret-shaped env name (`GITHUB_TOKEN`), `FACTORY_DB` env save → each errors; `settings_values` + `settings_audit` row counts unchanged.
3. **Effective-vs-pending (AC1):** saved override differs from snapshot; `effective_view` reports pending≠effective; after boot-snapshot it reports effective==pending.
4. **Rollback:** to seed revision and to an audit revision, both via validate→audit; pending-restart semantics preserved.
5. **Env overrides:** applied list excludes deny-listed names; `seed_if_empty` twice = idempotent (second call no-ops).

factory-store::metrics:
6. Fixture store with Merged/OutcomeRegression/drift/overhead rows → `StatusAggregate` equals the underlying store methods (`outcome_stats`, `merged_counts_since`, `drift_stats`, `overhead_stats`) with the same threshold-consensus inputs; `open_escalations`/`stop_request_peek`/usage totals checked.

factory-cli:
7. **Status output byte-identical:** existing cmd_status tests (they pin the printed lines) pass unmodified against the refactor.
8. **Daemon boot overlay:** temp-dir seed registry/prompts + store with a saved override → boot-step function materializes effective file contents (override present), writes the snapshot row, and with an empty store the materialized registry equals the seed byte-for-byte; toml/prompts outside the temp dirs untouched.

factory-web (hermetic, ephemeral-port server against fixture stores):
9. `GET /api/metrics` numbers equal the StatusAggregate for the same fixture (AC1 web side); judge TSV fixture → summary numbers; missing eval dir → null.
10. Task list views + terminal-page filters (repo/tier/date/regressed) return the right rows from fixtures.
11. **Actions:** each verb appends the expected event + CLI-identical dedup key (replay the log); `cancel` on a Merged task → 409 + zero new events (apply rejected the transition); `approve` with no pending plan → 200 "nothing pending" shape; actor recorded from `x-forwarded-user`, else `web`.
12. Settings PUT: invalid → 400 + nothing written (store-level check); valid → 200 + audit row; GET shows effective vs pending distinctly.
13. HTTP hardening smoke: malformed request line / chunked body / oversized body → 400/413, server stays up.

Verification run: `make fmt`, `make clippy`, `make test` (all in-container per AGENTS.md rule 1; the implementer runs them via the task container's cargo path).

## Assumptions (for the approval gate)

1. **Delivery shape:** `factory web` subcommand of the existing binary + new `factory-web` crate, new compose service off `image: factory:local` (factory-discord/factory-tui precedent). No separate Dockerfile target; Cargo.lock unchanged.
2. **Zero-dependency std HTTP/1.1** instead of an HTTP framework crate (repo dependency rule + protected Cargo.lock; Caddy-fronted, single-operator surface). If the reviewer prefers axum, it must build under the pinned `rust:1-slim-bookworm` digest and land via the normal Cargo.lock update.
3. **Per-repo editable knobs** = the five tuning knobs listed above; security/policy fields are read-only in the UI. Flagged because Q2 says "all categories" — the four categories are all editable; this assumption scopes *which keys within* per-repo.
4. **Env category semantics:** daemon applies saved env values to its own process at boot (set_var before config reads); secret-shaped names and `FACTORY_DB` rejected at save; compose-structural values are an operator-recreate ledger, labeled as such. The web never rewrites compose.yaml.
5. **Web cancel does not reap the worktree** (CLI verb owns cleanup); documented divergence, no daemon change.
6. **Seed scope:** toml + prompts seed the baseline; the `env` category starts empty (no file seed exists for it).
7. **Judge/eval data:** newest committed `eval/judge-report-*.tsv` via the ro checkout mount; factory-eval scan results are not file-backed → "no data".
8. **Caddy reachability:** today's edge Caddy is native on the edge LXC; a non-published compose-network container needs an operator-side cutover step to be reached from there. Repo-side deliverables per AC3 are met (no published port by construction + documented snippet); the cutover mechanism is not decided by this change.
9. **`make sync-trilium`** cannot run inside a task container (no docker socket): docs land in the same PR, sync runs on the host post-merge, noted in the PR body. Likewise the floorplan map regeneration (AGENTS.md note) is a host-side follow-up, not a task-container step.
10. CI `recheck.yml` package list unchanged (factory-store/factory-tui precedent: `make test` is the gate that covers the new crate).

## Risks

- Hand-rolled HTTP: mitigated by strict parsing, body caps, connection-close, hardening tests; surface is compose-network-internal behind Caddy.
- Cross-process SQLite: WAL + busy_timeout verified present; settings/action writes are short transactions via the existing store paths.
- Overlay write-back supersedes host `docker cp` registry edits at next daemon restart — intended by Q3, documented.
- Protected paths touched (compose.yaml, Cargo.toml, crates/factory-store/**) ⇒ tier3 full scrutiny; the policy-recheck CI gate judges the PR against the registry's protected list as usual.

## Scope

- `crates/factory-web/**`
- `crates/factory-store/**`
- `crates/factory-cli/src/main.rs`
- `compose.yaml`
- `Cargo.toml`
- `docs/web-ui.md`
- `README.md`

## Protected paths declared

- `compose.yaml`
- `Cargo.toml`
- `crates/factory-store/**`

## Acceptance criteria

- `make test` green in-container with new tests covering: settings seed→save→audit→overlay round-trip; validation rejection writes zero rows; effective-vs-pending computation; task-action verbs append the same events with the CLI's dedup keys and reject illegal transitions with no write; metrics aggregate returns the same numbers as `factory status` for the same store (cmd_status_at refactored onto the shared aggregate with byte-identical output).
- Settings save→restart round-trip: a test saves a `max_parallel_tasks` override, runs the daemon-boot overlay again (loader restart), reads back the new effective value, and the seed toml text on disk is byte-unchanged; an empty settings store seeds from the baked config and records the baseline revision.
- compose.yaml gains `factory-web`: `image: factory:local`, `command: ["web"]`, `expose: 4380` with no `ports:` entry (no LAN-published port by construction), `factory-home` volume mounted path-identically to the daemon (`/var/lib/factory/factory.sqlite3`), read-only factory-checkout mount for judge reports; the Caddy upstream snippet is documented in docs/web-ui.md and the PR body.
- All four UI areas render real store data (no fixture/placeholder numbers): metrics dashboard with every Q6 block each labeled with its source query/window; current + pending task board with the specified row fields and detail view; completed/cancelled page with working repo/tier/date/outcome-regressed/text filters; settings page for all four categories with effective-vs-pending values shown distinctly, audit history, and rollback.
- Task actions cover the Q7 verbs — approve, answer, cancel, takeover, resume, escalate resume/abandon, ack security, finding false-positive override — each appending the same event and dedup key the CLI appends through `factory_core::state::apply`; no global stop surface; acting identity recorded from the configured identity header when present, else `web`.
- Settings persistence writes only to SQLite: the web service never writes `config/repos.toml`, `prompts/`, or `compose.yaml` on the host; the daemon materializes effective registry/prompts only into container-local baked paths at boot; env saves reject secret-shaped names and `FACTORY_DB`.
- docs/web-ui.md lands in the same change (ops surface, Caddy snippet, effective-vs-pending semantics, action table incl. the cancel-reap divergence) with a README pointer; the PR body records `make sync-trilium` as a host-side post-merge step (task containers have no docker socket).
- No Node.js and no new external dependencies: Cargo.lock unchanged; `make fmt` and `make clippy -- -Dwarnings` green; the new crate passes the full-workspace `make test`.

