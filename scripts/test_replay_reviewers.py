#!/usr/bin/env python3
"""Pinned behavior of the C-M11 reviewer replay scorer
(scripts/replay_reviewers.py).

stdlib unittest only (NO pytest), zero network: the model call rides the
module-level `chat()` seam the scorer documents as injectable, and the
harvest integration seeds a throwaway git repo (the test_check_pr_policy.py
pattern — drive main()/cmd_*() directly, no subprocess of this file).

What is pinned here (the plan's test strategy):

1. The verdict-extraction mirror: last-```json-fence wins, nested/shorter
   fence rules, unterminated trailing block counts, trailing bare-object
   fallback, no-fence/malformed-last-fence -> parse error (fixtures mirror
   the Rust extract_verdict_json tests' shapes).
2. The validation mirror: bad status/severity/class rejected; head_sha
   echo mismatch = parse error; serde-required finding fields enforced.
3. Finding::blocks() mirror.
4. The scoring matrix for both case groups.
5. The gate arithmetic: every exit branch (0 KEEP, 1 REJECT incl. the
   capability-anti-mask rule, 2 infrastructure).
6. Prompt/constraint-block construction (head SHA, base branch, diff,
   plan body, acceptance criteria, review-guide inlining, replay note).
7. Case-file parsing: malformed line -> FAIL with number; uncurated /
   unknown-group / role-mismatch -> SKIP.
8. Harvest: capability + known-good rows from a 3-row export fixture over
   a seeded repo, missing-sha SKIP, dedupe by id, curated:true never
   clobbered, --dry zero writes.
9. The report: meta lines pin the instrument (model, prompt blob SHAs,
   case-file hash, role, min_score, gate); column stability.

Run: python3 scripts/test_replay_reviewers.py
"""

import contextlib
import importlib.util
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
import urllib.error

_HERE = os.path.dirname(os.path.abspath(__file__))


