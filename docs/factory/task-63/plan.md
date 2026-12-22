<!-- factory task 63 · plan-hash 256c184441e731f96b34b32ae7d497b2885b3d8d9342ff56ed978415a27641ee · tier Tier3 -->

# Stage curated skill packages read-only into task containers

## Plan

# Stage curated skill packages read-only into task containers

Closes gap 10 (P3.10) of `research/software-factory-talk-gap-report-2026-12-14.md`: task containers run `--no-skills` (`crates/factory-agent/src/lib.rs:220`), so factory-curated knowledge never reaches a role as a skill package — host sessions get skills, containers get only Trilium text + shared memory files.

## Context (what I read)

- Report P3.10 + P2 #7 (`research/software-factory-talk-gap-report-2026-12-14.md:135-160`): the denial strategy (`--no-skills --no-extensions ...`) is deliberate at today's tiny catalog; this slice adds a *staged* channel without reopening discovery.
- Mount precedents: `review_guide_mount()` (`crates/factory-orchestrator/src/flow.rs:779-794` — pure, env knob `FACTORY_REVIEW_GUIDE_DIR`, ro bind at a fixed container path, SINGLE SOURCE shared by real launch and `effective_spec` preview), the issue-#38 staging pattern for 600-mode omp configs (`flow.rs:512-534`), `agent_mounts` scratch (`flow.rs:536-572`). Prompts themselves are not mounted — they are read daemon-side and embedded (`read_prompt_file`, `planner_once` `flow.rs:2513-2531`, `implementer_prompt` `flow.rs:2875-2889`); mount references live in orchestrator-owned prompt blocks (`review.rs:1621` review-guide line).
- Gate: `factory_exec::spec_violations` (`crates/factory-exec/src/lib.rs:365-550`) is the mechanical launch gate; `Mount` already carries one class flag (`repo_store: bool`); `docker_args` renders `host:container[:ro]` (`lib.rs:558-631`). CI re-check (`scripts/check_pr_policy.py`) judges diffs, not specs — no change needed there.
- Preview contract: `effective_spec` (`flow.rs:921-1035`) is PURE (no fs), with a documented "honest-preview caveats" section for live facts.
- Trilium (`notes/factory`, `omp-memory` mirror): no prior plan/handoff for skill staging; 11A §2/§3 record each mount widening as a dated human approval — this PR is that approval vehicle.
- omp v19.0.1 (the binary staged into the runner images, `Makefile:91-94`), inspected directly: see the key decision below.

## Key decision: prompt-referenced ro mount; `--no-skills` STAYS

**Ship:** the factory repo owns a curated `skills/` tree (one `<pkg>/SKILL.md` package per skill, git-reviewed like `review-guide/`); the daemon mounts the opted-in set read-only at `/skills` in the task container, and an orchestrator-owned prompt block lists the catalog (name + description + in-container path) telling the role to read a package's SKILL.md when the work falls in its domain. Discovery stays off: `omp_argv` is byte-identical.

**Rejected alternative — native discovery (drop `--no-skills`, mount at `/agent/skills`, filter with `--skills`):** omp v19.0.1's skill providers scan, with discovery enabled: project walk-up dirs under cwd `/work` (`.omp/skills`, `.agent/skills`, `.agents/skills`, `.claude/skills`, `.codex/skills`, `.opencode/skills`, `.github/skills` — all task-repo-controlled), `HOME=/tmp` (agent-writable), agentDir `/agent` (`.omp`-native user level + `managed-skills`, the latter always-on in the provider filter). `--skills` is only a *name-glob* filter over discovered skills (`includeSkills`, glob-matched on frontmatter `name`), so a task repo naming a skill to match the filter steers the role — a name collision defeats it. `--no-skills` does short-circuit loading ahead of any config (`o.noSkills ? empty : load()`, CLI override beats `config.yml`), which is exactly why it stays: it is the mechanical bound that makes "repo or host settings cannot steer a role beyond the staged set" true by construction. Native discovery would need provenance-scoped skill loading that omp does not expose today; revisit only if the catalog grows enough to justify it (follow-up slice, not this PR).

