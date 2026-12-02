# M4 review round 2 (2026-12-02) — fix list for `c0f86c2..b854264`

Second-round review of your fix batch. Round-1 items are accepted as fixed except #2/#8/#15
(partial, covered below). Same ground rules as round 1: gates only via `make fmt/clippy/test`
(never cargo on the host), failing-then-green tests for behavior changes, fix code to match
docs/specs/11A-execution-security.md + docs/specs/13A-self-modification.md (or record honest
deviations), commit per fix. When ALL items here are done and gates are green: push a branch
`m4-review-fixes` from the current master HEAD (so the branch carries the whole remediation:
the existing unpushed commits c0f86c2..HEAD + your new ones), open a PR against master with `gh`
(if unauthenticated: `git push` + the API with the token in /run/secrets path per compose/docs, or
plain `gh auth login` failure → print the branch URL from push output and say the PR needs one
manual step). PR body must declare any protected paths it touches using the CI marker line
`Protected paths: <patterns>`. Also `git add plans/m4-review-findings-2026-12-02.md
plans/m4-review-round2-2026-12-02.md` so both review files ride the PR.

## Major

1. **Factory merge guard non-functional in its dominant states** — `crates/factory-orchestrator/src/review.rs`
   (`is_factory` branch of `observe_merge`) vs `crates/factory-core/src/state.rs` (`Escalated` legal
   only from Implementing|ChecksAndReview). From `PrOpen`/`AwaitingMerge` the append is Invalid,
   `watch_append` swallows it as an anomaly print, the row never parks, yet `write_escalation`
   rewrites a packet EVERY tick and `factory resume`/`abandon` fail (valid only from Escalated).
   And "resume to apply" is fiction even from legal states: after resume the guard re-enters
   (PR still merged), the append dedups on `m3:factory_merge_guard:{id}:{pr}`, and the branch
   returns BEFORE `merged_closeout` — no path ever appends `Merged` for a factory row.
   Fix properly, preserving the owner policy (factory master merges stay human):
   - add the `Escalated` transition for `PrOpen`/`AwaitingMerge` (with `pre_escalation` like the
     FindingsConsolidated arm) — or route the guard through an existing legal edge; and
   - make resume actually close: after `EscalationResume` the guard must fall through to the
     merged closeout for factory rows (e.g. detect resumed-but-still-merged via replay: an
     `EscalationResume` event in the log after the guard event), OR redesign the guard to record
     a dedicated event/escalation-id key per merge so resume→observe applies `merged_closeout`.
     Update 13A §5 + the packet text to match whatever you build.
   - add tests: guard from AwaitingMerge parks (through `store.record`), packet written once
     (not per tick), resume→observe→Merged closeout lands, abandon leaves the row.

2. **Factory CI check name mismatch** — `.github/workflows/recheck.yml` job id `recheck` has no
   `name:`, registry pins `required_checks = ["policy-recheck"]`; Actions jobs surface display
   names (crate contract: `crates/factory-github/src/lib.rs` comment on `list_check_runs`;
   DiscordMod ci.yml uses explicit `name:` fields). Add `name: policy-recheck` to the job. Also
   fix the misleading step name "floorplan — CI reproduces locally" (it runs cargo, not floorplan).

3. **Egress reconciliation drops a just-launched container's rules** — `crates/factory-exec/src/egress.rs`
   (`sync_egress_firewall_with`: the running-owner carry check) + `crates/factory-exec/src/lib.rs`
   (sync happens before `docker run`; there is NO mutex and reviewer/pr-agent threads launch
   concurrently in one process). A concurrent sync's `docker ps` read misses the not-yet-started
   container → its tagged rules are classified dead-owner and dropped from the new generation —
   silently, for the container's whole life. Fixes (all three):
   - serialize the whole sync (process-wide mutex around sync_egress_firewall; poison-tolerant), and
   - the sync that launches must ALSO be protected: either pass the launching container's own rules
     as a protected owner to the NEXT sync via a short-lived pending-launch registry (in-process
     set consulted by the carry filter), or order `docker run`'s container creation before the sync
     completes — simplest sound option: the launching sync records its container name in a process
     global "recently launched, pending start" set; the carry filter treats pending names as running;
     entries expire when `docker ps` reports them or after a short bound. Test the interleaving.
   - `live=None` case: scan BOTH generations for running-owned rules instead of carrying nothing.
   - Fix the 11A §2 sentence you added: it claims untagged/foreign rules are carried verbatim;
     the code DROPS them (correct behavior) — make the spec text say the code's rule.
   - Legacy cleanup: the pre-generation `FACTORY-Egress` chain + its DOCKER-USER jump are never
     retired (parse loops only know `-A`/`-B`). Retire legacy chain/jump once in convergence.

