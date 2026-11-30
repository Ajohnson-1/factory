# **Review: Poop Factory v0 Spec**



Strong foundation

Needs implementation-level decisions



**My overall assessment: this is a good architecture and product spec, but it isn't quite an executable engineering spec yet.**

The strongest part is that you've identified the right problem: building an autonomous software delivery pipeline that reduces human attention without surrendering human control.

The document has a coherent philosophy, sensible agent boundaries, a risk-based approval model, and a realistic roadmap. It also avoids a common trap: measuring agent activity instead of actual engineering outcomes.

I'd keep the overall architecture. I would not start implementing the entire spec as written, though. There are several important gaps around orchestration, security boundaries, state recovery, and what actually constitutes a successful review.

Here is my review, prioritizing what I think matters most.

## **1. What is particularly good**

### **A. The human-control model is well designed**

The separation between planner, implementer, and reviewers is the right starting point.

In particular:

- Planner cannot write code.
- Implementer cannot merge.
- Reviewers cannot edit code.
- Security reviewer can block and escalate.
- Only the human can lower a risk tier.
- Human merge is mandatory.

This creates useful separation of responsibilities rather than one agent pretending to be an entire engineering team. (Sections 3 and 9.)

I especially like the principle:

> Back pressure before human attention.

That's arguably the central product insight. The system should consume machine resources to reduce the amount of cognitive work demanded from the human.

### **B. Risk tiers are better than universal approval gates**

The expected-pain model is a good way to think about engineering autonomy.

Not every change deserves the same ceremony. A documentation typo shouldn't require the same approval process as a database migration.

The distinction between Tier 1, 2, and 3 is sensible. The rule that reviewers can raise a tier but only humans can lower one is particularly important. (Section 9.)

### **C. The implementation model is practical**

Worktrees, separate task branches, local verification, PR creation, CI monitoring, and bounded review loops are a sensible combination. (Sections 7–8.)

You're also correctly recognizing that the implementer should be responsible for producing evidence, not simply claiming that it completed the work.

### **D. The Laya section demonstrates good technical skepticism**

I like that you explicitly acknowledge:

- Weak zero-shot performance.
- Calibration requirements.
- Context limitations.
- The need for labeled examples.
- The distinction between classification and explanation.

This is much better than assuming a small decision model will magically provide reliable autonomous quality control.

One recommendation: don't let Laya become an architectural dependency for v1. Collect the data now, experiment with scoring later.

### **E. The success metrics are directionally correct**

The metrics in section 14 are much more useful than counting completed tasks or agent runs.

In particular, human minutes per merged PR and follow-up fixes are good measures of whether the factory is actually delivering value.

## **2. The biggest problems to solve**

These are the things I'd address before implementation.

### **P0 — Critical: Security boundaries aren't sufficiently defined**

Highest priority

Section 11 says:

- Agents run locally.
- They have scoped working directories.
- Secrets aren't readable.
- Network access is allowlisted where supported.

These are good intentions, but they're not yet a security architecture.

**A worktree is not a sandbox.**

A coding agent running with your user permissions can potentially:

- Read files outside its worktree.
- Read SSH keys and other credentials.
- Access environment variables.
- Execute arbitrary shell commands.
- Modify other local repositories.
- Communicate with arbitrary external services.
- Exploit credentials available through local developer tooling.

Blocking `.env` and key files by path is not sufficient. An agent may read secrets through another process, shell command, symlink, or credential helper.

**My recommendation:**

Define an explicit execution security model:

| Capability            | v1 policy                                |
| --------------------- | ---------------------------------------- |
| Filesystem            | Isolated workspace with explicit mounts  |
| Shell                 | Sandboxed execution                      |
| Git                   | Task branch only                         |
| GitHub                | Short-lived, least-privilege token       |
| Network               | Deny by default, explicit allowlist      |
| Secrets               | No access to host credentials            |
| Processes             | No access to unrestricted host processes |
| Factory configuration | Read-only to ordinary agents             |
| Human approval        | Required for privilege escalation        |

Ideally, use a container or VM boundary with an isolated user and controlled filesystem/network access.

