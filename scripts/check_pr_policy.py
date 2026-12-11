#!/usr/bin/env python3
"""Protected-path re-check for the factory repo (docs/specs/11A §3/§4).

Runs as CI (.github/workflows/recheck.yml), independently of the daemon: the
daemon-side gate (flow.rs step 5.5, `undeclared_protected`) can regress, the
daemon itself can be compromised, and the GitHub Free plan has NO server-side
branch protection — this script IS the mechanical backstop. The protected
globs are read ONLY from the BASE COMMIT's registry
(`git show $BASE_SHA:config/repos.toml`), so a PR cannot relax its own judge:
editing `config/repos.toml` inside the diff changes nothing here, exactly the
"decls live outside the worktree" rule of the plan-version gate (11A §3).

Inputs (environment, set by the workflow):
  BASE_SHA    the PR base commit sha (github.event.pull_request.base.sha)
  BODY        the PR body text (github.event.pull_request.body)
  PR_OWNER    the PR base repo owner (base.repo.owner.login) — REQUIRED
  PR_REPO     the PR base repo name  (base.repo.name)         — REQUIRED

M4-review defect 2: the workflow extracts THIS script's base-commit copy to
`/tmp/judge_base.py` and a sibling `/tmp/base_repos.toml` (also from BASE),
then runs the extracted copy — a PR can rewrite `config/repos.toml` AND
`scripts/check_pr_policy.py` in its own diff, so running the checkout's copy
means the PR judged itself with its own edited code. The extracted judge
reads its sibling registry (`-- REGISTRY from the same base commit --`).

Decision, mirroring the daemon gate's shape:
  touched = `git diff --name-status -z --find-renames $BASE_SHA...HEAD` (both sides of renames/copies — rename-out of a protected path is a touch, PR #34 review)
  globs = the protected_paths of the ONE [[repos]] block of the base
    commit's config/repos.toml whose owner/repo match PR_OWNER/PR_REPO —
    never the union across entries (finding 16: DiscordMod's `deploy/**`
    is not the factory's rule, and demanding its declaration on an
    unrelated repo's PR is a false gate as surely as missing a real one);
    no matching entry means this repo is not governed by this policy file
    and the run passes (exit 0, loudly skipped).
  FAIL (exit 1) on any touched path matching a protected glob, UNLESS the
  body contains the marker `Protected paths:` AND every matched pattern
  appears (substring, per pattern) AFTER the marker — the same per-pattern
  declaration discipline as `protected_path_decls` (11A §3), asserted in the
  human-written PR body instead of an approved plan row.

This script's own file is protected policy in every registry entry that
carries this CI job (the factory entry covers it via `scripts/**`; finding
5): a judge rewrite is a rules change only a human-approved plan may make —
and the workflow runs the BASE commit's copy regardless (defect 2 above), so
a PR can neither edit its judge in the checkout nor judge itself with an
edited one. Its behavior is pinned by `scripts/test_check_pr_policy.py`,
which the same workflow runs from BASE.

Matching semantics are the repo's own `matches_protected` twin (factory-core
plan.rs path_in_scope, used by scope drift and the security trigger): a
`<prefix>/**` pattern matches the prefix itself and everything under it; a
pattern ending in `/` matches by path prefix; anything else is a segment
glob — `*` within one path segment, `**` across segments.

Stdlib only: the subset parser scans `protected_paths = [ ... ]` array blocks
with one regex (strings only — the registry writes them one per line, which
this also handles).
"""

import os
import re
import subprocess
import sys

MARKER = "Protected paths:"
CONFIG = "config/repos.toml"


def base_sibling() -> "str | None":
    """The BASE registry the workflow extracted next to this script
    (`git show $BASE_SHA:config/repos.toml > /tmp/base_repos.toml`, then it
    runs /tmp/judge_base.py — the BASE copy of this file). If this script is
    running from that extraction, the sibling is the judge's data; a manual
    run from a checkout has no sibling and falls back to `git show` below.
    Either way the globs come from BASE, never from the worktree."""
    sibling = os.path.join(
        os.path.dirname(os.path.abspath(__file__)), "base_repos.toml"
    )
    return sibling if os.path.exists(sibling) else None


