<!-- factory task 56 · plan-hash 3e7a2bbfdb34c54e8536cf0d2b0afa5ab1578935ab5de643b2b70434c5b28e35 -->

# Implementation evidence

## Evidence

python3 scripts/test_run_eval.py -> 'Ran 22 tests ... OK' exit 0; python3 scripts/test_judge_openjev.py -> 'Ran 11 tests ... OK' exit 0 (stdlib unittest, hermetic, HTTP/evaluate_record monkeypatched, no network). Instrument invariance: /tmp/instrument_check.py execs HEAD vs worktree module sources and compares repr of SERVER_INSTRUCTIONS/PROBE_INSTRUCTIONS/BANDS/KIND_EXPECT + RUBRIC_INSTRUCTIONS/QUALITY/PLAN/RISK/VERDICT_CRITERIA/QUESTIONS/SCORE_FIELDS -> 'SAME' x11 + 'INSTRUMENT-INVARIANT' exit 0. CLI compare demo on synthetic /tmp reports: 'compare: McNemar b=2 (fail->pass) c=0 (pass->fail), exact two-sided p=0.5' + 'no significant change' exit 0; b=6,c=0 -> 'p=0.03125' + 'significant change (improved)' exit 0 — matches hand computation. Gitignore: touched eval/cases-report-*.json + eval/judge-report-*.json -> 'git status --porcelain -- eval/' printed 0 lines; git check-ignore -v matched .gitignore:23/24 (+existing :22 tsv). --help surfaces --repeats/compare on both scripts. git status --porcelain shows exactly the 8 intended paths, index clean (failed git add left nothing staged). Commit path: plain 'git add' -> 'error: insufficient permission for adding an object to repository database /home/factory/factory/.git/objects'; eval commit.draft+take+commit -> 'RuntimeError: git apply write blob: Could not create named temp file in .../objects' (CapEff=0000000000000000, uid_map '0 100000 65536'); flow.rs:1586-1594 shows the drive's commit_all step that will commit the worktree. Would-not-catch: live-endpoint behavior (real /systemone reply shapes, latency under 3x request volume) — 192.168.0.126:8088 unreachable from this container (curl -m 4 failed; LAN-only per plan §5, live runs are best-effort host-side); argparse edge paths beyond the tested ones; SVG render fidelity (well-formedness XML-parsed + coordinate review only, no rasterizer here).

## Risk

Blast radius is measurement-only: the weekly factory-eval loop reads exit codes only (compose.yaml greps nothing new), the band gate is unchanged run-for-run so the judge-drift canary cannot be weakened or strengthened, TSV consumers are human-only ('informational', docs/onboarding/discordmod.md:208), and reports are gitignored artifacts. Worst cases: 3x request volume slows the weekly scan (30 vs 10 /systemone calls), or a corrupted report JSON makes compare exit 2 (it never gates a scan).

## How to revert

Revert the drive's factory(task-56) commit (git revert <sha>) — restores single-run scoring, drops eval_stats.py/tests/compare. Behavioral no-op knob without revert: --repeats 1 reproduces today's one-request-per-case behavior (gate identical; only the additive output columns/report remain). No config flip or feature flag exists (scripts carry no persistent state).

## Visual evidence

```mermaid
graph LR; C[eval/cases.jsonl] --> R[run_eval.py cases --repeats N]; R -->|N sequential posts| J[(OpenJev /systemone)]; R --> L[case lines: scores, flip, stable/UNSTABLE]; R --> P[cases-report-STAMP.json schema 1 gitignored]; R --> S[summary: stability, mean + per-kind flip]; P --> M[run_eval.py compare BEFORE AFTER]; M --> MC[exact McNemar on flipped pairs b/c p + interpretation]; D[laya export] --> JJ[judge_openjev.py --repeats N]; JJ --> T[TSV: 9 fixed cols + repeats, verdict_flips, 3 score spans]; JJ --> SC[judge-report-STAMP.json sidecar gitignored]
```

![Committed under docs/factory/task-56/images/ and pr-assets/eval-stability/ (repo convention) — will ride the drive's commit_all](https://github.com/Ajohnson-1/factory/raw/factory/task-56/docs/factory/task-56/images/eval-stability.svg)

