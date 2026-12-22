<!-- factory task 68 · plan-hash a6a668067a9a0c137c556382afef03788c28061901457569fdaee352efca281c -->

# Implementation evidence

## Evidence

Gates (task container, cargo direct): cargo fmt --all --check → clean; cargo clippy --workspace --all-targets -- -Dwarnings → clean, exit 0; cargo test --workspace → 622 passed / 0 failed (factory-store 72 incl. 6 new settings/metrics tests, factory-cli 20 incl. daemon boot-overlay + pinned status-output tests, factory-web 4 lib + 6 hermetic API tests). Plan test strategy items 1-13 all present and green. Regression fix proven red-then-green: with the tasks.rs fix disabled, the new assertion failed with 'no TUI-named verbs the endpoint cannot act on: ["resume","abandon","cancel","escalate_resume","escalate_abandon"]'; green with it. E2E smoke against the real factory binary + fixture DB (8 tasks, replayable event chains, judge TSV): /api/metrics numbers EQUAL factory status on the same DB (outcome 1/2 regressed watched 7d; merged 7d 2/webrepo target ≥3; drift 0/2 + 0/6; overhead Tier2 4000/12000 ratio 0.3 threshold 3; judge means + model openjev from the TSV); all eight Q7 verbs appended CLI-identical events + dedup keys (task_events verified: takeover:2, resume:2, answer:7:<rfc3339>, escalate:3:<rfc3339>); cancel on Merged → 409 with zero events; escalate_abandon from Implementing → 409; verb=stop → 400; six invalid settings shapes → 400 with settings_values/settings_audit counts unchanged (0,12 → 0,12); valid saves → 200 + audit rows with header actor; rollback to seed and to audit → 200; hardening: malformed request line → 400, chunked → 400, 5MB body → 413, server stayed up; / served the UI with all four view sections. Commit blocker evidence: git hash-object -w → 'insufficient permission for adding an object to repository database'; eval commit bridge → 'Could not create named temp file in …/objects'; stat: objects + refs/heads/factory owner 1000:996 mode 755, id uid=0, uid_map '0 100000 65536'. Would NOT catch: daemon-side behavior of the boot overlay against a live registry (covered by unit test over temp dirs, not the real /opt path), compose network reachability of the service (needs the host), and rendered-JS behavior of the UI (no browser/rasterizer/egress in this container — visual limit declared; UI verified via raw HTTP + source/field-name cross-check).

## Risk

Blast radius is bounded: the new service is compose-network-internal with no published port (LAN-direct access impossible by construction), Caddy-fronted; settings writes are SQLite-only (web never touches toml/prompts/compose.yaml); the daemon boot overlay rewrites only container-local baked paths and only when DB overrides exist (empty store = byte-identical files); illegal task transitions are rejected by the existing state machine with nothing written. Worst case if shipped: a bad repo-knob save that passes validation changes orchestrator tuning on the next daemon restart (mitigated: full-document parse_registry re-validation + read-only policy fields); the hand-rolled HTTP server is the novel attack surface, mitigated by strict parsing, 4 MiB cap, chunked rejection, connection isolation, and the internal-only binding.

## How to revert

Revert the factory(task-68): impl commit on the branch (git revert <sha>) or drop the branch before merge; no feature flag exists. Runtime-only undo: 'docker compose stop factory-web' removes the service entirely (nothing else depends on it); settings overrides already saved live in the settings_values tables and can be cleared via the UI rollback or 'DELETE FROM settings_values' — the daemon's next boot then re-materializes the seed files (byte-identical to baked when no overrides exist).

## Visual evidence

![factory web topology + settings lifecycle: Caddy edge (strips inbound identity header, sets x-forwarded-user) → compose-network-internal factory-web:4380 (expose only, no ports entry) → shared factory-home SQLite volume; daemon boot overlay seeds/overlays/materializes effective registry+prompts into container-local baked paths](https://github.com/Ajohnson-1/factory/raw/factory/task-68/docs/factory/task-68/images/web-ui-architecture.svg)

```mermaid
flowchart LR; subgraph settings lifecycle [Q3] W[web PUT /api/settings] -->|validate first: reject writes nothing| SV[(settings_values pending)] SV --> A[settings_audit row] W --> EV[(settings_effective)] D[daemon boot] --> S[seed_if_empty] S --> O[overlay pending onto seed] O -->|overrides exist| M[atomic materialize baked registry/prompts, container-local only] D --> SNAP[record_boot_snapshot] SNAP -->|effective vs pending + drift flags| UI[settings page badges]
```