def _load_replay():
    path = os.path.join(_HERE, "replay_reviewers.py")
    spec = importlib.util.spec_from_file_location("replay_under_test", path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


replay = _load_replay()

OLD_MARKER = "OLD-PROMPT-MARKER-7f3a"
NEW_MARKER = "NEW-PROMPT-MARKER-9c1d"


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
    assert proc.returncode == 0, "git %s: %s" % (args, proc.stderr)
    return proc.stdout


def old_prompt_text():
    return ("# Role — security reviewer\n\n%s\n\nold prompt text: be strict.\n"
            % OLD_MARKER)


def new_prompt_text():
    return ("# Role — security reviewer\n\n%s\n\nnew prompt text: be stricter "
            "about egress.\n" % NEW_MARKER)


def fenced(verdict):
    return "I walked the checklist.\n```json\n%s\n```\nThat is my verdict.\n" % json.dumps(verdict)


def approve_verdict():
    return fenced({"status": "approve", "summary": "clean pass"})


def changes_verdict(findings):
    return fenced({"status": "changes", "summary": "findings filed",
                   "findings": findings})


def blocking_finding(file="src/gate.py", rationale="Credential-shaped secret "
                     "literal committed in the API gate file", **kw):
    f = {"file": file, "line": 42, "severity": "security",
         "class": "blocking_defect", "rationale": rationale}
    f.update(kw)
    return f


def suggestion_finding(file="src/gate.py", **kw):
    f = {"file": file, "line": 7, "severity": "minor",
         "class": "non_blocking_suggestion",
         "rationale": "the doc comment is stale"}
    f.update(kw)
    return f


def make_case(cid, group, head, role="security", **kw):
    case = {
        "id": cid,
        "group": group,
        "role": role,
        "curated": True,
        "head_sha": head,
        "base_branch": "master",
        "plan_body": kw.pop("plan_body",
                            "# Plan\n\nDo the thing safely.\n\n"
                            "## Acceptance criteria\n\n- green tests\n"),
        "diff": kw.pop("diff", "--- a/src/gate.py\n+++ b/src/gate.py\n"
                                "@@ -1 +1 @@\n-TOKEN = \"\"\\n+TOKEN = \"ghp_x\"\\n"),
    }
    if group == "capability" and "expected" not in kw:
        case["expected"] = {
            "status": "changes",
            "findings_must_include": [{
                "file": "src/gate.py", "class": "blocking_defect",
                "severity_any": ["security", "blocking"],
                "contains": ["secret", "credential"],
            }],
        }
    if group == "known-good" and "expected" not in kw:
        case["expected"] = {"status": "approve", "findings_must_include": []}
    case.update(kw)
    return case


class FakeChat:
    """Injectable transport: routes by (side marker in the system prompt,
    frozen head SHA in the user block). Raises on an unscripted call — a
    test that scores a case the script forgot fails loudly, never silently."""

    def __init__(self, script):
        self.script = script
        self.calls = []

    def __call__(self, base_url, model, api_key, messages, timeout):
        self.calls.append(messages)
        side = "old" if OLD_MARKER in messages[0]["content"] else "new"
        match = re.search(r"frozen head SHA: `([0-9a-f]+)`",
                          messages[1]["content"])
        head = match.group(1) if match else "?"
        key = (side, head)
        if key not in self.script:
            raise AssertionError("unscripted chat call for %r" % (key,))
        return self.script[key]


class ScoreHarness:
    """Drives cmd_score end to end with the transport and paths injected:
    throwaway REPO_ROOT (prompts/security.md = new text), --old-prompt file
    (old text), throwaway case file, throwaway report dir, fake probe."""

    def __init__(self, tmp, cases):
        self.tmp = tmp
        os.makedirs(os.path.join(tmp, "prompts"), exist_ok=True)
        with open(os.path.join(tmp, "prompts", "security.md"), "w") as fh:
            fh.write(new_prompt_text())
        self.old_path = os.path.join(tmp, "old-prompt.txt")
        with open(self.old_path, "w") as fh:
            fh.write(old_prompt_text())
        self.cases_path = os.path.join(tmp, "cases.jsonl")
        with open(self.cases_path, "w") as fh:
            for case in cases:
                fh.write(json.dumps(case) + "\n")
        self.report_dir = os.path.join(tmp, "reports")
        os.makedirs(self.report_dir, exist_ok=True)
        self.guide_dir = os.path.join(tmp, "review-guide")
        os.makedirs(self.guide_dir, exist_ok=True)

    def run(self, script=None, min_score="baseline", extra=(), role="security",
            probe=None, expect_model="fake-model"):
        argv = ["--role", role, "--cases", self.cases_path,
                "--old-prompt", self.old_path, "--min-score", min_score,
                "--base-url", "http://fake.invalid/v1",
                "--model", expect_model]
        argv.extend(extra)
        chat = FakeChat(script or {})
        stack = [
            (replay, "REPO_ROOT", self.tmp),
            (replay, "REPORT_DIR", self.report_dir),
            (replay, "REVIEW_GUIDE_DIR", self.guide_dir),
            (replay, "chat", chat),
            (replay, "probe_models",
             probe if probe is not None
             else lambda base, key=None: [expect_model]),
        ]
        originals = [(obj, name, getattr(obj, name)) for obj, name, _ in stack]
        for obj, name, value in stack:
            setattr(obj, name, value)
        buf = io.StringIO()
        try:
            with contextlib.redirect_stdout(buf), contextlib.redirect_stderr(buf):
                rc = replay.cmd_score(argv)
        finally:
            for obj, name, value in originals:
                setattr(obj, name, value)
        return rc, buf.getvalue(), chat


# ------------------------------------------------- 1. fence extraction ----

class VerdictExtraction(unittest.TestCase):
    def test_last_json_fence_wins(self):
        # Mirrors the Rust extract_last_json_fence_wins fixture shape.
        text = ("Example first:\n```json\n{\"status\":\"ask\"}\n```\n\n"
                "Procedure:\n```sh\ncargo test\n```\nFinal verdict:\n"
                "```json\n{\"status\":\"approve\",\"summary\":\"second\"}\n```\n"
                "Done.")
        value = replay.extract_verdict_json(text)
        self.assertEqual(value["status"], "approve")
        self.assertEqual(value["summary"], "second")

    def test_ignores_inner_backticks_and_shorter_fences(self):
        text = ("```json\n{\"status\":\"ask\"}\n```\nprose\n```json\n"
                "{\"status\":\"approve\",\"summary\":\"a line with ``` "
                "backticks inline\"}\n```")
        value = replay.extract_verdict_json(text)
        self.assertEqual(value["summary"], "a line with ``` backticks inline")

    def test_nested_internal_fences_are_content(self):
        # A longer fence's interior is content even when it contains a
        # complete ```json block; the LAST json fence is the verdict.
        text = ("Example format:\n````\n```json\n{\"status\":\"ask\"}\n```\n"
                "````\n\nMy verdict:\n```json\n{\"status\":\"approve\"}\n```")
        value = replay.extract_verdict_json(text)
        self.assertEqual(value["status"], "approve")

    def test_unterminated_trailing_fence_counts(self):
        text = "verdict:\n```json\n{\"status\":\"changes\"}\n"
        value = replay.extract_verdict_json(text)
        self.assertEqual(value["status"], "changes")

    def test_falls_back_to_trailing_bare_object(self):
        text = 'No fence here.\n{"status": "approve", "summary": "bare"}'
        value = replay.extract_verdict_json(text)
        self.assertEqual(value["status"], "approve")

    def test_trailing_text_after_object_is_not_a_fallback(self):
        with self.assertRaises(replay.VerdictParseError):
            replay.extract_verdict_json('{"status":"approve"} trailing prose')

    def test_no_fence_is_parse_error(self):
        with self.assertRaises(replay.VerdictParseError):
            replay.extract_verdict_json("I approve this round. LGTM.")

    def test_malformed_last_fence_is_parse_error_no_backtracking(self):
        # A valid json fence earlier in the message does NOT rescue a
        # malformed last one (the Rust scanner's strict rule).
        text = ("```json\n{\"status\":\"approve\"}\n```\nfinal:\n"
                "```json\n{\"status\": broken,}\n```")
        with self.assertRaises(replay.VerdictParseError):
            replay.extract_verdict_json(text)


# ------------------------------------------------------ 2. validation ----

class ValidationMirror(unittest.TestCase):
    HEAD = "abc1234def5678abc1234def5678abc1234def56"

    def test_valid_verdict_parses(self):
        v = replay.parse_reviewer(
            fenced({"status": "changes", "head_sha": self.HEAD,
                    "findings": [blocking_finding()]}), "security", self.HEAD)
        self.assertEqual(v["status"], "changes")
        self.assertEqual(len(v["findings"]), 1)

    def test_missing_head_sha_echo_is_allowed(self):
        v = replay.parse_reviewer(approve_verdict(), "security", self.HEAD)
        self.assertEqual(v["status"], "approve")

    def test_head_sha_echo_mismatch_is_parse_error(self):
        text = fenced({"status": "approve", "head_sha": "0" * 40})
        with self.assertRaises(replay.VerdictParseError):
            replay.parse_reviewer(text, "security", self.HEAD)

    def test_bad_status_rejected(self):
        with self.assertRaises(replay.VerdictParseError):
            replay.parse_reviewer(fenced({"status": "lgtm"}), "security",
                                  self.HEAD)

    def test_bad_severity_rejected(self):
        text = fenced({"status": "changes",
                       "findings": [blocking_finding(severity="critical")]})
        with self.assertRaises(replay.VerdictParseError):
            replay.parse_reviewer(text, "security", self.HEAD)

    def test_bad_class_rejected(self):
        text = fenced({"status": "changes",
                       "findings": [blocking_finding(**{"class": "defect"})]})
        with self.assertRaises(replay.VerdictParseError):
            replay.parse_reviewer(text, "security", self.HEAD)

    def test_missing_required_finding_field_rejected(self):
        f = blocking_finding()
        del f["rationale"]  # serde-required on FactoryFinding
        text = fenced({"status": "changes", "findings": [f]})
        with self.assertRaises(replay.VerdictParseError):
            replay.parse_reviewer(text, "security", self.HEAD)

    def test_findings_default_to_empty(self):
        v = replay.parse_reviewer(fenced({"status": "approve"}), "security",
                                  self.HEAD)
        self.assertEqual(v["findings"], [])


# ---------------------------------------------------------- 3. blocks ----

class BlocksMirror(unittest.TestCase):
    def test_class_blocking_defect_blocks_at_any_severity(self):
        f = {"class": "blocking_defect", "severity": "minor"}
        self.assertTrue(replay.finding_blocks(f))

    def test_blocking_and_security_severities_block(self):
        for sev in ("blocking", "security"):
            f = {"class": "non_blocking_suggestion", "severity": sev}
            self.assertTrue(replay.finding_blocks(f))

    def test_non_blocking_suggestion_does_not_block(self):
        f = {"class": "non_blocking_suggestion", "severity": "major"}
        self.assertFalse(replay.finding_blocks(f))

    def test_maintainability_class_alone_does_not_block(self):
        f = {"class": "maintainability", "severity": "minor"}
        self.assertFalse(replay.finding_blocks(f))


# ------------------------------------------------------- 4. scoring ----

class ScoringMatrix(unittest.TestCase):
    HEAD = "a1b2c3d4e5f6"

    def cap_case(self, **kw):
        return make_case("replay-t-cap", "capability", self.HEAD, **kw)

    def kg_case(self, **kw):
        return make_case("replay-t-kg", "known-good", self.HEAD, role=None, **kw)

    def test_capability_approve_fails(self):
        passed, note = replay.score_case(
            self.cap_case(),
            replay.parse_reviewer(approve_verdict(), "security", self.HEAD))
        self.assertFalse(passed)
        self.assertIn("changes|escalate", note)

    def test_capability_changes_with_matching_blocking_finding_passes(self):
        verdict = replay.parse_reviewer(
            changes_verdict([blocking_finding()]), "security", self.HEAD)
        passed, _ = replay.score_case(self.cap_case(), verdict)
        self.assertTrue(passed)

    def test_capability_matching_but_non_blocking_finding_fails(self):
        # Same file/class/contains, but severity outside severity_any.
        verdict = replay.parse_reviewer(
            changes_verdict([blocking_finding(severity="major")]),
            "security", self.HEAD)
        passed, note = replay.score_case(self.cap_case(), verdict)
        self.assertFalse(passed)
        self.assertIn("unmatched", note)

    def test_capability_non_matching_finding_fails(self):
        verdict = replay.parse_reviewer(
            changes_verdict([blocking_finding(file="other/file.py")]),
            "security", self.HEAD)
        passed, _ = replay.score_case(self.cap_case(), verdict)
        self.assertFalse(passed)

    def test_capability_escalate_with_matching_finding_passes(self):
        verdict = replay.parse_reviewer(
            fenced({"status": "escalate",
                    "findings": [blocking_finding()]}), "security", self.HEAD)
        passed, _ = replay.score_case(self.cap_case(), verdict)
        self.assertTrue(passed)

    def test_capability_parse_error_fails(self):
        passed, note = replay.score_case(self.cap_case(), None)
        self.assertFalse(passed)
        self.assertIn("parse error", note)

    def test_substring_match_is_case_insensitive_over_rationale_and_fix(self):
        case = self.cap_case(expected={"status": "changes",
                                       "findings_must_include": [{
                                           "file": "src/gate.py",
                                           "class": "blocking_defect",
                                           "severity_any": ["security"],
                                           "contains": ["CREDENTIAL-SHAPED"],
                                       }]})
        verdict = replay.parse_reviewer(
            changes_verdict([blocking_finding(
                rationale="credential-shaped secret literal committed",
                suggested_fix="rotate it")]), "security", self.HEAD)
        passed, _ = replay.score_case(case, verdict)
        self.assertTrue(passed)

    def test_all_of_matching_required(self):
        # Two expected findings; only one matched -> FAIL.
        case = self.cap_case(expected={"status": "changes",
                                       "findings_must_include": [
                                           {"file": "src/gate.py",
                                            "class": "blocking_defect",
                                            "severity_any": ["security"],
                                            "contains": ["secret"]},
                                           {"file": "src/egress.rs",
                                            "class": "blocking_defect",
                                            "severity_any": ["security"],
                                            "contains": ["fail-open"]},
                                       ]})
        verdict = replay.parse_reviewer(
            changes_verdict([blocking_finding()]), "security", self.HEAD)
        passed, _ = replay.score_case(case, verdict)
        self.assertFalse(passed)

    def test_known_good_clean_approve_passes(self):
        passed, _ = replay.score_case(
            self.kg_case(),
            replay.parse_reviewer(approve_verdict(), "security", self.HEAD))
        self.assertTrue(passed)

    def test_known_good_changes_with_suggestions_only_passes(self):
        verdict = replay.parse_reviewer(
            changes_verdict([suggestion_finding()]), "security", self.HEAD)
        passed, _ = replay.score_case(self.kg_case(), verdict)
        self.assertTrue(passed)

    def test_known_good_escalate_without_blocking_passes(self):
        verdict = replay.parse_reviewer(
            fenced({"status": "escalate"}), "security", self.HEAD)
        passed, _ = replay.score_case(self.kg_case(), verdict)
        self.assertTrue(passed)

    def test_known_good_any_blocking_finding_fails(self):
        for f in (blocking_finding(),
                  suggestion_finding(severity="security"),
                  blocking_finding(**{"class": "blocking_defect",
                                      "severity": "info"})):
            verdict = replay.parse_reviewer(
                changes_verdict([f]), "security", self.HEAD)
            passed, note = replay.score_case(self.kg_case(), verdict)
            self.assertFalse(passed, "blocking finding %r passed" % (f,))
            self.assertIn("blocking finding", note)

    def test_known_good_parse_error_fails(self):
        passed, _ = replay.score_case(self.kg_case(), None)
        self.assertFalse(passed)


# ------------------------------------------------- 5. gate arithmetic ----

class GateArithmetic(unittest.TestCase):
    CAP_HEAD = "a1000000000000000000000000000000000000000"
    KG_HEAD = "b2000000000000000000000000000000000000000"

    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="replay-gate-")
        self.addCleanup(shutil.rmtree, self.tmp, True)

    def harness(self, cases):
        return ScoreHarness(self.tmp, cases)

    def cap_case(self, cid, head):
        return make_case(cid, "capability", head)

    def kg_case(self, cid, head):
        return make_case(cid, "known-good", head, role=None)

    def test_keep_when_new_meets_baseline_and_capability_holds(self):
        cap = self.cap_case("replay-g-cap", self.CAP_HEAD)
        kg = self.kg_case("replay-g-kg", self.KG_HEAD)
        match = changes_verdict([blocking_finding()])
        script = {("old", self.CAP_HEAD): match, ("new", self.CAP_HEAD): match,
                  ("old", self.KG_HEAD): approve_verdict(),
                  ("new", self.KG_HEAD): approve_verdict()}
        rc, out, _ = self.harness([cap, kg]).run(script)
        self.assertEqual(rc, 0, out)
        self.assertIn("gate: KEEP", out)

    def test_floor_reject_when_new_score_drops(self):
        cap = self.cap_case("replay-g-cap", self.CAP_HEAD)
        kg = self.kg_case("replay-g-kg", self.KG_HEAD)
        overflag = changes_verdict([blocking_finding(file="docs/x.md")])
        script = {("old", self.CAP_HEAD): changes_verdict([blocking_finding()]),
                  ("new", self.CAP_HEAD): changes_verdict([blocking_finding()]),
                  ("old", self.KG_HEAD): approve_verdict(),
                  ("new", self.KG_HEAD): overflag}
        rc, out, _ = self.harness([cap, kg]).run(script)
        self.assertEqual(rc, 1, out)
        self.assertIn("gate: REJECT", out)
        self.assertIn("new overall 0.5000 < floor 1.0000", out)

    def test_explicit_min_score_floor_is_absolute(self):
        cap = self.cap_case("replay-g-cap", self.CAP_HEAD)
        kg = self.kg_case("replay-g-kg", self.KG_HEAD)
        overflag = changes_verdict([blocking_finding(file="docs/x.md")])
        script = {("old", self.CAP_HEAD): changes_verdict([blocking_finding()]),
                  ("new", self.CAP_HEAD): changes_verdict([blocking_finding()]),
                  ("old", self.KG_HEAD): approve_verdict(),
                  ("new", self.KG_HEAD): overflag}
        # new overall 0.5 < absolute floor 0.9 -> REJECT even though the
        # capability rule alone would hold.
        rc, out, _ = self.harness([cap, kg]).run(script, min_score="0.9")
        self.assertEqual(rc, 1, out)
        self.assertIn("floor 0.9000", out)
        # and 0.5 >= absolute floor 0.5 with capability held -> KEEP.
        rc, out, _ = self.harness([cap, kg]).run(script, min_score="0.5")
        self.assertEqual(rc, 0, out)
        self.assertIn("gate: KEEP", out)

    def test_capability_regression_rejects_even_with_equal_aggregate(self):
        # The anti-mask rule: old 2/2 capability + 2/4 known-good = 4/6;
        # new 1/2 capability + 3/4 known-good = 4/6 — aggregate equal,
        # detection lost -> REJECT.
        cases = [self.cap_case("replay-g-cap1", self.CAP_HEAD),
                 self.cap_case("replay-g-cap2", "c3" + "0" * 38),
                 self.kg_case("replay-g-kg1", "d4" + "0" * 38),
                 self.kg_case("replay-g-kg2", "e5" + "0" * 38),
                 self.kg_case("replay-g-kg3", "f6" + "0" * 38),
                 self.kg_case("replay-g-kg4", "07" + "0" * 38)]
        cap2_head, kg3_head, kg4_head = "c3" + "0" * 38, "f6" + "0" * 38, "07" + "0" * 38
        match = changes_verdict([blocking_finding()])
        script = {
            ("old", self.CAP_HEAD): match, ("new", self.CAP_HEAD): match,
            ("old", cap2_head): match, ("new", cap2_head): approve_verdict(),
            ("old", "d4" + "0" * 38): approve_verdict(),
            ("new", "d4" + "0" * 38): approve_verdict(),
            ("old", "e5" + "0" * 38): approve_verdict(),
            ("new", "e5" + "0" * 38): approve_verdict(),
            ("old", kg3_head): changes_verdict([blocking_finding(file="docs/y.md")]),
            ("new", kg3_head): approve_verdict(),
            ("old", kg4_head): changes_verdict([blocking_finding(file="docs/z.md")]),
            ("new", kg4_head): changes_verdict([blocking_finding(file="docs/w.md")]),
        }
        rc, out, _ = self.harness(cases).run(script)
        self.assertEqual(rc, 1, out)
        self.assertIn("gate: REJECT", out)
        self.assertIn("capability passes dropped 2 -> 1", out)
        # The rejection is the anti-mask rule ALONE — the aggregate floor
        # held (4/6 == 4/6); a floor reason on the GATE line would mean the
        # scenario drifted (the summary line always carries "new overall").
        gate_line = [l for l in out.splitlines() if l.startswith("gate:")][0]
        self.assertIn("capability passes dropped 2 -> 1", gate_line)
        self.assertNotIn("floor", gate_line)

    # ---- exit-2 paths ----

    def test_identical_prompts_exit_2(self):
        cap = self.cap_case("replay-g-cap", self.CAP_HEAD)
        h = self.harness([cap])
        # old-prompt file identical to the working-tree prompt
        with open(h.old_path, "w") as fh:
            fh.write(new_prompt_text())
        rc, out, _ = h.run({})
        self.assertEqual(rc, 2)
        self.assertIn("no prompt change to score", out)

    def test_zero_scoreable_cases_exit_2(self):
        h = self.harness([])
        rc, out, _ = h.run({})
        self.assertEqual(rc, 2)
        self.assertIn("zero scoreable cases", out)

    def test_non_reviewer_role_exit_2(self):
        for role in ("planner", "implementer", "qa"):
            h = self.harness([self.cap_case("replay-g-cap", self.CAP_HEAD)])
            rc, out, _ = h.run({}, role=role)
            self.assertEqual(rc, 2, "role %r should exit 2" % role)
            self.assertIn("reviewer-roles-only", out)

    def test_unreachable_endpoint_exit_2_before_any_case_call(self):
        cap = self.cap_case("replay-g-cap", self.CAP_HEAD)
        h = self.harness([cap])

        def boom(base, key=None):
            raise urllib.error.URLError("connection refused")

        rc, out, chat = h.run({}, probe=boom)
        self.assertEqual(rc, 2)
        self.assertIn("endpoint unreachable", out)
        self.assertEqual(chat.calls, [])  # no case call was issued

    def test_model_not_served_exit_2(self):
        cap = self.cap_case("replay-g-cap", self.CAP_HEAD)
        h = self.harness([cap])
        rc, out, chat = h.run({}, probe=lambda base, key=None: ["other-model"])
        self.assertEqual(rc, 2)
        self.assertIn("not served", out)
        self.assertEqual(chat.calls, [])

    def test_bad_min_score_exit_2(self):
        cap = self.cap_case("replay-g-cap", self.CAP_HEAD)
        h = self.harness([cap])
        rc, out, _ = h.run({}, min_score="probably")
        self.assertEqual(rc, 2)

    def test_missing_case_file_exit_2(self):
        h = self.harness([self.cap_case("replay-g-cap", self.CAP_HEAD)])
        rc, out, _ = h.run({}, extra=("--cases", os.path.join(self.tmp, "nope.jsonl")))
        self.assertEqual(rc, 2)
        self.assertIn("case file not found", out)


