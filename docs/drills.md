# Dormant-control drills (cybernetic plan C3)

Dormant mechanisms must be exercised, not just present: `takeover`, `resume`,
`ack`, forced stop, the escalation-packet path, and the reserved cleanup
budget look unused at steady state, and the efficiency temptation will cut
their surface the first quarter they seem idle. A drill is cheap and
scheduled; the emergency loop discovering a broken control is not. Every
quarter, `docs/ops-quarterly.md` runs the §8 regulator review over the whole
loop; these drills are its C3 evidence.

**Schedule: every ≥10th task, or weekly, whichever comes first** (M5 plan
C3 acceptance line). The weekly half rides the `factory-eval` compose
service, which runs `make eval` every 604800 s (weekly) — a scan FAIL prints
`FACTORY-EVAL FAIL <utc>` into `docker compose logs factory-eval` and keeps
looping. The same weekly loop also runs the G9 production tranche
(`scripts/prod_tranche.py`: export the live corpus, sample a fraction,
judge the sample through the fixed instrument); its failure marker is
`FACTORY-PROD-TRANCHE FAIL <utc>`, same fail-soft discipline. Log every
drill in the plans/ decisions log (the M5 plan file and the next review
round are that log).

## Rules of the drill

1. **Never drill against the live daemon DB casually.** The CLI resolves
   its store as `--db`, then `$FACTORY_DB`, then `/var/lib/factory/
   factory.sqlite3`, then `./factory.sqlite3` (first existing wins —
   crates/factory-cli `pick`/`open_store`). Drills set an explicit scratch
   store so the daemon's event log is never a target.
2. Every command below runs in `factory:local` via docker — nothing installs
   on the host. `make image` must have run (same image the daemon uses).
3. A drill PASSes when the control *answers with its documented shape*:
   named-state output, or a named error for state it was not given. rc=2
   "no such task" is a PASS for a state-machine command on an empty store —
   the control responded. A hang, a panic, or a silent rc=0 is a FAIL.

## The drill (copy-pasteable, scratch store)

Scratch dir mounted at /drill; `$FACTORY_DB` points inside it. First
existing wins, so this store is chosen even though the daemon's default
also exists in the image:

```bash
mkdir -p /tmp/factory-drill
DRILL="docker run --rm -v /tmp/factory-drill:/drill -e FACTORY_DB=/drill/drill.sqlite3 factory:local"

# 1. empty-store read: the control surfaces.
$DRILL status                 # -> "no tasks"                       rc=0
# 2. forced stop: global park + lease release.
$DRILL stop --force           # -> "force stop requested — running agents
                              #     are signaled, leases released"  rc=0
# 3. takeover -> resume round trip (state machine answers per task):
$DRILL takeover 1             # -> "factory: task 1: sqlite: no such task: 1"  rc=2
$DRILL resume 1               # -> same                              rc=2
# 4. ack: the security-escalation ack path (8A §5) counts pending acks:
$DRILL ack 1                  # -> "task 1: acked 0 security escalation(s)"  rc=0
# 5. escalation-packet resolution path — resume AND abandon halves:
$DRILL escalate 1             # -> "factory: task 1: sqlite: no such task: 1"  rc=2
$DRILL escalate 1 --abandon   # -> same                              rc=2
# 5b. cancel: the CancelRequested actuator (PR #11) — same state-machine
#     answer shape as takeover/resume on a missing task:
$DRILL cancel 1               # -> "factory: task 1: sqlite: no such task: 1"  rc=2
# 6. reserved cleanup budget: the constant that funds summary/cleanup/
#    escalation work at exhaustion must be nonzero, in the source AND in
#    the SHIPPED binary the daemon runs (factory-core/src/budget.rs;
#    `strings` is not in the runtime image, so grep the binary directly):
docker run --rm --entrypoint sh factory:local -c \
  'grep -aq budget /usr/local/bin/factory' && echo BUDGET-SURFACE-PRESENT
docker run --rm -v "$PWD":/src:ro --entrypoint sh factory:local -c \
  "grep -n 'CLEANUP_RESERVE_CENTS: u64' /src/crates/factory-core/src/budget.rs"
  # -> "pub const CLEANUP_RESERVE_CENTS: u64 = 100;" — the value must not
  #    have been zeroed or deleted by an efficiency pass ([R4] #11: keep
  #    the buffer above worst-case escalation cost, not at zero "unused")
# 7. live-store cross-check, read-only: the daemon's real board is untouched
#    — run from the repo dir (same mounts as the daemon service). `status`
#    prints each task's escalation packet (the ## 1/2/3 blocks) too, so the
#    packet path is verifiable live without mutating anything.
docker compose run --rm factory status
# 8. agent-readiness degradation gate (gap P2.8): the control `make eval`'s
#    env scan runs weekly. Mount the repo path-identically and point
#    --config at the MOUNTED registry — the image bakes its own copy at
#    /opt/factory/config/repos.toml, and without --config the fact root
#    resolves there (no docs/, images/, eval/ under it) and every repo
#    reads DEGRADED. The mounted registry + baseline are the truth.
docker run --rm -v "$PWD":"$PWD" factory:local \
  readiness --check --config "$PWD/config/repos.toml"
  # -> "readiness: 3 repo(s) at or above the pinned baseline"  rc=0
  #    (rc=1 names DEGRADED/UNPINNED/STALE — a registry or doc change
  #     demands a re-pin: `factory readiness`, then commit it)
```

Expected outputs above were captured verbatim (2026-12-03, factory:local on
branch m5-selfmod-outcome, empty scratch store). Once the scratch store has
real tasks (seed one via `$DRILL run "drill: ..." --repo <sandbox-repo>`
in a sandbox repo, per C3), the round trip deepens: `$DRILL status` shows
the task; `takeover <id>` parks it to a human state; `resume <id>` hands it
back; `ack <id>` clears pending security escalations and resumes the parked
state; `escalate <id>` / `escalate <id> --abandon` resolve an escalation
packet (packet contents ride the event log `factory status` prints).

## Recorded drill runs

| date | round | result |
|---|---|---|
| 2026-12-03 | scratch-store drill (steps 1–7 above), boundary: 9 live tasks, due at the 10th | PASS — all six controls answered with their documented shape (`status` "no tasks", `stop --force` park line, `takeover`/`resume`/`escalate [–-abandon]` named "no such task" rc=2, `ack` "acked 0", budget constant present in source and shipped binary); step 7 read-only `status` on the live store showed 9 tasks + escalation packets, no state written |
| 2026-12-03 | scratch-store drill rerun at the boundary (steps 1–7, plus the new `cancel` step 5b from PR #11), boundary: 10th live task reached | PASS — identical answer shapes to the first run (`s1=0 "no tasks"`, `s2=0` park line, takeover/resume/escalate/cancel all "no such task: 1" rc=2, `ack` "acked 0", budget constant =100 in source + shipped binary); step 7 live read-only showed 10 tasks (rows 5/8 newly Rejected via `escalate --abandon`, PRs #20/#23 closed), no state written. Note: step 7 ran on the daemon's pre-#11 image, so the outcome footer still printed the old `factory status <task>` text — expected until the next `make daemon` |
