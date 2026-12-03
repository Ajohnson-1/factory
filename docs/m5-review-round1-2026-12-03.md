# M5 review round 1 (reviewer: independent audit of 51b067e..HEAD vs plans/m5-plan-2026-12-02.md)

Independent `make test` run: green (425). Findings below were each verified in source at HEAD (3b3048d). Fix or record the honest deviation (spec/plan Decisions log) for each, then respond.

## MAJOR

1. **judge_laya.py digest reads the wrong nesting — the milestone's scored artifact is degraded.**
   `scripts/judge_laya.py:91-124`: export wraps events in the `Recorded` envelope `{seq,dedup_key,at,event:{type,...}}` and findings as `{id,head_sha,finding:{severity,...}}`, verdicts as `{reviewer,head_sha,approved}`. `derive_event_counts` reads `type` on the envelope (always absent) → drift/escalation counts always 0 (task 9 truly has 3 scope_drift + 3 escalation events; the digest says 0/0). `summarize_findings` reads `severity` on the wrapper → always `{"unknown": N}`; `summarize_verdicts` never reads `approved` → always "unknown". The committed `eval/judge-report-*.tsv` were produced from this digest — the judge never saw escalation/severity/approval signal. Fix the readers (unwrap `event`/`finding`, verdicts from `approved`), regenerate the report.