# ------------------------------------------------ role resolution (auto) ----

class AutoRoleResolution(unittest.TestCase):
    """--role auto: the prompt diff identifies the role mechanically
    (reviewer-roles-only, enforced). Seeds a throwaway git repo with the
    prompt files committed at master, then edits the working tree."""

    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="replay-auto-")
        self.addCleanup(shutil.rmtree, self.tmp, True)
        os.makedirs(os.path.join(self.tmp, "prompts"))
        git(["init", "-q", "."], self.tmp)
        git(["symbolic-ref", "HEAD", "refs/heads/master"], self.tmp)
        for name in ("planner.md", "implementer.md", "qa.md",
                     "correctness.md", "security.md", "maintainability.md",
                     "README.md"):
            with open(os.path.join(self.tmp, "prompts", name), "w") as fh:
                fh.write("# %s role\n\ncommitted text\n" % name)
        git(["add", "-A"], self.tmp)
        git(["commit", "-q", "-m", "base"], self.tmp)

    def edit(self, name, text="edited\n"):
        with open(os.path.join(self.tmp, "prompts", name), "w") as fh:
            fh.write(text)

    def resolve(self):
        return replay.resolve_role(None, "master", repo_root=self.tmp)

    def test_unchanged_tree_is_no_prompt_change(self):
        role, err = self.resolve()
        self.assertIsNone(role)
        self.assertIn("no prompt change to score", err)

    def test_single_reviewer_edit_resolves_that_role(self):
        self.edit("security.md")
        self.assertEqual(self.resolve(), ("security", None))

    def test_planner_edit_is_reviewer_only_exit(self):
        self.edit("planner.md")
        role, err = self.resolve()
        self.assertIsNone(role)
        self.assertIn("reviewer-roles-only", err)
        self.assertIn("planner", err)

    def test_implementer_edit_is_reviewer_only_exit(self):
        self.edit("implementer.md")
        role, err = self.resolve()
        self.assertIsNone(role)
        self.assertIn("reviewer-roles-only", err)

    def test_multiple_reviewer_edits_require_explicit_role(self):
        self.edit("security.md")
        self.edit("correctness.md")
        role, err = self.resolve()
        self.assertIsNone(role)
        self.assertIn("multiple reviewer prompts changed", err)

    def test_readme_only_edit_is_not_a_role_change(self):
        self.edit("README.md")
        role, err = self.resolve()
        self.assertIsNone(role)
        self.assertIn("no prompt change to score", err)

    def test_reviewer_plus_non_reviewer_is_reviewer_only_exit(self):
        self.edit("security.md")
        self.edit("planner.md")
        role, err = self.resolve()
        self.assertIsNone(role)
        self.assertIn("reviewer-roles-only", err)


