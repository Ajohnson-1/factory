<!-- factory task 61 · plan-hash b7509d3ea1974fc4fcbecdebdcb6d071c77aae4e3926572e5084016155bc0d7a -->

# Implementation evidence

## Evidence

Gates (cargo 1.100.0 in-container; docker CLI/socket absent so the Makefile's docker wrapper could not run — the cargo commands ARE the Makefile's, task-46 precedent): 'cargo fmt --all -- --check' exit 0; 'cargo clippy --workspace --all-targets -- -D warnings' exit 0; 'cargo test --workspace' exit 0 → 613 passed / 0 failed / 23 binaries (pre-change baseline 586 per task-46 evidence; +27 new). 'cargo test -p factory-core trust::' → 27 passed 0 failed, all names observed ok. RED proof (AGENTS.md rule 5, mutation): broke overlap oracle (trust.rs:151 'if false &&'), regressions gate (:359 '|| true'), drift revocation (:425 'if false &&') → 5 FAILED (class_intersecting_protected_paths_is_invalid, graduation_requires_zero_regressions, graduation_requires_every_gate, rung_b_requires_ninety_days_at_l1_clean_and_human_act, revokes_on_scope_drift); reverted → green. Inertness: 'grep -rn "trust::" crates/' zero hits outside trust.rs; 'grep -n Trust event.rs state.rs' empty (no new TaskEvent/TaskState); config/repos.toml + factory-cli/orchestrator/store/verify diffs empty; awk scan of non-test trust.rs for io/async/clock/println → empty. Spec↔test 1:1: all 27 cited test names exist (comm cross-check); only unreferenced symbol is fixture helper rung_b_ready. SVG parse-verified (xml.dom.minidom). Commit blocker: 'git add' → 'error: insufficient permission for adding an object to repository database /home/factory/factory/.git/objects'; touch probe into objects fanout → EACCES; CapEff=0000000000000000; uid_map '0 100000 65536'; git diff --cached empty (clean rollback); refs/heads/factory/task-61 exists at base f5869e2; 61fac20 (task-53) contains that task's untracked artifacts + record docs, proving host-side drive commit. Would-not-catch: no gate exercises a live daemon (nothing is wired — that is the point), the evidence-hash computation and store queries that will fill Evidence at activation do not exist yet, and the spec's prose citations were verified against files read this session but not re-checked by a tool.

## Risk

Worst case if shipped: nothing — the module is inert (zero callers outside its tests), no event/state/registry/CLI surface changed, daemon behavior byte-identical (existing 586 tests green). A wrong rule inside an inert predicate is latent: it surfaces only at a future activation, where the 27 tests plus the spec's F1–F7 falsification criteria are the named guards. The spec itself could mislead a future reader into thinking the ladder is live — 15A §0 declares PROPOSAL/unenforced and §11 lists what ships.

## How to revert

The single host-side commit on factory/task-61: 'git revert <sha>' (or delete the four files / drop the branch before a PR is opened). No config flip or feature flag exists — nothing is wired, so there is no runtime behavior to switch off.

## Visual evidence

```mermaid
stateDiagram-v2
    L0: L0 human-approve + human-merge (default)
    L1: L1 auto-approve, human merges
    L2: L2 auto-approve + auto-merge
    [*] --> L0
    L0 --> L1: rung A evidence (≥20 tasks ∧ ≥90d, all gates clean)
    L1 --> L2: rung B (≥90d at L1, clean, ≥3 audit draws) + human branch-protection act
    L1 --> L0: any single trigger / staleness / rules-changed
    L2 --> L0: any single trigger / staleness / rules-changed
    L0 --> L0: re-graduation needs a fresh full window
```

