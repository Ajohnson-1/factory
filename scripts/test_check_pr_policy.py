#!/usr/bin/env python3
"""Pinned behavior of the protected-path judge (scripts/check_pr_policy.py).

stdlib unittest only (NO pytest): CI runs this file with plain `python3`
against the BASE copy of the judge — the workflow extracts
`git show $BASE_SHA:scripts/test_check_pr_policy.py > /tmp/test_judge_base.py`
next to `/tmp/judge_base.py` and runs it before the judge itself, so the
base judge's semantics are proven before any verdict is trusted (M4-review
finding 16's scoping logic, finding 6's marker discipline, the matching
rules both sides twin, and the behind-base diff contract (factory PR #22)).

Judge discovery: the sibling `judge_base.py` (workflow extraction) first,
else `check_pr_policy.py` beside this file (a plain checkout run). Same
directory in both shapes, so a local `python3 scripts/test_check_pr_policy.py`
verifies the same code CI verifies — from the checkout, not a copy.

The integration cases seed a throwaway git repo (base commit + PR branch),
chdir into it, disable the base-sibling shortcut (so the test's own registry
fixture is the judge's data, never the workflow's /tmp copy), and drive
`main()` through its documented env contract: BASE_SHA, BODY, PR_OWNER,
PR_REPO.
"""

import contextlib
import importlib.util
import io
import os
import shutil
import subprocess
import sys
import tempfile
import unittest

_HERE = os.path.dirname(os.path.abspath(__file__))


def _load_judge():
    for name in ("judge_base.py", "check_pr_policy.py"):
        path = os.path.join(_HERE, name)
        if os.path.exists(path):
            spec = importlib.util.spec_from_file_location("judge_under_test", path)
            mod = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(mod)
            return mod
    raise RuntimeError(
        f"judge not found beside this test ({_HERE}): expected judge_base.py "
        "or check_pr_policy.py"
    )


judge = _load_judge()

# Two entries whose protected sets are disjoint by design: union parsing
# (the old defect) would mix them and false-gate both repos.
REGISTRY = """\
[settings]
self_modification = true

[[repos]]
name = "discordmod"
protected_paths = [
  "deploy/**",
  "Makefile",
]

[repos.github]
owner = "Ajohnson-1"
repo = "DiscordMod"

[[repos]]
name = "factory"
github = { owner = "Ajohnson-1", repo = "factory" }
protected_paths = [
  "scripts/**",
  "config/repos.toml",
]
"""


def git(args, cwd):
    env = dict(
        os.environ,
        GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@t", GIT_AUTHOR_DATE="1700000000 +0000",
        GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@t", GIT_COMMITTER_DATE="1700000000 +0000",
        GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_SYSTEM=os.devnull,
    )
    proc = subprocess.run(
        ["git", "-c", "commit.gpgsign=false"] + args,
        cwd=cwd, env=env, capture_output=True, text=True,
    )
    assert proc.returncode == 0, f"git {args}: {proc.stderr}"
    return proc.stdout


class SeededRepo:
    """base commit carries the registry fixture; a PR branch touches `paths`."""

    def __enter__(self):
        self.prev = os.getcwd()
        self.dir = tempfile.mkdtemp(prefix="judge-test-")
        os.chdir(self.dir)  # main()'s git calls run against this repo
        git(["init", "-q", "."], self.dir)
        os.makedirs(os.path.join(self.dir, "config"))
        with open(os.path.join(self.dir, "config", "repos.toml"), "w") as fh:
            fh.write(REGISTRY)
        with open(os.path.join(self.dir, "README.md"), "w") as fh:
            fh.write("seed\n")
        git(["add", "-A"], self.dir)
        git(["commit", "-q", "-m", "base"], self.dir)
        self.base = git(["rev-parse", "HEAD"], self.dir).strip()
        self.default = git(["symbolic-ref", "--short", "HEAD"], self.dir).strip()
        git(["checkout", "-q", "-b", "pr"], self.dir)
        return self

    def touch(self, *paths):
        for rel in paths:
            full = os.path.join(self.dir, rel)
            os.makedirs(os.path.dirname(full) or self.dir, exist_ok=True)
            with open(full, "a") as fh:
                fh.write("x\n")
        git(["add", "-A"], self.dir)
        git(["commit", "-q", "-m", "change"], self.dir)

    def __exit__(self, *exc):
        os.chdir(self.prev)
        shutil.rmtree(self.dir, ignore_errors=True)