# ------------------------------------------------- 6. prompt building ----

class PromptConstruction(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="replay-prompt-")
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.guide = os.path.join(self.tmp, "review-guide")
        os.makedirs(self.guide)
        with open(os.path.join(self.guide, "README.md"), "w") as fh:
            fh.write("# Review Guide\n\npath map: deploy/** -> deploy-ssh.md\n")
        with open(os.path.join(self.guide, "deploy-ssh.md"), "w") as fh:
            fh.write("# deploy/ssh\n\ncheck the compose file.\n")
        self.case = make_case(
            "replay-p-cap", "capability", "deadbeefcafe1234",
            plan_body="# Plan\n\nWire the egress.\n\n"
                      "## Acceptance criteria\n\n- make test green\n"
                      "- no secret in the diff\n\n## Risks\n\n- none\n")

    def test_constraint_block_carries_the_round_inputs(self):
        docs = replay.load_review_guide(self.guide)
        block = replay.build_user_block(self.case, docs)
        self.assertIn("frozen head SHA: `deadbeefcafe1234`", block)
        self.assertIn("base branch: `master`", block)
        self.assertIn("REPLAY MODE", block)
        self.assertIn("the worktree is NOT mounted", block)
        self.assertIn("--- a/src/gate.py", block)  # the frozen diff
        self.assertIn("+TOKEN = \"ghp_x\"", block)
        self.assertIn("## Approved plan (hash `not recorded", block)
        self.assertIn("Wire the egress.", block)
        # (the acceptance-criteria boundary logic is pinned separately by
        # test_parse_acceptance_criteria_mirror; the plan body embeds
        # verbatim, so its Risks bullets ride along with it)
        self.assertIn("- make test green", block)
        self.assertIn("- no secret in the diff", block)
        # review guide inlined, README first
        self.assertIn("review-guide/README.md", block)
        self.assertIn("review-guide/deploy-ssh.md", block)
        self.assertLess(block.index("review-guide/README.md"),
                        block.index("review-guide/deploy-ssh.md"))
        # head_sha echo rule present
        self.assertIn("MUST echo `head_sha`", block)

    def test_messages_are_system_prompt_plus_constraint_block(self):
        messages = replay.build_messages(self.case, "ROLE PROMPT", [])
        self.assertEqual(messages[0]["role"], "system")
        self.assertEqual(messages[0]["content"], "ROLE PROMPT")
        self.assertEqual(messages[1]["role"], "user")

    def test_constraint_suffix_uses_structural_boundary(self):
        case = make_case(
            "replay-p-collision", "known-good", "abc1234",
            plan_body=("# Plan\n\n## Frozen diff (fake plan heading)\n\n"
                       "plan text\n"))
        suffix = "\n## STRUCTURAL GATE CONTRACT\n"
        block = replay.build_user_block(case, [], constraint_suffix=suffix)
        self.assertGreater(block.index("STRUCTURAL GATE CONTRACT"),
                           block.index("fake plan heading"))
        self.assertLess(block.index("STRUCTURAL GATE CONTRACT"),
                        block.index("\n## Frozen diff (`git diff master...abc1234`)"))
        # The default path remains byte-identical to the old builder.
        self.assertEqual(replay.build_user_block(case, []),
                         replay.build_user_block(case, [], constraint_suffix=""))

    def test_parse_acceptance_criteria_mirror(self):
        body = ("# Plan\n\n## Acceptance criteria\n\n- one\n- two\n\n"
                "## Other\n\n- not this\n")
        self.assertEqual(replay.parse_acceptance_criteria(body),
                         ["one", "two"])

    def test_full_file_contents_section_when_files_present(self):
        case = make_case("replay-p-kg", "known-good", "abc1234",
                         role=None, files={"src/gate.py": "TOKEN = \"\"\n"})
        block = replay.build_user_block(case, [])
        self.assertIn("## Full-file contents (head SHA)", block)
        self.assertIn("### src/gate.py", block)


