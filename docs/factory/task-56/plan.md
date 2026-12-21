<!-- factory task 56 · plan-hash 3e7a2bbfdb34c54e8536cf0d2b0afa5ab1578935ab5de643b2b70434c5b28e35 · tier Tier3 -->

# Add repeat scoring, stability stats, and McNemar compare to eval scans

## Plan

# G7 — Repeat scoring and stability statistics for the eval scans

Closes G7 from `research/ai-evals-course-gap-report-2026-12-14.md:258`: single-run scoring everywhere; the course (M1/M3) prescribes 3–5 repeats, pass^k-style stability, and McNemar for before/after claims.

## Context (current state, verified)

- `run_eval.py cases` (`scripts/run_eval.py:166-228`) sends ONE `/systemone` request per case, prints `cases: PASS|FAIL|SKIP <id> — … score=…`, exits 1 on any out-of-band case, 2 on endpoint death (the `/models` gate runs first). No report file is written; nothing persists for later comparison. Bands (`BANDS`, `KIND_EXPECT`, `run_eval.py:89-110`) and the fixed instrument text (`SERVER_INSTRUCTIONS`, `PROBE_INSTRUCTIONS`) are calibrated and marked "never reword casually".
- `judge_openjev.py` (`scripts/judge_openjev.py`) sends ONE request per record (`evaluate_record`, :353-367), writes one TSV row per record (`TSV_COLUMNS`, :135-139) to stdout + `eval/judge-report-<utcstamp>.tsv`, fail-soft per call. No stability information.
- Repo constraints that bind the design:
  - `scripts/**` is a protected path (factory entry, `config/repos.toml:127`) ⇒ tier3; PR body needs the `Protected paths:` marker (m5-next handoff non-negotiable #3, Trilium `notes/factory/handoffs/m5-next-2026-12-03.md`).
  - Runtime artifacts must be gitignored — the self-driver dirty-check counts untracked files (handoff #4; `.gitignore:22` already ignores `eval/judge-report-*.tsv`).
  - Both scripts are stdlib-only (host rule: nothing installs; they run as one-shot `python3` in the runner image via `make eval`/`make judge` and the compose `factory-eval` weekly loop, `compose.yaml`). Tests follow the stdlib-unittest, hermetic, no-network convention of `scripts/test_check_pr_policy.py`.
  - No programmatic consumer of either output: grep across `crates/`, `Makefile`, `compose.yaml`, docs finds humans reading the TSV ("informational", `docs/onboarding/discordmod.md:208`) and exit-code/marker grepping of the scan. TSV changes can be additive.

## Design

```mermaid
flowchart LR
  C[eval/cases.jsonl] --> R["run_eval.py cases --repeats N (default 3)"]
  R -->|N requests per case| J[(OpenJev /systemone)]
  R --> L["per-case lines: scores, flip rate, stable/UNSTABLE"]
  R --> P["eval/cases-report-STAMP.json (gitignored)"]
  P --> M["run_eval.py compare BEFORE.json AFTER.json"]
  M --> MC["exact McNemar on flipped pairs"]
  D[laya export] --> JJ["judge_openjev.py --repeats N"]
  JJ --> T["TSV: existing 9 cols + repeats, verdict_flips, 3 score-span cols"]
  JJ --> S["eval/judge-report-STAMP.json per-run detail (gitignored)"]
```

### 1. New shared module `scripts/eval_stats.py` (stdlib-only, ~60 lines)

- `flip_rate(verdicts)` -> `float | None`: `1 - max(count(v) for v in set(verdicts)) / len(verdicts)`. All runs agree (any value) ⇒ `0.0` = stable (pass^k: all-runs-agree); empty input ⇒ `None`.
- `mcnemar_exact(b, c)` -> `float`: exact two-sided p = `2 * P(X >= max(b,c))`, `X ~ Binomial(b+c, 0.5)`, via `math.comb`, capped at 1.0; `(0, 0)` ⇒ 1.0. No scipy — both scripts are stdlib-only by construction.
- `repeat_count(spec)` -> int: argparse validator for `--repeats` (int, 1..10; help text: "3-5 is the measurement band").

Imported by both scripts through the same mechanism as the existing `from judge_openjev import resolve_api_key` (`run_eval.py:64`): `sys.path[0]` is `scripts/` when run as a script. Test files must insert the scripts dir into `sys.path` before `importlib` exec of the modules (same discovery shape as `test_check_pr_policy.py:_load_judge`).

### 2. `run_eval.py cases` — repeats, flip rate, stability, persisted report

- New `--repeats N` flag (default 3; applies to `cases` and `all`).
- Per case: N sequential `/systemone` calls, each producing `{score, in_band}`. On request error: record `{error}`, stop this case's remaining repeats (today one failed request already FAILs the case; a dead endpoint should not burn N timeouts), case FAILs.
- **Case gate — unchanged semantics**: FAIL if ANY run is out-of-band or errored, else PASS. The band threshold is applied per run exactly as today; repeats only add measurement, no new aggregation rule (a majority-vote gate would BE a new threshold — rejected). A stable all-in-band case behaves identically to a single-run scan; the canary can never be weakened.
- Per-case output line keeps the `cases: PASS|FAIL|SKIP <id>` prefix (grep-ability preserved) and adds `scores=0.768,0.770,0.765 flip=0.00 stable` (or `flip=0.33 UNSTABLE`); the `<- JUDGE DRIFT` arrow stays on out-of-band cases. SKIP (unknown kind), malformed-JSONL FAIL, invalid-band FAIL, and the `/models` exit-2 gate are untouched.
- Closing summary line: suite stability + mean flip rate + **per-kind flip rates** (the gap report's G7 wording: "report flip rate per kind").
- After the loop (including when cases failed — that is exactly when comparison matters), write `eval/cases-report-<UTCstamp>.json`, stamp format mirroring `judge_openjev.py`'s (`%Y%m%dT%H%M%SZ`), with `os.makedirs` as the judge does. Schema 1:
  ```json
  {"schema": 1, "generated_at": "...Z", "model": "...", "base_url": "...",
   "repeats": 3, "cases_path": "eval/cases.jsonl",
   "cases": [{"id": "...", "kind": "...", "band": "high", "status": "pass|fail|skip",
              "runs": [{"score": 0.76, "in_band": true} | {"error": "..."}],
              "flip_rate": 0.0, "stable": true}],
   "summary": {"cases": 10, "failed": 0, "skipped": 0, "stable": 10,
               "mean_flip_rate": 0.0, "flip_rate_by_kind": {"VERIFY:FAIL": 0.0}}}
  ```
  `model` + `base_url` ride along for free provenance (cross-report comparability is G6 territory; this just makes the data available). Not written on endpoint-death exit 2. No pruning (KB-sized files, weekly cadence).

### 3. `run_eval.py compare` — McNemar before/after (replaces raw-pass-count claims)

- New mode: `run_eval.py compare BEFORE.json AFTER.json` (mode positional gains `compare`; `compare_files` nargs positional validated per mode; wrong arg count ⇒ usage error exit 2). `all` unchanged.
- Load both reports; missing file, malformed JSON, or `schema != 1` ⇒ clear error, exit 2. Duplicate case ids within a report ⇒ exit 2 (pairing ambiguity).
- Model or `base_url` mismatch between reports ⇒ loud stderr warning ("cross-model/cross-endpoint comparison is not provable"), comparison continues — informational tool, never gates.
- Pair cases by `id`; only `pass`/`fail` statuses pair (`skip` and one-sided cases are printed as unpaired and excluded).
- Output: per discordant pair `compare: <id> fail->pass (improved)` / `pass->fail (regressed)`; then `b` (fail→pass) / `c` (pass→fail) counts, exact two-sided p from `mcnemar_exact(b, c)`, raw pass counts on each side as context, and an interpretation line: `p < 0.05` ⇒ "significant change (improved/regressed)", else "no significant change — raw count differences are within noise". Exit 0 on success (informational; the task adds measurement, not gates).

### 4. `judge_openjev.py` — repeats, flip/stability columns, sidecar JSON

- New `--repeats N` (default 3, same validator).
- Per record: N `evaluate_record` calls. Each failure warns to stderr (today's fail-soft, unchanged) and the loop continues. Row score/verdict/rationale values = the FIRST successful run; all-failed ⇒ today's blank row + `[judge request failed]` rationale note, preserved exactly.
- `verdict_flips` = `flip_rate` over successful runs' verdict strings; a malformed/blank verdict counts as its own category (instability, not silence); zero successful runs ⇒ blank column.
- Score stability as per-field spans: `quality_span`, `plan_accuracy_span`, `regression_risk_span` = `min-max` (`%g`) over successful runs, blank when no successful run.
- TSV: existing 9 columns keep position and meaning (additive change; one row per record preserved). Appended columns: `repeats`, `verdict_flips`, `quality_span`, `plan_accuracy_span`, `regression_risk_span`.
- Sidecar `eval/judge-report-<stamp>.json` (schema 1): model, base_url, repeats, dataset path, per record per-run detail (scores, verdict, error) + flips/stable — the material any future before/after judge analysis needs.
- stderr summary line gains: `N task(s) -> report; K verdict-unstable, mean flip X.XX; F failed run(s)`.

### 5. `.gitignore`

Add `eval/cases-report-*.json` and `eval/judge-report-*.json` next to the existing `eval/judge-report-*.tsv` (line 22) — same standing: regenerated runtime artifacts must never dirty the tree the self-driver dirty-check reads.

### Deliberately untouched

`Makefile`, `compose.yaml`, `.github/**`, `config/repos.toml`, `docs/specs/**`, `docs/drills.md`, the gap report itself. The weekly `factory-eval` loop picks up repeats through the script default (3); cadence, markers, and exit-code handling are unchanged. No CI wiring for the new tests — factory `required_checks` stays `["policy-recheck"]` ("per-check gates as they are"); the tests run manually by whoever changes the scripts.

## Test strategy

New `scripts/test_run_eval.py` and `scripts/test_judge_openjev.py` — stdlib `unittest`, hermetic (no network; `http_get_json`/`http_post_json`/`evaluate_record` monkeypatched at module level), runnable as `python3 scripts/test_run_eval.py` exactly like `test_check_pr_policy.py`:

- **eval_stats vectors**: `flip_rate`: all-agree ⇒ 0.0; 2-of-3 ⇒ 1/3; all-disagree ⇒ minority fraction; empty ⇒ None. `mcnemar_exact`: (0,0) ⇒ 1.0; (3,0) ⇒ 0.25; (2,2) ⇒ 0.75; (6,0) ⇒ 0.03125 (hand-computable exact binomials — these pin the implementation).
- **run_cases** (tmp cases file + patched HTTP): `--repeats 3` ⇒ 3 posts per case; all-in-band ⇒ PASS/exit 0; ANY run out-of-band ⇒ FAIL/exit 1 with flip + UNSTABLE in the line; error run stops that case's repeats and FAILs; SKIP/malformed/invalid-band paths unchanged; `/models` failure ⇒ exit 2 with no report written; report JSON schema/contents (runs, flip_rate, stable, summary incl. per-kind).
- **run_compare**: paired b/c counts + exact p in output; unpaired + skip statuses excluded; missing/malformed/schema-mismatched/duplicate-id reports ⇒ exit 2; model mismatch ⇒ warning + exit 0.
- **judge**: stable vs flipping verdicts ⇒ `verdict_flips` values; first-success row selection; all-fail ⇒ blank row + note (fail-soft preserved); header order + one row per record; sidecar JSON per-run detail; `--post-hoc` rank_score unchanged under repeats; `--repeats` validation (0, 11 ⇒ exit 2).

## Verification evidence plan

1. Both suites green — outputs pasted in the PR body.
2. **Instrument-invariance proof**: `git diff` shows ZERO changes to `SERVER_INSTRUCTIONS`, `PROBE_INSTRUCTIONS`, `BANDS`, `KIND_EXPECT`, `RUBRIC_INSTRUCTIONS`, `QUALITY/PLAN/RISK/VERDICT_CRITERIA`, `QUESTIONS`, `SCORE_FIELDS` — the "measurement, not new thresholds" claim made checkable.
3. Synthetic before/after reports (generated in /tmp by the test harness, never committed) through `run_eval.py compare` ⇒ McNemar numbers match hand computation (b=2,c=0 ⇒ p=0.50; b=6,c=0 ⇒ p=0.03125).
4. `git status --porcelain` after running cases + judge ⇒ clean (both new artifact patterns gitignored).
5. Live-endpoint runs (`make eval`, `make judge` in the runner container) are best-effort host-side evidence — 192.168.0.126:8088 is LAN-only; the hermetic suite is the required evidence.

## Assumptions (approval-gate review points)

1. Default repeats = 3 (inside the task's 3–5 band, cheapest); `--repeats` accepts 1–10, help recommends 3–5.
2. Gate with repeats: any run out-of-band (or errored) ⇒ case FAIL — today's per-run threshold applied N times; canary never weakened; flip-rate output enables triage of boundary flapping. Rejected alternative: majority-vote FAIL (a new aggregation rule = a new threshold).
3. McNemar lives in `run_eval.py compare` over cases-scan JSON reports (binary in-band verdict, paired by case id) — the task's "flipped cases / instead of raw pass counts" describes exactly this before/after judge-behavior comparison. The judge gets flip-rate/stability reporting + per-run JSON but no compare mode (judge before/after replay belongs to G3's replay scorer, out of scope).
4. TSV schema change is additive-only (columns appended); verified no programmatic consumer exists.
5. Exact two-sided binomial McNemar via `math.comb`; no scipy — scripts stay stdlib-only (host rule: nothing installs).
6. No CI/Makefile gate for the new Python tests; factory `required_checks` unchanged.
7. Reports are never pruned (KB-sized, weekly); operator cleans up.
8. `protected_path_decls` comes from the factory registry in `config/repos.toml` (`scripts/**`), since the spawn message carried no explicit list — conservative declaration.

## Scope

- `scripts/run_eval.py`
- `scripts/judge_openjev.py`
- `scripts/eval_stats.py`
- `scripts/test_run_eval.py`
- `scripts/test_judge_openjev.py`
- `.gitignore`

## Protected paths declared

- `scripts/**`

## Acceptance criteria

- python3 scripts/test_run_eval.py and python3 scripts/test_judge_openjev.py pass (stdlib unittest, hermetic, no network)
- run_eval.py cases --repeats N (default 3, accepted 1-10) sends N /systemone requests per case; every case line keeps the 'cases: PASS|FAIL|SKIP <id>' prefix and adds per-run scores, flip rate, stable/UNSTABLE; closing summary reports suite stability and per-kind flip rates
- Gate unchanged: a case with all runs in-band PASSes (exit 0); a case with any run out-of-band or errored FAILs (exit 1); SKIP/malformed/invalid-band handling and the /models exit-2 gate behave exactly as before; BANDS/KIND_EXPECT/SERVER_INSTRUCTIONS/PROBE_INSTRUCTIONS and the judge's RUBRIC_INSTRUCTIONS/QUESTIONS/criteria/SCORE_FIELDS are byte-identical (zero-diff proven)
- Each cases scan writes eval/cases-report-<utcstamp>.json (schema 1: model, base_url, repeats, per-case runs with score/in_band/error, flip_rate, stable, summary with flip_rate_by_kind); both new artifact patterns are gitignored so git status --porcelain stays clean after a scan
- run_eval.py compare BEFORE.json AFTER.json pairs cases by id, prints discordant pairs (fail->pass / pass->fail), exact two-sided McNemar p, and an interpretation line; exit 0 on valid input; exit 2 on missing/malformed/schema-mismatched/duplicate-id reports; model or base_url mismatch prints a warning but does not fail
- mcnemar_exact matches hand-computed exact binomial values pinned by tests: (b=0,c=0)->1.0, (3,0)->0.25, (2,2)->0.75, (6,0)->0.03125
- judge_openjev.py --repeats N: TSV keeps exactly one row per record with the existing 9 columns unchanged (first successful run's values) plus appended repeats, verdict_flips, quality_span, plan_accuracy_span, regression_risk_span columns; sidecar eval/judge-report-<stamp>.json carries per-run detail; stderr summary reports unstable records and failed runs; --post-hoc rank_score behavior unchanged; all-runs-fail keeps today's blank row + rationale note
- Stability semantics pinned by tests: all-N-agree => flip_rate 0.0 / stable; k!=N agreement => flip_rate = 1 - max_count/N
- Makefile, compose.yaml, .github/**, config/repos.toml, docs/specs/** untouched — weekly factory-eval cadence, markers, and all per-check gates unchanged (repeats ride the script default)

