# 11A — Execution and Security Architecture

The sandbox and credential model. Enforcement code: `crates/factory-exec/src/lib.rs` (launch-time),
`crates/factory-verify/src/lib.rs` (pre-PR policy), the CI re-check job (post-hoc), `crates/factory-github`
(token mint), `crates/factory-store` (trace storage/redaction). Companion documents:
`docs/specs/8A-verification-contracts.md` (what verification decides) and
`docs/specs/12A-orchestration-recovery.md` (container lifecycle under crash/stop).

## 1. Threat model

Assume **a bug or a prompt injection in an agent that has shell access inside the task worktree**. The agent runs
arbitrary repo code with a general-purpose shell; its judgment is not a security boundary at any point. The injected
or buggy agent may: read anything in its worktree, run any binary in the runner image, exfiltrate anything reachable
from the container, and shape its own PR text and review output. It MUST NOT be able to: read host credentials,
touch other tasks or the main checkouts, push anywhere but its task branch, merge, change repo settings, reach the
internet beyond its `NetworkPolicy`, read or edit factory policy, or escape its process namespace.

Design consequence: **the security reviewer is advisory; enforcement is mechanical and independent of verdicts.**
A reviewer's "approve" never relaxes a policy — `factory-exec` rejects a non-conforming launch spec regardless of
any agent's or reviewer's verdict, and `factory-verify` rejects a policy-violating diff regardless of any approval
(8A §3). Conversely, a reviewer's "escalate" grants no extra enforcement; the checks run unconditionally.

## 2. Enforcement capability table

