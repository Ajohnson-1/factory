# factory — usage examples

A prompt goes in, a reviewed CI-green pull request comes out, with a human at
every decision that matters. This page is the operator's how-to; the binding
engineering plan is `RewritePlan.md`, the system map is
[`floorplan.svg`](floorplan.svg), and the normative specs are
`docs/specs/8A` (verification), `11A` (sandbox), `12A` (recovery), `13A`
(self-modification).

## 0. Preconditions

| What | Where / how |
| --- | --- |
| Daemon | `make daemon` (compose service `factory`); watch with `make daemon-logs` |
| GitHub token | `~/factory-secrets/github_token` → `/run/secrets/github_token` (compose mount, ro) |
| Deploy keys | `~/.ssh/factory_github_deploy_*` + `known_hosts` (compose mounts, ro) |
| Repo registry | `config/repos.toml` — repos, checks, protected paths, reviewers, deploy targets |
| LLM endpoint | `FACTORY_LLM_API_BASE` / `_MODEL` / `_KEY` (host `.env`; omlx) |
| OpenJev decision model | omlx `192.168.0.7:8088/v1` (`/v1/systemone`) — DiscordMod moderation provider + eval/judge; bearer key shared with sushi |

Host rule: only docker, git, and the omp binary exist on the host. Every cargo
invocation is a `make` target that shells into a container.

## 1. The loop

```
prompt → planner Q&A (you) → approve (you) → implement (sandbox)
       → PR + CI watch → review rounds ≤3 → merge_ready → merge (you)
```

`factory run` owns the planning half: the planner agent asks questions in your
terminal, you answer, you approve. After approval that terminal exits and the
daemon drives the rest — worktree, implementer container, in-container
fmt/clippy/test, push, PR, CI watch, reviewers, merge-ready comment. A task can
also be submitted and walked away from: a row that parks at
`AwaitingPlanApproval` simply waits for `factory approve <task>`.

The state machine is event-sourced; `factory-core::state::apply` is the only
transition function:

```
TASK_CREATED → PLANNING → PLAN_GENERATED(vN) → PLAN_APPROVED(vN, hash)
→ WORKTREE_CREATED → IMPLEMENTATION → PR_CREATED → CI/REVIEW(sha)
→ FINDINGS_CONSOLIDATED → MERGE_READY(sha) → MERGED | ESCALATED | CANCELLED | REJECTED
```

A daemon crash is `RUN_INTERRUPTED` / lease expiry — never task failure. The
next claim re-dispatches the same step on the same worktree; `dedup_key`
uniqueness guarantees no duplicate PR.

## 2. Everyday commands

All CLI goes through the daemon's image against the shared SQLite volume:

```bash
make cli ARGS='status'
make cli ARGS='run "Add a comment above the uptime handler" --repo discordmod'
make cli ARGS='approve 11'
make cli ARGS='answer 11 "use the existing telemetry module"'
make cli ARGS='ack 11'
make cli ARGS='escalate 11'            # or: escalate 11 --abandon
make cli ARGS='takeover 11'            # human edits the worktree
make cli ARGS='resume 11'              # hand it back to the agent
make cli ARGS='cancel 11'              # terminal cancel for half-submitted rows
make cli ARGS='stop'                   # graceful drain; --force signals runs now
make cli ARGS='export laya --out eval/laya-manual.jsonl'
```

`GITHUB_TOKEN` is forwarded by `make cli` (PR creation). `run`'s plan Q&A and
approval are interactive — give it a terminal.

## 3. Example — small docs task, end to end

```text
$ make cli ARGS='run "Document the /ops/uptime probe in the README" --repo discordmod'
task 11 created (discordmod)
[planner] Q: Should this cover the metrics endpoint too, or uptime only?
$ make cli ARGS='answer 11 "uptime only — keep the diff to one file"'
plan v1 generated: Tier 1 · scope: [README.md] · 1 acceptance criterion
[you review the plan in the terminal, then]
$ make cli ARGS='approve 11'
plan v1 approved (hash 9c1e…) — daemon takes over
# … minutes later, unattended: worktree → implementer container →
# fmt/clippy/test green → push → PR opened → CI watched → correctness reviewer
$ make cli ARGS='status'
11  discordmod  AwaitingMerge  Tier1  …  https://github.com/Ajohnson-1/DiscordMod/pull/27
    head a1b2c3d
    ci: green
    review: correctness=yes
    blocking findings: 0
    pending security acks: 0
    merge_ready
```

