# M4 review findings (2026-12-02) — fix list

Independent review of the M4 range (`ce0d1b5..HEAD`) against `docs/specs/11A-execution-security.md`.
Working tree was clean at HEAD `c0f862` (tests 238/238 green — keep them green). Fix every finding
you can; if you deliberately skip one, say why in your final summary. Do NOT weaken a spec to match
the code — fix the code to match 11A, or record an explicit deviation note in the spec.

Ground rules (AGENTS.md): never run cargo/omp/builds on the host — gates are `make test`,
`make clippy`, `make fmt` (they shell into containers; run them only from the repo root).
`factory-core` behavior changes need a failing-then-green test. Enforcement stays mechanical.
Run `make fmt` after edits; run `make test` + `make clippy` before you finish. Commit your work
when green (one commit per fix or a tight series, messages like the existing history).

## Major

1. **Egress chain rebuild is non-atomic, transiently fail-open** —
   `crates/factory-exec/src/egress.rs` (`firewall_rules` + `sync_egress_firewall`): `-F` then ~8
   separate `iptables` processes ending in the final DROP. A flushed `FACTORY-Egress` falls through
   `DOCKER-USER` to docker's accept: every container ALREADY running on `factory-task-net` gets full
   egress during the rebuild (~100–300 ms), on every launch (concurrent reviewer/pr-agent launches
   make this routine). A mid-rebuild abort or daemon SIGKILL leaves the chain without its DROP rule
   until the next successful sync. Fix: build the full rule set under a temporary chain name and
   re-point the jump atomically, or drive the whole chain through one `iptables-restore`
   transaction (note: iptables-nft accepts `iptables-restore` format from stdin — pick the boring
   correct one and test the protocol, see (c) below for what is untested today).

2. **One global chain = last-launcher-wins targets** — same file: every launch rebuilds the single
   `FACTORY-Egress` chain from its own spec, but target sets differ by identity (implementer:
   github+llm+registry; reviewer: github+llm; check container: registry, no llm). A concurrent
   launch silently drops another live container's openings or grants it another's. "Per-role egress"
   (11A §2) is only enforced for whichever container synced last. Fix direction: per-role chains
   keyed by the resolved-target-set (one chain per distinct egress set, per-container jump by
   source IP), or union-of-live-launches with a recorded reconciliation. Whichever you pick,
   make it testable without a live daemon.

3. **Subnet pin never verified, comment claims it is** — `egress.rs` `ensure_task_network`: the
   inspect-success path is `if inspect.success() { return Ok(()); }` — no subnet read — yet the doc
   claims "the next launch's inspect confirms the subnet pin". If `factory-task-net` exists with a
   foreign subnet, the `-s 172.30.0.0/16` jump matches nothing: ALL task traffic unpoliced with a
   green daemon. Fix: on inspect success read the network's subnet via `docker network inspect
   --format '{{range .IPAM.Config}}{{.Subnet}}{{end}}'` and refuse the launch unless it equals the
   pinned subnet.

4. **PR body breaks out of the re-check heredoc** — `.github/workflows/recheck.yml`:
   `BODY="$(cat <<'PR_BODY_EOF' … ${{ github.event.pull_request.body }} …"` substitutes the Actions
   expression before bash parses; a body line exactly `PR_BODY_EOF` ends the heredoc early and the
   rest of the body is parsed as shell inside the judge job — arbitrary code execution from
   agent-shaped PR text (§1 threat model), turning the mechanical backstop advisory. Fix: pass the
   body via `env: BODY: ${{ github.event.pull_request.body }}` — env assignment performs no shell
   parsing.

5. **The judge script runs from PR head and is unprotected** — `recheck.yml` runs
   `python3 scripts/check_pr_policy.py` from the merge commit; the base-commit trick covers the
   GLOBS only. A self-PR rewriting the judge to `sys.exit(0)` passes with zero declaration.
   Fix: mark `scripts/check_pr_policy.py` protected in the factory registry entry's policy story —
   the factory entry doesn't exist in `config/repos.toml` yet, so at minimum add the finding as a
   header note in recheck.yml + a docs note in 11A §4, so the entry lands with the judge protected
   (state it explicitly: the judge FILE is protected policy in every entry that carries the job).

6. **Daemon ↔ CI declaration languages don't match** — `crates/factory-orchestrator/src/flow.rs`
   protected-gate body emits `## Protected paths touched` (no colon; the CI script's
   `MARKER = "Protected paths:"` in `scripts/check_pr_policy.py` never matches) and lists exact
   PATHS, while the script demands the matched registry PATTERNS (`deploy/**` is not a substring of
   `deploy/docker-compose.yml`). A daemon-generated Tier-3 protected PR fails its own re-check — the
   exit run passed only because bodies were hand-edited (`docs/m4-exit-runs.md`). Fix: when building
   the extended Tier-3 plan/PR body, emit the marker line the script requires followed by the
   matched `cfg.protected_paths` patterns, and test that a generated body round-trips through
   `check_pr_policy.py`'s matching rules (port the glob matcher call or assert marker+patterns
   presence with the same semantics).

