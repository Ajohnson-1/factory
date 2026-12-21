<!-- factory task 60 · plan-hash 1239260477eab9a643d9ebb454c657d22059237d71bbc2ea39f3d221a6518b01 -->

# Implementation evidence

## Evidence

1) python3 scripts/test_prod_tranche.py -> 'Ran 23 tests in 0.649s / OK' (sample_size floor/ceil/band incl. 0.07x100 Decimal guard; fraction 0/-0.1/1.5/abc + env=0 -> rc 2; same-day seed determinism; summarize with blanks exact counts/means; fake-server e2e rc 0 + exact report header+5 rows + exact summary row '20261216T000000Z 1 5 5 5 3 1 1 7.5 10 2.5 <report>'; dead endpoint rc 2 + 'unreachable' + no summary/report; empty export rc 0 + 'nothing to judge' + zero row + run_judge never called; instrument pin b1f1f57f…/815599ab…/b7c8f773…). 2) compose verifier (throwaway, deleted after): OK $$-discipline (every $ is $$, ${HOME}, or pre-existing flagged $judge_env) / OK bash -n on rendered 54-line loop / OK drift-scan block byte-identical to HEAD (22 lines) / OK tranche markers present. 3) CLI smoke vs fake judge on 127.0.0.1 with the real eval/laya-x.jsonl (10 records): happy path rc 0, stdout line 'prod-tranche: stamp=20261216T120000Z population=10 fraction=1 sampled=10 scored=10 verdicts good=10 … quality_mean=7.5 plan_accuracy_mean=10 regression_risk_mean=2.5'; same-day re-run -> sampled file cmp-identical, summary 2 rows (append-only); default 0.05 -> k=1; 0.25 -> warning + 3 judged; dead endpoint rc 2, stderr 'error: OpenJev endpoint unreachable … Connection refused', no files; empty -> rc 0 + zero row; fraction 0/-0.1/1.5/abc -> rc 2 each; FACTORY_EVAL_SAMPLE_FRACTION=0 -> rc 2; default REPO_ROOT paths wrote eval/prod-report-*.tsv + eval/prod-tranche-summary.tsv and git check-ignore matched all 4 artifact names (incl. tranche-x.sampled.jsonl via eval/tranche-*.jsonl), git status eval/ empty; judge --report wrote ONLY the given path (0 judge-report files in eval/), judge without flag still wrote 1 eval/judge-report-*.tsv (default unchanged). 4) Commit blocker evidence: 'git -c user.name=factory -c user.email=factory@local commit --allow-empty' -> 'error: insufficient permission for adding an object to repository database /home/factory/factory/.git/objects / fatal: failed to write commit object'; 'git add scripts/prod_tranche.py' -> same (blob insert blocked); id=root, uid_map '0 100000 65536', CapEff 0000000000000000; stat: .git/objects 1000:996 755 (denied), .git/worktrees/task-60 0:0 (writable), refs/heads/factory/task-60 0:0 644 (writable); no setuid helper, no per-worktree objects dir; eval commit namespace failed identically ('git apply write blob: Could not create named temp file in …/objects'). Drive recipe: cd /work && git add <the 12 paths> && git -c user.name=factory -c user.email=factory@local commit -m 'factory(task-60): impl — Sampled production-traffic judging tranche in the factory-eval loop (gap G9)'. Would NOT catch: the offline tests + fake-judge smoke prove the tranche contract but not the live omlx endpoint's real answers, the factory:local/factory-runner-rust images inside the compose loop, the live DB read through the factory-home mount, or host ${HOME} interpolation at compose render — those ride the docker-host steps (compose config, make prod-tranche live, loop boot + logs) this container cannot run; the plan itself designates the e2e test as the fail-soft repro ('Do NOT stop the live judge to test').

## Risk

Worst case if shipped: the tranche only runs inside the weekly factory-eval loop and operator-invoked make — a judge outage prints FACTORY-PROD-TRANCHE FAIL and the loop keeps looping (set +e), no daemon/task impact; the factory-home rw mount into factory-eval exercises the export's read path only (Store::open idempotent DDL + additive migrations, WAL busy_timeout safe beside daemon writes — same path make cli uses); invalid fraction/missing export exit 2 before any artifact is written; all runtime artifacts are gitignored so the self-driver dirty-check never sees them; no Rust/daemon/compose-scan changes (scan block byte-identical, verified); protected deltas scripts/** + compose.yaml pass through the normal factory approve + CI policy-recheck. Residual (documented in the service comment): the scheduled export's gh-token-content scrub is a no-op in the factory-eval container (no token mounted) — name-keyed scrub stays armed via the baked-in registry; 'no PAT' property preserved.

## How to revert

git revert the factory(task-60) commit on the branch (single commit; scripts + compose + docs + Makefile + .gitignore only). Non-code disable without revert: delete the tranche step block + environment: block + factory-home volume line from the factory-eval service in compose.yaml — the scan-only loop is restored byte-identically (scan block proven unchanged); make prod-tranche is operator-invoked only and can be ignored.

## Visual evidence

```mermaid
flowchart LR
  A[factory-eval weekly loop<br/>set +e · sleep 604800] --> B[drift scan<br/>run_eval.py all — unchanged]
  B --> C[factory export laya<br/>live DB via factory-home vol]
  C -->|rc=0| D[prod_tranche.py<br/>seeded sample<br/>k=max 1 ceil f·N · default f=0.05]
  C -->|rc≠0| F[FACTORY-PROD-TRANCHE FAIL<br/>loop continues]
  D -->|N=0| E[nothing to judge<br/>zero summary row · rc 0]
  D -->|N>0| G[judge_openjev.py subprocess<br/>FIXED instrument · --report]
  G -->|rc=0| H[prod-report-<stamp>.tsv<br/>+ summary row<br/>+ stdout line]
  G -->|rc≠0| F
```

![Committed SVG visual (also at pr-assets/prod-tranche/prod-tranche-flow.svg) — pipeline, artifacts, and fail-soft/edge paths](https://github.com/Ajohnson-1/factory/raw/factory/task-60/docs/factory/task-60/images/prod-tranche-flow.svg)

