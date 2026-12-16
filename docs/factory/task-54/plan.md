<!-- factory task 54 · plan-hash 5aee0ae743e2a85dbf685992f46a3bf0738bc040e5ba75fb38592915c3a83a28 · tier Tier3 -->

# Pin model, instructions-sha, and rubric version on every judge score

## Plan

# G6 — Pin instrument identity on every judge score

Closes gap G6 (`research/ai-evals-course-gap-report-2026-12-14.md` §M5-item-5 + gap table: "Add `model`, `instructions_sha`, `rubric_version` columns to judge + eval reports; refuse cross-version trend claims"). Three committed judge reports already exist under three different regimes (all-`borderline` laya-era → all-blank openjev 507s → typed scores) with nothing recording which model or instrument text produced them — the silent instrument change the gap warns about already happened.

## Context (verified in repo)

- `scripts/judge_openjev.py`: `TSV_COLUMNS = [task_id, repo, tier, state, quality, plan_accuracy, regression_risk, verdict, rationale]` (+ `rank_score` appended only with `--post-hoc`). Instrument = `RUBRIC_INSTRUCTIONS` (sent as `state.server_instructions`) + `QUESTIONS` (four typed questions with ordinal criteria lists, sent as `questions`). Model resolved from `OPENJEV_MODEL`/`DEFAULT_MODEL` and gated against the `/models` listing before any request. Row assembly is inline in `main()` — no offline seam for tests.
- `scripts/run_eval.py` cases mode: one stdout line per case (`cases: PASS|FAIL|SKIP <cid> — kind=… band=… [lo,hi) score=…`, optional ` <- JUDGE DRIFT` marker). Instrument = `SERVER_INSTRUCTIONS` + `PROBE_INSTRUCTIONS` + `BANDS`/`KIND_EXPECT` tables. Already imports `resolve_api_key` from `judge_openjev` — the natural home for the shared sha helper.
- **No mechanical consumers of the judge TSV exist** (grep-verified repo-wide; only `docs/m5-exit-runs.md`, `docs/onboarding/discordmod.md` mention `judge-report-*.tsv` in prose). The unmerged task-50 (G4) branch touches neither file and does not parse judge TSVs (verified against its Trilium handoff patch) — no merge interaction expected.
- Discipline precedent to follow: dated in-code notes — `run_eval.py` "Calibrated 2026-12-08 … retuning is deliberate, never silently" and the "FIXED … never reword casually: it is part of the instrument" comments, which the gap report explicitly credits.
- Test convention (per `scripts/test_check_pr_policy.py` and the task-50 handoff in Trilium `notes/factory/handoffs`): stdlib unittest only, no pytest, run with plain `python3` from the checkout. `make test` is Rust-only; these python tests are standalone.
- `config/repos.toml` factory entry protects `scripts/**` → tier3; the PR body must carry the `Protected paths: scripts/**` marker (`check_pr_policy.py` MARKER contract) or policy-recheck fails.

## Design

### 1. `scripts/judge_openjev.py`

- `import hashlib`.
- New shared helper:
  ```python
  def instrument_sha(*parts):
      """sha256 over the canonical JSON of the instrument parts.
      Derived from the instrument text itself — never stored — so a silent
      reword can never keep the sha. run_eval.py reuses it."""
      blob = json.dumps(list(parts), sort_keys=True, ensure_ascii=False,
                        separators=(",", ":"))
      return hashlib.sha256(blob.encode("utf-8")).hexdigest()
  ```
- New constants under the existing FIXED-instruction comment, with a **dated instrument-history block** (the bump register):
  ```python
  # Instrument versioning (gap G6): every score pins model + instrument sha +
  # this version. Bump DELIBERATELY: any edit to RUBRIC_INSTRUCTIONS, QUESTIONS,
  # or the criteria lists is an instrument change — bump RUBRIC_VERSION and add
  # a dated line below. Never bump silently: scores from different versions are
  # different measurements and are never compared (docs/usage-examples.md §9).
  #   v1-2026-12-16  first pinned version (G6). Reports before this date
  #                 (2026-12-03 laya-era, 2026-12-08 openjev) predate pinning
  #                 and carry no instrument identity.
  RUBRIC_VERSION = "v1-2026-12-16"
  INSTRUCTIONS_SHA = instrument_sha(RUBRIC_INSTRUCTIONS, QUESTIONS)
  ```
  The sha is **computed at import**, never hardcoded — it cannot drift from the text it hashes.