Consequences of keeping `--no-skills`: the staged set is delivered as *read-on-demand packages* (omp's own progressive-disclosure shape: catalog in prompt, SKILL.md read when relevant), not harness-loaded skills. The container path is `/skills` — deliberately OUTSIDE every omp discovery root (`/work` walk-up, `/tmp` home, `/agent` agentDir), so even a future accidental `--no-skills` removal cannot make it a discovery surface.

## Design

```mermaid
flowchart LR
  subgraph host["host: factory checkout (master)"]
    S["skills/&lt;pkg&gt;/SKILL.md"]
  end
  subgraph daemon["factory daemon"]
    ST["staged_skills(): scan dir + frontmatter catalog"]
    L["launch recipes (per-role opt-in): planner_launch, implementer_launch"]
    P["prompt block: catalog at /skills"]
  end
  subgraph cont["task container (opted-in role)"]
    M["/skills (ro bind)"]
    O["omp --no-skills: discovery OFF"]
  end
  S --> ST
  ST --> L
  ST --> P
  L -->|"Mount{skills:true, ro}"| D["docker run -v host:/skills:ro"]
  D --> M
  P -->|"spawn message"| O
  M -.->|"read on demand"| O
```

### 1. `skills/` — the staged set (new, factory-repo-owned)

- New top-level `skills/` directory, sibling of `prompts/` and `review-guide/` (repo-owned knowledge artifacts at the top level; `AGENTS.md` "Where things live" gains a line).
- Package format: `skills/<pkg>/SKILL.md` with YAML frontmatter requiring non-empty `name:` and `description:` (same shape the existing packages use), optional resource files alongside (mounted with the package). `skills/README.md` documents the format + how to add a package (short; mirrors `review-guide/README.md`'s role).
- Seed: `skills/factory/SKILL.md` — verbatim copy of the existing `.omp/skills/factory/SKILL.md` (the only curated skill package that exists; it encodes factory ops knowledge: make gates, protected paths, Trilium upkeep). `.omp/skills/factory/SKILL.md` STAYS (host sessions of the factory repo discover it natively — moving it would degrade host sessions); both copies get a one-line HTML comment *after* the frontmatter marking the twin and the sync duty (a comment before `---` would break frontmatter parsing). Twin drift is accepted for this slice (content is stable ops knowledge); unification (symlink or a sync check) is a follow-up.
- The staged source is the factory **checkout** (master, kept synced per 13A §1), not a task worktree — a task branch cannot alter what containers receive, exactly like the review-guide bind. `skills/` stays OUT of the factory registry `protected_paths`: `review-guide/**` and prompts are deliberately unprotected per 11A §7 (human approve/merge is their gate); same treatment here.

### 2. Mount class + `spec_violations` coverage (`crates/factory-exec`)

- `Mount` gains a second class flag `skills: bool` (follows the existing `repo_store: bool` convention — boring, additive; `Mount` is Serialize-only, so the `factory status` JSON grows the field with no descompat risk). New constant `pub const SKILLS_CONTAINER_PATH: &str = "/skills"`.
- `spec_violations` rules for `skills: true` mounts (in addition to all existing generic rules — sensitive host paths, path shape, absoluteness, `FORBIDDEN_CONTAINER_PATHS`):
  1. must be `read_only` — a writable skills mount would let an agent rewrite the staged set for the NEXT run;
  2. container path must equal `SKILLS_CONTAINER_PATH`;
  3. `repo_store` and `skills` are mutually exclusive;
  4. at most one skills mount per spec (pins the single-source property).
- `docker_args` needs no change (`read_only` already renders `:ro`; `/skills` is not nested under another mount).
- The hardlink guard (`lib.rs:689-736`) keys on `repo_store` only — untouched. `check_pr_policy.py` does not inspect mounts — untouched.

### 3. Launch recipes + per-role opt-in (`crates/factory-orchestrator/src/flow.rs`)

- `skills_mount()` — pure `Mount` constructor (env knob `FACTORY_SKILLS_DIR`, default `/home/factory/factory/skills`, mirroring `FACTORY_REVIEW_GUIDE_DIR`): host path from the knob, container `SKILLS_CONTAINER_PATH`, `read_only: true`, `skills: true`, `repo_store: false`. SINGLE SOURCE for launch + preview (the `review_guide_mount` contract).
- `staged_skills()` — the real-launch gate: returns `Option<StagedSkills { mount, packages: Vec<SkillRef{name, description}> }>`; `None` when the knob dir is missing or contains zero parseable packages (no mount ⇒ no docker-fabricated empty dir on the host, the SIBLING PATH RULE trap; no block). Scan: every `<dir>/*/SKILL.md` whose frontmatter yields non-empty `name` + `description`; unparseable dirs/packages skipped silently (the established additive-degrade philosophy: `load_user_agents_md` → None, `trilium_only_mcp_json` → None on any miss; never fail a launch over additive knowledge). Packages sorted by name for determinism.
- **Opt-in (this slice): planner + implementer.** `planner_launch` and `implementer_launch` push `staged_skills().mount` when `Some`. Reviewers do NOT opt in (their knowledge channel stays `review-guide`; opting one in later is one line in `review::reviewer_launch` + one in `reviewer_prompt`). `check_spec` (bash gates) and the pr-agent advisor: no.
- Prompt injection (flow-owned, orchestrator-owned block — role prompt FILES are untouched, same split as the review-guide constraint line at `review.rs:1621`):
  - `skills_prompt_block(&packages)` renders a `## Staged skill packages (orchestrator-owned)` block: what `/skills` is, the per-package line `- <name> — /skills/<pkg>/SKILL.md — <description>`, and the bound sentence: this list is the complete set in this container; repo and host skill directories are deliberately not discovered (`--no-skills` pinned), so nothing outside this list can steer the run.
  - `planner_once` (`flow.rs:2526-2531`): append the block after the `## Repo` section. `implementer_prompt` (`flow.rs:2875-2889`): insert before `## Approved plan`. Both call `staged_skills()`; when `None`, no block (prompt byte-identical to today).
- `effective_spec` preview (kept PURE, no fs): planner and implementer identities gain `skills_mount()` (the `/skills` ro mount); reviewer identity unchanged (still `review_guide_mount` only). The existence/catalog check is a live fact the preview never sees — documented under the existing "honest-preview caveats" (same treatment as the `/agent` scratch omission; `review_guide_mount`'s pure constructor is the exact precedent).
- `OmpLaunch`, `build_spec`, `OmpAdapter::run_role`, `omp_argv`: NO behavioral change (mounts pass through `launch.mounts`; the gate judges at `DockerSandbox::run`). `crates/factory-agent/src/lib.rs` gets a doc-comment note only: the `--no-skills` pin stays, and the staged `/skills` packages are prompt-referenced, never discovered.

### 4. Docs

- `docs/specs/11A-execution-security.md`: §2 Filesystem row — add the `/skills` ro mount (factory-curated skill packages, human-approved 2026-12-15, per-role opt-in planner+implementer); §3 `spec_violations` bullet — add the skills-class rules; §2 Privilege-escalation row — one dated sentence alongside the other approved mount widenings.
- `AGENTS.md` "Where things live" — one line for `skills/` (factory-curated skill packages staged read-only into opted-in task containers).

## Files to touch

| File | Change |
|---|---|
| `crates/factory-exec/src/lib.rs` | `Mount.skills` field, `SKILLS_CONTAINER_PATH`, `spec_violations` rules, tests |
| `crates/factory-orchestrator/src/flow.rs` | `skills_mount`/`staged_skills`/frontmatter scan/`skills_prompt_block`; `planner_launch`+`implementer_launch` opt-in; `planner_once`+`implementer_prompt` block; `effective_spec` planner/implementer identities; tests |
| `crates/factory-agent/src/lib.rs` | doc comment on `omp_argv` only; pass-through test |
| `crates/factory-cli/src/main.rs` | extend `effective_spec_shapes_follow_the_projected_state` with `/skills` assertions |
| `docs/specs/11A-execution-security.md` | §2 rows + §3 gate bullet |
| `AGENTS.md` | where-things-live line |
| `skills/README.md`, `skills/factory/SKILL.md` | new: packaging convention + seed package |
| `.omp/skills/factory/SKILL.md` | twin-sync comment (after frontmatter) |

## Test strategy (all in-container via `make test`)

`crates/factory-exec` (extend the existing `spec()`/`m()` test helpers' Mount literals with `skills: false`; add):
1. `skills_mount_class_requires_readonly_and_pinned_path` — ro `/skills` clean; writable → violation; container `/agent/skills` or any other path → violation; `repo_store: true` combo → violation; two skills mounts → violation; forbidden-path/relative-host shapes still judged (generic rules).
2. `docker_args_renders_the_skills_mount_readonly` — argv carries `-v <host>:/skills:ro` (extend/parallel `docker_args_carry_hardening_and_mount_order`).

`crates/factory-orchestrator/src/flow.rs` (fixture dirs + the existing `MOUNTS_ENV_GUARD` mutex + `set_var("FACTORY_SKILLS_DIR", …)` pattern from `agent_mounts_stage_configs_and_carry_scratch_and_memory`):
3. `staged_skills_parses_packages_and_degrades` — temp dir: two valid packages + one malformed SKILL.md → `Some` with the two parsed (name/description), mount host = fixture; missing dir → `None`; dir with only malformed → `None`.
4. `planner_and_implementer_launches_opt_in_to_the_skills_mount` — both launches carry the skills mount under the fixture; (reviewer non-inclusion is covered by 6).
5. `skills_prompt_block_lists_packages_and_the_no_discovery_rule` — exact block text: every `- name — /skills/<pkg>/SKILL.md — description` line present; the "complete set / --no-skills pinned" sentence present.
6. `effective_spec_carries_skills_mount_for_planner_and_implementer_only` — planner + implementer identities include the ro `/skills` mount; reviewer identity does not (pure fn, no fs).

`crates/factory-agent`:
7. `build_spec_passes_skills_mount_through_and_the_gate_accepts_it` — launch with a skills mount → `spec_violations(&build_spec(...))` empty, mount present (mirrors `build_spec_passes_egress_through`).
8. `omp_argv_shape` — **unchanged**; it stays green as the regression pin that `--no-skills` is still in every run's argv.

`crates/factory-cli`: extend the shape test — planner/implementer previews contain a ro `/skills` mount; reviewer preview does not.

## Verification evidence plan

1. `make fmt`, `make clippy` (`-D warnings`), `make test` — the workspace contract gate, in-container.
2. The unchanged `omp_argv_shape` test output, quoted in the verdict evidence, proving discovery stays off.
3. Optional extra (host docker available): one-shot sibling probe `docker run --rm -v <tmp-skills-dir>:/skills:ro factory-runner-rust:local --entrypoint ls ... /skills` showing the ro bind renders with content — mirrors the `make egress-smoke` probe style; the unit tests remain the gate.
4. Evidence must state what the tests would not catch: no live daemon run against a real task (model-dependent); the catalog scan and mount rendering are proven at the pure boundary, not end-to-end through `docker run`.

## Assumptions (approval gate reviews these)

1. **Opt-in roles = planner + implementer.** Reviewers keep `review-guide` as their knowledge channel for this slice; adding one is a one-line change in `reviewer_launch` + `reviewer_prompt` later.
2. **Staged source = factory repo `skills/`**, global (not per-repo, not per-task), env knob `FACTORY_SKILLS_DIR` default `/home/factory/factory/skills` mirroring `FACTORY_REVIEW_GUIDE_DIR`. Per-repo skill filtering (stage only skills relevant to the task repo) is out of scope.
3. **Seed content** = verbatim copy of `.omp/skills/factory/SKILL.md`; the host-session twin stays; drift accepted for the first slice with a sync note in both copies.
4. **Container path `/skills`**, not `/agent/skills`: keeps the staged set outside every omp discovery root (`/work` walk-up, `/tmp` HOME, `/agent` agentDir) so it stays invisible even if the pin is ever revisited; avoids nested-mount ordering complexity.
5. **`skills/` is NOT added to `config/repos.toml` protected_paths** — 11A §7 keeps `review-guide/**`/prompts deliberately unprotected (human approve/merge is the gate), and the staged source is the master checkout, not the task worktree, so task branches cannot alter what containers receive.
6. **The env knob is deployment plumbing, not a steering channel** (same class as `FACTORY_REVIEW_GUIDE_DIR`): it relocates the curated source; it cannot add content beyond what exists in the operator's factory checkout. "Host settings" in the task constraint means omp/agent configuration (host `~/.omp/agent/skills`, `config.yml` skills sections, the task repo's own skill dirs) — all mechanically inert under the kept `--no-skills` pin.
7. **Missing/malformed staged content degrades silently** (no mount, no block, no launch failure) — the additive-knowledge philosophy of user AGENTS.md / mcp.json staging.
8. **`Mount.skills: bool`** over a `MountKind` enum refactor: follows the existing `repo_store: bool` convention, keeps the diff minimal (22 Mount literals are mechanical); a enum refactor can ride a later cleanup.

## Out of scope (follow-up slices)

- Native omp skill discovery in containers (needs provenance-scoped loading omp v19.0.1 lacks; see Key decision).
- Reviewer opt-in; per-repo skill filtering; in-container skill authoring/auto-learn; `skills/` content beyond the seed; twin unification (symlink/sync check).

## Scope

- `crates/factory-exec/src/lib.rs`
- `crates/factory-orchestrator/src/flow.rs`
- `crates/factory-agent/src/lib.rs`
- `crates/factory-cli/src/main.rs`
- `docs/specs/11A-execution-security.md`
- `AGENTS.md`
- `skills/**`
- `.omp/skills/factory/SKILL.md`

## Protected paths declared

- `crates/factory-exec/**`
- `crates/factory-orchestrator/**`
- `crates/factory-agent/**`
- `docs/specs/**`

## Acceptance criteria

- make test green in-container including: skills mount-class gate tests (ro /skills clean; writable, off-path, repo_store-combo, and duplicate skills mounts each violate), staged_skills parse/degrade tests, planner/implementer launch opt-in tests, effective_spec identity tests, prompt-block text test, build_spec pass-through test, and the UNCHANGED omp_argv_shape test (the --no-skills pin)
- make fmt and make clippy (-Dwarnings) clean
- planner_launch and implementer_launch produce Mount{container:/skills, read_only:true, skills:true} when the skills dir exists with >=1 valid package, and docker_args renders it as -v <host>:/skills:ro
- reviewer_launch and the effective_spec reviewer identity carry NO /skills mount; planner and implementer preview identities carry the ro /skills mount
- planner and implementer spawn prompts contain the orchestrator-owned 'Staged skill packages' block listing every staged package (name, /skills/<pkg>/SKILL.md path, description) and stating that nothing outside the list can steer the run; reviewer prompts and non-opted-in launches are byte-identical to today
- skills/factory/SKILL.md exists seeded from the .omp twin, skills/README.md documents the package format (frontmatter name+description required), and both copies carry the twin-sync note
- docs/specs/11A updated (Filesystem row, spec_violations bullet, dated approval note) and AGENTS.md where-things-live lists skills/
- omp_argv is byte-identical: --no-skills remains in every run's argv, so no repo (.omp/.claude/.agent/... skill dirs under /work) or host (~/.omp/agent/skills, config.yml) skill content can reach a role; the only skill content in a container is the daemon-chosen ro /skills mount plus its prompt block

