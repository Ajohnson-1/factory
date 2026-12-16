# factory web — ops surface

The web interface (plans/web-ui-spec-2026-12-16, operator decisions Q1–Q10):
dashboards, task actions, and settings editing in one Rust HTTP service —
`factory web`, a compose service off the `factory:local` image. No Node.js
(repo rule); no new external dependencies (the HTTP/1.1 server is hand-rolled
over `std::net`, Caddy-fronted).

## Launch / compose service

`compose.yaml` service `factory-web`:

- `command: ["web"]` — the `factory` binary's `web` subcommand.
- `expose: ["4380"]` with **no `ports:` entry** — the port is
  compose-network-internal only (Q9). LAN-direct access to the container is
  impossible by construction; Caddy is the only entry point (Q4).
- `FACTORY_DB: /var/lib/factory/factory.sqlite3` + the `factory-home` volume
  mounted **path-identically** to the daemon (task containers are siblings —
  every mount resolves on the host; the service reads/writes the same WAL
  SQLite volume through `factory-store` transactions).
- `${HOME}/factory:${HOME}/factory:ro` — the factory checkout, read-only, for
  the judge-report block (`eval/judge-report-*.tsv`).
- Default compose network (the repo's first bridge-network service; the
  daemon/discord/eval services stay `network_mode: host`).

Flags (the `pick` ladder style of `run`): `factory web [--port 4380]
[--config PATH] [--prompts-dir PATH] [--checkout PATH]`; the DB knob is the
global `--db` / `$FACTORY_DB` ladder. Identity header: `$FACTORY_WEB_ACTOR_HEADER`
(default `x-forwarded-user`).

## Caddy site block

The service trusts the Caddy-authenticated identity header; Caddy must strip
inbound copies of the header before setting its own (identity hygiene — a
client-supplied `x-forwarded-user` must never reach the service as the acting
identity):

```caddy
# factory web (compose-network internal; no published port — Q9).
# Topology note: today's edge Caddy runs NATIVE on the edge LXC, so reaching
# a non-published compose-network container is an operator cutover step
# (same-host edge, or an operator-approved delivery). The repo-side guarantee
# is that nothing is published; the snippet below is the upstream config once
# the route exists.
factory.example.internal {
    # ... existing TLS + auth (forwardAuth / basicAuth) ...
    @nouser header_down X-Forwarded-User *   # strip client-supplied copies
    header_up X-Forwarded-User {http.auth.user.id}
    reverse_proxy factory-web:4380
}
```

`reverse_proxy` target `factory-web:4380` resolves on the compose network
(the Caddy container must join it, or the route is delivered by the
operator-approved step above).

## The four UI areas

1. **Dashboard** — throughput (merges per 7d vs the ≥3/7d target,
   `merged_counts_since`), outcome regressions (`outcome_stats` + the
   watched-days consensus), drift per repo vs `drift_warn_threshold`,
   verification overhead per tier vs the resolved `verification_overhead_ratio_max`
   ceiling (OVERHEAD-ALERT flag), usage by role/tier/task, judge summary,
   open escalations + the daemon stop-latch state (read-only peek — the latch
   itself is never consumed by the web). Every block labels its source
   query/window. Poll: 10 s (Q8). The numbers come from the SAME
   `StatusAggregate` `factory status` prints — structural equality, not
   duplicated logic.
2. **Tasks** — current (the 8 non-terminal active states) + pending
   (AwaitingPlanApproval/AwaitingAnswer/Escalated/AwaitingMerge, visually
   separated). Row fields: id, repo, tier, state + age-in-state, head SHA
   short, CI green?, reviewers approved?, blocking findings, merge_ready, PR
   link. Detail drawer: plan versions + approval state, findings, verdicts,
   escalations + outcome-regression packets, runs with trace paths, answers,
   event timeline.
3. **Completed** — Merged/Rejected/Cancelled on one page (Q10) with filters:
   repo, tier, date range (task creation), outcome-regressed flag (Merged rows
   carrying an `OutcomeRegression` packet), text search over prompt/PR.
4. **Settings** — all four categories (global, per-repo knobs, prompts,
   compose/env), effective-vs-pending shown distinctly, audit history,
   rollback to the seed revision or any prior audit revision.

## Settings: effective vs pending (Q3)

Settings are **saved to the SQLite store and loaded by the daemon on
restart**. `config/repos.toml` and `prompts/*.md` remain the bootstrap seed
only:

- The web UI **never writes** `config/repos.toml`, `prompts/`, or
  `compose.yaml` — on the host or anywhere. Settings persistence is SQLite
  only (`settings_seed` / `settings_values` / `settings_audit` /
  `settings_effective` tables).
- The daemon, at boot, seeds the baseline from the baked files (first boot
  only), overlays the DB's pending values, **materializes the effective
  registry/prompts into the container-local baked paths** (atomic
  temp+rename; container layer, never the host), and records the boot
  snapshot. The per-tick `[settings]` re-read (11A §2) and every prompt read
  then see effective values with zero orchestrator changes.