7. **Stale-row merge closeout clobbers the real PR number with 0** —
   `crates/factory-orchestrator/src/review.rs` `merged_closeout`: from `Implementing` it appends a
   synthetic `PrCreated { pr_number: 0 }` under key `m3:prcreated:{id}:{sha}`; the real event used
   key `pr:{id}:{number}` (`flow.rs`), so it is NOT deduped, and `record_in` in
   `crates/factory-store/src/sqlite.rs` runs `UPDATE tasks SET pr_number = 0` unconditionally —
   task 9's merged row now records PR #0. Fix: thread the real `pr.number` through
   `merged_closeout` (the caller `observe_merge` holds it) and add a test that drives
   `merged_closeout` through `store.record()` and asserts `tasks.pr_number` (the existing extension
   test walks `apply()` only and misses the column write).

## Minor

8. **Redaction misses the JSON-quoted key shape** — `crates/factory-store/src/redaction.rs`
   `named_line`: after a case-insensitive NAME hit it requires `:`/`=` immediately (spaces/tabs
   only), so JSONL's `"NAME":"value"` (a quote between name and colon — the dominant shape in omp
   traces) never matches, and pass 3's `quoted_secret_tail` has the same gap. Values pass 1 cannot
   resolve verbatim survive unredacted. Fix: allow an optional quote BEFORE the `:`/`=` as well,
   and add tests for `"NAME":"value"` and `NAME":"value` shapes.

9. **PEM bodies survive redaction** — `redaction.rs` `private_key_spans` replaces only the
   `-----BEGIN … PRIVATE KEY-----` header; the base64 body (the key itself) stays in the corpus.
   Fix: redact from BEGIN to END (inclusive) when the framing appears in the same stream (the
   redactor sees the complete body at once, so spans may cross lines), else document precisely why
   not.

10. **"Nothing survives a daemon bounce" has a hole** —
    `crates/factory-orchestrator/src/worker.rs` boot/stop revoke loops iterate `open_tasks()` only;
    a crash between a terminal-event append and the adjacent `revoke_task_tokens` leaves a live
    0400 PAT copy + open `token_mints` row no sweep revisits. Fix: boot revoke should sweep every
    un-revoked mint regardless of task state (the `token_mints` table knows them all). Make the
    `sqlite.rs` docstring honest while you are there (it references a "TTL sweeper" that does not
    exist — implement the expiry sweep or remove the promise).

11. **Token file world-readable before chmod** — `crates/factory-github/src/lib.rs` `mint_token`:
    `fs::write` (0644 & umask) then `set_permissions(0400)` — window. Fix: create via
    `std::os::unix::fs::OpenOptionsExt::mode(0o400)` from the start. Related: `DockerSandbox::run`
    (`crates/factory-exec/src/lib.rs`) refuses a non-file token bind but never checks the mode is
    actually 0400 as §5 pins; add the check + test.

12. **Convergence stop rule contradicts its doc** — `egress.rs` `resolve_to_convergence`: doc says
    "two consecutive" quiet rounds, code returns on the first. A shuffled (non-cyclic) DNS pool can
    stop early and re-introduce the exit-run (a) defect-3 failure. Fix: implement two consecutive
    quiet rounds (keep the cap), sync doc + test pin.

13. **`FACTORY_EXEC_NO_FIREWALL` disables on any value** — `factory-exec/src/lib.rs`: `.is_none()`
    means `""`/`"0"` silently drop the firewall. Fix: treat only a truthy value (or exactly `"1"`)
    as on; document.