- `TSV_COLUMNS` becomes `[task_id, repo, tier, state, model, instructions_sha, rubric_version, quality, plan_accuracy, regression_risk, verdict, rationale]` — instrument identity sits between record identity and the scores it pins; `rank_score` stays appended last by `main()` under `--post-hoc`.
- Extract row assembly out of `main()` into a testable seam (no behavior change):
  ```python
  def tsv_row(record, score, columns, model, post_hoc=False, weights=(1.0, 1.0, 1.0)):
      row = {"task_id": ..., "repo": ..., "tier": ..., "state": ...,
             "model": model, "instructions_sha": INSTRUCTIONS_SHA,
             "rubric_version": RUBRIC_VERSION}
      row.update(score)
      if post_hoc:
          row["rank_score"] = rank_score(row, weights)
      return "\t".join(tsv_cell(row[c]) for c in columns)
  ```
  The fail-soft path (endpoint died mid-run) keeps its empty-score dict — instrument columns still pin on failed rows: a blank score is a measurement of *this* instrument too.
- Extend the two stderr lines so `make judge` output is self-pinning before anyone opens the file: startup `judge: decision model %s up at %s (rubric %s, instructions_sha %s)` and final `judge: %d task(s) rubric %s -> %s`.
- Update the module docstring: TSV layout + the pin/bump rule.

### 2. `scripts/run_eval.py`

