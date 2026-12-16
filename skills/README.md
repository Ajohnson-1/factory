# skills/ — staged factory skill packages

Factory-curated skill packages the daemon stages **read-only at
`/skills`** inside opted-in task containers (planner + implementer this
slice; 11A §2, P3.10). The container run pins `--no-skills`, so these
are prompt-referenced read-on-demand packages — the orchestrator lists
the catalog in the role prompt, the role reads a package's `SKILL.md`
when the work falls in its domain. Host sessions do NOT read this tree:
omp discovers `.omp/skills/` natively there; the seed package is a
twin of `.omp/skills/factory/SKILL.md` (both copies carry a sync note).

## Package format

One directory per package:

```
skills/<package>/
  SKILL.md    # required: YAML frontmatter + body
  ...         # optional resource files, mounted with the package
```

`SKILL.md` frontmatter requires non-empty `name` and `description` —
anything else (missing frontmatter, empty value, unterminated block)
makes the launch-time scan skip the package silently:

```yaml
---
name: factory
description: Use when operating the factory repo — ...
---
```

- `name` — the skill name the prompt catalog lists.
- `description` — the when-to-read signal; the catalog line
  (`- name — /skills/<package>/SKILL.md — description`) is what tells a
  role to open the package on demand.

The body is on-demand reference material, not standing instruction.
Keep packages small and ops-shaped (make gates, protected paths,
staging conventions) — the prompt catalog carries one line per package.

## Adding a package

1. `mkdir skills/<package>` and write `SKILL.md` (format above).
2. Nothing else: the daemon re-scans the dir at every launch
   (`FACTORY_SKILLS_DIR`, default the factory checkout's `skills/`),
   so a valid package stages on the next launch with no registry or
   config change. A missing/malformed catalog degrades to no mount and
   no prompt block — launches never fail over additive knowledge.
3. `skills/` is deliberately NOT a protected path (11A §7: human
   approve/merge is the gate, same as `review-guide/` and prompts), and
   the staged source is the factory checkout (master), not a task
   worktree — a task branch cannot alter what containers receive.