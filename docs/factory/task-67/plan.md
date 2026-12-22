<!-- factory task 67 · plan-hash 3f7fdd264577d28dc96a14ebdc9bf47d4dbf441e41dd914bd4f3cc7164859fab · tier Tier3 -->

# Add a per-person permission matrix to the Discord bridge

## Plan

# Gap 12 (P3.12) — surfaces/portability: minimal first slice = per-person permission matrix on the Discord bridge

## Context

`research/software-factory-talk-gap-report-2026-12-14.md` P3.12 (lines 166–170): "CLI + Discord bridge (allowlisted users, `crates/factory-discord/src/config.rs:96`) + read-only TUI. No Slack, IDE, phone/desktop, or BYO-machine execution; single-host docker is an iron rule. Per-person permission granularity beyond an allowlist doesn't exist (single-operator assumption)." P3 framing: deliberate divergences, revisit only if goals change.

Current mechanics (verified in repo):
- One authorization check fronts every inbound Discord path: `BridgeConfig::authorized` (guild match AND allowlist member) — `crates/factory-discord/src/config.rs:95-97`, called at `bridge.rs:169` (replies), `:279` (buttons), `:350` (slash commands). It is binary: allowlisted ⇒ full privilege equivalence with the CLI verbs (14A §7); not allowlisted ⇒ ignored.
- The privileged actions behind that gate: Approve/Reject buttons (`approve_plan`, `PlanRejected`), Resume/Abandon (`EscalationResume`/`EscalationAbandon`), security Ack (`ack_security_and_resume`), `/run` (`create_task`), `/status` (read-only), thread replies (`Answered` + change notes → `ChangesRequested`).
- CLI actors are audit-only by design: `factory_store::actor_id` (`crates/factory-store/src/lib.rs:56`, loginuid `uid:<n>` → `$USER` → `operator`); every human-action site records it. No gating, none possible below the host boundary (see evaluation).
- Operator reality: single operator. README: "a personal agentic software factory"; example bridge config carries one allowlist ID; Discord guild already wired to three repos (`config/discord-bridge.example.toml`); the Discord mobile/desktop apps already ARE the phone surface.

## Cost/benefit evaluation against operator reality

| Option | Cost | Benefit today | Verdict |
|---|---|---|---|
| Slack surface | New sidecar ≈ 800–1000 LOC (gateway 389 + client 280 + embed 226 + inbound routing ≈ 300, all duplicated for Slack's API), second bot credential + secret file, compose service, spec section | ≈ zero new reach — Discord already covers phone/desktop/web for the single operator | **Reject** |
| IDE / phone / desktop / read-only web board | New surface + auth story; web board duplicates TUI + `/status` | None beyond existing surfaces | **Reject** |
| BYO-machine execution | Amends iron rule 1 (host = docker only) and requires rebuilding the 11A sandbox story (nftables egress, per-launch tokens, worktree binds all assume one host) | None; single-host is the security model itself | **Reject — would amend iron rules for no operator need** |
| Per-person permission matrix (bridge) | ~50–70 LOC production (one enum, one config table, one predicate, three call-site wirings) + ~12 hermetic tests + docs; fully backward-compatible; no compose/daemon/core changes | Turns the allowlist from a binary trust switch into a graduated grant — the prerequisite for safely adding ANY second human (today they get nothing or everything, including security-ack and task-abandon). Mechanical governance (iron rule 4) extended per person, matching the talk's per-person governance mechanism | **Take — the minimal first slice** |
| CLI half of a "CLI + bridge" matrix | Would be enforcement theater: CLI access requires `docker.sock` = host root (iron rule 1 makes the host trusted); a check inside the CLI binary is bypassable by any container the actor can run. `actor_id` already provides the audit half | Accidental-misuse hygiene only | **Reject enforcement; keep audit. Stated explicitly, not omitted.** |

The gap's surfaces half stays a deliberate divergence at single-operator scale (P3's own framing: revisit only if goals change); this slice closes the granularity half, which is the part with option value while the codebase is small.