@contextlib.contextmanager
def judge_env(base, body, owner, repo):
    """main()'s env contract; missing parts are passed as None → unset."""
    saved = {}
    want = {
        "BASE_SHA": base,
        "BODY": body,
        "PR_OWNER": owner,
        "PR_REPO": repo,
    }
    try:
        for key, val in want.items():
            saved[key] = os.environ.get(key)
            if val is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = val
        yield
    finally:
        for key, val in saved.items():
            if val is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = val


def verdict(seed, body, owner="Ajohnson-1", name="factory"):
    """One full main() pass inside the seeded repo: sets the env contract
    (None → unset), disables the sibling shortcut so the fixture registry
    comes from `git show`, captures output, restores everything."""
    repo_dir = seed.dir
    with judge_env(seed.base, body, owner, name):
        real_sibling = judge.base_sibling
        judge.base_sibling = lambda: None  # fixture registry via git show
        try:
            buf = io.StringIO()
            with contextlib.redirect_stdout(buf), contextlib.redirect_stderr(buf):
                code = judge.main()
            return code, buf.getvalue()
        finally:
            judge.base_sibling = real_sibling
            assert os.path.realpath(os.getcwd()) == os.path.realpath(repo_dir)


def behind_base(seed, head_paths, master_paths):
    """The PR #22 topology: the PR branch descends from the base commit and
    touches `head_paths`; the base branch then ADVANCES with a commit touching
    `master_paths` (master moving while the PR is in flight); finally the
    test-merge ref (merge of the branch into the base-branch tip) is built,
    like GitHub's refs/pull/N/merge. Returns (head_sha, merge_sha)."""
    seed.touch(*head_paths)  # on the PR branch
    head = git(["rev-parse", "HEAD"], seed.dir).strip()
    git(["checkout", "-q", seed.default], seed.dir)
    seed.touch(*master_paths)  # master-side change after the branch point
    git(["merge", "--no-ff", "-q", "-m", "test merge", "pr"], seed.dir)
    merge = git(["rev-parse", "HEAD"], seed.dir).strip()
    return head, merge


class ScopedEntry(unittest.TestCase):
    def test_parses_both_coordinate_forms(self):
        entries = judge.parse_repo_entries(REGISTRY)
        self.assertEqual(
            entries,
            [
                ("Ajohnson-1", "DiscordMod", ["deploy/**", "Makefile"]),
                ("Ajohnson-1", "factory", ["scripts/**", "config/repos.toml"]),
            ],
            "inline github table AND [repos.github] block must both bind",
        )

    def test_skips_blocks_without_coordinates(self):
        text = '[[repos]]\nname = "orphan"\nprotected_paths = ["x/**"]\n' + REGISTRY
        owners = [(o, r) for o, r, _ in judge.parse_repo_entries(text)]
        self.assertNotIn((None, None), owners)
        self.assertEqual(len(owners), 2, "a coordinate-less block cannot be a PR target")

    def test_select_is_scoped_not_union(self):
        entries = judge.parse_repo_entries(REGISTRY)
        self.assertEqual(judge.select_globs(entries, "Ajohnson-1", "factory"),
                         ["scripts/**", "config/repos.toml"])
        self.assertEqual(judge.select_globs(entries, "Ajohnson-1", "DiscordMod"),
                         ["deploy/**", "Makefile"])
        # case-insensitive GitHub names
        self.assertIsNotNone(judge.select_globs(entries, "ajohnson-1", "FACTORY"))

    def test_no_entry_is_none(self):
        entries = judge.parse_repo_entries(REGISTRY)
        self.assertIsNone(judge.select_globs(entries, "someone", "else"))