Also, distinguish between the security reviewer and the security enforcement mechanism.

**The security reviewer is advisory. The sandbox must enforce security regardless of what the reviewer says.**

This distinction is especially important because the factory is eventually going to modify its own repository.

### **P0 — Critical: The orchestration model is underspecified**

The lifecycle is well described, but the actual mechanism that moves tasks between states is missing.

For example:

1. The planner finishes.
2. The plan is awaiting approval.
3. The user closes the terminal.
4. The machine restarts.
5. The user resumes the task.
6. The system needs to know whether the plan was approved and whether the implementer has already started.

SQLite and durable state are mentioned, but this requires more than saving a status field. (Sections 4 and 12.)

I'd explicitly define:

- A task state machine.
- A durable event log.
- An orchestration worker.
- A task execution lease.
- Idempotent transitions.
- Recovery behavior after process crashes.
- Handling of duplicate events.
- Cancellation semantics.

For example, don't simply store:

`status = implementing`

Store an event history:

```
TASK_CREATED
PLANNING_STARTED
PLAN_GENERATED
PLAN_APPROVED
WORKTREE_CREATED
IMPLEMENTATION_STARTED
PR_CREATED
CI_STARTED
REVIEW_STARTED
```

The current state can be derived from the events or maintained as a transactional projection.

This will make recovery, auditing, and debugging substantially easier.

I'd also make sure that an interrupted agent run can be distinguished from a failed task. Those are different conditions.

### **P0 — Critical: Define what constitutes approval of a plan**

Section 6 describes human plan approval, but it doesn't define what the approval actually binds.

This matters because an implementer can discover something unexpected during implementation.

Consider:

- Approved plan: Add a field to an existing API response.
- Implementation discovers that this requires a database migration.
- Implementer decides to add the migration.
- PR gets created.

Has the original approval authorized this?

It shouldn't.

I'd introduce **plan versioning and scope-drift detection**.

Every approved plan should have:

- Immutable plan version.
- Plan hash.
- Risk tier.
- Explicit scope.
- Acceptance criteria.
- Protected-path declarations.
- Approval identity and timestamp.

If implementation requires a material deviation, the task returns to planning or requests human approval for the delta.

This is especially important for Tier 3 changes.

### **P0 — Critical: Protected paths need technical enforcement**

Section 10 says protected paths cannot be approved by agents.

That's good, but how is it enforced?

An agent can still edit a protected file. A prompt saying not to do something is not a security boundary.

I'd implement a separate policy enforcement layer:

1. Detect changed paths.
2. Compare them against repository policy.
3. Reject unauthorized changes before PR creation.
4. Require explicit human authorization for protected-path changes.
5. Verify the same policy in CI.

Also, protect the protection mechanism itself. Otherwise, an agent could modify the configuration that prevents it from modifying configuration.

This is particularly important for the factory's own repository.

### **P1 — Important: The review process needs a clearer contract**

The review architecture is reasonable, but there's a potential problem with three independent reviewers.

You could end up with:

- Correctness reviewer requesting changes.
- Maintainability reviewer requesting changes.
- Security reviewer escalating.
- Implementer making a combined fix.
- All reviewers finding new problems in the next round.

Three rounds is a useful limit, but you need a precise definition of a round.

I'd define one review round as:

1. A specific PR commit SHA is frozen for review.
2. Deterministic checks execute.
3. All applicable reviewers inspect that exact SHA.
4. Findings are consolidated.
5. Implementer addresses findings.
6. A new commit SHA begins the next round.

This prevents ambiguity about whether a reviewer is examining the latest code.

I'd also add:

**Findings must be deduplicated and prioritized.**

Three agents reporting the same underlying defect shouldn't generate three separate work items.

And reviewers should distinguish:

- Blocking defects.
- Non-blocking suggestions.
- Questions requiring human judgment.
- False positives.

Finally, a reviewer should not be able to approve a commit it hasn't actually inspected.

### **P1 — Important: CI and reviewer approval need explicit completion semantics**