| Capability | Task container may | Mechanism (never prompt-based) |
| --- | --- | --- |
| Filesystem | Read/write **only the task worktree** (bind-mounted rw) + token file + omp state under `/agent` (per-task scratch rw; host `config.yml`/`models.yml` ro; host memory root rw at `/agent/memories`, human-approved 2026-12-11; Trilium-only `mcp.json` staged in the scratch, human-approved 2026-12-11) | `TaskSpec::mounts` is constructed by the orchestrator, not the agent; host `$HOME`, `~/.ssh`, `.env` are inside `FORBIDDEN_CONTAINER_PATHS` (§4) and cannot be mounted. The staged `mcp.json` is the `mcpServers.trilium` slice of the host file only — the GitHub entry (PAT) never crosses (§5) |
| Shell | Arbitrary commands **only inside the container** | Every `AgentRuntime::invoke` (planner, implementer, both reviewers) executes in the runner container (`factory-exec`); the host binary is never invoked directly; dev-mode `systemd-run` sits behind the same trait with the same spec checks |
| git | Push/commit **only the task branch** `factory/task-<id>`, in its own worktree | One worktree + one branch per task (`factory-git`); the minted token (§3) physically cannot write the default branch; other checkouts are not mounted |
| GitHub | Create/update branch and PR for this repo only | **Short-lived, repo-scoped, task-scoped token via file mount — never an env var** (§5); branch protection forbids push to `master`/`main`, merge, and settings changes |
| Network | Per-role egress only, **deny-by-default** | `NetworkPolicy` on launch: `None` (reviewers/agents that only need the repo — no egress), `GithubOnly` (implementer: github.com + the repo's declared registries), `Allowlisted` (registry-declared extra egress; adding an entry is a `config/repos.toml` policy change, never an agent decision). Every agent launch additionally reaches Trilium (`192.168.0.172:8080`, per-repo `egress_allow`, Registry source; planner/reviewers ride `egress_allow` only, never the build registries) — human-approved 2026-12-11 |
| Secrets | See no host credentials at all | No production credentials in any sandbox, v1–present (v0 §11); the only credentials the container receives are its own task token and the Trilium MCP token inside the staged `/agent/mcp.json` (file only, never env/argv); secret values in traces are redacted before insert (§6) |
| Processes | See/signal only its own container's processes | Own PID namespace; no host processes; no docker socket inside the task container (`/var/run/docker.sock` ∈ `FORBIDDEN_CONTAINER_PATHS`) |
| Factory config | Read a per-task **read-only** export | Policy (protected paths, secret inventory, budgets, reviewer domains) lives in the factory DB + `config/repos.toml`, keyed by repo id, **outside every worktree**; only a read-only export of this repo's slice is mounted. The task cannot edit the policy that judges it because it is not in the checkout the task sees |
| Privilege escalation | Nothing by default | Any widened mount, new network destination, or new env entry is a registry/config change that a **human must approve**; there is no in-task escalation path. The shared omp memory root rw mount (2026-12-11) is one such approval: task agents may write host memory, whose content omp treats as heuristic context only — never as policy, and never overriding repo state or user instruction. Trilium egress + the Trilium-only MCP staging (2026-12-11) is another: task agents may read/write the memory/notes backend (planner/implementer write `notes/`; reviewers are prompt-bound read-only — the token itself is full-access, so this row's mechanical bound is the egress + file slice, not per-role token scoping) |

## 3. Container launch mechanics

- The factory daemon runs as a docker service on the single host and gets `/var/run/docker.sock`; **task containers
  are launched as siblings on the host docker daemon through that socket, not nested.** The host runs nothing but
  docker: no cargo/rustc/omp on the host path, toolchain + `omp` + git are baked into the per-repo runner image
  (`images/runner-rust/` → `factory-runner-rust` for DiscordMod), named in the repo's `config/repos.toml` entry.
- The orchestrator builds a `TaskSpec { task_id, runner_image, worktree, network, env_allowlist, mounts }` and hands
  it to `factory-exec`. The spec is constructed entirely from registry + store data; no field originates from agent
  output.
- **Env is scrubbed to an explicit allowlist** (`env_allowlist`): the container environment starts empty and only
  named non-credential variables are injected. The default allowlist carries no credential-shaped names —
  `spec_violations` rejects any `env_allowlist` entry whose name contains `SECRET`, `TOKEN`, `KEY`, or
  `PASSWORD` (case-insensitive): credential material travels as file mounts only.
- **`FORBIDDEN_CONTAINER_PATHS`** — `/home`, `/root`, `/run/host`, `/var/run/docker.sock`, `/var/lib/factory` —
  covers host home (ssh keys, `.env`, docker config), the control socket, and the factory's own state. Enforcement
  is **`factory_exec::spec_violations(&spec)` at launch time** (any mount whose container path equals or is under a
  forbidden path, or any credential-shaped env name ⇒ non-empty violations ⇒ the container MUST NOT start), and the
  same function is **re-checked in CI** against the launch-spec construction, so a regression in the launch code
  fails CI rather than leaking a mount. `spec_violations` is pure and deterministic; the proof test (M4 exit) is
  that an agent inside the sandbox cannot read host keys or `.env`.
- Exactly one container per task at a time; the container is **removed on terminal state**. Cancellation keeps the
  worktree (human may want the diff) and deletes the container (12A §8).
- Reviewer containers get `NetworkPolicy::None` or `GithubOnly` per role (reviewers need the repo content only —
  the worktree at the frozen SHA is already mounted); implementers get `GithubOnly`.
- **Deviation (M4 as landed):** every agent role — reviewers included — runs against a **remote model endpoint**
  on the LAN (the LLM at `192.168.0.126:12345`), so `NetworkPolicy::None` is unusable for any omp-driven role;
  reviewers keep `GithubOnly` and the endpoint enters the effective spec's `egress` list tagged
  `runtime_llm` (at most one such entry, set by the daemon's own config — never by a repo or an agent).
  Registry destinations (crates.io/static.crates.io) are tagged `registry` from the repo entry. Enforcement is
  a pair of nftables generations (`FACTORY-Egress-A`/`FACTORY-Egress-B`, managed via iptables-restore/iptables-nft
  from the daemon's host network namespace with `CAP_NET_ADMIN`, hooked from `DOCKER-USER` position 1 for the task
  network's 172.30.0.0/16): established + DNS(udp/53) + each allowlisted destination's **resolved IPv4 addresses**,
  then a final DROP. IPv4-only by design — iptables is ip-family and an AAAA-only destination is a hard error at
  resolution (a v6-capable allowlist would need an ip6tables twin; the resolved-target probes confirmed this
  choice; live proof: exit run (a)). The sync is **atomic and reconciling** (M4-review findings 1–3): each rebuild
  builds the spare generation in ONE `iptables-restore --noflush` transaction, then inserts its `DOCKER-USER` jump
  before deleting the old one (no traffic window is un-judged; a crash mid-flip converges on the next sync), and
  each launch's declared destinations ride `factory-launch:<container>` comment tags so the next reconciliation —
  run before EVERY launch, not just on target-set change — carries only rules whose owning `factory-task*` container
  is still running. Chain content is **daemon-owned**: an untagged or foreign rule inside a `FACTORY-Egress*`
  generation is NOT carried — it is dropped, because the generation is rebuilt from the running launches' declared
  specs, not edited in place (external state that must survive belongs in `DOCKER-USER`, which the daemon only
  ever prepends its own jump to). Reconciliation is concurrency-safe (round-2 item 3): the whole
  enumerate/rebuild/flip sequence runs under a process-wide sync lock, and every successful sync pins its launch
  name in a bounded pending registry — `docker ps` does not report a container that `docker run` has not started
  yet, so without the pin a concurrent sync would classify the just-committed rules dead-owner and drop them for
  the new container's whole life; pinned names expire once `docker ps` observes them or after a fixed age. When no
  subnet jump exists the sync additionally scans both generations and the round-1 legacy chain (`FACTORY-Egress`)
  for running-owned rules before rebuilding — "no jump" is not "nothing to carry" (a generation built by a sync
  that crashed before its insert still holds live launches' openings) — and a host mid-upgrade from the legacy
  single chain has its running rules carried into the new generation while its jump and husk are retired once.
  An existing `factory-task` network
  whose `IPAM` subnet is not exactly 172.30.0.0/16 is refused at `ensure_task_network` (the egress hook and the
  DNS pin both assume it; a stale network must be deleted deliberately, not silently repinned).

## 4. Advisory vs mechanical

Two independent layers, deliberately not wired to each other:

1. **Advisory:** `CorrectnessReviewer` / `SecurityReviewer` verdicts and `Finding`s (8A §2). These can be wrong,
   biased, or injected; they influence only the human and the `merge_ready` bookkeeping.
2. **Mechanical:** `factory-exec` launch rejection (§3), `factory-verify` deterministic checks against the frozen
   SHA (protected paths, scope drift, secret scan, dependency/egress diff), and the CI workflow re-check. These run
   regardless of any verdict; only the `MergeReadiness::ready()` predicate (8A §3) may say "safe to present for
   merge", and it is evaluated by code.

The CI re-check exists because the pre-PR check runs in the daemon's trust domain: re-running the policy checks on
GitHub Actions against the pushed commit catches a compromised daemon or a launch bug. Protected paths are enforced
in both places; the policy source cannot be edited by the task because it is not in the checkout (§2, last row).
The judge FILE itself — `scripts/check_pr_policy.py` — is protected policy in every registry entry that carries the
re-check job (the factory entry covers it, and `.github/workflows/recheck.yml`, via `scripts/**` and
`.github/workflows/**`): rewriting the judge or its pipeline is a rules change that needs a human-approved plan,
and the workflow additionally executes only the BASE commit's copy of judge, registry, and judge-test suite, so a PR
can neither edit its judge in the checkout nor judge itself with an edited one (M4-review finding 5; the base copy
and the scoped per-`[[repos]]`-entry selection are pinned by `scripts/test_check_pr_policy.py`).

## 5. Credentials: mint, lifetime, rotation

- `factory-github` mints a **repo-scoped, task-scoped token** (from the repo's provisioned deploy credential, e.g.
  `factory_github_deploy_discordmod_ed25519`) with permissions limited to: create/update the task branch, open/update
  the task PR, read checks. It cannot push `master`/`main`, cannot merge, cannot change settings — belt (scopes) and
  suspenders (branch protection).
- The token is injected as a **file mount** (rotatable, revocable, and absent from `/proc/*/environ`, so a leaked
  process listing or a traced shell transcript cannot carry it in plain env), never an env var (§3).
- **Lifetime:** a minted token's TTL MUST NOT exceed the task's `Budget::wall_clock_secs`; minting happens at
  `WorktreeCreated` time, per container launch, not per task, so a task that spans restarts never carries a token
  older than its last launch.
- **Rotation/revocation:** the token is revoked when the task reaches any terminal state (`Merged`, `Cancelled`,
  `Rejected`), when the task is parked (`Escalated`, `AwaitingPlanApproval` past lease release), and whenever the
  lease is re-claimed after expiry (12A §3) — the new container launch mints a fresh token; the old file mount dies
  with the old container. A suspected compromise revokes every live token by restarting the daemon: tokens are
  per-launch artifacts, so nothing survives a daemon bounce.

- **Deviation (M4 as landed):** the deploy credential is a fine-grained PAT, which cannot self-mint child tokens,
  so a "minted token" is a per-launch **file copy of the repo-scoped PAT**, mounted 0400 read-only at
  `/run/secrets/task_token` and revoked by file deletion + a `token_mints.revoked_at` stamp (TTL enforced at
  mint time and by boot purge; the per-launch lifecycle of the rows matches this section). The boot and stop
  sweeps are driven by the `token_mints` rows themselves — every un-revoked mint dies at a daemon bounce,
  including one whose task row went terminal before its revoke landed (M4-review finding 10), so "nothing
  survives a daemon bounce" holds across crash windows, not just clean paths. The file is created `O_CREAT`
  mode 0400 — the bits exist before the secret does (finding 11; a write-then-chmod window left it
  world-readable, racing the `factory-exec` launch gate that refuses any `token_file` whose mode is not
  exactly 0400). The permission story
  therefore leans on GitHub-side repo scope plus the daemon's retained push authority for merges, not on
  child-token scopes; a GitHub App installation token (true per-task mint, no `master` push permission) is the
  future drop-in replacement. pr-agent keeps its advisory env credential (`allow_credential_env`), an accepted
  M3 deviation (it reviews, it does not push). The tokens directory MUST be pinned to a **host path identical
  inside the daemon** (`FACTORY_TOKENS_DIR`, compose.yaml): the daemon's own `$HOME` is container-local, and
  dockerd resolves launch binds on the host — a mistargeted dir fabricates an empty directory over the mint
  (caught live in the M4 exit run; `DockerSandbox::run` now refuses a `token_file` host path that is not a
  regular file).

## 6. Traces and redaction

- Every `AgentRuntime::invoke` yields `AgentResult { run_id, status, output, tool_trace_path, artifacts }`; the
  trace is JSONL — prompts, tool calls, outputs, model used — stored at `agent_runs.trace_path`
  (`crates/factory-store`), and is the raw material for the Laya dataset (8A §2 false-positive data likewise).
- **Secrets are redacted BEFORE insert**, never "before display": the redactor runs on the JSONL stream between the
  runner container and the store, using the repo's exported secret inventory (names + known values from the
  registry). A trace row exists only in redacted form; the raw stream inside the container dies with the container.
  Order is a hard invariant: redact → write; there is no window where a stored artifact holds an unredacted value.
  Coverage follows the shapes the JSONL corpus actually carries — quoted key/value assignments (`"NAME":"value"`,
  finding 8) and complete PEM private-key blocks BEGIN..END inclusive (the base64 body IS the key material;
  finding 9) — pinned by `crates/factory-store/src/redaction.rs` tests, and deliberately wider than the CI diff
  judge's line-shaped twin where the formats differ.
- **Retention:** redacted traces of `Merged`/`Rejected`/`Escalated` tasks are kept for the life of the factory
  dataset (they are the evaluation corpus); traces of `Cancelled` tasks and of `RunStatus::Interrupted` runs are
  purged after 30 days. Cost and usage rows (`Usage` attribution per task and per agent) are retained with the
  events permanently — they are the audit record, not trace payload.

## 7. Self-modification gate

The factory repo is a registry entry like any other (v0 §10), and the factory may eventually open PRs to itself.
**Self-modification is allowed only after the full M4 sandbox enforcement is in place and proven**: complete network
policy enforcement, mount policy including `FORBIDDEN_CONTAINER_PATHS` + `spec_violations` in CI, file-mounted
token policy, protected-path rejection with CI re-check, and trace redaction. Until then, a `config/repos.toml`
entry for the factory repo MUST NOT be schedulable — the orchestrator refuses tasks whose repo is the factory repo
while the M4 enforcement flag is unset. Rationale: a self-modifying agent edits the prompts, reviewer config, and
scoring logic that gate it; in task repos those paths are protected and always Tier 3 (8A §4/§6). The factory's own
registry entry protects its enforcement surface — the gate commands (`Makefile`), the sandbox image (`Dockerfile`),
`compose.yaml`, workflows, `scripts/**`, `docs/specs/**`, the registry, and the core crates — with one honest
deviation from the blanket wording: per 13A §6 the factory's self-modification targets (`AGENTS.md`,
`review-guide/**`, prompts) stay deliberately unprotected, because they are precisely what a self-modification
task exists to edit, and the human `approve` flow, not a protected glob, is their gate. The mechanical
layers above are the only thing standing between an injected self-edit and policy tampering.

## 8. Day-one floor (M1) vs full policy (M4)

From M1 — because agents execute arbitrary repo code from the first milestone — even before the full policy lands:
env scrubbed to an explicit allowlist; no `~/.ssh` and no host `.env` inside the sandbox; repo-scoped, task-scoped
token that cannot push default branch, merge, or change settings; one worktree container per task, removed on
terminal state. Full network allowlisting, the complete mount policy, and the CI re-check harden at M4; self-
modification stays gated behind M4 completion (§7). Every item in §2 is machine-verifiable from the `TaskSpec` the
daemon would build for a task — `factory status` prints the effective spec so a human can audit it without reading code.