You merge the PR on GitHub (branch protection makes the agent token physically
unable to). The merge observer closes the row out; the outcome watcher probes
the merged PR daily for 7 days.

## 4. Example — security escalation (the loop refuses to stay silent)

A credential-shaped literal in the diff fires a mechanical trigger
(`secret_in_diff`) and/or the security reviewer declines to approve. The task
parks `Escalated` with a decision packet — a security finding never enters the
silent fix loop:

```text
$ make cli ARGS='status'
5  discordmod  Escalated  Tier2  …
   ## 1. What is still failing
   - security finding: backend/src/api/auth.rs:42 (class security, human_question)
   ## 2. What was tried  …
   ## 3. Recommendation  …
$ make cli ARGS='ack 5'        # ack the escalations → daemon resumes from the parked state
$ make cli ARGS='escalate 5'   # or: resolve the packet — resume, or --abandon to reject
```

`factory finding <id> false-positive` is the human override that removes a
finding from the gate (8A §2); the row stays for reviewer-accuracy scoring.

## 5. Example — budget exhaustion

Per-tier caps (defaults in `factory-core::budget`, M5-recalibrated):

| Tier | Risk | Tokens | Invocations | Wall clock | CI reruns |
| --- | --- | --- | --- | --- | --- |
| 1 | reversible: docs, copy, styling, tests | 5M | 12 | 4 h | 3 |
| 2 | normal: features, refactors | 10M | 24 | 8 h | 5 |
| 3 | hard to reverse: schema, auth, infra/CI, protected paths | 20M | 36 | 16 h | 5 |

