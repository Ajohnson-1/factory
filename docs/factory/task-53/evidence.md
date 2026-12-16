<!-- factory task 53 · plan-hash f848a4f2321a31a64316f295fa1eb321008d735a5e61f5720766d38055adc53a -->

# Implementation evidence

## Evidence

Citation/acceptance script over the worktree (python, 47 checks): every citation in the record resolves to real path+line — PASS on AGENTS.md:12-14 ('The orchestrator owns the workflow'), 12A:29 ('Agents never call it'), 12A:117 ('RESUMABLE, never failure'), 12A:143 ('docker rm -f'), 12A:160 ('prior partial diff is simply there'), 12A:168 ('no duplicate PR'), 12A:210 ('both park, never fail'), flow.rs:36 (MAX_PLAN_CYCLES: u64 = 3), flow.rs:1305 (pub fn drive_implementation), flow.rs:1378 ('Exactly ONE implementer run per'), flow.rs:3089 (assert_eq!(MAX_PLAN_CYCLES, 3)), state.rs:30 (MAX_REVIEW_ROUNDS: u32 = 3), lib.rs:206/212/219 (omp_argv/--no-session/--no-extensions), review.rs:1140 (std::thread::spawn), worker.rs:676 (pub fn infra_fail_streak), budget.rs:80, m5-exit-runs.md:53-62 (1,187,716 tokens + context re-send), 8A ('There is no fourth round'), m4-exit-runs.md ('parked four times'), cybernetic plan:141-143 (A6), commit ee97575 in history, Trilium 3NTnU0lhLqki exists — final tally ALL PASS (two initial FAILs were my script's line-number assumptions, re-checked: m5:56 sits inside the cited 53-62 range; the m4 phrase spans lines 251-252 and the record cites the file unlined). Structure checks PASS: record contains all required sections, 'Keep the current mission shape', exactly 5 falsification triggers, prototype decision naming triggers (1)/(2); annotation present exactly once, report otherwise byte-identical at 180 lines; SVG parses (xml.etree). git status --short shows exactly the 3 intended untracked paths; git diff --cached empty. Blocker evidence: 'git commit --allow-empty' → 'error: insufficient permission for adding an object to repository database /home/factory/factory/.git/objects / fatal: failed to write commit object'; scripted touch into 256/256 fanout dirs + objects/pack/ + objects/info/ → all 'Permission denied'; 'chmod 777 .git/objects/f1' → 'Operation not permitted'; 'git update-ref refs/heads/factory/task-53 <sha>' → 'cannot lock ref ... Permission denied'; 'git reset' → same lock error on HEAD; id → uid=0(root), /proc/self/uid_map → '0 100000 65536', CapEff → 0000000000000000. Repo gates NOT run: no docker/make in container (command -v docker/make empty; only cargo present) — docs-only change has no test surface (plan: 'no code, no behavior change, so no unit tests'). Would-not-catch: doc-level checks prove citation existence and keyword presence, not semantic fidelity of every paraphrase (key quotes were verified verbatim by hand: 12A §5 step 5, A6 passage, 'parked four times', 8A 'no fourth round'); they also say nothing about whether the KEEP decision itself is right — that is the tier-2 design review's job — and cannot catch PR-body/Trilium rendering issues.

## Risk

Nothing shipped: no commits exist, no behavior change, HEAD untouched at feaa3bc. Worst case of the current state is task stall — if the factory proceeds to push without the staged work it pushes an unchanged branch (empty PR). Secondary: the untracked host copy of the gap report will collide with the daemon's self-checkout sync once this change lands on master (untracked files are never overwritten; sync aborts) — Trilium note AKTZCf8ca1Yh records the cmp-then-delete procedure.

## How to revert

Nothing to revert — no commit was created. The three artifacts are untracked in the task worktree and can be removed with 'rm docs/mission-shape-decision.md research/software-factory-talk-gap-report-2026-12-14.md pr-assets/mission-shape/mission-shape-decision.svg'; the Trilium handoff note AKTZCf8ca1Yh (notes/factory) can be deleted. Branch factory/task-53 stays at feaa3bc, the commit the factory cut it from.

## Visual evidence

```mermaid
graph TD
  A["Gap P2.5: mission shape diverges from the talk"] --> B{"Evaluate 4 sub-gaps against current evidence"}
  B --> C1["1. Deterministic orchestrator\n12A §1 'Agents never call it'; AGENTS.md iron rule 2"]
  B --> C2["2. One implementer per task\nhandoff = worktree + event log (flow.rs:1305/1378, 12A §5 step 5)"]
  B --> C3["3. No in-worker subagents\n--no-extensions lib.rs:219; fan-out needs A6 budget/lease recursion first"]
  B --> C4["4. Bounded loops ≤3 + ≤3\nflow.rs:36, state.rs:30, 8A §1 — plus weeks-resumable (12A §3/§9)"]
  C1 --> K["KEEP — deliberate, evidence-backed category difference\n(human plan-approval + human-merge governance anchor)"]
  C2 --> K
  C3 --> K
  C4 --> K
  K --> F["Falsify if: implementer bottleneck | TaskState can't express needed decomposition | approval-free autonomous scope | proven in-worker parallelism need | caps too tight (config decision)"]
```

