<!-- factory task 60 · plan-hash 1239260477eab9a643d9ebb454c657d22059237d71bbc2ea39f3d221a6518b01 · tier Tier3 -->

# Schedule sampled production-traffic judging in the factory-eval loop

## Plan

# Plan — G9: sampled production-traffic judging tranche

## Context

- Gap G9 (`research/ai-evals-course-gap-report-2026-12-14.md:196-200,260`): the OpenJev judge is operator-run over an export; the scheduled weekly scan (compose.yaml:132-168 `factory-eval` → `make eval` → `scripts/run_eval.py all`) re-scores 10 fixed drift cases (`eval/cases.jsonl`), not live tasks. No 1-10% sampling, no failure-rate tracking over time. Course anchor M6: 'sample 1-10% of traffic for judges, human reads flagged + random'.
- Existing machinery to reuse (evidence):
  - `factory export laya --out <f>.jsonl` (crates/factory-cli/src/main.rs:1092-1256): one scrubbed JSONL record per task (events/findings/verdicts/escalations/outcome_regressions). Scrub inventory resolves `/opt/factory/config/repos.toml` baked into the image (Dockerfile:19-21), so the name-keyed scrub is armed in any container.
  - `scripts/judge_openjev.py`: the FIXED instrument (RUBRIC_INSTRUCTIONS + 4 typed QUESTIONS + build_digest; 'never reword casually' at :67). Writes `eval/judge-report-<utcstamp>.tsv` (:449-452). Fail-soft: exit 2 before any /systemone request when the endpoint is unreachable (:431-443); a single failed call blanks that row and continues (:459-465).
  - compose `factory-eval` loop pattern: `set +e` + loud `FACTORY-EVAL FAIL` marker + keep looping (:140-168); nested `docker run` into `factory-runner-rust:local` with path-identical repo mount + `OPENJEV_*` passthrough.
  - Artifact policy: runtime eval artifacts are gitignored so the self-driver dirty-check never sees them (.gitignore:16-22).
  - A5 standing-capacity precedent (plans/cybernetic-factory-management.md:137,334; plans/m5-plan-2026-12-02.md:175-177): scheduled eval rides the compose `factory-eval` service; the tranche joins that loop instead of inventing a new scheduler.
- Trilium/memory check: `notes/` book's factory tree holds milestone handoffs (m3-m6) only — no prior G9 contract or handoff; no conflicting omp-memory decisions. The repo docs + gap report are the contract source.

## Design (decisions, with rejected alternatives)

