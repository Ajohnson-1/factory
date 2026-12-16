<!-- factory task 49 · plan-hash 26cbe9ee2be5f30eef8939366eba20ecf82031d7f0c7f34394f0ad52f6b911ce · tier Tier3 -->

# Add the C-M11 reviewer replay scorer with a --min-score keep gate

## Plan

# C-M11: reviewer replay scorer with a `--min-score` keep gate

## Context

Gap G3 (`research/ai-evals-course-gap-report-2026-12-14.md:254`): prompt/model changes land unmeasured — `prompts/README.md:61-67` declares the C-M11 scoring hook out of scope, and no replay scorer exists in `scripts/`. The fix the report prescribes: *"Build reviewer replay: frozen diffs from past tasks are fixed inputs — score old vs. new prompt on capability (blocking-finding tasks) + known-good (merged clean) sets before merge."*

What already exists (verified in repo + Trilium):

- **Legacy design precedent**: `docs/factory.md` §"Reviewer replay scoring (C-M11)" specifies the JS-era instrument this task ports: committed case set next to the prompts, `curated` flag = expert sign-off (only curated cases scored), `findingsMustInclude` substring matching, `eval-run --min-score <baseline>` (exit 1 = score dropped = don't keep), `--dry` harvest (`eval-seed`, dedupe by id, curated edits never clobbered), key-stable report, *no CI job runs it* (pre-merge operator act). Trilium search found no prior C-M11 plan in `notes/factory/` — this is the first; `notes/factory/handoffs/m5-next-2026-12-03.md` supplies the operative constraints (runtime eval artifacts gitignored because the self-driver dirty-check counts untracked files; PR body carries `Protected paths:` marker).
- **The replayable surface**: reviewer roles ARE replayable — `spot_audit_pass` (`crates/factory-orchestrator/src/review.rs:1441`) already re-runs one reviewer role against a frozen merged SHA outside the round machinery. `reviewer_prompt` (`review.rs:1600-1635`) is the exact prompt assembly to mirror: role prompt file + constraint block (frozen SHA, base branch, diff instruction, `head_sha` echo rule, plan body + hash, acceptance criteria via `parse_acceptance_criteria` = `- ` items under `## Acceptance criteria` until the next `## `).
- **Verdict contract to mirror**: `ReviewerVerdict`/`parse_reviewer`/`extract_verdict_json` (`crates/factory-agent/src/lib.rs:573-845`): last ` ```json ` fence (or trailing bare object), `status ∈ {approve,changes,escalate}`, severity/class snake_case vocabularies validated, `head_sha` echo must match. `Finding::blocks()` (`crates/factory-core/src/finding.rs:58`): `class==blocking_defect || severity ∈ {blocking,security}`.
- **Dataset**: `factory export laya` lines (`eval/laya-x.jsonl` shape, `crates/factory-cli/src/main.rs:1190`) carry everything a case needs except the diff body: `task_id, repo, prompt, tier, state, events[], plan_versions[], runs[], findings[] ({id,head_sha,finding{reviewer,file,line,severity,class,rationale,...}}), verdicts[], escalations[], outcome_regressions[]`. Sample check: tasks 5 & 9 have blocking/security findings (capability), tasks 1 & 3 are Merged with 0 findings / 0 regressions (known-good).
- **Script conventions**: `scripts/run_eval.py` (JSONL cases, `PASS/FAIL/SKIP` lines, exit 2 = unreachable endpoint outranks 1 = judgment FAIL) and `scripts/judge_openjev.py` (`resolve_api_key`: `OPENJEV_API_KEY` → `PROVIDER_SUSHI_API_KEY` from `/opt/discordmod/.env`; `/models` probe before any call; TSV report `eval/judge-report-<stamp>.tsv`). `scripts/test_check_pr_policy.py`: stdlib-unittest script tests, runnable from a plain checkout, throwaway-git-repo integration style.
- **Model endpoint**: the reviewer-class model is the omlx server — compose.yaml: `FACTORY_LLM_API_BASE=http://192.168.0.126:8088/v1`, `FACTORY_LLM_MODEL=Qwen4-35B-A3B-8bit`, described as a "local OpenAI-completions endpoint" (pr-agent rides it via the openai provider). The OpenJev decision model on the same server is the *judge's* instrument (scores pipeline outcomes) — not the reviewer role; replay must score the role prompt, so it calls chat completions, not `/systemone`.

## Design

Prompt-level A/B replay: for one reviewer role, run the **old** prompt file and the **new** prompt file over the same frozen cases (inline diff + plan), score both against the historically recorded reviewer outcome, and gate keeping the change. The prompt file is the unit of change (`prompts/README.md` scoring hook: "diffing a prompt file identifies exactly which role's behavior changed"). Full omp-container replay is deliberately not attempted (see Assumptions); `spot_audit_pass` remains the in-pipeline high-fidelity path.

```mermaid
flowchart LR
  H[laya export + repo checkouts] -->|harvest: freeze diffs| C[eval/replay-cases.jsonl\ncommitted, curated]
  P[prompts/&lt;role&gt;.md new vs old-ref] --> S[scripts/replay_reviewers.py score]
  C --> S
  S -->|chat/completions, temp 0| M[omlx /v1 Qwen4-35B-A3B-8bit]
  M --> S
  S -->|old vs new| G{"gate: new ≥ min_score\nAND capability passes not down"}
  G -->|exit 0 KEEP / 1 REJECT / 2 infra| R[eval/replay-report-&lt;stamp&gt;.tsv\nmeta pins model + prompt blob SHAs]
```

### Case file — `eval/replay-cases.jsonl` (new, committed)

One JSON object per frozen reviewer round, following `eval/cases.jsonl` conventions (JSONL, stable id, `expected`, `curated` sign-off flag, `added`, provenance). Fields:

| field | meaning |
| --- | --- |
| `id` | stable: `replay-<repo>-<sha7>-<slug>`; harvest dedupes on it |
| `source` | `factory-history` (seed) or `laya-export` (harvest) |
| `task_id`, `repo`, `tier` | provenance from the export row / git |
| `role` | reviewer role for capability cases (`correctness`\|`security`\|`maintainability`); `null` for known-good (applies to any role) |
| `group` | `capability` \| `known-good` |
| `head_sha`, `base_branch` | the frozen round (verdict echo rule, diff reference) |
| `plan_body` | frozen approved plan (export `plan_versions[last].body`; seed cases: the change's plan/prompt text) |
| `diff` | **inline** frozen `git diff <base>...<head>` output — the fixed input; scorer needs no checkout (hermetic, reproducible) |
| `files` | optional `{path: content}` full current content of touched files (harvest caps per-file size, e.g. 64 KiB) — mirrors the reviewer procedure's whole-file step as far as frozen inputs allow |
| `expected` | `{status: "changes"\|"approve", findings_must_include: [{file, class, severity_any, contains: [substrings]}]}` — `contains` reuses the legacy `findingsMustInclude` substring convention |
| `evidence_note`, `added`, `curated`, `curator_note` | provenance + sign-off; only `curated: true` cases are ever scored |

Group definitions (the task's, made mechanical):
- **capability** — the task had ≥1 finding at the frozen head with `blocks()` true (class `blocking_defect` or severity `blocking`/`security`). PASS ⟺ replay status ∈ {changes, escalate} AND every expected finding matched: same `file`, same `class`, severity in `severity_any` (default `blocking`,`security`), and ≥1 `contains` substring (case-insensitive) in the finding's `rationale`+`suggested_fix`. `approve`, a missed finding, a matched-but-non-blocking finding, or an unparseable verdict = FAIL.
- **known-good** — task `Merged` with zero blocking findings and zero `outcome_regressions`. PASS ⟺ the replay verdict files **no** blocking finding (mirror of `Finding::blocks()`); `approve`/`changes`/`escalate` all pass when nothing blocks. Over-flagging a clean merge is the failure this group catches (cases.jsonl `manual-docs-only-approve` precedent).

Unparseable verdicts count FAIL for that side — a reviewer that cannot produce a verdict is worse than one that misses. All-of matching for `findings_must_include` (legacy semantics).

### Scorer — `scripts/replay_reviewers.py` (new)

CLI (argparse subcommands; `score` is the default mode when no subcommand is given, like the other scripts' single-mode shape):

```
scripts/replay_reviewers.py [--role R|auto] [--cases F] [--old-ref REF] [--old-prompt F]
                            [--base-url U] [--model ID] [--timeout S]
                            [--min-score FLOAT|baseline]     # default: baseline
scripts/replay_reviewers.py harvest --export F [--checkout name=path]… [--cases-out F] [--dry]
```

Score flow:
1. **Role resolution** — `--role` explicit, else `auto`: diff `--old-ref` vs working tree across `prompts/*.md`; exactly one changed **reviewer** prompt → that role; planner/implementer/qa changed or nothing/multiple → exit 2 with a message (`qa.md` is legacy-unused; planner/implementer are not replayable — this mechanically enforces *reviewer roles only*). This is the scoring hook's "diff identifies the role" made executable.
2. **Prompt pair** — new = working-tree `prompts/<role>.md`; old = `git show <old-ref>:prompts/<role>.md` (default `--old-ref master`) or `--old-prompt FILE`. Identical old/new → exit 2 "no prompt change to score" (post-merge runs must pass `--old-ref <pre-merge-ref>`; loud, never a vacuous KEEP). Record both blob SHAs for the report.
3. **Cases** — read JSONL; malformed line → FAIL with line number (run_eval convention); `curated: false` → SKIP; capability cases whose `role` ≠ scored role → SKIP (the gate scores the changed role; known-good cases are role-agnostic); zero scoreable cases → exit 2.
4. **Endpoint** — defaults `FACTORY_LLM_API_BASE` env → `http://192.168.0.126:8088/v1`, model `FACTORY_LLM_MODEL` env → `Qwen4-35B-A3B-8bit`; `GET /models` probe first (fail-fast exit 2, judge/run_eval pattern). Key: `FACTORY_LLM_API_KEY` env, else `judge_openjev.resolve_api_key()` (imported — `run_eval.py` already imports it), so the Makefile's `/opt/discordmod/.env` mount keeps working.
5. **Replay call** — per case × side: `POST {base}/chat/completions`, `temperature: 0`, `max_tokens: 4096` (documented; repeats/`pass^k` are gap G7, not this task), `--timeout` (default 300s). Messages: **system** = the role prompt file verbatim; **user** = a constraint block mirroring `reviewer_prompt` — frozen head SHA, base branch, "the worktree is NOT mounted (replay mode); the frozen diff is provided verbatim; full-file contents are provided where listed", the diff, the optional `files`, the plan body + hash, acceptance criteria (mirror of `parse_acceptance_criteria`), and the **entire `review-guide/` tree inlined** (README + 5 area docs ≈ 14 KiB total — measured; fixed, identical for old/new, so the path-map/ground-truth step of the reviewer procedure is not lost). The prompt's permissive Trilium/tool language degrades gracefully (model has no tools; identical handicap both sides — noted in the docstring as a bounded-fidelity caveat).
6. **Verdict parse** — Python mirror of `extract_verdict_json` (last ` ```json ` fence; ≥3-backtick fence rules; unterminated trailing block counts; trailing bare-object fallback) + `parse_reviewer` validation (status/severity/class vocabularies; `head_sha` echo mismatch = parse error). The mirror is the only Rust↔Python seam; tests pin it against fixtures of the documented shape (schema-drift risk acknowledged; the prompts state the role-side copy of the schema, so drift surfaces as FAIL, not silent skip).
7. **Score + gate** — per side: overall pass rate and per-group pass rates (capability / known-good). Keep ⟺ `new_overall ≥ floor` AND `new_capability_passes ≥ old_capability_passes` (capability non-regression is a hard rule — an aggregate can mask a lost detection by gaining a known-good point; losing detection is exactly what this gate exists to prevent). `--min-score` takes a FLOAT (absolute bar, set before looking — course M7) or `baseline` (default; legacy `eval-run` semantics: score dropped = don't keep).
8. **Report** — `eval/replay-report-<UTC stamp>.tsv` (judge convention; gitignored): `#`-prefixed meta lines pinning the instrument (timestamp, base_url, model, old/new prompt blob SHAs, case-file sha256, role, min_score, per-group scores, gate verdict — answers gap G6's "scores not pinned to instrument" for this report), then one row per (case, side): `case_id, group, role, side, status, n_findings, n_blocking, pass, expected, note`. stdout: `replay: PASS/FAIL <id> — …` lines + one summary line + a grep-able `gate: KEEP|REJECT` line.
9. **Exit codes** — 0 KEEP, 1 REJECT (report written either way), 2 infrastructure (endpoint/model unreachable, no case file, zero scoreable cases, identical prompts, non-reviewer role, bad args). Mirrors run_eval's "2 outranks 1".

Harvest flow (the "past tasks" ingestion bridge — legacy `eval-seed` port):
- Input: a `factory export laya` file + checkouts (`--checkout name=path`, else the `checkout` fields in `config/repos.toml`). Eligibility per task row: capability = ≥1 finding with `blocks()` true → one case per (task, head_sha, role) with `expected` from those findings (file/class/severity/rationale substrings), `plan_body` = latest plan version (mirrors `spot_audit_pass`'s `latest_plan_version` fallback discipline); known-good = `state == "Merged"` ∧ 0 blocking findings ∧ 0 outcome regressions ∧ has a plan.
- Diff freeze: `git -C <checkout> diff <base>...<head>` (subprocess, read-only); missing object (gc'd/reaped worktree objects) → loud SKIP note, never fabricated. `files` filled under the size cap when readable.
- Merge into the case file: dedupe by id, **never clobber `curated: true` rows** (legacy rule); new rows `curated: false`; `--dry` prints the merge with zero writes. Harvest runs where checkouts exist (host operator via `make replay-harvest`); the scorer itself never needs a checkout.

### Makefile (new targets, `judge`/`eval` recipe shape)

- `replay` — one-shot python3 in `factory-runner-rust:local`, host network, repo mounted path-identically, `/opt/discordmod/.env` mounted ro when present, `-e` passthrough for `FACTORY_LLM_API_KEY`/`OPENJEV_API_KEY`/`OPENJEV_BASE_URL`, runs `scripts/replay_reviewers.py $(ARGS)`. Comment block documents the gate semantics + "run before keeping a prompt change; never in CI" (legacy rule: the gate is a pre-merge operator act; the weekly `factory-eval` scan stays the judge-drift canary).
- `replay-harvest` — same shape plus conditional ro binds of the registry checkouts (`${HOME}/DiscordMod`, `${HOME}/factory`, `${HOME}/discord-bot` — the paths compose.yaml already bind path-identically, `$(wildcard …)` guarded like the `.env` mount), runs `… harvest $(ARGS)`.

### Seed cases — `eval/replay-cases.jsonl`

The task environment has no DiscordMod checkout, no store DB, and no verified anonymous GitHub access (probe timed out), so store-derived cases cannot be frozen here. Seed instead from **in-repo recorded evidence** — the cases.jsonl `manual-*` precedent (hand-authored, `curated: true`, `curator_note` documenting derivation) applied to real factory history:
- **Capability (≥2)**: recorded review findings with named files — `plans/m4-review-findings-2026-12-02.md` (e.g. finding 4: recheck.yml heredoc breakout, `.github/workflows/recheck.yml`, introduced by `61259e6`; finding 1: egress fail-open, `crates/factory-exec/src/egress.rs`), `docs/m5-review-round1/2-*.md`, `docs/m6-review-round1/2-*.md`. Trace each defect to its introducing commit (`git log --diff-filter=A`/`--follow` on the named file), freeze that diff, `expected` cites the recorded finding's file/class/rationale substrings, `role` = the finding's domain (11A security findings → `security`, etc.), `curator_note` cites doc + finding number + introducing SHA. Prefer small focused diffs; every capability case's diff must verifiably contain the expected file.
- **Known-good (≥2)**: clean merged commits — ≥1 docs-only (the over-flagging tripwire, `559b1a2`-style) + ≥1 substantive reviewed fix (e.g. the focused `fix(...)` commits in history whose PRs passed review and merged). `expected.status: approve`, no `findings_must_include`.
- Every case: unique id, `head_sha` resolving in history (`git cat-file -e`), `base_branch`, `plan_body` (the change's plan/prompt text or a faithful concise description), `added` stamp, `curated: true`, `curator_note` citing the in-repo source. Harvest remains the documented path to extend the set from full store history on the host (tasks 5/9 capability, 1/3 known-good in the current export) — an operator action, not a code follow-up.

### Docs

- `prompts/README.md` §"Scoring hook (C-M11)" (lines 61-67): replace the out-of-scope declaration with the built reality — scorer path, `make replay` usage, gate semantics, reviewer-only scope. Closes the declaration loop the task references.
- `docs/usage-examples.md` §9 ("eval and judging"): the replay gate command + when to run it (before keeping any `prompts/*.md` change).
- `.gitignore`: add `eval/replay-report-*.tsv` (self-driver dirty-check rule from the Trilium handoff: regenerated artifacts must never ride the tree).

## Files to change

| path | change |
| --- | --- |
| `scripts/replay_reviewers.py` | new — scorer (default) + `harvest` subcommand; ~500-650 lines, stdlib only, module-level pure functions + injectable `chat()` transport |
| `scripts/test_replay_reviewers.py` | new — stdlib unittest suite (below) |
| `Makefile` | `replay` + `replay-harvest` targets, judge/eval recipe shape |
| `eval/replay-cases.jsonl` | new — seeded curated cases (≥2 capability + ≥2 known-good) |
| `.gitignore` | `eval/replay-report-*.tsv` |
| `prompts/README.md` | scoring-hook section: C-M11 built |
| `docs/usage-examples.md` | §9 replay gate usage |

No Rust changes; no CI workflow changes (the gate is a pre-merge operator act — legacy rule; `recheck.yml`/policy-recheck still applies to the PR itself via the plan's protected-path declarations).

## Test strategy — `scripts/test_replay_reviewers.py`

Stdlib unittest only, no pytest, no network (model call via a module-level `chat()` the tests monkeypatch; the `test_check_pr_policy.py` pattern of driving `main()` and seeding a throwaway git repo for harvest). Pinned behavior:
1. **Verdict-extraction mirror**: nested-backtick fence rules, unterminated trailing block counts, trailing bare-object fallback, no-fence → parse error (fixtures mirror the Rust `extract_verdict_json` tests' shapes).
2. **Validation mirror**: bad status/severity/class rejected; `head_sha` echo mismatch = parse error.
3. **`blocks()` mirror**: class `blocking_defect` or severity blocking/security; non-blocking suggestions don't block.
4. **Scoring matrix**: capability — approve→FAIL; changes+matching blocking→PASS; changes+matching non-blocking→FAIL; changes+non-matching→FAIL; escalate+matching→PASS; parse error→FAIL. Known-good — clean approve→PASS; changes with only suggestions→PASS; any blocking finding→FAIL; parse error→FAIL. Substring match case-insensitive over rationale+suggested_fix.
5. **Gate arithmetic**: `--min-score` float; `baseline`; new<floor→1; capability regression with equal aggregate→1 (the anti-mask rule); else 0; exit-2 paths (identical prompts, no cases, non-reviewer role, unreachable endpoint before any call).
6. **Prompt construction**: constraint block contains head SHA, base branch, diff, plan body, acceptance criteria (mirror of `parse_acceptance_criteria`), review-guide inlining, replay-mode note.
7. **Case parsing**: malformed line → FAIL with number; uncurated/unknown-group/role-mismatch → SKIP.
8. **Harvest**: throwaway git repo (base + defect commit) + a 3-row export fixture → capability row with inline diff + expected from the finding; known-good row from a merged clean task; missing sha → SKIP note; dedupe by id; `curated: true` never clobbered; `--dry` writes nothing.
9. **Report**: meta lines pin model + prompt blob SHAs + case-file hash; column stability.

## Verification evidence plan

1. `python3 scripts/test_replay_reviewers.py` from a clean checkout — all green, zero network.
2. Seed-case integrity: every `head_sha` passes `git cat-file -e`; every capability case's diff contains its expected file (`git show <head_sha> -- <file>` non-empty); every `curator_note` cites a real in-repo source.
3. `make replay ARGS='--role security'` with unchanged prompts → exit 2 "no prompt change"; with a touched prompt and an unreachable endpoint → exit 2 before any case call (both observed in the implementer env; a live KEEP/REJECT run is best-effort where the LAN endpoint is reachable — the gate arithmetic itself is unit-proven).
4. `make replay-harvest ARGS='--export eval/laya-x.jsonl --dry'` → runs, prints candidates/SKIPs, zero writes; on a host with checkouts it yields tasks 5/9 (capability) + 1/3 (known-good).
5. `--role planner`/`--role implementer`/`--role auto`-with-planner-edit → exit 2 reviewer-only (test-pinned).
6. `make fmt clippy test` green (no Rust touched; DoD requires the gates anyway); `.gitignore` covers the report artifact.

## Assumptions (approval gate reviews these)

1. **Prompt-level replay, not container replay**: the scorer calls the omlx chat-completions endpoint with the role prompt file; it does not re-launch omp in a container. Rationale: the prompt file is the unit of change (prompts/README scoring hook); container replay would freeze the harness too and conflate prompt effects with harness effects; `spot_audit_pass` is the existing high-fidelity in-pipeline path. Consequence (documented in the script docstring): replay is tool-less (no worktree reads, no Trilium) — identical handicap for old and new, fair for the delta; absolute capability claims are bounded by this.
2. **Endpoint/model**: `FACTORY_LLM_API_BASE`/`FACTORY_LLM_MODEL` defaults (compose.yaml facts), OpenAI chat-completions shape (compose describes it as a "local OpenAI-completions endpoint"; pr-agent rides it). The OpenJev decision model is NOT used — it is the judge's instrument (gap G1/G2 territory), not the reviewer role.
3. **Gate default `baseline`** (legacy `eval-run` semantics: drop = don't keep) plus the hard capability non-regression rule; absolute floors are opt-in `--min-score FLOAT`. The bar is the operator's, set before looking (course M7).
4. **Seeding from factory history + in-repo recorded findings** (cases.jsonl manual-case precedent) because store-derived diffs are not freezable in the task environment; harvest extends the set on the host. No case is fabricated without a cited in-repo source.
5. **Single run per (case, side), temperature 0** — repeats/`pass^k`/McNemar are gap G7, explicitly out of scope.
6. **No CI wiring** — pre-merge operator act (legacy rule); script tests run from a checkout like `test_check_pr_policy.py`.
7. **Old-prompt default ref = `master`** — prompt changes are scored pre-merge; post-merge, the identical-prompt error directs the operator to `--old-ref`.

## Non-goals (explicit)

- Implementer/planner replay (task says reviewer-only; `--role` resolution rejects the rest mechanically).
- OpenJev judge changes (G1), alignment/labels (G2), repeats/statistics (G7), CI integration, store-DB reading (exports are the portable store snapshot; harvest consumes exports + checkouts).

**Trilium applied**: `notes/factory/handoffs/m5-next-2026-12-03.md` (gitignore/dirty-check rule for eval artifacts; `Protected paths:` marker; gates are make-target-only) and `notes/factory/` tree (no prior C-M11 plan exists — verified by search); `omp-memory` raw memories (make-surface orientation, `make judge`/`eval` conventions). Repo evidence: gap report G3, `prompts/README.md:61-67`, `docs/factory.md` §Reviewer replay scoring, `review.rs` (`spot_audit_pass`/`reviewer_prompt`), `factory-agent/src/lib.rs` (verdict contract), `factory-core/src/finding.rs` (`blocks()`), `run_eval.py`/`judge_openjev.py` (script conventions), `compose.yaml` (endpoint facts), `eval/cases.jsonl` + `eval/laya-x.jsonl` (case/dataset conventions).

## Scope

- `scripts/replay_reviewers.py`
- `scripts/test_replay_reviewers.py`
- `Makefile`
- `eval/replay-cases.jsonl`
- `.gitignore`
- `prompts/README.md`
- `docs/usage-examples.md`

## Protected paths declared

- `scripts/**`
- `Makefile`

## Acceptance criteria

- `python3 scripts/test_replay_reviewers.py` from a clean checkout exits 0 with all tests green and zero network access (model call injected; harvest integration uses a throwaway git repo).
- `eval/replay-cases.jsonl` exists with ≥2 capability and ≥2 known-good cases, all `curated: true`, unique ids, each with `head_sha`, `base_branch`, `group`, `role` (capability) / `null` (known-good), `plan_body`, inline `diff`, `expected` block, and a `curator_note` citing a real in-repo source; every capability case's diff contains its expected file (verifiable via `git show <head_sha> -- <file>`) and every `head_sha` resolves (`git cat-file -e`).
- `make replay ARGS='--role security'` with unchanged old/new prompts exits 2 with a 'no prompt change to score' message; with an unreachable model endpoint it exits 2 before issuing any case call.
- Gate arithmetic is unit-proven for every branch: new score < `--min-score` floor → exit 1; capability pass count below the old prompt's with equal aggregate → exit 1; new ≥ baseline and capability not down → exit 0; endpoint-unreachable/no-cases/identical-prompts/non-reviewer-role → exit 2.
- `--role planner`, `--role implementer`, or `--role auto` resolving to a non-reviewer prompt exits 2 with a reviewer-only message (replay is reviewer-roles-only, enforced mechanically).
- `make replay-harvest ARGS='--export eval/laya-x.jsonl --dry'` runs with zero writes, emitting candidate rows (or loud SKIPs where a checkout/diff is unavailable); run on a host with checkouts it yields capability candidates from tasks with blocking findings (e.g. 5, 9) and known-good candidates from clean merges (e.g. 1, 3), with `curated: true` rows never clobbered and dedupe by id.
- `prompts/README.md` §Scoring hook no longer declares C-M11 out of scope and names the scorer + make target; `docs/usage-examples.md` §9 documents the pre-merge gate command.
- The TSV report's meta lines pin the instrument (model id, old/new prompt blob SHAs, case-file hash, role, min_score, gate verdict) and `eval/replay-report-*.tsv` is gitignored.
- `make fmt clippy test` remain green (no Rust behavior changes; workspace gates per DoD).

## Scope extension (approved drift)

- `pr-assets/replay-scorer/replay-gate.svg`