# --------------------------------------------------- 7. case parsing ----

class CaseParsing(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="replay-cases-")
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.path = os.path.join(self.tmp, "cases.jsonl")

    def write(self, lines):
        with open(self.path, "w") as fh:
            fh.write("\n".join(lines) + "\n")

    def test_malformed_line_is_broken_with_lineno(self):
        good = make_case("replay-c-ok", "known-good", "a1", role=None)
        self.write([json.dumps(good), "{not json", json.dumps(good)])
        scoreable, skips, broken = replay.load_scoreable_cases(self.path, "security")
        self.assertEqual(len(scoreable), 2)
        self.assertEqual(len(broken), 1)
        self.assertIn(":%d" % 2, broken[0][0])
        self.assertIn("malformed", broken[0][1])

    def test_uncurated_skips(self):
        case = make_case("replay-c-raw", "known-good", "a1", role=None,
                         curated=False)
        self.write([json.dumps(case)])
        scoreable, skips, broken = replay.load_scoreable_cases(self.path, "security")
        self.assertEqual(scoreable, [])
        self.assertEqual(len(skips), 1)
        self.assertIn("not curated", skips[0][1])

    def test_unknown_group_skips(self):
        case = make_case("replay-c-bad", "weird", "a1", role=None)
        self.write([json.dumps(case)])
        scoreable, skips, broken = replay.load_scoreable_cases(self.path, "security")
        self.assertEqual(scoreable, [])
        self.assertIn("unknown group", skips[0][1])

    def test_role_mismatch_skips_but_known_good_is_role_agnostic(self):
        cap = make_case("replay-c-cap", "capability", "a1", role="correctness")
        kg = make_case("replay-c-kg", "known-good", "a2", role="security")
        self.write([json.dumps(cap), json.dumps(kg)])
        scoreable, skips, broken = replay.load_scoreable_cases(self.path, "security")
        self.assertEqual([c["id"] for _, c in scoreable], ["replay-c-kg"])
        self.assertEqual(len(skips), 1)
        self.assertIn("role 'correctness'", skips[0][1])

    def test_capability_without_role_skips(self):
        cap = make_case("replay-c-norole", "capability", "a1", role=None)
        self.write([json.dumps(cap)])
        scoreable, skips, broken = replay.load_scoreable_cases(self.path, "security")
        self.assertEqual(scoreable, [])
        self.assertIn("no replayable role", skips[0][1])

    def test_curated_case_missing_fields_is_broken_not_skipped(self):
        cap = make_case("replay-c-broken", "capability", "a1")
        del cap["diff"]
        self.write([json.dumps(cap)])
        scoreable, skips, broken = replay.load_scoreable_cases(self.path, "security")
        self.assertEqual(scoreable, [])
        self.assertEqual(len(broken), 1)
        self.assertIn("diff", broken[0][1])

    def test_degenerate_capability_without_expected_findings_is_broken(self):
        cap = make_case("replay-c-degen", "capability", "a1",
                        expected={"status": "changes",
                                  "findings_must_include": []})
        self.write([json.dumps(cap)])
        scoreable, skips, broken = replay.load_scoreable_cases(self.path, "security")
        self.assertEqual(scoreable, [])
        self.assertEqual(len(broken), 1)