class MatchingSemantics(unittest.TestCase):
    def test_prefix_double_star(self):
        self.assertTrue(judge.matches_protected("deploy/**", "deploy"))
        self.assertTrue(judge.matches_protected("deploy/**", "deploy/docker-compose.yml"))
        self.assertFalse(judge.matches_protected("deploy/**", "deployments/x"))
        self.assertTrue(judge.matches_protected("scripts/**", "scripts/a/b.py"))

    def test_exact_and_trailing_slash(self):
        self.assertTrue(judge.matches_protected("config/repos.toml", "config/repos.toml"))
        self.assertFalse(judge.matches_protected("config/repos.toml", "config/repos.toml.bak"))
        self.assertTrue(judge.matches_protected("src/", "src/a.rs"))
        self.assertFalse(judge.matches_protected("src/", "srcroom/a.rs"))

    def test_segment_globs(self):
        self.assertTrue(judge.matches_protected("scripts/*.py", "scripts/x.py"))
        self.assertFalse(judge.matches_protected("scripts/*.py", "scripts/sub/x.py"))
        self.assertTrue(judge.matches_protected("scripts/check_*.py", "scripts/check_pr_policy.py"))
        self.assertFalse(judge.matches_protected("scripts/check_*.py", "scripts/other.py"))


class JudgeDecisions(unittest.TestCase):
    def test_clean_touch_passes(self):
        with SeededRepo() as seed:
            seed.touch("README.md")
            code, out = verdict(seed, "body")
            self.assertEqual(code, 0, out)
            self.assertIn("no protected touch", out)

    def test_scoping_the_real_defect(self):
        # finding 16: `deploy/docker-compose.yml` hits DiscordMod's pattern.
        # For a FACTORY PR it must pass (scoped globs) where the old union
        # parser demanded a DiscordMod declaration on factory PRs — and the
        # other direction: a factory-only pattern must not gate DiscordMod.
        with SeededRepo() as seed:
            seed.touch("deploy/docker-compose.yml")
            code, out = verdict(seed, "nothing declared", name="factory")
            self.assertEqual(code, 0, f"cross-repo glob must not gate factory: {out}")
            code, out = verdict(seed, "nothing declared", name="DiscordMod")
            self.assertEqual(code, 1, f"own entry must still gate: {out}")
            self.assertIn("deploy/**", out)
        with SeededRepo() as seed:
            seed.touch("scripts/x.py")
            code, out = verdict(seed, "nothing declared", name="DiscordMod")
            self.assertEqual(code, 0, f"factory scripts/** must not gate DiscordMod: {out}")

    def test_unregistered_repo_passes_loudly(self):
        with SeededRepo() as seed:
            seed.touch("scripts/x.py")
            code, out = verdict(seed, "body", owner="somewhere", name="else")
            self.assertEqual(code, 0, out)
            self.assertIn("SKIP", out)

    def test_protected_touch_needs_marker_and_pattern(self):
        with SeededRepo() as seed:
            seed.touch("scripts/check_floorplan.py", "src/main.rs")
            code, out = verdict(seed, "clean prose, no marker here")
            self.assertEqual(code, 1, out)
            self.assertIn("scripts/**", out)
            # marker present but pattern BEFORE it → still FAIL (only text
            # after the marker declares)
            code, out = verdict(seed, "scripts/**\nProtected paths: none")
            self.assertEqual(code, 1, f"pattern before marker is not a declaration: {out}")
            # marker + every matched pattern after it → PASS
            code, out = verdict(seed, "changes\nProtected paths: scripts/**")
            self.assertEqual(code, 0, out)
            # path text alone does NOT declare the pattern (finding 6):
            code, out = verdict(
                seed, "Protected paths: scripts/check_floorplan.py src/main.rs"
            )
            self.assertEqual(code, 1, f"paths are not the judge's language: {out}")

    def test_body_is_data_not_syntax(self):
        # env transport means shell metacharacters in a body are literal
        # text; the marker/pattern rule still applies around them.
        body = '`rm -rf /`;\nProtected paths: scripts/**\n$(back $(tick)) `x`'
        with SeededRepo() as seed:
            seed.touch("scripts/x.py")
            code, out = verdict(seed, body)
            self.assertEqual(code, 0, out)

    def test_rename_out_of_protected_path_is_flagged(self):
        # The 2026-12-11 audit bypass: `--name-only` lists only a rename's
        # destination, so renaming the protected registry to an innocuous
        # path (and editing it there) passed this judge. Both sides of an
        # R entry are touches now.
        with SeededRepo() as seed:
            git(["mv", "config/repos.toml", "config/moved.toml"], seed.dir)
            with open(os.path.join(seed.dir, "config/moved.toml"), "a") as fh:
                fh.write("# gutted\n")
            git(["add", "-A"], seed.dir)
            git(["commit", "-q", "-m", "rename-out"], seed.dir)
            code, out = verdict(seed, "body")
            self.assertEqual(code, 1, f"rename-out must fail undeclared: {out}")
            self.assertIn("config/repos.toml", out)
            code, out = verdict(seed, "changes\nProtected paths: config/repos.toml")
            self.assertEqual(code, 0, out)

    def test_rename_into_protected_path_is_flagged(self):
        # PR #34 review test gap: the mirror direction — renaming an
        # innocuous file ONTO a protected path replaces the protected
        # file's content; both sides of the R entry are touches, so the
        # destination must gate exactly like a direct edit.
        with SeededRepo() as seed:
            os.rename(
                os.path.join(seed.dir, "README.md"),
                os.path.join(seed.dir, "config/repos.toml"),
            )
            git(["add", "-A"], seed.dir)
            git(["commit", "-q", "-m", "rename-into"], seed.dir)
            code, out = verdict(seed, "body")
            self.assertEqual(code, 1, f"rename-into must fail undeclared: {out}")
            self.assertIn("config/repos.toml", out)
            code, out = verdict(seed, "changes\nProtected paths: config/repos.toml")
            self.assertEqual(code, 0, out)

    def test_name_status_z_parser(self):
        out = "M\0plain.txt\0R100\0old name.txt\0new name.txt\0A\0added.txt\0"
        self.assertEqual(
            judge.parse_name_status_z(out),
            ["plain.txt", "old name.txt", "new name.txt", "added.txt"],
        )
        self.assertEqual(judge.parse_name_status_z(""), [])

    def test_required_env_missing_is_infra_error(self):
        with SeededRepo() as seed:
            seed.touch("README.md")
            code, out = verdict(seed, "body", owner=None)
            self.assertEqual(code, 2, f"PR_OWNER unset is infra, not a verdict: {out}")
            code, out = verdict(seed, "body", name=None)
            self.assertEqual(code, 2, f"PR_REPO unset is infra, not a verdict: {out}")
            code, out = verdict(seed, "body")  # control: full env passes
            self.assertEqual(code, 0, out)