2. **Export redaction invariant is claimed but not implemented, and the plan-required export test is missing.**
   `crates/factory-cli/src/main.rs:863-868` doc comment: "the store writes events only through `record`, whose redaction is a store-insert invariant (crate::redaction)" — false: `record_in` (`sqlite.rs:1782-1793`) inserts `serde_json::to_string(event)` raw; `insert_finding` stores rationale raw; the only production `redact()` caller is `factory-agent::write_trace` (traces only). Event prompts, escalation summaries, finding rationales reach the Laya export unscrubbed (AGENTS.md #4: security mechanical, not advisory). Plan P4: "Redaction-before-export is already the store invariant; **pin it in an export test**" — the only export test asserts JSONL structure, no scrub assertion. Either redact at store-insert (or at export) + a failing-then-green test, or fix the comment and record the deviation in 12A §2.

3. **Deploy verify probes a different systemd unit than the self driver arms.**
   `verify.rs:91 SELF_UNIT = "factory"` vs `selfdrv.rs:36 UNIT = "factory-daemon.service"`. `systemctl --user is-active factory` resolves `factory.service`, not what `self_deploy` arms (`systemd-run ... restart factory-daemon.service`) or what the idempotence guard probes (`selfdrv.rs:197`). Old daemon shared ONE constant. Each side's tests pin its own spelling, so CI can't catch it. Share one constant; update tests.

4. **verify_self has no "restart actually landed" proof — can PASS the old daemon.**
   `selfdrv.rs:212` promises "completion is the verify gate's proof (unit active + a board poll after the restart)" but `verify_self` (`verify.rs:458-487`) checks only `is-active`. Run inside the 2 s arm window it reads the OLD daemon active → PASS; if the transient unit then fails, the deploy is recorded verified with the pre-deploy binary still running — the untruthful state C2 forbids. Old contract scanned the journal `--since=<restart>`. Carry the deploy ts into verify (sleep past the arm + journal scan), or record the deviation in docs/deploy-host.md.

5. **Self-driver rollback dropped from the port, deviation unrecorded.**
   Plan P6: "Re-implement the old daemon's docker-ssh / **self** driver logic." `factory deploy factory rollback` exits 2 (`main.rs:~1153`, Rollback pinned to DockerSsh). Old deploy-factory.js had a self rollback (second-to-last history entry → arm restart → append `rollback`). Now rollback remnants are dead-by-design in selfdrv (`selfdrv.rs:112` detached-HEAD attach branch, `selfdrv.rs:186` guard accepting `action:"rollback"`, `rollback_history_tolerates_truncated_last_line`). Wire self rollback, or delete the unreachable remnants + record the posture in 13A/deploy-host/plan.

6. **Regulator latch trips on EVERY rejected append — daemon-wide stall from a routine human race.**
   `worker.rs:2196`: `regulator_trip` sits in `append_event`'s `StoreError::Transition` arm, whose own doc comment says the surface includes "the human or another worker already moved the task" (routine: cancel/resolve/takeover racing a bookkeeping append, e.g. `interrupt:{run_id}` against a since-closed row). Plan A3 scopes the claiming-stop to the replay≠projection anomaly. One benign race now refuses ALL claiming/dispatch until daemon restart. Scope the append-rejection trip to genuine anomalies (or make it park-per-row like the verify pass), or record the widened posture in 12A.

## MINOR

7. `repo.rs:510-619` SHIPPED fixture drifted from `config/repos.toml`: comment+`assert_eq!(cfg.outcome_watch_days, None)` at :615-619 claims the shipped file carries no knob, but repos.toml:43,126 set `outcome_watch_days = 7`; both `[repos.deploy]` subtables never parsed by the pinning test. Sync fixture or `include_str!` the live file (sibling bootstrap test already reads from disk).

8. Missing S5 record required by plan line 31: the human-merge reading is recorded only in `docs/m5-exit-runs.md:152-155` which points at a "(See 13A §5 note.)" that does not exist — 13A §5 was untouched in all 30 commits (its "moves only by human hands" text is the M4 merge-guard, from 7e6850e). Add the note.

9. Budget caps retouched (1/2/4M→5/10/20M tokens, 6/16/28→12/24/36 invocations) against the plan's "budget-cap numbers are not touched this milestone", and the recalibration is missing from the Decisions log — evidence-driven, but belongs in the plan's log per the §4 M6 ritual.

10. `max_parallel_tasks = 0` silently starves all claiming forever (no doc, no test, no fault line), unlike siblings where 0 = documented opt-out (`worker.rs:1816`, `:1924`). Reject 0 or document it as pause-claiming.

11. `flow.rs:1908-1916` `_`-state escalation arm still keys dedup on `{usage.agent_invocations}` — the exact silent-spin collision class eeed692 fixed two lines above: post-resume with unchanged invocations → key collides, no event, no park, fresh `write_escalation` row EVERY tick. Tail-key it too.

12. Spot audit is not restart-tolerant: `spot_audited` is process-local (`worker.rs:979`) and run id `spot-audit-{id}-{sha7}-{name}` deterministic, so after a restart the k-th merged row is re-observed → `start_run` INSERT on existing PK → Err → "infra fault" print for every previously-audited row per boot, and the comment claiming duplicates are "invisible" is false. Skip when the run row exists, or key per attempt.

13. `compose.yaml:101` loop is `sleep 86400` (daily) while compose.yaml:69 comment, Makefile:45, and the plan Decisions log all say weekly. Pick one cadence and make all four agree.

14. `factory status` outcome line (`main.rs:687-690`) names no actuator ("no number without an actuator within reach" — P2). Drift/overhead lines name their levers; add ack/escalate (or the escalation-packet pointer) to the outcome line.

15. Probe infra ladder flattened in production: `verify.rs:1188-1191` counts `PROBE_RETRY_LADDER_MS` but the production `pause()` hook sleeps fixed 60 s (`verify.rs:267-270`) — docs/deploy-host.md §5 promises the old 30/60/120 s. Make the seam duration-taking or record the deviation like the gateway-recheck one did (`verify.rs:278-281`).

16. Registry strings interpolated unquoted into remote shells: `driver.rs:328-329` (`repo_url`), `dir`/`image_repo` in mkdir/cd/printf templates (`driver.rs:460,625,648`) — `validate()` checks only host. `dir = "/opt/x && <cmd>"` executes remotely. Protected-path today, but make it mechanical: character-class check at preflight, exit 2, zero remote calls.

17. No in-flight marker/lock on docker-ssh deploy (`driver.rs:238-248`, `:695-706`): two concurrent deploys → duplicate history appends → rollback (second-to-last entry) targets the live sha forever; killed-after-compose-up-before-append leaves stack newer than history with no test (the C2 crash test covers self only). Document the operator constraint or add a lock file.

18. Export embeds `trace_path` references, not the "redacted traces" the plan lists as dataset content (`main.rs:895-899`); judge sees run_count only. If paths-as-references is the reading, say so in 12A §2; else the dataset is short one plan-listed member.