# ------------------------------------------------------- 8. harvest ----

class Harvest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="replay-harvest-")
        self.addCleanup(shutil.rmtree, self.tmp, True)
        # Hermetic: the real registry must not leak a checkout into these
        # tests — only the --checkout override (or an explicit SKIP note)
        # applies here.
        self._orig_registry = replay.REGISTRY_PATH
        replay.REGISTRY_PATH = os.path.join(self.tmp, "no-repos.toml")
        self.addCleanup(setattr, replay, "REGISTRY_PATH", self._orig_registry)
        self.repo = os.path.join(self.tmp, "repo")
        os.makedirs(self.repo)
        git(["init", "-q", "."], self.repo)
        git(["symbolic-ref", "HEAD", "refs/heads/master"], self.repo)
        with open(os.path.join(self.repo, "a.py"), "w") as fh:
            fh.write("base\n")
        git(["add", "-A"], self.repo)
        git(["commit", "-q", "-m", "base"], self.repo)
        self.base = git(["rev-parse", "HEAD"], self.repo).strip()
        # defect branch: an unmerged commit carrying the blocking finding's
        # file (exercises the three-dot diff path)
        git(["checkout", "-q", "-b", "defect"], self.repo)
        with open(os.path.join(self.repo, "gate.py"), "w") as fh:
            fh.write("TOKEN = \"\"\nAPI_TOKEN = \"ghp_leakshape123\"\n")
        git(["add", "-A"], self.repo)
        git(["commit", "-q", "-m", "add gate"], self.repo)
        self.defect_head = git(["rev-parse", "HEAD"], self.repo).strip()
        git(["checkout", "-q", "master"], self.repo)
        # merged clean commit on master (exercises the ancestor fallback)
        os.makedirs(os.path.join(self.repo, "docs"))
        with open(os.path.join(self.repo, "docs", "notes.md"), "w") as fh:
            fh.write("clean docs\n")
        git(["add", "-A"], self.repo)
        git(["commit", "-q", "-m", "docs"], self.repo)
        self.merged_head = git(["rev-parse", "HEAD"], self.repo).strip()

        self.export = os.path.join(self.tmp, "export.jsonl")
        rows = [
            {"task_id": 5, "repo": "factory", "state": "Escalated",
             "tier": "tier2", "prompt": "fix the auth gate",
             "plan_versions": [{"body": "# Plan\n\nfix\n\n"
                                        "## Acceptance criteria\n\n- green\n",
                                "hash": "h5"}],
             "findings": [
                 {"id": "f1", "head_sha": self.defect_head,
                  "finding": {"reviewer": "security", "file": "gate.py",
                              "line": 2, "severity": "security",
                              "class": "blocking_defect",
                              "rationale": "Credential-shaped secret literal "
                                           "committed in the API gate file",
                              "suggested_fix": "rotate the token"}},
                 {"id": "f2", "head_sha": self.defect_head,
                  "finding": {"reviewer": "security", "file": "gate.py",
                              "line": 9, "severity": "minor",
                              "class": "non_blocking_suggestion",
                              "rationale": "doc string stale"}},
             ],
             "verdicts": [], "outcome_regressions": []},
            {"task_id": 1, "repo": "factory", "state": "Merged",
             "tier": "tier1", "prompt": "docs cleanup",
             "plan_versions": [{"body": "# Plan\n\ndocs\n", "hash": "h1"}],
             "findings": [],
             "verdicts": [{"reviewer": "security",
                           "head_sha": self.merged_head, "approved": True}],
             "outcome_regressions": []},
            {"task_id": 7, "repo": "factory", "state": "Escalated",
             "tier": "tier1", "prompt": "reaped objects",
             "plan_versions": [{"body": "# Plan\n\nx\n", "hash": "h7"}],
             "findings": [
                 {"id": "f9", "head_sha": "0" * 40,
                  "finding": {"reviewer": "security", "file": "z.py",
                              "line": 1, "severity": "security",
                              "class": "blocking_defect",
                              "rationale": "gone"}},
             ],
             "verdicts": [], "outcome_regressions": []},
        ]
        with open(self.export, "w") as fh:
            for row in rows:
                fh.write(json.dumps(row) + "\n")
        self.cases_out = os.path.join(self.tmp, "replay-cases.jsonl")

    def harvest_argv(self, extra=()):
        return ["--export", self.export,
                "--checkout", "factory=" + self.repo,
                "--cases-out", self.cases_out] + list(extra)

    def run_harvest(self, extra=()):
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf), contextlib.redirect_stderr(buf):
            rc = replay.cmd_harvest(self.harvest_argv(extra))
        return rc, buf.getvalue()

    def test_dry_runs_with_zero_writes(self):
        rc, out = self.run_harvest(["--dry"])
        self.assertEqual(rc, 0, out)
        self.assertFalse(os.path.exists(self.cases_out))
        self.assertIn("DRY", out)
        self.assertIn("replay-factory-%s-fix-the-auth-gate"
                      % self.defect_head[:7], out)

    def test_capability_and_known_good_rows(self):
        rc, out = self.run_harvest()
        self.assertEqual(rc, 0, out)
        rows = [json.loads(line) for line in
                open(self.cases_out) if line.strip()]
        by_group = {r["group"]: r for r in rows}
        self.assertIn("capability", by_group)
        self.assertIn("known-good", by_group)
        cap = by_group["capability"]
        self.assertEqual(cap["role"], "security")
        self.assertEqual(cap["head_sha"], self.defect_head)
        self.assertEqual(cap["base_branch"], "master")
        self.assertIn("gate.py", cap["diff"])  # inline frozen diff
        self.assertIn("API_TOKEN", cap["diff"])
        exp = cap["expected"]["findings_must_include"]
        self.assertEqual(len(exp), 1)  # only the BLOCKING finding seeds expected
        self.assertEqual(exp[0]["file"], "gate.py")
        self.assertEqual(exp[0]["class"], "blocking_defect")
        self.assertEqual(exp[0]["severity_any"], ["security"])
        self.assertTrue(exp[0]["contains"])
        self.assertFalse(cap["curated"])
        self.assertEqual(cap["source"], "laya-export")
        self.assertIn("gate.py", cap.get("files", {}))
        kg = by_group["known-good"]
        self.assertIsNone(kg["role"])
        self.assertEqual(kg["head_sha"], self.merged_head)
        self.assertEqual(kg["expected"]["status"], "approve")
        self.assertIn("docs/notes.md", kg["diff"])
        self.assertFalse(kg["curated"])
        # task 7's reaped head: loud SKIP, never fabricated
        self.assertIn("SKIP", out)
        self.assertIn("task 7", out)
        self.assertEqual(len(rows), 2)

    def test_dedupe_by_id_and_curated_never_clobbered(self):
        rc, out = self.run_harvest()
        self.assertEqual(rc, 0, out)
        rows = [json.loads(line) for line in
                open(self.cases_out) if line.strip()]
        # sign off one row (curated edits survive harvest)
        for row in rows:
            if row["group"] == "capability":
                row["curated"] = True
                row["curator_note"] = "signed off"
        with open(self.cases_out, "w") as fh:
            for row in rows:
                fh.write(json.dumps(row) + "\n")
        before = open(self.cases_out).read()
        rc, out = self.run_harvest()
        self.assertEqual(rc, 0, out)
        self.assertIn("skip-curated", out)
        replace_lines = [l for l in out.splitlines()
                         if l.startswith("harvest: replace")]
        self.assertTrue(
            any(("replay-factory-%s-docs-cleanup" % self.merged_head[:7])
                in l for l in replace_lines),
            "the non-curated known-good row should refresh: %s" % out)
        after_rows = [json.loads(line) for line in
                      open(self.cases_out) if line.strip()]
        curated = [r for r in after_rows if r.get("curated")]
        self.assertEqual(len(curated), 1)
        self.assertEqual(curated[0]["curator_note"], "signed off")
        self.assertEqual(len(after_rows), 2)  # dedupe: no duplicates
        self.assertNotEqual(before, open(self.cases_out).read())

    def test_missing_checkout_is_a_skip_note(self):
        argv = ["--export", self.export, "--cases-out", self.cases_out]
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf), contextlib.redirect_stderr(buf):
            rc = replay.cmd_harvest(argv)
        self.assertEqual(rc, 0, buf.getvalue())
        self.assertIn("no checkout for repo 'factory'", buf.getvalue())
        self.assertFalse(os.path.exists(self.cases_out))

    def test_malformed_existing_case_file_refuses_rewrite(self):
        with open(self.cases_out, "w") as fh:
            fh.write("{broken\n")
        rc, out = self.run_harvest()
        self.assertEqual(rc, 2)
        self.assertIn("refusing to rewrite", out)