14. **Any-state merge observer races the drive** — `worker.rs` catch-all `_` arm: a human head push
    during `Implementing` flips the row to `PrOpen` mid-drive via `PrUpdated`; the later `PrCreated`
    append fails as an invalid transition (`flow.rs` `record_keyed`), aborting before
    `finish_drive` cleanup — one failed drive + late token revoke per push until the next tick
    self-heals. Fix: skip the observer when the drive is about to dispatch from that row (or make
    the drive re-check state before appending `PrCreated`/treat that specific invalid as adopted-PR
    success). Add the integration test the gap lacks.

15. **Re-check crate set misses the spec construction** — `.github/workflows/recheck.yml` runs
    `cargo test -p factory-exec -p factory-verify -p factory-core` only; the launch-spec
    CONSTRUCTION tests live in `factory-orchestrator` and `factory-cli` (§3 demands the spec gate
    be re-checked in CI against the construction). Fix: add `-p factory-orchestrator -p
    factory-cli`.

16. **Cross-repo glob union** — `scripts/check_pr_policy.py` `parse_protected_globs` merges every
    `[[repos]]` block's `protected_paths` and judges any PR against all of them (factory #1 was
    flagged by DiscordMod's `Makefile` glob). Fix: scope selection to the entry whose github
    owner/repo matches the PR (pass owner/repo in as args or env from the workflow), and test both
    the scoped match and the no-entry-for-this-repo case (skip, not judge-by-union).

17. **pr-agent mounts host root read-only at /work** — `crates/factory-agent/src/pr_agent.rs`
    (`worktree: PathBuf::from("/")`): that identity can read `/work/home/…` (host keys, tokens
    dir); `spec_violations` cannot catch it (worktree mount is exempt at `/work`). Fix: either
    narrow the bind to the actual checkout being reviewed, or record an explicit deviation note in
    11A §2 next to the pr-agent advisory-credential note. Prefer the narrow bind if the review only
    needs the worktree.

## Nits

18. `crates/factory-exec/src/lib.rs` `TaskSpec::token_file` doc still claims `docker_args` emits it
    after the mounts (7fc70b3 removed that — the doc invites a duplicate re-add). Sync the comment.
19. `egress.rs` `resolve_egress`: the resolver-reachability paragraph is duplicated verbatim
    (once above the loop, once inside). Collapse.
20. `worker.rs` boot purge clears `trace_path` even when `remove_file` failed → orphan file with no
    retry path. Keep the row selected (exclude failed deletes from the clear list).
21. `redaction.rs` purge SQL hard-codes `?2, ?3, ?4` against the 3-element `PURGE_EXEMPT_STATES`;
    generate the placeholders from the array.
22. `crates/factory-cli` tests mutate process-global env (`FACTORY_CONFIG`,
    `FACTORY_LLM_API_BASE`) — races any future env-reading test in the same binary. Acceptable
    today; if trivial, isolate (serial guard or pass paths directly).
23. `flow::effective_spec` duplicates the reviewer guide mounts and `agent_spec_env` re-implements
    `factory_agent::build_spec`'s env merge; `review.rs` re-inlines `flow::llm_egress`. Single
    source of truth where cheap.

## Missing coverage to add while fixing (each maps to a finding above)

- `sync_egress_firewall` execution protocol (skip-next guard, `-N` already-exists tolerance,
  fail-closed abort, atomicity) — needs a command-runner seam so the protocol is testable without
  a live daemon (this also unlocks finding 1/2 tests).
- `resolve_egress` and `ensure_task_network` (needs injectable lookup/status).
- `check_pr_policy.py`: zero tests today. Add a small pytest-free stdlib test script (or unittest
  module) covering: marker presence/absence, pattern-vs-path matching semantics, scoped repo
  selection, the `PR_BODY_EOF` breakout input, and diff collection against a seeded temp git repo.
  Wire it into recheck.yml's second step and `make test` is NOT required (CI runs it) — but note it
  in the docs where the judge is described.
- Protected gate: a flow-level test that the gate PREVENTS the push (currently only unit tests of
  the delta body and the state arm).
- Boot revoke across a terminal-but-unrevoked crash window (finding 10's test).

## Definition of done

- `make fmt && make clippy && make test` green (238+ tests; every behavior fix above ships with
  its test).
- Findings 1–7 fixed in code; 8–17 fixed or explicitly deviated-in-spec; nits at your judgment.
- Final summary: per finding — fixed how (file + test), or why skipped.