## Design

### Config model (`crates/factory-discord/src/config.rs`)

```toml
# membership gate — unchanged, still required, still empty-means-boot-error
allowlist = ["111111111111111111", "222222222222222222"]

# OPTIONAL narrowing. An allowlisted user with no entry keeps the full
# set (byte-compatible with every existing config). An entry lists the
# EXACT permissions that user keeps; an empty list keeps none. A key not
# in the allowlist is a boot error, never a silent no-op.
[permissions]
"222222222222222222" = ["status", "answer"]
```

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission { Status, Run, Answer, Approve, Escalate, Ack }

// field: #[serde(default)] pub permissions: BTreeMap<String, Vec<Permission>>

pub fn permission_granted(&self, user_id: &str, perm: Permission) -> bool {
    self.permissions.get(user_id).map_or(true, |list| list.contains(&perm))
}
```

- Six permissions, one per verb class: `Status` (`/status`), `Run` (`/run`), `Answer` (thread replies: answers AND plan-thread change notes — both feed the planner, neither decides), `Approve` (Approve + Reject buttons — one plan-decision class; a user who can't Approve can only stall, never advance), `Escalate` (Resume/Abandon), `Ack` (security Ack — 8A §5, the most dangerous permission after Approve, gets its own).
- `load()` validation (fail-closed, loud — the repo's config-error philosophy): unknown permission spellings fail serde parse → `BridgeError::Config`; a `[permissions]` key outside the allowlist → `BridgeError::Config` ("permissions entry not allowlisted"), checked after the existing empty-allowlist check. Sidecar boots loudly rather than running with dead policy.
- Membership stays `authorized` (guild + allowlist) — unchanged semantics; `permission_granted` layers on top. Empty list = zero permissions; absent entry = full set (distinct, both pinned by tests).
- Config file remains the daemon-side secret already ro-mounted into the `factory-discord` sidecar only (`compose.yaml:117-118`) — 11A §2 invariant preserved: authorization data stays out of `repos.toml` and out of agent reach. No compose change. Like today, the sidecar reads config once at boot: a permission edit requires a sidecar restart (documented, not hot-reloaded).

### Enforcement points (`crates/factory-discord/src/bridge.rs`)

```mermaid
flowchart TD
    A["Discord inbound: reply / button / slash"] --> B{"BridgeConfig::authorized<br/>guild match AND allowlisted"}
    B -- no --> C["unchanged: silent for replies,<br/>ephemeral refusal for interactions"]
    B -- yes --> D["map action to Permission<br/>answer / approve / escalate / ack / run / status"]
    D --> E{"permission_granted?"}
    E -- no --> F["explicit refusal note<br/>NO event, NO store write"]
    E -- yes --> G["store append paths unchanged<br/>actor discord:<user id>"]