- `from judge_openjev import resolve_api_key, instrument_sha`.
- Same pattern under the existing FIXED-instruction comments: dated history block (bump rule covers `SERVER_INSTRUCTIONS`, `PROBE_INSTRUCTIONS`, **and** `BANDS`/`KIND_EXPECT` — the bands are the rubric's decision boundary; retuning stays "deliberate, never silently"), then `RUBRIC_VERSION = "v1-2026-12-16"` and `INSTRUCTIONS_SHA = instrument_sha(SERVER_INSTRUCTIONS, PROBE_INSTRUCTIONS)`. Symmetric constant names, module-qualified — different instruments, different versions, each with its own register.
- `run_cases`: after the "decision model up" gate line, print one instrument header line: `cases: instrument model=%s instructions_sha=%s rubric_version=%s`. Append ` model=%s instructions_sha=%s rubric_version=%s` to **every case-attributed line** (PASS, band-FAIL, request-FAIL, SKIP), keeping the ` <- JUDGE DRIFT` marker last. The JSONL parse-error line (identifies a file line, not a case, attributes no score) stays unpinned. Full 64-hex sha everywhere — no prefixes, no partial pins that invite the confusion this closes. A grepped line from the weekly `factory-eval` log is therefore self-pinning months later.
- Update the module docstring cases paragraph.

### 3. New `scripts/test_instrument_pinning.py` (stdlib unittest, plain python3)

No tests exist for these two scripts today; this is the contract pin, following `test_check_pr_policy.py` conventions:

- `instrument_sha`: deterministic; text-sensitive; dict-key-order-insensitive (sort_keys); list-order-sensitive.
- judge: `INSTRUCTIONS_SHA` equals a fresh computation over `(RUBRIC_INSTRUCTIONS, QUESTIONS)` (derived, not hardcoded); mutating ONE criterion string changes the sha (the anti-silent-drift guard); `RUBRIC_VERSION` matches `^v\d+-\d{4}-\d{2}-\d{2}$`; `TSV_COLUMNS` order pinned exactly; `tsv_row` places model/sha/version at the declared positions, pins fail-soft (empty-score) rows, and appends `rank_score` last with `post_hoc=True`.
- eval: `INSTRUCTIONS_SHA` derived and different from the judge's; version format; `run_cases` driven with fake `http_get_json`/`http_post_json`/`resolve_api_key` (monkeypatched module attributes, restored in tearDown) over a temp cases file → instrument header printed, and every case line carries the three pins — verified for an in-band PASS **and** an out-of-band FAIL (drift marker still last).

~10 tests, all offline, no network.

### 4. Consumers / docs

- `docs/usage-examples.md` §9 (eval and judging): document the pinned columns/fields and the **cross-version rule** — scores from different `model` / `instructions_sha` / `rubric_version` are different measurements; never trend or diff across a pin change, re-judge instead. This is the mechanical-free enforcement of "refuse cross-version trend claims": the pin travels with every score, and the rule is where scores are read.
- `docs/onboarding/discordmod.md` judge paragraph (~line 208): one sentence — reports pin model/instructions_sha/rubric_version; cross-pin comparisons are invalid.
- Per AGENTS.md: run `make sync-trilium` after the doc changes (best-effort from the task container; Trilium egress is allowlisted).
- **Not touched**: historical docs (`docs/m5-exit-runs.md` describes past runs — left as history; the pre-pinning era is recorded in the version-history comments instead), `eval/cases.jsonl`, bands, Makefile/compose.yaml (format-agnostic consumers), `floorplan/descriptions/eval.json` (already stale — still describes `judge_laya.py`; floorplan process owns it).

```mermaid
flowchart LR
  A[instrument text<br/>RUBRIC_INSTRUCTIONS + QUESTIONS<br/>SERVER_INSTRUCTIONS + PROBE_INSTRUCTIONS] -->|sha256 at import| B[INSTRUCTIONS_SHA]
  A -->|deliberate edit + dated line| C[RUBRIC_VERSION bump]
  B --> D[judge TSV columns]
  C --> D
  M[model id] --> D
  B --> E[cases log lines + header]
  C --> E
  M --> E
```

## Assumptions (recorded for the approval gate)

1. **Sha coverage**: `instructions_sha` hashes the full instruction payload sent to the endpoint (judge: `RUBRIC_INSTRUCTIONS` + `QUESTIONS` incl. criteria; eval: `SERVER_INSTRUCTIONS` + `PROBE_INSTRUCTIONS`), not just the server-instructions string. A narrower hash would leave criteria/question edits invisible — exactly the silent drift G6 exists to catch. The task's parenthetical ("hash of the fixed rubric/server instructions") is subsumed: those strings are included.
2. Score-mapping *code* (`score_to_010`, band arithmetic) stays git-versioned; the sha covers instrument text, the version string is the human-facing identity that band/criteria retunes bump by the dated-note rule.
3. Column position (after `state`) and the log-line pin format are free choices — grep-verified no mechanical consumer exists.
4. "Refuse cross-version trend claims" ships as per-score pinning + the documented rule; there is no comparison tool in the repo to guard mechanically (error_analysis.py on the task-50 branch does not read judge reports).
5. Both instruments start at `v1-2026-12-16` independently (dated format `v<N>-<YYYY-MM-DD>`; the regex test enforces the format on every future bump).

## Test strategy & verification evidence

1. `python3 scripts/test_instrument_pinning.py` → `Ran N tests … OK` (the contract pin; covers the TSV header/row shape, sha derivation + drift sensitivity, eval line pinning via fakes).
2. `python3 scripts/test_check_pr_policy.py` → still OK (protected judge untouched; regression check).
3. `python3 scripts/run_eval.py fixtures` and `… env` → identical behavior to before (those modes are untouched; docker-probe SKIP inside the sandbox is pre-existing).
4. `python3 scripts/judge_openjev.py --help` parses; paste one synthesized `tsv_row` header+row (via the test or a one-liner) into the PR body as the shape sample.
5. End-to-end `make judge` / live cases mode need the LAN endpoint (192.168.0.126:8088) — likely unreachable from the task sandbox (fail-soft gate exits 2 before writing); the unit tests + sample-row paste are the offline evidence, and the limit is stated plainly. If the endpoint is reachable, run `make judge ARGS=eval/laya-x.jsonl` and check the committed-style report header carries the three columns.
6. PR body declares `Protected paths: scripts/**` (tier3, full scrutiny).

## Scope

- `scripts/judge_openjev.py` (protected)
- `scripts/run_eval.py` (protected)
- `scripts/test_instrument_pinning.py` (new, protected)
- `docs/usage-examples.md`
- `docs/onboarding/discordmod.md`

Trilium applied: task-50 (G4) handoff in `notes/factory/handoffs` (stdlib-unittest/plain-python3 convention, dated band-note discipline, scope-isolation check that sibling gap work does not touch these files); `omp-memory` gates list and AGENTS.md doc+sync-trilium rule.

## Scope

- `scripts/judge_openjev.py`
- `scripts/run_eval.py`
- `scripts/test_instrument_pinning.py`
- `docs/usage-examples.md`
- `docs/onboarding/discordmod.md`

## Protected paths declared

- `scripts/**`

## Acceptance criteria

- Judge TSV header is exactly task_id, repo, tier, state, model, instructions_sha, rubric_version, quality, plan_accuracy, regression_risk, verdict, rationale (rank_score appended last only with --post-hoc); every row — including fail-soft rows — carries the model id, the 64-hex instructions_sha, and the rubric version.
- instructions_sha is computed from the instrument text at import time (no hardcoded sha constant) in both scripts: editing RUBRIC_INSTRUCTIONS/QUESTIONS (judge) or SERVER_INSTRUCTIONS/PROBE_INSTRUCTIONS (eval) changes it; pinned by tests.
- run_eval cases mode prints one instrument header line per run and every case-attributed line (PASS/FAIL/SKIP) carries model=, instructions_sha=, rubric_version=, with the JUDGE DRIFT marker still last on drift FAILs.
- Both scripts carry a dated instrument-history comment register next to RUBRIC_VERSION; versions match v<N>-<YYYY-MM-DD> (v1-2026-12-16 initial); the bump rule (instrument text or bands change ⇒ version bump + dated line) is documented in the comments and in docs.
- python3 scripts/test_instrument_pinning.py passes (stdlib unittest, no pytest, no network); scripts/test_check_pr_policy.py still passes; run_eval fixtures and env modes behave identically to before the change.
- docs/usage-examples.md §9 and docs/onboarding/discordmod.md document the pinned fields and the rule that scores across different model/instructions_sha/rubric_version are never compared; make sync-trilium run after the doc edits.
- PR body declares 'Protected paths: scripts/**' so policy-recheck passes on the tier3 change.

## Scope extension (approved drift)

- `pr-assets/instrument-pinning/instrument-pinning.svg`