Review rounds are ≤3 at every tier. Exhaustion emits `BUDGET_EXHAUSTED`, spends
from the reserved cleanup budget to post the same three-section packet, and
parks: `factory escalate <task>` to resume (the packet's resume path) or
`--abandon` to reject terminally. The planner assigns the tier; a reviewer may
raise it; only a human may lower it.

## 6. Example — human takeover and resume

```bash
make cli ARGS='takeover 11'   # parks the task, releases the lease, hands you the branch
# … edit /home/factory/factory-worktrees/discordmod/task-11, commit, push …
make cli ARGS='resume 11'     # daemon drives the restored state; your pushed head
                              # is picked up by the head reconciler on the next watch
```

A takeover commit touching a protected path without a declaring Tier 3 delta is
rejected before any PR exists — the gate is mechanical, not advisory.

## 7. Example — cancelling a stale row

A row whose PR was closed **without** merging stays `AwaitingMerge` forever
(the merge observer only reconciles open/merged PRs). The exit is `cancel`:

```bash
make cli ARGS='cancel 4'   # legal from every non-terminal state; lands Cancelled
```

## 8. Example — deploying (daemon-side op, never a task)

The task sandbox sees no docker socket and no deploy key, so deploys run from
the CLI process. `DEPLOY_HOST` comes from the environment only (exit 2, zero
remote calls, when unset):

```bash
docker compose run --rm -e GITHUB_TOKEN -e DEPLOY_HOST factory \
  deploy discordmod build --dry-run     # prints resolved spec + planned stage
docker compose run --rm -e GITHUB_TOKEN -e DEPLOY_HOST factory \
  deploy discordmod build               # stdout tail SHA=/SHORT=/IMAGE= is the contract
# then: deploy discordmod deploy --sha <SHA=>, then verify (0 PASS / 1 FAIL / 2 config)
factory deploy factory self             # self driver — run on the HOST as the factory user
```

`.deploy-history` on the deploy host is the append-only audit trail. Host
provisioning and day-2 ops: `docs/deploy-host.md`.

## 9. Example — eval and judging

```bash
make eval                                            # one-shot: fixtures · env · cases
make judge                                           # newest eval/laya-*.jsonl through the OpenJev judge
make prod-tranche ARGS='--fraction 0.1'              # G9: export the live corpus, sample a fraction, judge the sample
make cli ARGS='export laya --out eval/laya-manual.jsonl'
python3 scripts/error_analysis.py sample --n 100 --out eval/coding-sample.txt   # quarterly error analysis
python3 scripts/error_analysis.py code --sample eval/coding-sample.txt --out eval/coding-2027Q1-tranche-01.jsonl
python3 scripts/error_analysis.py report --tranche eval/coding-2026Q4-tranche-01.jsonl
make replay ARGS='--role security'                   # C-M11 pre-merge gate for a prompts/*.md change
make replay-harvest ARGS='--export eval/laya-manual.jsonl --dry'  # freeze past tasks into replay cases
```

The compose `factory-eval` service reruns the scan weekly; dormant-control
drills follow `docs/drills.md`; the quarterly regulator review is
`docs/ops-quarterly.md`. Judge scoring is informational, never gating. The
quarterly error-analysis routine (`docs/error-analysis.md`) samples and
codes exports with `scripts/error_analysis.py` and makes fixed failures
addable to `eval/cases.jsonl`, where the weekly scan scores them.

The judge also flags records whose minimum answer confidence falls below
`--confidence-threshold` (default 0.5) into a `#`-comment spot-check section
appended to the report, for human review; that routing is informational too —
never gating.

**C-M11 reviewer replay (the one gating eval).** Before keeping ANY
`prompts/<role>.md` change, run the replay gate for the role whose prompt
you touched: `make replay ARGS='--role security'` (or `--role correctness` /
`--role maintainability`; omit `--role` to auto-detect the single changed
reviewer prompt vs `master`). It replays the old and new prompt over the
frozen cases in `eval/replay-cases.jsonl` and prints `gate: KEEP` (exit 0)
or `gate: REJECT` (exit 1) — KEEP iff the new score did not drop AND the
capability (blocking-finding) pass count did not fall. Pass
`--min-score 0.9` for an absolute bar instead of the `baseline` default.
Reviewer roles only — planner/implementer/qa edits exit 2. The gate is a
pre-merge operator act, never a CI job. See `prompts/README.md` §Scoring
hook and `scripts/replay_reviewers.py`.

Human-alignment loop (gap G2 — does the judge agree with HUMANS?):

```bash
make cli ARGS='export laya --out eval/laya-refresh.jsonl'  # refresh the corpus (as it grows)
make alignment ARGS='eval/laya-refresh.jsonl seed'         # machine ground truth from outcome_regressions
make alignment ARGS='eval/laya-refresh.jsonl pack'         # worksheet + inbox TSV (eval/alignment/packets/)
# … a human fills PASS/FAIL per failure mode in the inbox (blank = skip) …
make alignment ARGS='ingest eval/alignment/packets/inbox-<sha>.tsv --labeler jane'
make alignment ARGS='seed eval/laya-refresh.jsonl'         # re-seed after refresh (idempotent)
make alignment ARGS='kappa'                                 # Cohen's kappa on the double-labeled subset
make alignment ARGS='eval/laya-refresh.jsonl report'        # judge TPR/TNR/precision/recall, test split
make alignment ARGS='eval/laya-refresh.jsonl report --split all --human-only'
make alignment ARGS='eval/laya-refresh.jsonl findings'      # reviewer FP-rate tranche (precision side)
```

The loop, its label-file format, the no-self-labeling rule (judge output is
never a label source), κ thresholds, the split salt, and the exact human
backlog live in `eval/alignment/README.md`; the binary PASS/FAIL cuts and
worked examples in `eval/alignment/RUBRIC.md`. `report` runs the live
judge (same fail-soft ladder as `judge`: exit 2 pre-flight when the
endpoint or key is missing) and pins model + questions/labels sha256 +
rubric version in every header. Alignment metrics are informational, never
gating — but the rubric's gating rule binds: question/rubric changes bump
the version and must be re-scored against the same label set before merge.

Every judge score pins its instrument (gap G6). Judge reports
(`eval/judge-report-*.tsv`) carry `model`, `instructions_sha` (sha256 over
the rubric text + questions, computed at import — never stored), and
`rubric_version` columns; every `make eval` cases line prints the same
three pins, plus one instrument header line per run. **Cross-version rule:**
scores from different `model` / `instructions_sha` / `rubric_version` are
different measurements — never trend or diff across a pin change, re-judge
instead. Instrument edits are deliberate: any change to the rubric text,
questions, or eval bands bumps `RUBRIC_VERSION` with a dated line in the
script's version-history comment, never silently.

`make prod-tranche` (gap G9) exports the live laya corpus, samples a
fraction of it through the FIXED judge, and appends one row per run to
`eval/prod-tranche-summary.tsv` (plus a dated `eval/prod-report-<stamp>.tsv`
— diff them over time to track failure-mode rates). Default fraction 5% —
the midpoint of the course's 1-10% sampling band (override: `--fraction` /
env `FACTORY_EVAL_SAMPLE_FRACTION`; out-of-band values warn but are
respected); the weekly `factory-eval` loop runs the same tranche after the
drift scan.