4. **Infra-fault bound blind to pre-launch faults; park key creeps after resume** —
   `crates/factory-orchestrator/src/worker.rs` (`infra_failure`, `enforce_infra_bound`,
   `infra_fail_streak`). Pre-run-row faults keep run_id `prelaunch`, so the tail-dedup key
   `infra_failed:{task}:prelaunch` pins ONE Infrastructure event in the replay forever — streak
   stays 1, task spins in place indefinitely (the exact failure the bound stops). Post-resume,
   `infra_bound:{id}:{streak}` collides with the previous cycle's spent key: the packet+"parked"
   log fires for an UNPARKED row and the bound creeps +1 per bounce cycle. Fix: make fault keys
   monotonic (replay length or last event seq), act on `record`'s bool before logging/packeting,
   and count the `AgentRunInterrupted` launch-fault shape the bound currently resets. Test both
   the prelaunch spin (streak crosses the bound and parks) and the resume cycle (bound exact).

5. **recheck.yml bootstrap hard-fail** — `git show "$BASE_SHA:scripts/test_check_pr_policy.py"`
   under `set -eu` dies 128 for any PR whose base predates f585bf8. Make it a loud, tolerated
   probe (`git cat-file -e` first; print a SKIP line and run the judge without the base test suite)
   so the bootstrap window produces a real verdict, not an infra red.

## Minor

6. **Redactor over-redacts compact JSONL** — `crates/factory-store/src/redaction.rs` `named_line`:
   after the fix-8 key-quote acceptance, the value run (maximal non-whitespace) swallows the rest
   of a compact JSON line (`"NAME":"abc","model":"opus"` eats `","model":"opus"`). Stop the value
   run at `"` when a quote opened it, or at `,`+quote boundaries for JSONL; pin multi-field lines
   in tests (assert the following fields survive).

7. **PEM stray-END fallback leaks the body** — `pem_block_spans`: require the END LABEL to match
   the BEGIN label, scan forward for the next END (don't abandon on the first non-matching one);
   bound the block distance (reject spans crossing more than N lines). Test interleaved-END shape.

8. **Boot/stop sweep swallows store faults as "0 revoked"** — `revoke_all_open_tokens` in
   `crates/factory-orchestrator/src/flow.rs`: return Result (or log a loud REVOKER-FAULT line
   the boot path prints instead of "0 stale") — "nothing survives a daemon bounce" must not fail
   silently.

9. **Factory registry entry gaps** — `config/repos.toml` factory entry: add `"Makefile"` to
   `protected_paths` (it defines the gate commands; DiscordMod already protects it); decide
   `review-guide/**` + `AGENTS.md`: either protect them (matching 11A §7's claim that scoring
   config is "protected in every repo") or add the honest one-line deviation to 11A §7 naming
   13A §6. Make the claim and the entry agree.

10. **pr_body ships DiscordMod's checklist on factory PRs** — `crates/factory-github/src/lib.rs`
    `pr_body`: source the checklist from `cfg.required_checks`/`cfg.checks` (factory AGENTS.md has
    no §9/§10 floorplan rules). Update callers/tests.

11. **13A §4 CI set stale** — spec says 3 crates; the workflow runs 5. Sync the doc.

12. **PAT asymmetry line** — 13A §1: add one sentence that git transport is per-repo deploy key
    while the GitHub API credential is the single daemon PAT; note the ops requirement that the
    PAT must cover both repos (or the factory PR API path InfraFaults).

13. **Hygiene** — remove the duplicate compose mount of the discordmod deploy key if unused, or
    have the registry discordmod entry use it; keep `forge_task_state` but mark `#[doc(hidden)]`/
    add a debug_assert that production never calls it (public apply-bypassing UPDATE on a protected
    crate).

## Definition of done

- `make fmt && make clippy && make test` green; every behavior fix ships with its test.
- Items 1–5 fixed; 6–13 fixed or honestly deviated in-spec.
- Then: branch `m4-review-fixes` from current master HEAD, push, open the PR (per the header),
  both plans/ review files committed, PR body declares protected paths via the marker, and print
  a per-item summary + the PR URL.