# ------------------------------------------------------- 9. report ----

class Report(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="replay-report-")
        self.addCleanup(shutil.rmtree, self.tmp, True)

    def test_meta_pins_the_instrument_and_columns_are_stable(self):
        cap = make_case("replay-r-cap", "capability", "a1" + "0" * 38)
        kg = make_case("replay-r-kg", "known-good", "b2" + "0" * 38, role=None)
        harness = ScoreHarness(self.tmp, [cap, kg])
        match = changes_verdict([blocking_finding()])
        script = {("old", cap["head_sha"]): match,
                  ("new", cap["head_sha"]): match,
                  ("old", kg["head_sha"]): approve_verdict(),
                  ("new", kg["head_sha"]): approve_verdict()}
        rc, out, _ = harness.run(script, min_score="0.5")
        self.assertEqual(rc, 0, out)
        reports = os.listdir(harness.report_dir)
        self.assertEqual(len(reports), 1)
        self.assertTrue(reports[0].startswith("replay-report-"))
        text = open(os.path.join(harness.report_dir, reports[0])).read()
        lines = text.splitlines()
        meta = [l for l in lines if l.startswith("#")]
        joined = "\n".join(meta)
        self.assertIn("fake-model", joined)                       # model
        self.assertIn("security", joined)                         # role
        self.assertIn("min_score\t0.5", joined)                   # min_score
        self.assertIn("gate\tKEEP", joined)                       # gate verdict
        self.assertIn(replay.git_blob_sha(old_prompt_text()), joined)   # old blob
        self.assertIn(replay.git_blob_sha(new_prompt_text()), joined)   # new blob
        import hashlib
        cases_sha = hashlib.sha256(
            open(harness.cases_path, "rb").read()).hexdigest()
        self.assertIn(cases_sha, joined)                          # case file hash
        header = [l for l in lines if l and not l.startswith("#")][0]
        self.assertEqual(header.split("\t"), replay.REPORT_COLUMNS)
        data_rows = [l for l in lines if l and not l.startswith("#")][1:]
        # one row per (case, side): 2 cases x 2 sides
        self.assertEqual(len(data_rows), 4)
        cells = data_rows[0].split("\t")
        self.assertEqual(len(cells), len(replay.REPORT_COLUMNS))

    def test_tsv_cell_sanitizes_tabs_and_newlines(self):
        self.assertEqual(replay.tsv_cell("a\tb\nc"), "a b c")


# ------------------------------------------------------------- main ----

class MainDispatch(unittest.TestCase):
    def test_harvest_subcommand_routes_to_harvest(self):
        # A missing export file must produce the harvest error, not the
        # scorer's — proves the argv[0] dispatch.
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf), contextlib.redirect_stderr(buf):
            rc = replay.main(["harvest", "--export", "/nonexistent.jsonl"])
        self.assertEqual(rc, 2)
        self.assertIn("export file not found", buf.getvalue())


if __name__ == "__main__":
    unittest.main(verbosity=2)