def git(*args: str) -> str:
    """One git call; a failure is an infra error (exit 2), never a verdict."""
    proc = subprocess.run(("git",) + args, capture_output=True, text=True)
    if proc.returncode != 0:
        sys.exit(
            f"check_pr_policy: git {' '.join(args)} failed "
            f"(exit {proc.returncode}): {proc.stderr.strip()}"
        )
    return proc.stdout

def parse_name_status_z(out: str) -> list:
    """Parse `git diff --name-status -z` output (see factory-git
    touched_paths): flat NUL-separated <status>/<path>[/<path2>] tokens,
    statuses may carry a similarity score (R100). Both sides of a
    rename/copy are returned — `--name-only` lists only the destination,
    so a rename-out of a protected file would otherwise slip this judge
    (the 2026-12-11 audit bypass, proven against this script)."""
    paths = []
    tokens = iter(t for t in out.split("\0") if t)
    for status in tokens:
        first = next(tokens, None)
        if first is not None:
            paths.append(first)
        if status[0] in ("R", "C"):
            second = next(tokens, None)
            if second is not None:
                paths.append(second)
    return paths


def parse_repo_entries(text: str) -> list:
    """One `(owner, repo, [protected globs])` per `[[repos]]` block that
    carries GitHub coordinates (M4-review finding 16). Stdlib subset parse:
    the registry is chunked header-to-header (`[[repos]]` up to the next
    one, so a trailing `[repos.github]` table — TOML attaches it to the
    last array element — stays inside its block's chunk); coordinates come
    from `owner = "…"`/`repo = "…"` lines OR the inline
    `github = { owner = "…", repo = "…" }` form, protected_paths from the
    block's `protected_paths = [...]` array literal(s), quoted strings only.
    A block without coordinates cannot be a PR target and is skipped.
    The point of per-block parsing: one repo's `deploy/**` must NOT judge
    another repo's `deploy/docker-compose.yml` (live miss: a DiscordMod-only
    pattern would have demanded a DiscordMod declaration on every factory
    PR touching a same-named path, and vice versa)."""
    entries = []
    heads = [m.start() for m in re.finditer(r"(?m)^\s*\[\[repos\]\]\s*$", text)]
    for i, start in enumerate(heads):
        chunk = text[start : heads[i + 1] if i + 1 < len(heads) else len(text)]
        owner = re.search(r'owner\s*=\s*"([^"]*)"', chunk)
        repo = re.search(r'repo\s*=\s*"([^"]*)"', chunk)
        if not (owner and repo):
            continue
        globs = []
        for block in re.finditer(r"protected_paths\s*=\s*\[(.*?)\]", chunk, re.DOTALL):
            globs.extend(re.findall(r'"([^"]*)"', block.group(1)))
        entries.append((owner.group(1), repo.group(1), globs))
    return entries


def select_globs(entries: list, owner: str, repo: str) -> "list | None":
    """The protected globs of the registry entry whose GitHub coordinates
    match the PR base repo — the ONLY globs this run may apply. GitHub
    names are case-insensitive, so comparison is casefolded. No matching
    entry returns None: an unregistered repo is not governed by this
    policy file, and the caller passes (it is not this repo's judge)."""
    want = (owner.casefold(), repo.casefold())
    globs = []
    found = False
    for entry_owner, entry_repo, entry_globs in entries:
        if (entry_owner.casefold(), entry_repo.casefold()) == want:
            found = True
            globs.extend(entry_globs)  # duplicate entries union (defensive)
    return globs if found else None


def _segment_star(seg: str, part: str) -> bool:
    """`*` within one path segment: literal head/tail anchors plus ordered
    interior parts between them."""
    parts = seg.split("*")
    if not part.startswith(parts[0]):
        return False
    if not part.endswith(parts[-1]):
        return False
    pos = len(parts[0])
    for interior in parts[1:-1]:
        found = part.find(interior, pos)
        if found < 0:
            return False
        pos = found + len(interior)
    # The head and tail must not overlap: the string has to be at least
    # long enough to carry both plus every interior part.
    return len(part) >= len(parts[0]) + len(parts[-1]) + sum(
        len(p) for p in parts[1:-1]
    )


