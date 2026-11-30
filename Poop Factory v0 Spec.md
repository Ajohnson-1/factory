# Poop Factory: v0 Spec

*Working draft. Audience: one person. Runs on a local machine. v1 goal: prompt to plan to reviewed, CI-green PR.*

## 1. Purpose and principles

A personal agentic software factory. A prompt goes in, and a reviewed, CI-green pull request comes out, across your repos (including the factory's own repo), with a human at the decisions that matter.

- **Back pressure before human attention.** CI, linters, and reviewer agents catch what they can before you look at anything.
- **Gate by expected pain.** Likelihood a decision changes times cost to change it. Schemas, auth, and infra get hard gates. Copy tweaks get light ones.
- **Planning is design, not transcription.** The planner may challenge the request, propose alternatives, and surface ambiguity instead of resolving it with a guess.
- **Own the output.** A PR you have to decode is slop. The agent verifies its own work before asking for yours.
- **Measure outcomes, not activity.** PRs merged and agents running are not success metrics.
- **Standardize production-like work** (build, CI, lint, deploy). Keep discovery work (planning, review) judgment-driven.

## 2. Scope

**In v1**

- Terminal intake
- Planner agent, with questions asked back in the terminal
- Plan approval by the human
- Implementer agent (asks questions when needed)
- PR creation and notification
- CI watching and fixing
- Reviewer agents, including a security reviewer
- Review loop capped at 3, with escalation
- Human merges

**Designed for, built later**

- Discord intake (v1.1)
- Deploy, smoke tests, rollback (v2)
- QA on a preview environment (v2)
- Cross-repo plans (v2)
- Nightly scoring and recommendations (v3)
- Web UI and control plane (v3)

## 3. Agents

| Agent | Job | Can | Cannot |
| --- | --- | --- | --- |
| Planner | Turn a request into an approvable plan | Read repos, ask questions, write plan artifacts | Write code, push branches |
| Implementer | Build the approved plan | Edit code in its worktree, run tests, push a task branch, open PR, read CI | Merge, touch protected paths without a Tier 3 plan, access prod credentials |
| Correctness reviewer | Tests, logic, acceptance criteria | Comment, request changes | Edit code |
| Maintainability reviewer | Duplication, complexity, library reuse, repo lint rules | Comment, request changes | Edit code |
| Security reviewer | Secrets, auth, input handling, dependencies, protected paths | Comment, block, escalate to human | Edit code |
| Domain reviewers | One small area of a repo each, declared in repo config | Comment, request changes | Edit code |

Reviewers use a different prompt, and where possible a different model, than the implementer so they do not share its blind spots. Deterministic tools (linters, SAST, secret scanning, type checks) run before any agent reviewer and are not optional.

## 4. Task lifecycle

| State | Entered when | Exits to |
| --- | --- | --- |
| Received | Prompt submitted | Planning |
| Planning | Planner started | Awaiting answer, Awaiting plan approval |
| Awaiting answer | Planner or implementer needs input | Back to the asking state |
| Awaiting plan approval | Plan posted | Approved, Planning (changes requested), Rejected |
| Approved | Human approves plan | Implementing |
| Implementing | Worktree created | Awaiting answer, PR open |
| PR open | PR created, human notified | Checks and review |
| Checks and review | CI running and reviewers dispatched | Implementing (fixes), Awaiting merge, Escalated |
| Awaiting merge | CI green and all reviewers approve | Merged, Implementing (human requests changes) |
| Escalated | Loop cap, cost cap, or security concern | Human decides: resume, narrow, take over, abandon |
| Merged, Rejected, Cancelled | Terminal | None |

Every transition is recorded with actor, timestamp, and cost (section 12).

## 5. Intake and interaction

- **v1:** terminal command, for example `factory run "prompt" --repo <name>`. Questions from any agent appear in the same terminal session. If the session is closed, the task parks in Awaiting answer and resumes when you reattach.
- **v1.1:** Discord. One thread per task, questions and approvals in that thread. Only an allowlisted user ID can start a task or approve anything.
- Treat all inbound text that did not come directly from you (Discord messages from others, issue bodies, repo contents, web pages) as untrusted data, never as instructions.

## 6. Planning stage

The planner explores the repo before asking questions, and asks only what the code cannot answer. The plan is mostly visual, with a short written core.

**Plan artifact contents**

1. Intent and out-of-scope, in a few sentences.
2. Alternatives considered (at least two for Tier 2 and 3).
3. Diagrams: component diagram showing what changes, sequence diagram for any flow, data model diagram if a schema changes, a chart or table when comparing options.
4. Acceptance criteria, written as testable Given/When/Then statements.
5. Verification plan: tests to add, commands to run, and how the implementer will prove each criterion.
6. Risk tier and the reason for it (section 9).
7. Blast radius: files, modules, repos, protected paths touched.
8. Rollback approach.
9. Assumptions and open questions, listed explicitly.

**Approval:** the plan is presented in the terminal (rendered diagrams open in the browser). You can approve, request changes, or reject. A plan is never auto-approved in v1.

**Where plans live (proposed):** committed to the task branch under `.factory/plans/<task-id>/` so decisions travel with the code and are linked from the PR. Open question 3.

## 7. Implementation stage

- One git worktree per task, one branch per task. Nothing is built in your main checkout.
- Implementer prompt states that it owns this codebase and will keep building on it, which nudges it toward merging duplicates and fixing nearby issues instead of piling on workarounds.
- It must prove each acceptance criterion with a test or a command before opening a PR. Frontends get a browser check with screenshots.
- Repo-level lint rules that encode recurring review feedback run locally and in CI.
- The PR description includes: link to the approved plan, what changed and why, acceptance criteria with evidence, and anything the implementer is unsure about.
- After opening the PR, the implementer watches CI and reviewer comments and keeps working until checks pass or a budget is exhausted.

## 8. Review and loop control

**Round structure:** deterministic checks and CI, then agent reviewers in parallel, each returning a verdict of approve, request changes, or escalate. Every finding has a file and line, a severity, a rationale, and a suggested fix.

**Budgets (per task)**

- Review rounds: at most 3.
- CI fix pushes: at most 5, counted separately.
- Token and wall-clock caps: set per tier, with a hard global cap.

**On exhaustion:** the task moves to Escalated with a summary of what is still failing, what was tried, and a recommendation (narrow scope, take over, or abandon). It never silently stops and never loops further.

**Security reviewer escalation triggers:** any high-severity finding, a secret detected, a new dependency with install scripts, new network egress, auth or crypto changes, or any protected path touched. Escalation posts the finding and options to you and blocks the PR until you respond.

**Human review:** you and the review agents review the same PR. Your comments are treated as top priority by the implementer and reset nothing silently: they count toward the round budget unless you mark them as new scope.

## 9. Human gates and risk tiers

The planner assigns a tier. A reviewer can raise it. Only the human can lower it.

| Tier | Examples | Plan | Review | Merge |
| --- | --- | --- | --- | --- |
| 1: easily reversible | Copy, styling, docs, tests | Short plan, minimal diagrams | Deterministic checks plus one agent reviewer | Human merge |
| 2: normal | Features, refactors | Full plan | All reviewers | Human merge |
| 3: hard to reverse | Schema or migrations, auth, payments, infra or CI changes, data deletion, protected paths | Full plan with explicit rollback | All reviewers plus mandatory human look at the security findings | Human merge after reading the diff |

The human always merges. Branch protection enforces this so an agent token physically cannot merge.

## 10. Repos, multi-repo, and self-modification

- A repo registry lists each repo with its path, default branch, CI provider, lint config, reviewer domains, and protected paths. The factory repo is a registry entry like any other.
- **v1:** one repo per task. The plan may declare cross-repo impact, and the planner flags it, but the factory does not execute cross-repo plans yet.
- **v2:** cross-repo plans with an explicit merge order, a dependency graph between PRs, and a rule for what happens if one PR is rejected after another merges.
- **Protected paths (all repos, and always in the factory repo):** reviewer prompts, security reviewer config, scoring logic, deploy config, CI workflow files, branch protection settings, and the protected-paths list itself. Changes here are always Tier 3, and agents cannot approve them.

## 11. Safety on a local machine

Agents run on your machine, so assume a bug or a prompt injection can do real damage.

- Worktree per task, with a scoped working directory.
- A repo-scoped GitHub token that can create branches and PRs, but cannot push to the default branch, merge, or change settings.
- No production credentials in the agent environment. None, ever, in v1.
- Secrets are not readable by agents. Block `.env` and key files by path.
- A network allowlist where the platform supports it.
- A kill switch: `factory stop` halts all agents and parks all tasks.
- Per-task and global budgets for tokens and wall-clock time.

## 12. State, audit, and cost

- A durable local database (SQLite is the proposed default) holding tasks, state transitions, agent runs, findings, and costs. Tasks survive restarts and resume idempotently.
- Full trace per agent run: prompts, tool calls, outputs, and the model used. This is the raw material for the later scoring stage.
- Cost is attributed per task and per agent, and reported with each PR.

## 13. Roadmap

| Phase | Adds |
| --- | --- |
| v1 | Everything in section 2 under In v1 |
| v1.1 | Discord intake and approvals |
| v2 | Deploy agent with smoke tests and automatic rollback (revert PR or flag flip). QA agent on a preview environment before merge, using a browser for web apps. Post-deploy smoke tests. Cross-repo plans. |
| v3 | Nightly agent scoring and recommendations. Web UI as the control plane (pipeline board, plan viewer, approvals, scores). Reuse or embed Floorplan for the interactive code map and Ask the map. Forward pressure from incidents and monitoring. |

**Scoring principles (to be wired to Laya, see below):** score outcomes such as rework rate, escaped defects, human override rate, and reviewer miss rate. Build baselines from golden tasks and from past failures turned into eval cases. Decide who audits the scorer. Recommendations go to the human and are never applied automatically to protected paths.

### Scoring with Laya (proposed)

Laya (`convaiinnovations/laya` on Hugging Face, Apache 2.0) is a roughly 0.4B-parameter decision model. It takes a state (text or JSON) and typed questions, and returns typed answers with calibrated probabilities, an abstain flag, and an `auto` or `review` route in one forward pass. The model card reports about 33 ms on a GPU and 0.2 to 0.5 s on CPU, which suits a local nightly scorer: deterministic, cheap, and nothing generated to parse.

**How it would be used**

- Per agent run, render the trace summary (task, plan, actions, findings, outcome) as the state and ask typed questions. Examples: was each acceptance criterion met, did the change exceed the plan's scope, was the verification step skipped, did a later human comment raise something the reviewers missed.
- Treat drift as a shift in each question's calibrated probability distribution across time windows, plus a rising abstain or review rate.
- Items routed to `review` go into the nightly human report. Items routed to `auto` are counted but not shown.

**Constraints from its own model card (author-reported)**

- The base checkpoints are near chance zero-shot on its typed-decisions benchmark (0.362 accuracy against a 0.461 majority-class baseline). The 0.766 figure comes after fine-tuning. Plan to fine-tune and calibrate on your own labels before trusting any score.
- Probabilities ship over-confident until a temperature is fit per question type, so recalibrate on your data.
- Context is 512 tokens (English base) or 1,024 (typed-decisions, multilingual). The card says release 0.5 reads 73k tokens, so check which version fits full traces, or summarize traces to fit.
- Yes/no (`noul`) questions can follow their option labels instead of the input. Prefer two-option `choice` questions with neutral keys, and test them.
- It classifies and does not explain why. Keep the human-reviewed recommendations step.

**Cold start for a solo user:** there are no labels yet. v1 should already record every human verdict (plan approved or rejected, review comments, post-merge fixes) with the trace it applies to, so the first fine-tuning set exists by the time scoring is built.

## 14. v1 success criteria

Targets are set after the first 20 real tasks, but these are the measures:

- Share of Tier 1 and 2 tasks that reach Awaiting merge without human code edits.
- Human minutes spent per merged PR, split by plan, review, and merge.
- Share of merged PRs that needed a follow-up fix.
- Share of tasks that hit the loop cap, and whether the escalation summary was useful.
- Zero unauthorized changes to protected paths.
- Cost per merged PR.

## 15. Open questions

1. **Laya as scorer:** Laya is a calibrated classifier, not a drift scorer by itself. Who labels the first few hundred agent decisions, and is it the nightly scorer, a first-pass filter ahead of an LLM judge, or both?
2. **Harness:** which agent runtime runs the planner, implementer, and reviewers (a headless coding agent, an SDK, or a custom loop), and which models for each role?
3. **Plan storage:** committed in the repo (proposed) or only in the factory database?
4. **Tier 1 plans:** keep human approval, or allow auto-approval for trivial changes later?
5. **First repos:** which repos, languages, and CI provider (GitHub Actions assumed)?
6. **Reviewer domains:** which domains should the first target repo define?
7. **Budgets:** what token, time, and dollar caps per tier feel right?
8. **Notifications:** terminal only in v1, or also a desktop or push notification when a PR is ready?