## 10. Reading `factory status`

Per task: `id repo state tier lease expires pr`, then the escalation packet
(when parked), `head`, `ci`, per-role `review:` verdicts for that head,
`blocking findings`, `pending security acks`, and either `merge_ready` or the
named `waiting:` fields of the `merge_ready` predicate.

Footer aggregates:

- `outcome:` merged tasks with a post-merge regression label (7-day watch;
  `Merged` is terminal — labels ride `factory export laya`, no verb reopens
  them). The loop closes through the follow-up verbs: `factory followups`
  lists regressed-but-unproposed tasks with the drafted prompt;
  `factory followup <task>` commits that draft as a new task in the same repo
  (the daemon plans it; plan approval and the merge gate still apply) and
  records `FollowUpProposed` on the regressed row
- `drift:` per-repo planner scope-drift rate — the lever is tightening scope
  **at the first approve** (the `DRIFT-WARN` line prints beside the approval
  once the daemon runs a post-M6-P2 image)
- `overhead:` per-tier spend ratio against the registry threshold (3)
- `merged 7d:` per-repo merge count — the M6 exit instrument (ships in PR #16;
  absent until the next daemon fold-forward)

## 11. What the agents cannot do (mechanical, not advisory)

- **No host surface**: task containers see only their worktree
  and scrubbed env — no `/home`, no `~/.ssh`, no docker socket, no factory DB.
- **Egress**: deny-by-default nftables (`FACTORY-Egress` at `DOCKER-USER`):
  github + the registry's crates.io + the single LLM endpoint by resolved
  IPv4, everything else DROP; fail-closed — a resolution failure refuses launch.
- **Credentials**: none in task containers at all (2026-12-11 audit) —
  the daemon pushes over the deploy key and owns all GitHub API use
  (sole exception: the pr-agent advisor's env credential, §10); trace
  secrets redacted **before** store insert.
- **Protected paths**: the gate runs after scope-drift and **before push** —
  an unauthorized protected touch never becomes a PR; drift∩protected forces a
  Tier 3 delta declaring the paths. CI re-checks judge PRs against the base
  commit's policy outside the daemon (`scripts/check_pr_policy.py`).
- **Merges**: containers hold no credential that could merge anything; on the
  factory's own repo a human merge parks the row (`Escalated`) for a human to
  apply — the daemon never self-merges (13A §5).
- **Policy**: the registry lives outside every worktree; a task cannot edit
  the rules that judge it.

## 12. Troubleshooting

| Symptom | Move |
| --- | --- |
| Task parked `Escalated` | `status` prints the packet → `ack` (security acks) or `escalate` (resume / `--abandon`) |
| `AwaitingMerge` but the PR is closed unmerged | stale row — `cancel <task>` |
| Daemon behind `master` | `make daemon` (image rebuild + recreate). The restart sentinel only schedules a *safe restart point*; the fold-forward stays human beside the merge trigger (13A §3) |
| Budget exhausted mid-drive | packet → `escalate <task>` to resume, or resubmit a smaller task |
| Planner asks after you walked away | `answer <task> "…"` while the row is in an ask state, or `approve <task>` once the plan is generated |
| Want proof the sandbox holds | `make egress-smoke PROBE=<script>` (M4 exit-run helper) and `docs/m4-exit-runs.md` |