class BehindBase(unittest.TestCase):
    """The factory PR #22 regression (2026-12-09): the workflow left HEAD on
    GitHub's test-merge ref while BASE_SHA stayed the PR-creation base sha,
    so `base...HEAD` swept in master's own commits — a protected file master
    changed while the PR was in flight failed the PR as UNDECLARED even
    though the PR never touched it. The fix checks out the PR head
    (ref: github.event.pull_request.head.sha); these tests pin the contract
    on the behind-base topology: HEAD = branch tip judges the branch's own
    changes (GitHub Files Changed semantics), and the old wiring's false
    positive stays pinned so the mechanism cannot silently return."""

    def test_master_side_change_not_flagged(self):
        with SeededRepo() as seed:
            head, merge = behind_base(
                seed, head_paths=("README.md",),
                master_paths=("scripts/review_gate.py",),
            )
            # Fixed wiring: HEAD = the PR head sha the workflow checks out.
            git(["checkout", "-q", "--detach", head], seed.dir)
            code, out = verdict(seed, "body")
            self.assertEqual(code, 0, out)
            self.assertIn("no protected touch", out)
            self.assertNotIn("scripts/review_gate.py", out)
            # Old wiring: HEAD = the test-merge ref — the #22 false positive,
            # pinned: the merge ref contains the master-side change.
            git(["checkout", "-q", "--detach", merge], seed.dir)
            code, out = verdict(seed, "body")
            self.assertEqual(code, 1, out)
            self.assertIn("scripts/review_gate.py", out)
            self.assertIn("scripts/**", out)

    def test_head_side_change_still_flagged(self):
        with SeededRepo() as seed:
            head, _merge = behind_base(
                seed, head_paths=("scripts/head_tool.py", "README.md"),
                master_paths=("scripts/review_gate.py",),
            )
            git(["checkout", "-q", "--detach", head], seed.dir)
            code, out = verdict(seed, "body")
            self.assertEqual(code, 1, out)
            self.assertIn("scripts/head_tool.py", out)
            self.assertNotIn("scripts/review_gate.py", out)
            # Declaration discipline unchanged under the fixed wiring.
            code, out = verdict(seed, "changes\nProtected paths: scripts/**")
            self.assertEqual(code, 0, out)


if __name__ == "__main__":
    unittest.main(verbosity=2)
