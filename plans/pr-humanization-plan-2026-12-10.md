# PR humanization plan (2026-12-10)

Make factory PRs readable by humans: a short title, a compact body with
visual evidence near the top, and the agent-facing record moved out of the
PR body into `.md` docs committed on the task branch.

## Problem (observed)

- PR titles come out as paragraphs: the title is the first prose line of the
  planner's summary, which usually opens with a context paragraph.
- The PR body is a document dump: the ENTIRE plan markdown under `## Plan`,
  the ENTIRE implementer evidence under `## Evidence`, then plan-hash,
  `Protected paths:`, the checklist, and the image LAST.
- Agents never read the PR body. The implementer prompt embeds the plan body
  (`flow.rs` `implementer_prompt`), the reviewer prompt embeds plan body +
  hash + acceptance criteria from the store (`review.rs` `reviewer_prompt`).
  The only machine reader of the body is the CI judge
  (`scripts/check_pr_policy.py`), which needs exactly one thing: the
  `Protected paths:` marker plus every matched glob after it. The body is
  human-facing real estate used as storage.

## Decisions (human, 2026-12-10)

1. Record docs live at `docs/factory/task-<id>/{plan,evidence}.md`.
2. Keep the `factory(task-N):` PR title prefix (traceability, 14 chars).
3. Body opener = planner title line + the implementer's one-sentence
   `summary` verdict field.
4. More visual evidence is better: mermaid diagrams and images render into
   the PR body and the evidence doc.

## Design

### 1. Short title, owned by the planner

- `prompts/planner.md`: add a REQUIRED `title` field to the plan verdict:
  one line, imperative, ≤72 chars, no trailing period — "this becomes the PR
  title and commit subject; the details stay in `summary`".
- `PlannerVerdict` (`factory-agent/src/lib.rs`): add `title: Option<String>`
  (unknown fields already tolerated); parse test for the new field.
- `assemble_plan_md` (`flow.rs`): prepend the title as the first heading —
  body becomes `# {title}\n\n## Plan\n\n{summary}…`. The title rides inside
  the hashed body, so the approval hash binds the exact title that ships.
  Same-input-same-bytes property unchanged; `parse_acceptance_criteria`
  and `extend_plan_md*` unaffected (they key on `## ` sections).
- `plan_title(body)` (new, `flow.rs`): first line starting with `# `, minus
  the marker; legacy bodies (old `# Plan` heading, no title) fall back to
  today's `approved_first_summary_line`. Mechanical guard for a chatty
  planner: collapse whitespace/newlines, strip leading `#`/`- `, truncate
  at 72 chars + `…`.
- Used at `flow.rs:1599` (PR title) and `flow.rs:1409` (commit subject),
  both as `factory(task-N): {title}`.

### 2. Agent/human record docs committed on the task branch

Before `commit_all` (`flow.rs` step 5), the orchestrator writes into the
worktree:

- `docs/factory/task-<id>/plan.md` — the approved plan body verbatim
  (including any approved drift / protected extensions), under a small
  header: plan hash, tier, protected decls.
- `docs/factory/task-<id>/evidence.md` — implementer evidence, risk,
  how-to-revert, and the visual evidence (section 4).

`docs/factory/**` is unioned into the scope at the drift check
(`flow.rs:1412`) as a constant — never planner-declared — so the record
docs never trip the scope-drift gate. Re-pushes (M3 §7 fix batches) rewrite
them each drive, so they stay fresh. After merge they live in the repo
permanently: the durable record for agents and humans.

### 3. Human-first PR body

New `pr_body` (`factory-github/src/lib.rs`), in this order:

```
![factory-task](https://github.com/Ajohnson-1/factory/raw/master/images/pr-placeholder.svg)

{title}

{implementer summary sentence}

Plan: docs/factory/task-<id>/plan.md · Evidence: docs/factory/task-<id>/evidence.md · plan-hash `{hash}`

Protected paths: {decls}

### Visual evidence

{mermaid blocks and inline images, section 4}

### Pre-merge checklist

- [ ] {gate}
…
```

- Image FIRST (satisfies the `pr-images` rule: inline `![...](...)` present,
  no `raw.githubusercontent.com` — private repo, the proxy fetches without
  auth). Placeholder until the M3 committed-PNG pipeline.
- REMOVED: the full plan markdown and the full evidence dump. Replaced by
  links to the committed docs.
- KEPT verbatim: the `Protected paths:` marker line (the CI judge runs
  judge+registry from the BASE commit; moving the marker into a doc would
  mean rewriting that enforcement — not worth it for one line), the
  checklist (it is the human's confirm list), the plan-hash (one short line,
  traceability).
- New signature: `pr_body(title, summary_line, plan_doc, evidence_doc,
  plan_hash, protected_path_decls, checklist, visuals)`.

### 4. Visual evidence

- `ImplementerVerdict` (`factory-agent/src/lib.rs`): add
  `visuals: Option<Vec<VisualEvidence>>` where
  `VisualEvidence = { kind: "mermaid" | "image", source: Option<String>,
  path: Option<String>, caption: Option<String> }`.
- `prompts/implementer.md`: evidence rule extended — include visual evidence
  wherever it helps a human reviewer: mermaid diagrams (flow, before/after,
  architecture) as fenced source; for UI work, commit screenshots to
  `docs/factory/task-<id>/images/` (committed work survives; anything
  outside git does not) and reference them by path.
