# `factory-modulation-profile/v1` — the behavioral-policy profile format

P1 of the modulation plan (`plans/pi-modulator-modulation-plan-2026-12-23.md`).
A profile is **pinned, schema-validated JSON** that carries behavioral policy
as data — not prompt prose, not plugin code. The runtime
(`crates/factory-modulation`) loads, validates, pin-checks, resolves, and
renders it; it never executes anything from a profile.

This is the factory's from-scratch counterpart to pi-modulator's
`pathguided-modulator-profile/v1`. It borrows the *shape* (strict schema,
SHA-256 pinning, bounded sections, calibration-as-data), not the code (which
is GPL-3.0). The research record and the counter-research audit that shaped
it live in the plan file, §1 and §9.

## Layout

```text
modulation/
  schema.md                          # this file
  lock.toml                          # SHA-256 pins, keyed by profile file name
  profiles/
    <profile-id>.json                # one profile per file
```

The tree is policy: `modulation/**` is a **protected path** on the factory
repo entry, so a task PR cannot add, edit, or re-pin a profile without
declaring the delta and passing `factory approve` (the 13A §2 doctrine
applied to ourselves).

## The profile object

Every field is required unless marked *(optional)*. The schema is strict
(`deny_unknown_fields`): **an invented key is a load failure, never a silently
dropped field** — the same doctrine `config/repos.toml` applies.

| Field | Type | Meaning |
| --- | --- | --- |
| `schema` | string | Must be exactly `factory-modulation-profile/v1`. A mismatch is a load failure. |
| `profile_id` | string | Stable identity; unique across the loaded set. The resolver reports it. |
| `version` | integer | The profile's own revision. Informational to the loader (which trusts the SHA-256 pin, not this number); bump it when a human edits the content. |
| `match` | object | The `(role, model)` selector — see below. |
| `calibration` | object *(optional)* | The model's review-tendency record — data a P2 gate or a human reads; **never injected as a guard**. |
| `sections` | array *(optional)* | Bounded prompt sections, in declaration order — see below. |
| `gates` | array *(optional)* | P2 verdict/completion gate declarations. P1 parses, pins, and carries them; **enforcement is P2**. |
| `provenance` | object | Where the profile came from — see below. |

### `match`

| Field | Type | Meaning |
| --- | --- | --- |
| `roles` | string array | `AgentRole::from_name` wire names (`planner` / `implementer` / `correctness` / `security` / `maintainability`). **Empty ⇒ every role.** |
| `models` | string array | `*`-globs over the model id. **Empty ⇒ every model**, including an unpinned host-default role. A non-empty list requires the role's *effective primary* (the head of `model_chain_for_role`) to match; a role with no pinned primary never matches a model-specific profile. |

The §9 audit found model-specific review rules do **not** beat a shared
structural default, so the common case is `models = []` (a structural profile
covers the whole single-model fleet). Match order is first-match in the
registry's deterministic (file-name) order; the owner controls precedence by
file order.

### `calibration`

| Field | Type | Meaning |
| --- | --- | --- |
| `review_tendency` | string *(optional)* | The standing review-tendency note (e.g. an over-approval signature), as data. |
| `review_dev_record` | string *(optional)* | The deviation record a P2 gate checks against (pi-modulator's `ownRecord(over-pass)` analogue). |

Calibration is **first-class data**, not prose modulation: P1 never renders it
into a prompt. A P2 gate interpolates it into a refusal message, or a human
reads it during calibration.

### `sections`

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | Stable identity; the render report names dropped sections by id. |
| `roles` | string array *(optional)* | Roles this section applies to. **Empty ⇒ every role the profile matched.** |
| `max_tokens` | integer *(optional)* | Per-section token ceiling. `None` ⇒ the render-level cap bounds it alone. |
| `text` | string | The section body, rendered verbatim in P1 (`{{var}}` interpolation is a P2 concern). |

Sections are **atomic**: the renderer includes a section whole or drops it
whole, never truncating mid-text (a half-injected policy is worse than none).
The rendered block never exceeds the render-level cap
(`DEFAULT_SECTION_TOKEN_CAP`, 350 — pi-modulator's `composition.max_turn0_tokens`
discipline).

### `gates` (P2, declared now, enforced never in P1)

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | Stable identity within the profile. |
| `kind` | string | The P2 gate kind (`escalate_demoted_finding`, `verify_runtime_claim`, …). P1 does not validate the vocabulary. |
| `params` | object *(optional)* | Gate parameters, carried verbatim for P2. The one deliberately lenient field: gate params are P2's schema, and P1 must not guess it — but a gate is still pinned by the profile's SHA-256, so it cannot change under P1. |

### `provenance`

| Field | Type | Meaning |
| --- | --- | --- |
| `source` | string | Human-readable origin (author + why). |
| `authored` | string *(optional)* | ISO-8601 date, informational. |
| `references` | string array *(optional)* | Upstream research / records (plan files, reports). Informational; never executed. |

## Pinning (`lock.toml`)

`lock.toml` is a file-integrity manifest:

```toml
[profiles]
"<profile-file>.json" = "<sha256 hex of the file's bytes>"
```

The loader reads each `profiles/*.json`, hashes its bytes, and **refuses to
parse it unless the hash matches the pin recorded for that file name**. An
unpinned file is a hard failure — never a trust-by-omission — and a pin
mismatch is a hard failure. Only after a file's bytes are proven to be the
pinned bytes is it deserialized, so every profile the registry hands out is
byte-identical to what a human pinned.

To re-pin after a deliberate edit:

```sh
sha256sum modulation/profiles/<file>.json   # then update lock.toml in the same commit
```

A profile-id collision (two files declaring the same `profile_id`) is a hard
failure; so is an empty `profiles/` directory (an empty registry is a failure,
not a dark launch).

## Registry knob (`config/repos.toml`)

The `[repos.modulation]` sub-table (a sub-table of a `[[repos]]` entry, like
`[repos.models]`) turns the mechanism on for that repo. It ships **dark**:

```toml
[repos.modulation]
enabled = true          # default false — the table alone is dark
shadow = true           # default true — resolve + record, inject nothing
profile_dir = "modulation"   # required; relative to the repo's checkout
```

- `enabled = false` (or no table) ⇒ no profile resolution, byte-identical
  launches (today's behavior).
- `enabled = true, shadow = true` ⇒ the orchestrator resolves the matched
  profile and records it as a `ModulationResolved` event in the task event log
  and **injects nothing** — measurable before any launch changes.
- `shadow = false` ⇒ **no effect until P2**: the knob is inert in P1 (the
  resolver never reads it), so a run still records and injects nothing. Live
  injection is a P2+ behavior gated on P3/P4 evidence.

`profile_dir` is the only required key: a modulation table without a tree to
load is a typo, not a default. A relative path resolves against the repo's
`checkout`.