def glob_match(pattern: str, path: str) -> bool:
    """Segment glob: `*` matches inside a segment, `**` across segments —
    the recursive descent twin of factory-core plan.rs match_segments."""
    pat = pattern.split("/")
    pth = path.split("/")

    def match_segments(pat, pth):
        if not pat and not pth:
            return True
        if pat and pat[0] == "**":
            if match_segments(pat[1:], pth):
                return True
            return bool(pth) and match_segments(pat, pth[1:])
        if pat and pth:
            seg, part = pat[0], pth[0]
            ok = _segment_star(seg, part) if "*" in seg else seg == part
            return ok and match_segments(pat[1:], pth[1:])
        return False

    return match_segments(pat, pth)


def matches_protected(pattern: str, path: str) -> bool:
    """Repo-standard semantics: `<prefix>/**` is equals-or-under, a trailing
    `/` is a path-prefix match, everything else is the segment glob."""
    if pattern.endswith("/**"):
        prefix = pattern[: -len("/**")]
        return path == prefix or path.startswith(prefix + "/")
    if pattern.endswith("/"):
        return path.startswith(pattern)
    return glob_match(pattern, path)


def main() -> int:
    base = os.environ.get("BASE_SHA", "").strip()
    body = os.environ.get("BODY") or ""
    owner = os.environ.get("PR_OWNER", "").strip()
    repo = os.environ.get("PR_REPO", "").strip()
    if not base:
        print(
            "check_pr_policy: BASE_SHA not set (workflow must pass the PR base sha)",
            file=sys.stderr,
        )
        return 2
    if not owner or not repo:
        print(
            "check_pr_policy: PR_OWNER/PR_REPO not set (workflow must pass the "
            "PR base repo coordinates — the judge is per-entry, never a union)",
            file=sys.stderr,
        )
        return 2
    sibling = base_sibling()
    try:
        if sibling:
            with open(sibling) as fh:
                config_text = fh.read()
        else:
            config_text = git("show", f"{base}:{CONFIG}")
    except SystemExit:
        print(
            f"check_pr_policy: {CONFIG} missing at base {base} — there is no "
            "judge to check against; the base must carry the registry",
            file=sys.stderr,
        )
        raise
    globs = select_globs(parse_repo_entries(config_text), owner, repo)
    if globs is None:
        print(
            f"SKIP: base registry ({base}:{CONFIG}) has no [[repos]] entry for "
            f"{owner}/{repo} — that repo is not governed by this policy file"
        )
        return 0
    touched = parse_name_status_z(
        git("diff", "--name-status", "-z", "--find-renames", f"{base}...HEAD")
    )
    touches = [(path, pat) for path in touched for pat in globs if matches_protected(pat, path)]
    if not touches:
        print(
            f"PASS: {len(touched)} touched path(s) vs {len(globs)} protected "
            f"glob(s) from {base}:{CONFIG} — no protected touch"
        )
        return 0
    parts = body.split(MARKER, 1)
    if len(parts) < 2:
        print(f"FAIL: {len(touches)} protected touch(es) with no `{MARKER}` declaration in the PR body:")
        for path, pat in touches:
            print(f"  {path}  (protected by: {pat})")
        return 1
    declared = parts[1]
    matched_patterns = sorted({pat for _, pat in touches})
    missing = [pat for pat in matched_patterns if pat not in declared]
    if missing:
        print(f"FAIL: protected touches not declared after the `{MARKER}` marker:")
        for path, pat in touches:
            flag = "UNDECLARED" if pat in missing else "declared"
            print(f"  {path}  (protected by: {pat}) [{flag}]")
        print(f"declare every matched pattern after `{MARKER}` in the PR body: "
              + ", ".join(missing))
        return 1
    print(
        f"PASS: {len(touches)} protected touch(es) all declared under `{MARKER}` "
        f"({len(matched_patterns)} pattern(s))"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
