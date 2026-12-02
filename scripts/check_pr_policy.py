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
  BASE_SHA  the PR base commit sha (github.event.pull_request.base.sha)
  BODY      the PR body text (github.event.pull_request.body)

M4-review defect 2: the workflow extracts THIS script's base-commit copy to
`/tmp/judge_base.py` and a sibling `/tmp/base_repos.toml` (also from BASE),
then runs the extracted copy — a PR can rewrite `config/repos.toml` AND
`scripts/check_pr_policy.py` in its own diff, so running the checkout's copy
means the PR judged itself with its own edited code. The extracted judge
reads its sibling registry (`-- REGISTRY from the same base commit --`).

Decision, mirroring the daemon gate's shape:
  touched = `git diff --name-only $BASE_SHA...HEAD`
  protected = the union of every `protected_paths` glob of every [[repos]]
    block in the base commit's config/repos.toml (the factory's own
    is_factory entry joins the same arrays when it lands)
  FAIL (exit 1) on any touched path matching a protected glob, UNLESS the
  body contains the marker `Protected paths:` AND every matched pattern
  appears (substring, per pattern) AFTER the marker — the same per-pattern
  declaration discipline as `protected_path_decls` (11A §3), asserted in the
  human-written PR body instead of an approved plan row.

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


def parse_protected_globs(text: str) -> list:
    """Every protected_paths entry of every [[repos]] block (stdlib subset
    parse: the array-literal bodies, quoted strings only)."""
    globs = []
    for block in re.finditer(r"protected_paths\s*=\s*\[(.*?)\]", text, re.DOTALL):
        globs.extend(re.findall(r'"([^"]*)"', block.group(1)))
    return globs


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
    if not base:
        print(
            "check_pr_policy: BASE_SHA not set (workflow must pass the PR base sha)",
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
    globs = parse_protected_globs(config_text)
    touched = [
        p
        for p in git("diff", "--name-only", f"{base}...HEAD").splitlines()
        if p.strip()
    ]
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
