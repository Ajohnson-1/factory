<!-- factory task 63 · plan-hash 256c184441e731f96b34b32ae7d497b2885b3d8d9342ff56ed978415a27641ee -->

# Implementation evidence

## Evidence

Commands run in /work (docker CLI absent; the Makefile's in-container cargo commands executed directly, same image family, warm /tmp/omp-target cache): (1) `cargo fmt --all -- --check` → exit 0, clean. (2) `cargo clippy --workspace --all-targets -- -Dwarnings` → exit 0, clean. (3) `cargo test --workspace` → 12 unit suites + 11 doc-test suites, all 'test result: ok', 0 failed (per-suite: 108 orchestrator, 66, 64 factory-exec, 51, 48+19 factory-agent, 47, 45, 23, 20, 19, 19, 83 factory-deploy; 593 unit tests total); `cargo test --workspace --all-targets` → 12 suites, 0 failed. (4) Target tests all 'ok': skills_mount_class_requires_readonly_and_pinned_path, docker_args_renders_the_skills_mount_readonly, staged_skills_parses_packages_and_degrades, planner_and_implementer_launches_opt_in_to_the_skills_mount, skills_prompt_block_lists_packages_and_the_no_discovery_rule, effective_spec_carries_skills_mount_for_planner_and_implementer_only, build_spec_passes_skills_mount_through_and_the_gate_accepts_it, effective_spec_shapes_follow_the_projected_state (extended: planner/implementer carry ro /skills, reviewer carries none), and omp_argv_shape UNCHANGED — the --no-skills pin regression test proving discovery stays off. (5) Seed twin: `diff <(sed 5d skills/factory/SKILL.md) <(sed 5d .omp/skills/factory/SKILL.md)` → identical; frontmatter head shows ---/name/description/--- (the shape staged_skills requires). (6) Commit wall proof: `git hash-object -w /etc/hostname` → 'error: insufficient permission for adding an object to repository database /home/factory/factory/.git/objects' exit 128; /proc/self/status CapEff=0000000000000000; mount shows .git/objects rw but uid-1000-owned 755. (7) `git status --porcelain` → exactly 7 modified + docs/factory/task-63/, pr-assets/skills-staging/, skills/ (3 new files), nothing else. Would NOT catch: no live daemon run against a real task (model-dependent); catalog scan + mount rendering proven at the pure boundary, not end-to-end through `docker run` (host docker unavailable; the plan's optional sibling-probe not run).

## Risk

Worst case if shipped: an over-broad or wrong seed package misleads planner/implementer roles within prompt budget (content is factory-repo master, human-approved/merged like review-guide/); the Mount.skills field grows the factory-status spec JSON additively (Serialize-only, no deserializer); the /skills ro bind is the only new container surface — gate rejects writable/off-path/duplicate/combo shapes, and --no-skills stays pinned so no discovery surface exists. Reviewers, check_spec, and pr-agent are untouched.

## How to revert

Revert the factory's task-63 commit (single commit on factory/task-63). Operational flip without code: delete or empty the host skills/ dir, or point FACTORY_SKILLS_DIR at an empty/missing dir — staged_skills() returns None, so no mount and no prompt block and launches/prompts are byte-identical to today.

## Visual evidence

```mermaid
graph LR; S["host: factory checkout skills/<pkg>/SKILL.md (master, human-merged)"] --> ST["daemon: staged_skills() scan — frontmatter name+description required; malformed skipped; 0 valid -> None"] ; ST -->|"Mount{skills, ro}"| D["docker run -v host:/skills:ro"] ; ST -->|"catalog + closed-set bound"| P["prompt block (planner_once, implementer_prompt)"] ; D --> C["task container: /skills ro + omp --no-skills (discovery OFF)"] ; G["spec_violations: ro-only, pinned /skills, repo_store-exclusive, one per spec"] -.judges.-> D
```

![Detailed diagram incl. per-role opt-in matrix (planner/implementer in; reviewers/checks/pr-agent out) and the four gate rules; twin copy at pr-assets/skills-staging/skills-staging.svg for the embed step](https://github.com/Ajohnson-1/factory/raw/factory/task-63/docs/factory/task-63/images/skills-staging.svg)