The lifecycle currently has `Checks and review` and `Awaiting merge`, but doesn't define exactly how results are aggregated.

For example:

- What if CI is green but a reviewer times out?
- What if one reviewer approves and another escalates?
- What if CI gets rerun against a newer commit?
- What if the security reviewer is unavailable?

I'd define a merge-readiness predicate.

Conceptually:

```
merge_ready =
    plan_approval_valid
    AND current_commit_verified
    AND required_ci_checks_green
    AND all_required_reviewers_approved
    AND no_open_blocking_findings
    AND no_pending_security_escalations
```

The predicate should be evaluated against the current PR head SHA, not merely the PR's general status.

Human merge remains the final authorization.

### **P1 — Important: The cost model needs more specificity**

Section 8 mentions token, wall-clock, and global caps.

I'd also include:

- Maximum agent invocations.
- Maximum CI reruns.
- Maximum PR updates.
- Maximum concurrent tasks.
- Maximum individual agent runtime.
- Maximum tool calls.
- Maximum dollar cost per task.

One subtlety: cost exhaustion should not prevent the factory from reporting a failure or preserving its state.

Reserve a small operational budget for cleanup, summarization, and escalation.

## **3. Architectural decisions I'd make now**

These are currently open questions or implicit assumptions that could create expensive rework.

| Decision           | My recommendation                                               |
| ------------------ | --------------------------------------------------------------- |
| State storage      | SQLite                                                          |
| Orchestration      | Explicit durable state machine                                  |
| Agent execution    | Separate execution adapter from orchestration                   |
| Workspace          | One isolated worktree per task                                  |
| GitHub integration | Least-privilege GitHub App or scoped token                      |
| Plan storage       | Database as canonical source; versioned artifact linked from PR |
| Approval           | Explicit, version-bound approval                                |
| CI                 | GitHub Actions initially                                        |
| Notifications      | Terminal initially                                              |
| Reviewer output    | Structured findings with commit SHA                             |
| Configuration      | Versioned, declarative repo configuration                       |

### **One important observation about plan storage**

Section 6 proposes committing plans to the task branch, but the planner cannot push branches.

This creates an architectural ambiguity.

I'd separate the responsibilities:

- Planner produces a plan artifact.
- Orchestrator stores and versions it.
- Human approves a specific version.
- Implementer receives the approved version.
- Orchestrator publishes a copy or reference in the PR.

That keeps the planner's permissions clean.

### **Agent runtime should be replaceable**

Open question 2 is important.

I would avoid coupling the factory to a particular coding agent or model.

Define a standard agent interface:

```
AgentRequest
  task_id
  role
  repository_context
  approved_plan
  constraints
  budget

AgentResult
  status
  output
  tool_trace
  usage
  artifacts
```

The orchestration system shouldn't care whether the planner uses one model and the implementer another.

This gives you the ability to change models, providers, or agent runtimes without redesigning the factory.

## **4. Things I'd simplify for v1**

There is a risk of building too much infrastructure before proving that the central workflow works.

I would aggressively constrain the initial implementation.

| Feature                  | Recommendation                              |
| ------------------------ | ------------------------------------------- |
| Multiple reviewer agents | Keep, but start with 2–3                    |
| Domain reviewers         | Defer until needed                          |
| Browser screenshots      | Only for frontend tasks                     |
| Interactive diagrams     | Defer                                       |
| Laya scoring             | Data collection only                        |
| Cross-repo planning      | Keep informational                          |
| Self-modification        | Allow only after basic security enforcement |
| Desktop notifications    | Defer                                       |
| Web UI                   | Defer                                       |
| Nightly scoring          | Defer                                       |

One particular suggestion: reconsider the requirement that every Tier 2 and Tier 3 plan must contain at least two alternatives.

It's a good planning discipline, but it could become performative. Some engineering decisions have an obvious best solution.

I'd require alternatives when a meaningful architectural choice exists, rather than forcing alternatives for every task.

Similarly, the plan being "mostly visual" might be unnecessarily expensive in v1. Diagrams are useful when they communicate something, but shouldn't become mandatory ceremony.