```

- `handle_button`: after `authorized`, parse custom id (garbage still ignored), map verb→permission (`approve`/`reject`→Approve, `resume`/`abandon`→Escalate, `ack`→Ack), check, refuse ephemerally ("You lack the `<perm>` permission for this action.") matching the existing refusal style. `apply_verb` itself untouched — enforcement stays at the surface boundary.
- `handle_command`: `status`→Status, `run`→Run; ephemeral refusal otherwise; unknown-command path unchanged.
- `handle_reply`: after `authorized` + seen-dedup + row lookup, check Answer for both reply classes; refusal is an in-thread note (allowlisted users already receive informational messages — "Use the buttons…", "already resolved" — so explicit refusal is consistent; only NON-members stay silent, unchanged: no probing oracle).
- Refusals append NOTHING — same semantics as stale-click refusals ("refusals with a note, never events", `bridge.rs:449-452`). `factory_core::state::apply` untouched; no new events/states.

### Docs (same change — AGENTS.md doc discipline)

- `docs/specs/14A-discord-bridge.md` §5: inbound table gains the Permission column + refusal semantics; §7 security posture: allowlist = membership, `[permissions]` = optional narrowing, default-full, config stays daemon-side secret. **This file is a protected path** (`docs/specs/**` in the factory's own `config/repos.toml` entry) — the plan declares it; human plan approval owns the rules change, exactly the 13A §3 bootstrap intent. Not in the spawn message's (absent) protected list; derived from the repo registry.
- `config/discord-bridge.example.toml`: `[permissions]` block with a narrowed-guest example and the default-full comment.
- `crates/factory-discord/src/config.rs` module header: mention the matrix.
- After merge: `make sync-trilium` (AGENTS.md upkeep loop).

## Files to change

1. `crates/factory-discord/src/config.rs` — Permission enum, `permissions` field, validation, predicate; update the two test struct literals (`cfg()` at :104, and `bridge.rs::test_config()` at :807 gains `permissions: BTreeMap::new()`).
2. `crates/factory-discord/src/bridge.rs` — three call-site wirings + new tests (FakeClient/`temp_store`/`park_answer` patterns at :714+).
3. `config/discord-bridge.example.toml` — documented `[permissions]`.
4. `docs/specs/14A-discord-bridge.md` — §5/§7 (protected; declared).

No changes to compose.yaml, factory-core, factory-store, factory-cli, Makefile, or the daemon.

## Test strategy (iron rule 5: red before green, in-container `make test`)

config.rs (unit):
1. Legacy flat allowlist (no `[permissions]`) → every Permission granted for members; non-member/wrong-guild/DM denied (extends existing `authorize_requires_allowlist_and_guild`).
2. `[permissions]` parses and narrows: listed perms granted, unlisted denied.
3. Unknown permission spelling → `Err(BridgeError::Config)`.
4. `[permissions]` key not in allowlist → `Err(BridgeError::Config)`.
5. Empty list denies everything; absent entry grants everything.

bridge.rs (hermetic, FakeClient — no live Discord):
6. Approve click by Approve-less user → ephemeral refusal; state stays `AwaitingPlanApproval`; no approvals row. Control: legacy-config user approves (regression).
7. Ack click by Ack-less user → refusal, no `ack_security_and_resume` effect (park via `raise_security_escalation` + `notify_security_scan`, per `sqlite.rs:1547,1581`).
8. Resume/Abandon by Escalate-less user → refusal (one verb class pinned).
9. `/run` without Run → refusal, `all_tasks` empty.
10. `/status` with Status → embed; without → refusal.
11. Answer reply without Answer → in-thread refusal; no `Answered` event, `task_answers` empty, row unresolved.
12. Plan-thread change note without Answer → refusal; no `ChangesRequested` in replay.
13. All pre-existing bridge/config tests pass unchanged in behavior (struct literals aside) — the backward-compat contract.

## Iron-rule audit (explicit)

1. **Host = docker only — RESPECTED.** No new host dependency; the matrix is one TOML table in the existing daemon-side secret config, ro-mounted sidecar-only. No compose change, no install.
2. **Orchestrator owns workflow; `state::apply` the only transition — RESPECTED.** Checks run at the surface boundary before store appends; refusals append nothing; no new events/states; factory-core untouched.
3. **No Trello, no Node.js — RESPECTED** (n/a).
4. **Security is mechanical, not advisory — RESPECTED and extended.** Unknown spellings fail parse loudly; non-allowlisted permission keys fail boot; empty list denies; no agent or reviewer verdict anywhere in the gate.
5. **Tests are the contract — RESPECTED.** Every permission path gets a failing-then-green test; gates run in-container via `make test`.

**Nothing asks to amend.** (A Slack/BYO-machine surface WOULD amend rule 1's trust model — precisely why it is not the slice.)

## Out of scope (named, with reasons)

- Slack/IDE/phone/web surfaces, BYO-machine execution — evaluated above; P3 "revisit only if goals change" applies; the phone reach already exists via the Discord app.
- CLI enforcement — structurally theater (docker.sock = host root); audit via `actor_id` stays as-is.
- Per-repo/per-task scoping — the natural next step if a second human appears; the `BTreeMap<String, Vec<Permission>>` shape extends to (user, repo) pairs without migration.
- Actor attribution for `EscalationResume`/`EscalationAbandon`/`CancelRequested` — those event variants carry no `actor` field (`crates/factory-core/src/event.rs:109-135`); adding one is a protected event-enum change with a serde-default migration (precedent: 14A v2 `notes`). Adjacent to #12's per-person theme but a separate slice; recorded here, not done.

## Verification evidence plan

- Each new test observed red before its implementation lands, green after (iron rule 5 evidence).
- `make test` (workspace, in-container), `make clippy -- -D warnings`, `make fmt` clean.
- Backward compat proven by: unchanged legacy tests + test 1 + test 13.
- PR body declares the protected path `docs/specs/14A-discord-bridge.md`; `policy-recheck` (factory repo required check) green on the protected doc diff — the M4 precedent (factory#1) covers exactly this shape.
- Post-merge operator step (no behavior change until used): `docker compose --profile discord up -d factory-discord` restart picks up the new config shape.

## Memory consulted

- Trilium `notes/factory/handoffs/task-44-model-selection-handoff-2026-12-15.md` — the parallel gap-P1.1 task: confirms program conventions (red-before-green, in-container gates, plan-hash approval). No prior gap-12 plan/handoff exists in `notes/factory/` (verified via `get_child_notes`).
- Repo: `AGENTS.md` (iron rules, doc discipline), `RewritePlan.md` (decisions 2/9/12: surfaces history), `docs/specs/14A` (bridge contract), `config/repos.toml` (factory protected paths), `docs/factory-tui.md` (read-only TUI guarantee — untouched), gap report P3.12.

## Assumptions

- Single operator today; the matrix is option value for the first additional human, taken now because the cost is small and the codebase is young. If the owner prefers zero code at single-operator scale, the honest fallback is a docs-only decision record — but the task asked for a tested slice, so this plan delivers one.
- Permissions are global per person, not per-task/per-repo (the talk's full model); per-repo scoping is the named next step.
- Approve+Reject share one permission; Answer covers answers and change notes; refusals are explicit to members, silent to non-members (unchanged).
- Protected-path list was not carried in the spawn message; `protected_path_decls` is derived from the factory's own `config/repos.toml` registry, hence tier3.

## Scope

- `crates/factory-discord/**`
- `config/discord-bridge.example.toml`
- `docs/specs/14A-discord-bridge.md`

## Protected paths declared

- `docs/specs/14A-discord-bridge.md`

## Acceptance criteria

- `make test` green in-container; every new permission test (config parsing/validation + bridge verb-class refusals) observed red before implementation, green after
- Legacy bridge config (flat allowlist, no [permissions]) behaves identically: all existing config/bridge tests pass and allowlisted users retain the full permission set
- A user narrowed via [permissions] is refused on every out-of-list action (approve/reject/resume/abandon/ack/run/status/answers/change-notes) with an ephemeral or in-thread refusal, and the store gains zero events, answers, tasks, or resolution-state changes from the refusal (asserted in tests)
- An unknown permission spelling or a [permissions] key outside the allowlist makes BridgeConfig::load return BridgeError::Config (bridge refuses to boot loudly)
- An empty permission list denies every action for that user; an absent entry grants the full set (unit-pinned)
- Verb→permission mapping is exactly: approve/reject→Approve, resume/abandon→Escalate, ack→Ack, /run→Run, /status→Status, answers and plan-thread change notes→Answer
- docs/specs/14A §5/§7 and config/discord-bridge.example.toml document the model; the PR body declares the protected path docs/specs/14A-discord-bridge.md and policy-recheck is green
- `make clippy -- -D warnings` and `make fmt` clean; the diff touches only scope_paths (no compose, daemon, core, store, or CLI changes); `make sync-trilium` run after the doc update

