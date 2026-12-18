<!-- factory task 67 · plan-hash 3f7fdd264577d28dc96a14ebdc9bf47d4dbf441e41dd914bd4f3cc7164859fab -->

# Implementation evidence

## Evidence

RED stage 1: cargo test -p factory-discord after writing all 12 tests pre-implementation → 'could not compile factory-discord (lib test) due to 17 previous errors': E0425/E0432 cannot find type Permission, E0609 no field permissions, E0599 no method permission_granted. RED stage 2: after landing the config model but before enforcement → 'test result: FAILED. 28 passed; 7 failed' (all 7 bridge permission tests failed behaviorally, e.g. approve clicks succeeded instead of refusing; config tests 5/5 green; 16 pre-existing tests green). GREEN: cargo test -p factory-discord → 'test result: ok. 35 passed; 0 failed' (23 pre-existing unchanged + 12 new). cargo test --workspace → all 12 crates 'test result: ok', 598 passed / 0 failed total, exit 0. cargo clippy --workspace --all-targets -- -Dwarnings → clean, exit 0 (one fix en route: map_or → is_none_or per clippy::unnecessary_map_or; is_none_or already used in factory-orchestrator/src/worker.rs). cargo fmt --all -- --check → clean. scripts/test_check_pr_policy.py → 'Ran 18 tests ... OK'. scripts/check_pr_policy.py simulated with BASE_SHA=f5869e2 + declaring PR body → 'PASS: 0 touched path(s) vs 22 protected glob(s)', exit 0 (real diff empty pre-commit; the GitHub CI run judges base...HEAD with the declared body). config/discord-bridge.example.toml → tomllib parse OK, permissions={} (copy-as-is = legacy behavior). Commit blocker observed: 'git add -A' → 'error: insufficient permission for adding an object to repository database /home/factory/factory/.git/objects'; eval commit bridge → 'git apply write blob: Could not create named temp file in .../objects'; id=uid 0, /proc/self/uid_map='0 100000 65536', CapEff=0, .git/objects+refs owned 1000:996 755, touch → EACCES. Post-reset state verified: git status shows exactly the 5 modified files + pr-assets/ untracked, 671 insertions / 11 deletions, only removed line in bridge.rs is the old single-symbol import. Would-not-catch: hermetic FakeClient tests never touch the live Discord API (real interaction-response/button-render semantics unverified here); no live sidecar smoke ran (no docker in container); the daemon-side secret config file itself is operator-owned — only the example shape is parse-verified; red-before-green proves the tests fail without enforcement, not that a misconfigured production table cannot lock out a human (fail-closed by design: boot error or explicit refusal).

## Risk

Worst case if shipped: a misconfigured [permissions] table locks the operator (or a guest) out of actions — fail-closed by design (non-allowlisted key or unknown spelling refuses the sidecar's boot; empty list denies everything for that user; refusal notes tell the user exactly which permission is missing). Enforcement bugs can only BLOCK actions, never grant them: the default path (no table, or absent entry) is byte-identical to legacy behavior, a present entry is an exact list, and every check runs before any store write. Blast radius is the Discord bridge surface only — CLI, TUI, daemon, factory-core, store, compose untouched; no new events or states; a bad config is immediately visible (sidecar refuses to boot) and recoverable by editing the daemon-side file and restarting the sidecar.

## How to revert

Config flip: remove/comment the [permissions] table from ~/factory-secrets/discord-bridge.toml and restart the sidecar (docker compose --profile discord up -d factory-discord) — the matrix is opt-in, so legacy behavior returns byte-identically with no code revert. Full revert: git revert the factory(task-67): impl — commit (the drive's commit_all commit) — the change is additive (serde-default field, new enum, new tests, docs), needs no migration and touches no other service.

## Visual evidence

```mermaid
flowchart TD
    A["Discord inbound: reply / button / slash"] --> B{"authorized?\nguild match AND allowlisted (unchanged)"}
    B -- no --> C["unchanged: silent reply,\nephemeral not-authorized"]
    B -- yes --> D["verb → Permission\napprove/reject→approve · resume/abandon→escalate\nack→ack · /run→run · /status→status\nanswers + change notes→answer"]
    D --> E{"permission_granted?\n[permissions] entry — or none = full set"}
    E -- no --> F["refusal note — appends NOTHING\nephemeral (interactions) / in-thread (replies)"]
    E -- yes --> G["store append paths unchanged\nactor discord:<user id>"]
```