The real requirement should be that the plan communicates the proposed change clearly enough for a human to approve it.

## **5. Specific inconsistencies and missing requirements**

These are smaller than the architectural issues, but worth fixing in the next revision.

| Location  | Issue                                                                                                     | Suggested resolution                                                                   |
| --------- | --------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------- |
| §2 vs §13 | Scope says v1 includes CI watching and fixing, but doesn't explicitly define CI integration requirements. | Specify supported CI operations and failure handling.                                  |
| §6 vs §7  | Planner cannot push, but plans are proposed to live on the task branch.                                   | Make the orchestrator responsible for plan publication.                                |
| §8        | Review rounds and CI fix pushes have separate limits.                                                     | Define how they interact and what triggers escalation.                                 |
| §9        | Tier 3 requires a human look at security findings.                                                        | Require explicit acknowledgement, not merely presentation.                             |
| §10       | Protected paths include the protected-paths list itself.                                                  | Define an out-of-band policy source that cannot be modified by an ordinary task.       |
| §11       | Kill switch parks tasks, but doesn't define process termination.                                          | Define graceful shutdown, forced termination, and recovery.                            |
| §12       | Full traces are retained.                                                                                 | Define secret redaction, retention, and access controls.                               |
| §14       | Targets are established after 20 tasks.                                                                   | Define the baseline methodology and what happens if fewer than 20 tasks are completed. |
| §15       | Harness and model selection are unresolved.                                                               | Decide the interface now, even if the implementation choice is deferred.               |

A few additional requirements are missing:

**Repository onboarding**

What happens when a new repository is registered?

I'd want a preflight that checks:

- Git status and branch cleanliness.
- Language and build tooling.
- Existing test commands.
- CI configuration.
- Branch protection.
- Protected paths.
- Secret scanning.
- Required GitHub permissions.

Don't let the first task discover all these requirements during implementation.

**Human intervention**

The spec covers approval and escalation, but not enough about human takeover.

For example:

- Can a human edit the branch while the agent is running?
- Does the agent stop immediately when a human takes over?
- Can the human resume the agent?
- How does the factory detect external commits?
- Can a task be cancelled without deleting its worktree?

I'd make human takeover a first-class lifecycle operation.

**Failure classification**

Not every failure should trigger another implementation attempt.

Distinguish:

- Agent failure.
- Infrastructure failure.
- CI failure.
- Test failure.
- Reviewer disagreement.
- Security escalation.
- Human rejection.
- Budget exhaustion.

This will make both recovery and later scoring much more meaningful.

## **6. My recommended v1 architecture**

I'd organize the system into six relatively independent components.

**1. CLI / Human Interface**

Intake · Questions · Approval · Escalation · Status

**2. Orchestrator**

State machine · Event log · Budgets · Scheduling · Recovery

**3. Agent Runtime**

Planner · Implementer · Reviewers

**4. Execution Environment**

Worktrees · Sandboxing · Tool permissions

**5. Verification**

Tests · Linters · SAST · CI · Reviewer aggregation

**6. Persistence**

SQLite · Artifacts · Audit traces · Cost records

The key architectural principle:

**The orchestrator owns the workflow. Agents perform work within the workflow.**

Agents should never be responsible for deciding their own permissions, budgets, approval status, or whether they are allowed to proceed to another stage.

That belongs to deterministic application code.

I'd also make the verification layer independent of the agent runtime. You should be able to replace the agents without replacing the quality-control infrastructure.

## **7. What I'd actually build first**

I would not attempt to implement all of section 2 in one go.

I'd use the following milestones:

1. **Milestone 1: One task, one repo, one PR**
   - CLI intake.
   - Repository registry.
   - Planner.
   - Plan approval.
   - One implementer.
   - Isolated worktree.
   - Local tests.
   - PR creation.

   First end-to-end proof
2. **Milestone 2: Durable execution**
   - SQLite persistence.
   - Event-driven state transitions.
   - Resume after restart.
   - Idempotency.
   - Cancellation.
   - Cost and time budgets.
