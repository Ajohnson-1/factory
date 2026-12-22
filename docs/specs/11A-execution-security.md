# 11A — Execution and Security Architecture

The sandbox and credential model. Enforcement code: `crates/factory-exec/src/lib.rs` (launch-time),
`crates/factory-verify/src/lib.rs` (pre-PR policy), the CI re-check job (post-hoc), `crates/factory-github`
(daemon-side GitHub API + push), `crates/factory-store` (trace storage/redaction). Companion documents:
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
| Filesystem | Read/write **only the task worktree** (bind-mounted rw) + omp state under `/agent` (per-task scratch rw; host `config.yml`/`models.yml` ro; host memory root rw at `/agent/memories`, human-approved 2026-12-11; Trilium-only `mcp.json` staged in the scratch, human-approved 2026-12-11) + the factory-curated skill packages read-only at `/skills` (planner/implementer opt-in, human-approved 2026-12-15; `--no-skills` stays pinned, so the packages are prompt-referenced read-on-demand material, never harness-discovered skills) | `TaskSpec::mounts` is constructed by the orchestrator, not the agent; host `$HOME`, `~/.ssh`, `.env` are inside `FORBIDDEN_CONTAINER_PATHS` (§4) and cannot be mounted. The staged `mcp.json` is the `mcpServers.trilium` slice of the host file only — the GitHub entry (PAT) never crosses (§5); the checkout's `.git/config`+`.git/hooks` sit under a read-only mount for every role. The `/skills` bind is the `skills: true` mount class: read-only only, pinned container path, one mount per spec, mutually exclusive with `repo_store` — §3 |
| Shell | Arbitrary commands **only inside the container** | Every `AgentRuntime::invoke` (planner, implementer, both reviewers) executes in the runner container (`factory-exec`); the host binary is never invoked directly; dev-mode `systemd-run` sits behind the same trait with the same spec checks |
| git | Commit **only the task branch** `factory/task-<id>`, in its own worktree; push is daemon-only | One worktree + one branch per task (`factory-git`); the daemon pushes over the deploy key behind a mechanical `factory/task-` namespace guard; containers hold no GitHub credential (§5) and the checkout's `.git/config`+`.git/hooks` sit under a read-only mount for every role |
| GitHub | Nothing directly — all GitHub API traffic is daemon-side | The daemon's octocrab client holds the credential (§5); containers hold none, so there is nothing to exfiltrate from a launch even if its egress were widened |
| Network | Per-role egress only, **deny-by-default** | `NetworkPolicy` on launch: `None` (reviewers/agents that only need the repo — no egress), `GithubOnly` (implementer: github.com + the repo's declared registries), `Allowlisted` (registry-declared extra egress; adding an entry is a `config/repos.toml` policy change, never an agent decision). Every agent launch additionally reaches Trilium (`192.168.0.172:8080`, per-repo `egress_allow`, Registry source; planner/reviewers ride `egress_allow` only, never the build registries) — human-approved 2026-12-11 |
| Secrets | See no host credentials at all | No production credentials in any sandbox, v1–present (v0 §11); task containers receive no GitHub credential (§5 — the pr-agent advisor is the one declared exception); the sole in-container credential is the Trilium MCP token inside the staged `/agent/mcp.json` (file only, never env/argv); secret values in traces are redacted before insert (§6) |
| Processes | See/signal only its own container's processes | Own PID namespace; no host processes; no docker socket inside the task container (`/var/run/docker.sock` ∈ `FORBIDDEN_CONTAINER_PATHS`) |
| Factory config | Read a per-task **read-only** export | Policy (protected paths, secret inventory, budgets, reviewer domains) lives in the factory DB + `config/repos.toml`, keyed by repo id, **outside every worktree**; only a read-only export of this repo's slice is mounted. The task cannot edit the policy that judges it because it is not in the checkout the task sees |
| Privilege escalation | Nothing by default | Any widened mount, new network destination, or new env entry is a registry/config change that a **human must approve**; there is no in-task escalation path. The shared omp memory root rw mount (2026-12-11) is one such approval: task agents may write host memory, whose content omp treats as heuristic context only — never as policy, and never overriding repo state or user instruction. Trilium egress + the Trilium-only MCP staging (2026-12-11) is another: task agents may read/write the memory/notes backend (planner/implementer write `notes/`; reviewers are prompt-bound read-only — the token itself is full-access, so this row's mechanical bound is the egress + file slice, not per-role token scoping). The staged `/skills` read-only mount (2026-12-15) is another: planner and implementer containers receive the factory's curated skill packages read-only — knowledge in, no write channel, and the pinned `--no-skills` keeps every other skill directory (repo or host) undiscovered |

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
  `spec_violations` rejects any `env_allowlist` entry or assignment whose name tokenizes (snake_case and
  camelCase humps) into the credential vocabulary (`SECRET`, `TOKEN`, `KEY`, `PASSWORD`, `AUTH`,
  `AUTHORIZATION`, `BEARER`, `SESSION`, …): task containers carry no credential material at all (§5); the
  one declared exception is the pr-agent advisor's env credential (§10).
- **`FORBIDDEN_CONTAINER_PATHS`** — `/home`, `/root`, `/run/host`, `/var/run/docker.sock`, `/var/lib/factory` —
  covers host home (ssh keys, `.env`, docker config), the control socket, and the factory's own state. Enforcement
  is **`factory_exec::spec_violations(&spec)` at launch time** (any mount whose container path equals or is under a
  forbidden path, or any credential-shaped env name ⇒ non-empty violations ⇒ the container MUST NOT start), and the
  same function is **re-checked in CI** against the launch-spec construction, so a regression in the launch code
  fails CI rather than leaking a mount. `spec_violations` is pure and deterministic; the proof test (M4 exit) is
  that an agent inside the sandbox cannot read host keys or `.env`.
- **Skills mount class (P3.10, 2026-12-15):** a `skills: true` mount must be read-only, pinned to
  `/skills` (`SKILLS_CONTAINER_PATH` — deliberately outside every omp skill-discovery root: the `/work`
  walk-up dirs, the `/tmp` HOME, the `/agent` agentDir), mutually exclusive with `repo_store`, and unique
  per spec; `spec_violations` judges all four at launch. A writable or duplicated staged set would let one
  run rewrite the curated knowledge the next run receives, and a second path would be a source the prompt
  catalog does not list. The class delivers the factory's `skills/` tree (human-approved/merged like
  `review-guide/`, §7) into opted-in roles; discovery stays off — `omp_argv` keeps `--no-skills`, so the
  only skill content in a container is the daemon-chosen bind plus its orchestrator-owned prompt block.
- Exactly one container per task at a time; the container is **removed on terminal state**. Cancellation keeps the
  worktree (human may want the diff) and deletes the container (12A §8).
- **Capability shape (task 74, 2026-12-22):** every launch drops the full default capability set
  (`--cap-drop ALL`) and refuses setuid escalation (`no-new-privileges`). The one exception is the
  **implementer shape** (writable worktree, `worktree_readonly == false`): it additionally retains
  `CAP_DAC_OVERRIDE` (`--cap-add DAC_OVERRIDE`), because the worktree is owned by the host checkout uid while the
  container runs under userns-remap (container uid 0 ↔ host uid 100000+) with CapEff=0 — without the cap the kernel
  DAC-denies every write and the implementer cannot `git commit` its own work (the git-provisioning wall). The cap
  relaxes uid checks only *within* the mount set the spec already declares: `:ro` mounts keep their `:ro` suffix
  (MS_RDONLY is enforced at the mount layer; a capability does not override it) and unmounted host paths stay
  unreachable. Planner/reviewer/diagnosis launches (`worktree_readonly == true`) never write the worktree and keep
  the full drop. `scripts/git_provisioning_probe.sh` is the host-side probe (CapEff diagnostic, in-container
  `git commit`, `:ro`-write denial, hardlink block, no-cap negative control).
- Reviewer containers get `NetworkPolicy::None` or `GithubOnly` per role (reviewers need the repo content only —
  the worktree at the frozen SHA is already mounted); implementers get `GithubOnly`.
- **Deviation (M4 as landed):** every agent role — reviewers included — runs against a **remote model endpoint**
  on the LAN (the LLM at `192.168.0.126:12345`), so `NetworkPolicy::None` is unusable for any omp-driven role;
  reviewers keep `GithubOnly` and the endpoint enters the effective spec's `egress` list tagged
  `runtime_llm` (at most one such entry, set by the daemon's own config — never by a repo or an agent).
  Registry destinations (crates.io/static.crates.io) are tagged `registry` from the repo entry. Enforcement is
  a pair of nftables generations (`FACTORY-Egress-A`/`FACTORY-Egress-B`, managed via iptables-restore/iptables-nft
  from the daemon's host network namespace with `CAP_NET_ADMIN`, hooked from `DOCKER-USER` position 1 for the task
  network's 172.30.0.0/16): established + DNS to docker's embedded resolver only (`127.0.0.11:53`, udp+tcp) + each allowlisted destination's **resolved IPv4 addresses** — residual: queries still recurse upstream host-side, so a low-rate label channel to an attacker authoritative domain remains (bounded by resolver rate/logging), unlike the direct arbitrary-resolver tunnel this closes,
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

## 5. Credentials: no agent-held credential (2026-12-11 audit)

- **Task containers carry no GitHub credential at all.** There is no
  mint, no token file mount, and no `token_mints` table. The earlier
  M4 model — a per-launch 0400 *copy* of the daemon's fine-grained PAT,
  "revoked" by file deletion — was a copy of a static, server-side
  valid credential: file deletion never invalidated the bytes, and
  nothing except a prompt ("do not push") restrained its use. It is
  gone by construction now: nothing to copy, nothing to revoke.
- **Who pushes:** only the daemon, over the per-repo SSH deploy key
  (`factory-git::push_branch`, branch-guarded to `factory/task-*`),
  and only the daemon talks to the GitHub API (octocrab client with
  the daemon-resident credential). The implementer commits locally on
  the task branch — the only writes it needs are the narrowed RW git
  subtrees (objects, `refs/heads/factory`, matching logs, own gitdir)
  under the read-only checkout base (§2 Filesystem row), so
  `.git/config` and `.git/hooks` are structurally out of its write
  reach. **Precondition (enforced at launch):** the RO base shares a
  superblock with the RW submounts, so a hardlink of `.git/config`
  into an RW subtree would write through to the real file. Launches
  refuse when the primary `.git/config` is already hardlinked
  (nlink > 1) or is hardlinkable by container root under
  `protected_hardlinks` (owner euid 0, or the applicable permission
  class grants euid 0 read+write — `--cap-drop ALL` removes
  CAP_FOWNER). **Capability-aware (task 74, 2026-12-22):** the
  implementer shape retains `CAP_DAC_OVERRIDE` (§3), which grants
  read+write access to every mounted path but *not* `CAP_FOWNER`;
  `protected_hardlinks` keys off ownership/CAP_FOWNER rather than mere
  r+w access, so DAC_OVERRIDE does not re-open the write-through
  hardlink path. The guard's mode-bit pre-check stays sound and the
  kernel stays the runtime backstop — verified empirically (the config
  hardlink into an RW subtree stays blocked and `:ro` writes stay
  denied; `scripts/git_provisioning_probe.sh`). Operator fix: chown
  the config to a non-root user
  without other-write (e.g. mode 0640). Daemon git additionally
  validates `GIT_DIR`/`GIT_COMMON_DIR` against the registry checkout
  threaded through `factory-git` (a rewritten `commondir` fails
  closed before git spawns).
- **pr-agent exception (unchanged):** the advisory reviewer still
  takes its GitHub token + model key via env (`allow_credential_env`),
  its documented interface. It reviews and comments; it does not push.
  Its image is digest-pinned; the token is the daemon credential
  scoped read-ish by GitHub-side repo scope.
- **Future shape:** if a role ever genuinely needs an API credential
  in-container, it must be a GitHub App installation token — minted
  server-side, per-repo, minutes-TTL, revocable server-side — never a
  copied PAT. The `TaskSpec::token_file` field and the whole mint
  lifecycle were removed rather than left as dead plumbing for it.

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
policy enforcement, mount policy including `FORBIDDEN_CONTAINER_PATHS` + `spec_violations` in CI, no-credential-in-container policy (§5),
protected-path rejection with CI re-check, and trace redaction. Until then, a `config/repos.toml`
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