- Mechanical validation (never trust the agent's claim): every `image`
  visual MUST exist in the worktree at PR-build time and live under
  `docs/factory/task-<id>/images/`; `mermaid` source passes through as a
  fenced block (markdown, no injection surface). Invalid visuals are
  dropped with a logged warning, never fail the drive.
- Rendered twice: the PR body `### Visual evidence` section and
  `evidence.md`. Images use
  `https://github.com/{owner}/{repo}/raw/{branch}/docs/factory/task-<id>/images/<file>`
  (proxy-safe on a private repo; the branch exists by PR time).
- `prompts/planner.md`: the planner MAY include mermaid diagrams in the plan
  summary (they render in `plan.md` on GitHub).
- Visuals ride the same lifecycle as `evidence` (built from the current
  drive's verdict at PR time; recomputed on re-push).
- Dependency note: the runner images carry no browser tooling today, so real
  UI screenshots need headless-browser tooling in the runner image — that is
  the M3 image-pipeline follow-up. This change ships the PIPELINE: mermaid
  always works, and any image an agent manages to commit renders.

## Contract updates (same change, per repo rules)

Tests (failing-then-green where behavior changes):

- `factory-github` pr_body tests: `pr_body_carries_all_gate_artifacts`,
  `pr_body_checklist_is_the_repos_own_gates`,
  `pr_body_carries_the_ci_declaration_line` re-pointed at the new shape;
  image-order test (`lib.rs:1077`) flips to "image is the first line";
  pr-images gate test (`lib.rs:1029-1032`) unchanged (image present, no raw
  host); NEW: body carries no full plan/evidence text (bounded length, no
  `## Plan` section), visuals render, invalid image path dropped.
- `factory-agent`: `title` parse test; `visuals` parse test.
- `flow.rs`: `assemble_plan_md_is_stable_and_carries_the_bound_content`
  updated for the `# {title}` heading; `plan_title` unit tests (new body,
  legacy `# Plan` body, over-long title truncation);
  `protected_delta_and_pr_body_pass_the_ci_judges_matching_rules`
  (`flow.rs:2821`) stays valid — marker + patterns unchanged; drift-scope
  test for the `docs/factory/**` union.
- `scripts/test_check_pr_policy.py`: UNCHANGED (judge untouched).

Docs updated in the same change:

- `prompts/planner.md`, `prompts/implementer.md` (verdict contracts).
- `docs/specs/13A-self-modification.md` §2 / `11A` §3: marker statements
  remain true; add a sentence that the body is human-first and the record
  docs are the canonical agent-facing copy.
- This plan doc lands in `plans/` (done).

## Verification

- `make test`, `make clippy`, `make fmt` in-container (never host cargo).
- Judge suite (`scripts/test_check_pr_policy.py`) run unchanged.
- End-to-end smoke: one real task drive producing a PR; inspect title
  length, body shape, doc links, and (if the task touches UI) a rendered
  visual.

## Out of scope

- Runner-image browser tooling / real screenshot capture (M3 image pipeline).
- Replacing the placeholder image (stays until the M3 PNG pipeline).
- Any change to `scripts/check_pr_policy.py`, `recheck.yml`, or the
  protected-path gates.

## Implementation status (2026-12-10)

Implemented as specified. Changed files:

- `crates/factory-agent/src/lib.rs` — `PlannerVerdict.title`,
  `ImplementerVerdict.visuals` + `VisualEvidence`; parse tests.
- `crates/factory-github/src/lib.rs` — `pr_body` human-first rewrite
  (image first, title + one-line summary, record-doc links, `Protected
  paths:` line, visuals, checklist); `PrVisual`/`render_visuals`;
  `task_docs_dir`/`task_raw_url`/`task_doc_links`/`RECORD_DOCS_SCOPE`.
- `crates/factory-orchestrator/src/flow.rs` — `assemble_plan_md` binds the
  title as the first heading; `plan_title`/`plan_title_from_summary`/
  `summary_line` (+`normalize_title`/`truncate_at`); `write_record_docs`
  (`docs/factory/task-<id>/{plan,evidence}.md` before `commit_all`);
  `collect_visuals` (worktree-validated); `docs/factory/**` drift exemption;
  PR title + commit subject from `plan_title`.
- `crates/factory-orchestrator/src/review.rs` — repaired 4 `PrState` test
  literals that were missing the `closed` field (pre-existing breakage from
  the master merge, unrelated to this plan; the field is only read on the
  `!merged` branch, fixtures set `closed: true`).
- `prompts/planner.md`, `prompts/implementer.md` — verdict contracts.
- `docs/specs/13A-self-modification.md` §2 — human-first body note.

Verification (in-container, never host cargo):

- `factory-github` 46 passed, `factory-orchestrator` 91 passed,
  `factory-agent` 43 passed — 0 failed.
- `clippy --all-targets -Dwarnings` clean on all three crates; `fmt --check`
  clean on all three.
- Judge suite `scripts/test_check_pr_policy.py` 15 passed (judge untouched).
- End-to-end drive NOT run: the live daemon (`factory-factory-1`, task 32
  in flight) runs the pre-change binary; a new-code drive needs a daemon
  rebuild + restart, which would interrupt the in-flight task. Deferred to
  the next daemon cycle.

Note: a concurrent session is adding `sync_base_branch` to
`crates/factory-git/src/lib.rs`; its in-progress test
`sync_conflict_aborts_whole_and_leaves_the_tree_alone` is red (returns
`Blocked`, expects `Conflict`). That crate is outside this plan's scope and
was left untouched.