3. **Milestone 3: Automated quality control**
   - CI monitoring.
   - Deterministic checks.
   - Correctness reviewer.
   - Security reviewer.
   - Bounded fix loop.
   - Escalation.
4. **Milestone 4: Production hardening**
   - Execution sandbox.
   - Protected-path enforcement.
   - Credential isolation.
   - Human takeover.
   - Audit and secret redaction.
   - Failure recovery testing.
5. **Milestone 5: Expand autonomy**
   - Maintainability reviewer.
   - Domain reviewers.
   - More repositories.
   - Factory self-modification.
   - More sophisticated planning.

One important nuance: sandboxing and credential isolation must be implemented before allowing agents to execute arbitrary repository code. Milestone 4 is a functional expansion milestone, not permission to defer basic security.

## **8. The eight decisions I'd resolve before coding**

These are the open questions I'd prioritize from section 15.

| Priority | Question            | My position                                      |
| -------- | ------------------- | ------------------------------------------------ |
| 1        | Agent runtime       | Pick one initially, but abstract it.             |
| 2        | Execution isolation | Container or VM with explicit permissions.       |
| 3        | Plan storage        | SQLite canonical, versioned plan artifact.       |
| 4        | First repo          | Pick the simplest representative repo.           |
| 5        | CI                  | GitHub Actions initially.                        |
| 6        | Budgets             | Start conservative; tune using actual task data. |
| 7        | Reviewer domains    | Correctness and security first.                  |
| 8        | Notifications       | Terminal only.                                   |

I would remove the Tier 1 auto-approval question from the immediate decision list. Keep human approval for all tasks until you have evidence that the planning process is reliable.

## **9. The Laya strategy: one adjustment**

I'd make one meaningful change to section 13.

Don't think of Laya primarily as a nightly scoring engine. Think of v1 as building the dataset and evaluation infrastructure that could eventually support Laya.

I'd record these events from day one:

- Plan approved/rejected.
- Plan changes requested.
- Reviewer findings.
- Reviewer false positives.
- Human corrections.
- Implementer scope deviations.
- CI failures and subsequent fixes.
- Post-merge defects.
- Human time spent.

I'd also preserve the exact artifact and commit SHA associated with each judgment.

One concern: a solo user may not generate hundreds of high-quality labels quickly. Don't make fine-tuning a prerequisite for v3. Start with evaluation datasets, simple deterministic metrics, and an LLM judge with human auditing. Introduce Laya only when it demonstrates measurable value.

## **10. Final verdict**

# **8/10**

**Architecture and product direction**

| Dimension              | Assessment             |
| ---------------------- | ---------------------- |
| Product vision         | Excellent              |
| Agent responsibilities | Very good              |
| Human approval model   | Very good              |
| Risk management        | Good                   |
| Orchestration detail   | Needs work             |
| Security architecture  | Needs significant work |
| Operational resilience | Needs work             |
| Measurement strategy   | Very good              |

My biggest takeaway:

**The hard part of Poop Factory isn't getting agents to write code. It's building a reliable system that knows when to let agents work, when to stop them, and when to ask a human.**

Your spec already understands that philosophically. The next revision needs to make it true mechanically.

### **My three recommended changes to v0**

If I were editing this document, I'd make three additions:

1. **Section 11A: Execution and security architecture.** Define actual sandboxing, permissions, credential boundaries, and enforcement.
2. **Section 12A: Orchestration and recovery.** Define event semantics, idempotency, leases, crash recovery, and task resumption.
3. **Section 8A: Verification contracts.** Define review rounds, commit SHA binding, finding aggregation, and merge-readiness.

Everything else can evolve as you build.

### **One strategic question**

There's one product decision that I think deserves particular attention:

Are you building a factory that *runs coding agents*, or a factory that *owns the entire software delivery process*?

I strongly favor the second.

That means the agent runtime is replaceable infrastructure. The valuable asset is the orchestration, policy enforcement, verification, audit trail, and accumulated engineering knowledge.

If you get that boundary right, Poop Factory can survive multiple generations of coding agents and models without having to be rebuilt around each new one.

**I'd revise the spec around that principle, then start building Milestone 1.**