1. **One new script, `scripts/prod_tranche.py`** (stdlib-only, like run_eval.py/judge_openjev.py; `scripts/test_check_pr_policy.py` is the stdlib-unittest precedent). Flow: read export → sample → run `judge_openjev.py` as a SUBPROCESS over the sample → write dated report + append-only summary. The judge is run, never reimplemented (task requirement + instrument discipline: one code path for manual and scheduled judging). Imports `judge_openjev.read_records` (run_eval.py:64 already imports that module; `scripts/__pycache__/` is gitignored).
2. **Cadence: the existing weekly `factory-eval` loop**, tranche step after the drift scan. 'Reuse the compose factory-eval pattern' = one service, one sleep, scan-then-tranche. Rejected: a separate `factory-tranche` service (duplicates loop boilerplate + a second sleep to keep in sync); an independent cadence knob (not asked; the loop's weekly sleep is the documented schedule).
3. **Population = every task in the export** (no state filter, no time window). Faithful to 'sample a fraction of the exported laya tasks'; the judge already grades any state (the 2026-12-08 report contains a `Received` row); the report's `state` column lets operators slice; because the corpus is monotonic, older tasks re-enter samples over time — that doubles as run-to-run stability data (the G7 concern, incidentally covered). Rejected: 7-day creation window (needs envelope-timestamp parsing; misses late-arriving outcome labels — the 7-day post-merge watch, docs/usage-examples.md:197); 'unjudged-only' state file (stateful, fragile, lost on fresh clone).
4. **Sample size `k = max(1, ceil(fraction * N))`; default fraction 0.05** — midpoint of the course's 1-10% band (M6). The judge is a local decision model (~33ms-0.5s/call, Poop Factory v0 Spec.md:171), so endpoint load is not the constraint; report readability is — at factory volume 5% keeps weekly tranche rows in the single digits to low dozens. Floor 1 guarantees signal at tiny N (today: 10 tasks → 1 record/week). Configurable: `--fraction` flag, then env `FACTORY_EVAL_SAMPLE_FRACTION`, else 0.05. Values outside [0.01, 0.10] warn on stderr but are respected (configurable means configurable; the band is guidance). Invalid (≤0 or >1) → exit 2. Rejected: clamping to the band (hides operator intent).
5. **Seeded sampling**: `random.Random('prod-tranche:<YYYYMMDD>:<fraction>')`, sample sorted by `task_id`. Same-day re-runs reproduce the sample (audit/debug); different days differ. Rejected: unseeded (non-reproducible) — the repo's frozen-SHA/fixed-instrument discipline favors reproducibility.
6. **Reports** (runtime artifacts, gitignored, same standing as judge reports):
   - `eval/prod-report-<stamp>.tsv` — the judge's per-task rows for the tranche, via a new `--report` flag on judge_openjev.py (OUTPUT PATH ONLY; QUESTIONS/RUBRIC_INSTRUCTIONS/build_digest/parse_answers untouched — a pin test enforces immutability). Flag absent → existing `eval/judge-report-<stamp>.tsv` behavior unchanged.
   - `eval/prod-tranche-summary.tsv` — append-only, one row per tranche, header on creation: `stamp fraction population sampled scored good borderline bad quality_mean plan_accuracy_mean regression_risk_mean report`. `scored` = rows with verdict in {good,borderline,bad}; means over non-blank score cells (`%.4g`, blank when none). This is the diff-over-time surface (one awk gives the trend); the dated per-tranche report diffs with the same tooling as judge reports.
   - One greppable stdout line per tranche → lands in `docker compose logs factory-eval` (the loop's observability surface, same as the FAIL marker): `prod-tranche: stamp=… population=N fraction=f sampled=k scored=s verdicts good=g borderline=b bad=bd quality_mean=Q plan_accuracy_mean=P regression_risk_mean=R report=<path>`.
   - Rejected: naming the tranche report `judge-report-*` (mixes manual and scheduled runs); summary-only without a dated report (loses per-task evidence).
7. **Export artifact naming `eval/tranche-<stamp>.jsonl` + `<stem>.sampled.jsonl`** — deliberately NOT `laya-*`, so tranche artifacts never match the Makefile `judge` target's 'newest eval/laya-*.jsonl' glob (Makefile:29) and bare `make judge` keeps its manual-dataset meaning. The full export is kept (debug answer to 'why wasn't task X judged'); the sample is what the judge runs on.
8. **Compose wiring** (compose.yaml `factory-eval` service):
   - Add volume `factory-home:/var/lib/factory` — the export reads the live event DB. Precedent: `make cli` (`docker compose run --rm factory <args>`) and drills.md step 7 already open the live store from a second container; `Store::open` is idempotent DDL + additive migrations with WAL busy_timeout (crates/factory-store/src/sqlite.rs:354-392) — same code path, safe beside the daemon's writes. The export only reads.
   - Add `environment:` passthrough `OPENJEV_BASE_URL`/`OPENJEV_API_KEY`/`FACTORY_EVAL_SAMPLE_FRACTION` from the host `.env` (interpolation-only, the factory service's `FACTORY_LLM_API_KEY` pattern, compose.yaml:33). NECESSARY because the existing `judge_env` file guard can never fire from inside the factory-eval container (the .env lives on the host, unmounted; and `$judge_env` without `$$` is host-interpolated at compose render time, so even a fired guard would expand empty host-side — a pre-existing latent hole in the scan block, FLAGGED, not restructured here; the scan block stays byte-identical). With the passthrough, both the scan's and the tranche's nested runs authenticate via the already-present `-e OPENJEV_API_KEY=$${OPENJEV_API_KEY:-}` (compose.yaml:153-154).
   - Loop step after the scan (exact YAML below; runtime variables `$$`-escaped, host paths `${HOME}` interpolated host-side at render): export → nested runner `docker run` → PASS/FAIL markers mirroring the scan (`FACTORY-PROD-TRANCHE FAIL <ts>` on nonzero, loop continues — `set +e` already active).
   - Scrub residual (documented in the service comment): the factory-eval container mounts no GitHub token, so the export's token-content scrub pass is a no-op there — the same honest floor as the CLI's documented no-registry case (main.rs:1122-1128, 1174-1182); name-keyed scrub stays armed via the baked-in registry. The 'no PAT' property is preserved.
9. **Empty population**: export with 0 records → NO judge call (a fresh deploy is not a failure; and the judge's reachability gate would turn an endpoint outage into a false FAIL with nothing to judge), zero summary row, 'nothing to judge' line, exit 0. Missing/unreadable export or invalid fraction → exit 2 with a clear error. Judge nonzero (2 = endpoint down) → error line on stderr + propagate the code (loop marks FAIL, keeps looping).
10. **Operator path**: `make prod-tranche` (Makefile, mirrors judge/eval recipe shape): `docker compose run --rm factory export laya --out $(CURDIR)/eval/tranche-manual.jsonl` then the nested runner run of prod_tranche.py with the same mounts/env/`$(if $(wildcard /opt/discordmod/.env),…)` pattern; `ARGS=` passthrough for extra flags (e.g. `--fraction 0.1`). Depends on `image` like `cli` does. Runs from the repo root (path-identical mount assumption shared with `make cli`).
11. **No Rust changes.** Export CLI, store, CLI parsing untouched; no cargo gates required (diff is scripts/ + compose + docs + Makefile + .gitignore).
12. **Script name** `prod_tranche.py` (vs sample_judge/prod_eval): matches the task's own 'tranche' vocabulary; recorded as an assumption.

### Flow

```mermaid
flowchart LR
  A[factory-eval weekly loop\nset +e] --> B[drift scan\nrun_eval.py all\nunchanged]
  B --> C{rc==0?}
  C -->|no| D[FACTORY-EVAL FAIL marker]
  C -->|yes| E[scan PASS marker]
  D --> F
  E --> F[factory export laya\nlive DB via factory-home vol]
  F --> G{rc==0?}
  G -->|no| H[FACTORY-PROD-TRANCHE FAIL]
  G -->|yes| I[prod_tranche.py in runner image\nsample k=max 1 ceil f*N, seeded]
  I --> J{N==0?}
  J -->|yes| K[nothing to judge;\nzero summary row; rc 0]
  J -->|no| L[judge_openjev.py subprocess\nfixed instrument, --report prod-report-stamp.tsv]
  L --> M{rc==0?}
  M -->|no| N[propagate rc; FAIL marker]
  M -->|yes| O[append prod-tranche-summary.tsv\nprint summary line]
```

## Files to change

1. **`scripts/prod_tranche.py`** (new, ~200 lines, stdlib only). CLI: `--export PATH` (required), `--stamp` (default now UTC `%Y%m%dT%H%M%SZ`), `--fraction` (default env `FACTORY_EVAL_SAMPLE_FRACTION` else 0.05), `--report` (default `<repo>/eval/prod-report-<stamp>.tsv`; repo root from `__file__`, same as the judge), `--summary` (default `<repo>/eval/prod-tranche-summary.tsv`), `--base-url` (forwarded to the judge ONLY when given; otherwise the judge reads env itself — this keeps the offline tests deterministic). Sampled file = export basename minus `.jsonl` + `.sampled.jsonl`, same directory. Exit codes: 0 ok/empty; 2 preflight (export missing/unreadable, invalid fraction) or the judge's code propagated; 1 unexpected (summary write). Summary line to stdout; errors to stderr.
2. **`scripts/judge_openjev.py`** — add `--report PATH` (default None → existing `eval/judge-report-<stamp>.tsv`) + one docstring line (:12-13). Nothing else; the pin test enforces instrument immutability. This file is the fixed instrument: RUBRIC_INSTRUCTIONS/QUESTIONS/build_digest/parse_answers/score_to_010 must be byte-identical.
3. **`compose.yaml`** — `factory-eval` service only:
   - `environment:` block (host `.env` interpolation with defaults):
     ```yaml
     environment:
       # G9: host .env interpolation only (same pattern as the factory
       # service's FACTORY_LLM_API_KEY). The nested runner runs read these
       # from the container env; the scheduled judge authenticates through
       # them (the /opt/discordmod/.env file guard in the loop can never
       # fire from inside this container — the file lives on the host,
       # unmounted).
       OPENJEV_BASE_URL: ${OPENJEV_BASE_URL:-}
       OPENJEV_API_KEY: ${OPENJEV_API_KEY:-}
       FACTORY_EVAL_SAMPLE_FRACTION: ${FACTORY_EVAL_SAMPLE_FRACTION:-0.05}
     ```
   - volume `- factory-home:/var/lib/factory` (comment: the export reads the live event DB; same store-open path `make cli` uses; Store::open idempotent; WAL busy_timeout safe beside daemon writes).
   - loop step appended after the scan block, before `sleep 604800` (note `$$` for script-time vars, `${HOME}` interpolates host-side):
     ```yaml
           # == production tranche (gap G9): export the live corpus, sample a
           # fraction, judge the sample through the FIXED instrument, emit a
           # dated report + summary row. A tranche FAIL must NOT kill the loop
           # (set +e above), same discipline as the scan.
           tranche_stamp=$$(date -u +%Y%m%dT%H%M%SZ)
           tranche_export=${HOME}/factory/eval/tranche-$${tranche_stamp}.jsonl
           factory export laya --out "$$tranche_export"
           erc=$$?
           if [ $$erc -eq 0 ]; then
             docker run --rm --network=host \
               -v ${HOME}/factory:${HOME}/factory \
               -e OPENJEV_BASE_URL=$${OPENJEV_BASE_URL:-} \
               -e OPENJEV_API_KEY=$${OPENJEV_API_KEY:-} \
               -e FACTORY_EVAL_SAMPLE_FRACTION=$${FACTORY_EVAL_SAMPLE_FRACTION:-0.05} \
               --entrypoint python3 factory-runner-rust:local \
               ${HOME}/factory/scripts/prod_tranche.py \
               --export "$$tranche_export" --stamp "$$tranche_stamp"
             trc=$$?
             if [ $$trc -eq 0 ]; then
               echo "factory-eval: tranche PASS $$(date -u +%FT%TZ)"
             else
               echo "FACTORY-PROD-TRANCHE FAIL $$(date -u +%FT%TZ): tranche exited $$trc — judge down, export unreadable, or report write failed; see docs/drills.md and the lines above" >&2
             fi
           else
             echo "FACTORY-PROD-TRANCHE FAIL $$(date -u +%FT%TZ): export laya exited $$erc — DB unreadable or factory:local image stale; see docs/drills.md" >&2
           fi
     ```
   - rewrite the service comment block (compose.yaml:120-131) to describe scan + tranche, the DB mount, the env auth path, and the gh-token scrub residual. The scan block itself stays byte-identical.
4. **`scripts/test_prod_tranche.py`** (new, stdlib unittest, run `python3 scripts/test_prod_tranche.py`; test_check_pr_policy.py precedent). Cases:
   - plan_sample: N=10/f=0.05 → 1 (floor); N=100/f=0.05 → 5; N=7/f=0.10 → 1 (ceil); N=0 → 0; band warning flags 0.25 and 0.005 but not 0.05.
   - fraction validation: `--fraction 0` / `-0.1` / `1.5` → exit 2.
   - selection determinism: same stamp+fraction → identical sorted task_id list; membership ⊆ export; k respected.
   - summarize: fake judge TSV (blanks included) → exact counts/means; empty body → zeros.
   - e2e fake server (offline, deterministic): `ThreadingHTTPServer` on 127.0.0.1:0 serving GET `/v1/models` (`{"data":[{"id":"fake-model"}]}`) + POST `/v1/systemone` with the documented typed-answer shape; 5 synthetic records; `--fraction 1.0` → rc 0, report header + 5 rows, summary row exact (score means 7.5/10/2.5 for answers 3/4/1 via `level/(levels-1)*10`), sampled file present. Sets `OPENJEV_MODEL=fake-model` (restored in tearDown; the judge subprocess inherits env).
   - e2e dead endpoint: `--base-url http://127.0.0.1:9/v1` → rc 2, stderr mentions unreachable, NO summary row written.
   - empty export: 0 records → rc 0, 'nothing to judge' line, zero summary row, no judge call.
   - instrument pin: sha256 of RUBRIC_INSTRUCTIONS + canonical JSON of QUESTIONS + `build_digest` output for a synthetic record match values the implementer generates from the CURRENT judge_openjev.py before editing; the test fails if anyone rewords the instrument without updating the pin deliberately.
5. **`Makefile`** — `prod-tranche` target (+ `.PHONY`), mirroring the judge/eval recipe shape (runner image, host network, path-identical repo mount, judge `.env` wildcard mount, `OPENJEV_*` + fraction env passthrough), export step `docker compose run --rm factory export laya --out $(CURDIR)/eval/tranche-manual.jsonl`, `$(ARGS)` passthrough, depends on `image` like `cli`.
6. **`.gitignore`** — extend the runtime-artifact block (:16-22): `eval/tranche-*.jsonl`, `eval/prod-report-*.tsv`, `eval/prod-tranche-summary.tsv` (the self-driver dirty-check rationale is already documented there).
7. **`docs/usage-examples.md` §9** — `make prod-tranche` example + one sentence: default fraction 5% (midpoint of the course's 1-10% band; `FACTORY_EVAL_SAMPLE_FRACTION`), reports diffable over time, runs weekly in the `factory-eval` loop beside the drift scan.
8. **`docs/drills.md`** — schedule paragraph (:11-16): the weekly `factory-eval` loop now runs the drift scan AND the G9 production tranche (marker name); fix the stale 'every 86400 s' → weekly (604800 s) — compose.yaml:163-167 already documents the loop as weekly (round-1 finding 13); drills.md contradicts it and this change touches that exact sentence.
9. **`README.md`** — extend the `make eval` bullet block (:64-70) with a `make prod-tranche` bullet.
10. **`.omp/skills/factory/SKILL.md`** — commands table row for `make prod-tranche` (after `make judge`).

## Test strategy

- The Python tests above are the contract: offline, deterministic, no host needed. Run in-container per the host rule: `docker run --rm -v $PWD:$PWD -w $PWD --entrypoint python3 factory-runner-rust:local scripts/test_prod_tranche.py` (stdlib-only, so host `python3` also works — the host rule bans installs, not interpreters; test_check_pr_policy.py runs the same way).
- The instrument-pin test guards the fixed-instrument discipline mechanically.
- No Rust changes → no cargo gates; implementer may still run `make test` as a sanity no-op (expected: unchanged green).
- Tranche tests are NOT wired into `recheck.yml` (that workflow re-runs the BASE protected judge + its pinned tests; run_eval/judge have no CI tests today either — consistent).

## Verification evidence (implementer)

1. `python3 scripts/test_prod_tranche.py` — all green; paste output in the PR body.
2. `docker compose config` renders; extract the rendered factory-eval command and run `bash -n` on it (catches `$$`-escaping mistakes before the weekly boot).
3. Host live run (implementer has the host; the dev container does not): `make prod-tranche` against the live DB → `eval/prod-report-<stamp>.tsv` with real rows + a summary row appended; same-day re-run → identical sampled task_ids (seed determinism); after `docker compose up -d factory-eval`, `docker compose logs factory-eval` shows the summary line + PASS marker.
4. Fail-soft proof: dead-endpoint e2e test covers it; optionally `FACTORY_EVAL_SAMPLE_FRACTION=0 make prod-tranche` → exit 2 clear error (no service impact). Do NOT stop the live judge to test — the e2e test is the repro.
5. `make sync-trilium` after merge (docs changed; AGENTS.md upkeep rule) — host-side, like every docs change.
6. PR body declares the protected deltas (`scripts/**`, `compose.yaml`) per 13A §2; CI `policy-recheck` runs the base judge tests unchanged.

## Assumptions (approval gate reviews these)

1. Weekly cadence (the existing loop's 604800s sleep) is the tranche cadence; no separate scheduler.
2. Default sample fraction 0.05 — midpoint of the course's 1-10% band; out-of-band values respected with a warning, not clamped.
3. Population = all exported tasks (no state filter, no window); older tasks re-sampled across tranches is accepted (stability bonus, G7-adjacent).
4. `factory-home` rw mount into factory-eval is acceptable (`make cli` / drills-step-7 precedent; `Store::open` idempotent DDL + additive migrations; WAL busy_timeout) — the export only reads.
5. `OPENJEV_API_KEY` must be present in the host `${HOME}/factory/.env` for the scheduled path to authenticate (today the .env carries `FACTORY_LLM_API_KEY` only — the same omlx key, one server serves both; the operator adds the line). The pre-existing `$judge_env` guard hole is flagged, NOT fixed (scan block untouched; with the env passthrough the guard is dead weight either way).
6. gh-token-content scrub residual in the scheduled export (no token mounted; name-keyed scrub armed via the baked-in registry) — documented; 'no PAT' property preserved.
7. Script name `prod_tranche.py`; artifact names `tranche-*`/`prod-report-*`/`prod-tranche-summary.tsv` (deliberately not `laya-*` to keep `make judge`'s newest-export glob semantics).
8. G10 (confidence routing) and G7 (repeats/pass^k) stay OUT of scope: the tranche rationale already carries conf, and cross-tranche re-sampling gives incidental stability data.
9. Trilium `notes/factory` carries no prior G9 contract; the gap report + repo docs are the contract source.
10. Export-file name collisions (manual + scheduled in the same second) truncate harmlessly (the export truncates by design).

## Scope

- `scripts/**`
- `compose.yaml`
- `Makefile`
- `.gitignore`
- `docs/usage-examples.md`
- `docs/drills.md`
- `README.md`
- `.omp/skills/factory/SKILL.md`

## Protected paths declared

- `scripts/**`
- `compose.yaml`

## Acceptance criteria

- python3 scripts/test_prod_tranche.py passes offline: sampling (floor/ceil/band-warning), fraction validation, seed determinism, summarize, fake-server e2e (rc 0 + exact report/summary values), dead-endpoint e2e (rc 2, no summary row), empty export (rc 0 + nothing-to-judge), judge-instrument pin (RUBRIC_INSTRUCTIONS/QUESTIONS/build_digest hashes unchanged)
- scripts/prod_tranche.py --export <laya.jsonl> writes <export-stem>.sampled.jsonl (k = max(1, ceil(fraction*N)); default 0.05 via --fraction/env FACTORY_EVAL_SAMPLE_FRACTION; out-of-band values warn but are respected), runs scripts/judge_openjev.py over the sample, writes eval/prod-report-<stamp>.tsv, appends one row to eval/prod-tranche-summary.tsv (stamp fraction population sampled scored good borderline bad quality_mean plan_accuracy_mean regression_risk_mean report), prints one summary line to stdout
- Empty export exits 0 with a nothing-to-judge line + zero summary row; missing export or invalid fraction exits 2 with a clear error; judge failure propagates its exit code
- compose.yaml factory-eval service gains the factory-home volume + OPENJEV_*/FACTORY_EVAL_SAMPLE_FRACTION environment passthrough + a tranche step after the drift scan; the scan block is byte-identical; docker compose config renders and the rendered loop script passes bash -n; a nonzero tranche prints FACTORY-PROD-TRANCHE FAIL and the loop keeps running
- make prod-tranche runs export+sample+judge from the repo root on the host and is documented in docs/usage-examples.md §9, README.md, and .omp/skills/factory/SKILL.md
- .gitignore covers eval/tranche-*.jsonl, eval/prod-report-*.tsv, eval/prod-tranche-summary.tsv; docs/drills.md describes the weekly loop as 604800 s and names the tranche step + FAIL marker
- judge_openjev.py diff is limited to the --report flag + docstring line; no Rust/cargo files change

