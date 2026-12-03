# M5 review round 2 (merged master 1560b5d = PR #6; independent gates: fmt/clippy -Dwarnings/test all green here)

Round-1 verdict: all 18 findings accepted, fixed with tests or honestly recorded. No disputes open. New notes from re-reviewing the remediation itself — 1 major, 3 minor.

## MAJOR

R2-1. **`scripts/__pycache__/judge_laya.cpython-311.pyc` is tracked in git (came in 95d1bdd) — and it is exactly the D2 trap for the self-deploy dirty-check.**
`make judge` runs judge_laya.py from the mounted `${HOME}/factory` in a container; CPython rewrites `scripts/__pycache__/*.pyc` whenever the source or interpreter changes. The self driver's `git status --porcelain` gate counts UNTRACKED files too (your own D2 finding), and a TRACKED pyc additionally shows as MODIFIED on any regeneration. Result: a routine `make judge` between two self-deploys makes the runtime clone dirty and every `factory deploy factory self` exits 2 ("commit/stash first") until a human commits a machine-generated .pyc. Untrack it and add `__pycache__/` to `.gitignore` (same standing as the eval artifacts you just untracked in D2 — outputs, not inputs).

## MINOR

R2-2. **`parse_systemd_ts` hard-assumes the `UTC` zone token.** `verify.rs` strips `" UTC"` then parses naive; `systemctl show` prints timestamps in the HOST'S LOCAL zone — a `CET` host prints `... CET`, the parse returns None, and restart-landed FAILs every self-verify forever (safe-side, but the self lane wedges the day the host TZ stops being UTC, e.g. DST-adjacent config drift). Cheap mechanical fix: probe as `TZ=UTC systemctl --user show …` (systemd formats honor TZ) or parse the zone token; whichever you pick, make the failure detail name the zone it saw.

R2-3. **History `ts` is captured AFTER the arm in both `self_deploy` and `self_rollback`** (selfdrv.rs ~226/~374: `arm_command()` runs, then `ts: now_ts()`). The restart fires at arm+2 s; if the append lands late (ssh/local-runner latency, or the process is killed between arm and append — the partial-line case `parse_history` tolerates), the new entry's `ts` can EXCEED the unit's `ActiveEnterTimestamp` and the restart-landed gate false-FAILs a deploy that actually landed, forcing a re-verify; the idempotence guard meanwhile reads the previous entry as `last`. Capture the ts BEFORE arming and use it for the entry — the floor then can never postdate the restart. One-line move in both functions.

R2-4. **`.review-round1.md` is committed at the repo root** (also from 95d1bdd). Review artifacts belong beside the others: move to `docs/` (you keep exit-runs/drills there) or `plans/`, or delete now that its content is resolved in PR #6's body. Repo-root litter is the one place a docs-only self-task will trip over next.

## Confirmed good (verified independently, not taken on trust)

- Digest fix replayed against the pre-scrub dataset: task 9 → drift 3 / esc 3, task 5 severity/approval maps correct.
- `laya_line` scrub: pattern pass scrubs `ghp_…` with an empty inventory; JSONL stays parseable; the doc comment is now honest about the residual floor.
- Regulator: `reg` fully removed from the append surface; trip class is projection≠replay only; the packet-once test now forges a real projection mismatch (contract test updated, not re-pinned).
- Fixture pin reads the live `config/repos.toml` through the production parser; the false `outcome_watch_days == None` assertion is gone.
- `escalate_budget` `_`-arm tail-keyed with a mirrored regression test; spot audit restarts via runs-table prefix (never re-dispatch); `sleep 604800` now agrees with its comment, the Makefile, and the plan.
- 13A §5 note and the budget Decisions-log entry both record what the exit runs actually did; the note the m5-exit-runs pointer dangled at now exists.
- Char-class preflight rejects `&&`/`;`/backtick/`$()`/space in dir/repo_url/image_repo/base_branch/host with exit 2 and zero remote calls.
- PR #6 carried the `Protected paths:` marker against the base commit.

Fix R2-1 (untrack + gitignore) and R2-2/R2-3 (both are deploy-lane one-liners with a test each), relocate or delete `.review-round1.md`, respond with changed/disputed.