- The UI shows **effective** (the boot snapshot — what actually loaded) vs
  **pending** (saved, awaits restart) distinctly, and badges keys whose
  pending ≠ effective. Nothing applies live; a change is `pending restart`
  until `docker compose restart factory`.
- Env values apply at daemon restart (the daemon `set_var`s them before
  anything reads the env); compose-structural values are labeled as needing a
  service recreation (operator action). The web never rewrites compose.yaml.
- Host-side `docker cp` registry edits are superseded by the DB overlay at
  the next daemon restart — that is Q3's intent (the toml is the bootstrap
  seed only).
- Validation on save: the same invariants the parsers enforce — global values
  parse as the `Settings` serde types; repo knobs are typed and the whole
  effective document re-serializes through TOML and must pass
  `parse_registry`; prompt keys exist in the seed set with non-empty text;
  env names match `^[A-Z][A-Z0-9_]*$`. **A save that fails validation writes
  nothing** (no pending row, no audit row).
- Editable per-repo knobs are the tuning knobs only (`outcome_watch_days`,
  `drift_warn_threshold`, `verification_overhead_ratio_max`,
  `spot_audit_every`); security/policy fields (`checks`, `required_checks`,
  `ci_repro`, `reviewers`, `protected_paths`, `env_allowlist`, `registries`,
  `egress_allow`, `secrets`, `deploy`, identity) render read-only — a policy
  edit stays a registry/git change.
- Rollback restores the seed revision or any prior audit revision's value
  through the same validate→audit path (still pending-restart).

## Task actions (Q7)

Each action appends the same event with the same dedup key the CLI appends
through `factory_core::state::apply` — the web never writes ad-hoc SQL to
task tables. Illegal transitions come back 409 with nothing written.

| verb | sequence (CLI-identical) |
|---|---|
| approve | `approve_plan(id, actor)` |
| answer | `record_task_answer(id, "", text, actor)` + `record(Answered{actor}, "answer:{id}:{rfc3339}")` |
| cancel | `record(CancelRequested, "cancel:{id}")` — **no worktree reap**: the web has no docker/git surface; CLI `factory cancel` owns the cleanup (documented divergence) |
| takeover | `record(HumanTakeover, "takeover:{id}")` |
| resume | `record(AgentResume, "resume:{id}")` |
| escalate_resume / escalate_abandon | `record(EscalationResume\|EscalationAbandon, "escalate:{id}:{rfc3339}")` |
| ack_security | `ack_security_escalations(id, actor)` + when `Escalated`: `record(EscalationResume, "m3:resume:{id}:{n+1}")` (`cmd_ack`'s exact path) |
| finding_override | `reclassify_finding(fid, FalsePositive, actor)` |

No global `stop` surface (Q7 exclusion); the stop-latch is read-only on the
dashboard (`stop_request_peek`, non-consuming — `take_stop` is the daemon's
one-shot read+delete).

Acting identity: the first value of the configured identity header when
present (Caddy-authenticated), else `web`. The header value rides the audit
trail, so it is sanitized to the `actor_id` character set.

## Judge / eval data

The judge block parses the newest committed `eval/judge-report-*.tsv` under
the read-only checkout mount (mean quality / plan_accuracy / regression_risk,
verdict mix, row count, timestamp from the filename, model from the
rationale — `openjev` when present, else `unknown`). **Absence renders "no
data" — never invented numbers.** The factory-eval scan results are log-only
(no file the service has), so they render `null` (spec-sanctioned).

## Security notes

- The service binds compose-network-internal only; Caddy terminates TLS +
  auth (Q4). No published port by construction (Q9).
- Env saves reject secret-shaped names (case-insensitive contains
  `token|secret|pass|api_key|_key`) and `FACTORY_DB` (the DB path must never
  move); values are single-line. The deny-list is enforced at save AND
  re-checked at the daemon's boot application.
- The web never writes toml/prompts/host files; all mutations are SQLite
  transactions through `factory-store` (WAL + `busy_timeout` verified on
  `Store::open` — readers tolerate daemon writes).
- Hand-rolled HTTP discipline: strict request-line/header parsing,
  Content-Length bodies capped at 4 MiB, chunked/Transfer-Encoding rejected,
  malformed → 400, `Connection: close` per response; every connection
  independent (a malformed request cannot take the server down).
- Single operator identity (no multi-user roles beyond the Caddy-authenticated
  actor — spec non-goal).

## Post-merge steps (host-side)

- `make sync-trilium` mirrors `docs/` → `factory-docs/`; task containers have
  no docker socket, so it runs on the host after merge (noted in the PR body).
- The floorplan map regeneration (AGENTS.md note) is a host-side follow-up.
- The Caddy route cutover (above) is an operator step — the repo-side
  deliverables (no published port, documented snippet) are what this change
  ships.