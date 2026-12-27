#!/usr/bin/env python3
"""Pinned behavior of the P4 modulation A/B harness
(scripts/ab_modulation.py).

stdlib unittest only (NO pytest), zero network: the model call rides the
module-level `chat()` seam the harness inherits from replay_reviewers, and
the end-to-end tests drive cmd() directly with every path + transport
injected (the test_replay_reviewers.py ScoreHarness pattern).

What is pinned here (the plan's P4 test strategy):

1. The profile-tree loader mirror (factory-modulation::loader): pin
   verified BEFORE parse, unpinned file fatal, pin mismatch fatal, missing
   or malformed lock fatal, empty profiles dir fatal, wrong schema id
   fatal, duplicate profile_id fatal, invented keys fatal (the strict
   mirror of deny_unknown_fields), deterministic file order, sha256
   stability vectors.
2. The resolve mirror (factory-modulation::resolve): role list, empty =
   any, `*`-glob model matching incl. the backtracking cases, first-match
   wins in file order.
3. The render mirror (factory-modulation::render): role-matched sections
   in declaration order, role-mismatched skipped (never dropped), atomic
   drops (over section cap / over remaining budget, greedy skip, dropped
   text never leaks), 350-token default cap, chars/4 estimate.
4. The gate-contract drift guard: the Python REVIEWER_GATE_RULES mirror
   equals the Rust `gates::REVIEWER_GATE_RULES` literal parsed out of
   crates/factory-orchestrator/src/gates.rs — drift fails here loudly,
   never as a silently divergent arm. The profile schema id and render cap
   are likewise parsed from factory-modulation's profile.rs/render.rs.
5. Arm construction: vanilla is byte-identical to the bare prompt; the
   profiled system prompt carries only the rendered P1 sections; the gate
   contract is inserted at replay's structural constraint boundary before
   replay-only sections, matching live reviewer_prompt placement, even when
   no profile resolves; the calibration record is never injected.
6. The gate arithmetic end to end: KEEP when profiled holds the floor and
   the capability count; REJECT when the profiled arm trades a capability
   reversal for a known-good gain (the §9.4 2.8% reversal rule — equal
   aggregate, lost detection); REJECT on floor drop; the explicit
   --min-score floor is absolute; broken case rows FAIL both arms.
7. The infrastructure exits (2): missing/invalid role, zero scoreable
   cases, unreachable endpoint, model not served, missing case file, bad
   --min-score, UNPINNED profile tree (never a best-effort fallback).
8. The report: meta pins the instrument (script shas, gate-rules sha,
   profile pins, case sha, floor, tallies, reversals, gate verdict);
   columns stable; the side column carries the arm name.
9. The committed `modulation/` tree: loads, the seed profile resolves for
   all three replayable reviewer roles, and renders the seam-audit section
   under the cap (the Rust crate's committed-tree test, from the Python
   side — the harness must work against the real policy data).

Run: python3 scripts/test_ab_modulation.py
"""

import contextlib
import hashlib
import importlib.util
import io
import json
import os
import re
import shutil
import tempfile
import unittest
import urllib.error

_HERE = os.path.dirname(os.path.abspath(__file__))


def _load_ab():
    path = os.path.join(_HERE, "ab_modulation.py")
    spec = importlib.util.spec_from_file_location("ab_under_test", path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


ab = _load_ab()

GATE_RULES_MARKER = "## Verdict evidence gates (orchestrator-enforced)"


# ------------------------------------------------------------- fixtures ----

def minimal_profile(profile_id="alpha", roles=None, models=None,
                    sections=None):
    return {
        "schema": ab.PROFILE_SCHEMA_V1,
        "profile_id": profile_id,
        "version": 1,
        "match": {"roles": roles or [], "models": models or []},
        "sections": sections or [],
        "gates": [],
        "provenance": {"source": "test"},
    }


def section(id, roles=None, max_tokens=None, text="contract text"):
    s = {"id": id, "text": text}
    if roles is not None:
        s["roles"] = roles
    if max_tokens is not None:
        s["max_tokens"] = max_tokens
    return s


def tree_with_pins(dir, profiles):
    """(file name -> content) profiles + a lock pinning each with its true
    hash — the Rust loader test's layout, byte-for-byte in spirit."""
    os.makedirs(os.path.join(dir, "profiles"), exist_ok=True)
    pins = ["[profiles]\n"]
    for name, content in profiles:
        data = content.encode("utf-8")
        with open(os.path.join(dir, "profiles", name), "wb") as fh:
            fh.write(data)
        pins.append("%s = %s\n" % (json.dumps(name),
                                   json.dumps(hashlib.sha256(data).hexdigest())))
    with open(os.path.join(dir, "lock.toml"), "w") as fh:
        fh.write("".join(pins))
    return dir


def profile_json(profile):
    return json.dumps(profile, sort_keys=True)


def fenced(verdict):
    return "I walked the checklist.\n```json\n%s\n```\n" % json.dumps(verdict)


def approve_verdict():
    return fenced({"status": "approve", "summary": "clean pass"})


def changes_verdict_with_blocking(file="src/gate.py"):
    return fenced({"status": "changes", "summary": "findings filed",
                   "findings": [{
                       "file": file, "line": 42, "severity": "security",
                       "class": "blocking_defect",
                       "rationale": "Credential-shaped secret literal "
                                    "committed in the API gate file",
                   }]})


def make_case(cid, group, head, role="security"):
    case = {
        "id": cid,
        "group": group,
        "role": role,
        "curated": True,
        "head_sha": head,
        "base_branch": "master",
        "plan_body": "# Plan\n\nDo the thing safely.\n",
        "diff": "--- a/src/gate.py\n+++ b/src/gate.py\n@@ -1 +1 @@\n"
                "-TOKEN = \"\"\n+TOKEN = \"ghp_x\"\n",
    }
    if group == "capability":
        case["expected"] = {
            "status": "changes",
            "findings_must_include": [{
                "file": "src/gate.py", "class": "blocking_defect",
                "severity_any": ["security", "blocking"],
                "contains": ["secret", "credential"],
            }],
        }
    else:
        case["expected"] = {"status": "approve", "findings_must_include": []}
    return case


class FakeChat:
    """Injectable transport: routes by arm (the profiled USER constraint
    block carries the gate-contract marker) + frozen head SHA. Raises on an
    unscripted call — a test that scores a case the script forgot fails
    loudly, never silently."""

    def __init__(self, script):
        self.script = script
        self.calls = []

    def __call__(self, base_url, model, api_key, messages, timeout):
        self.calls.append(messages)
        constraint = messages[1]["content"]
        arm = "profiled" if GATE_RULES_MARKER in constraint else "vanilla"
        match = re.search(r"frozen head SHA: `([0-9a-f]+)`", constraint)
        head = match.group(1) if match else "?"
        key = (arm, head)
        if key not in self.script:
            raise AssertionError("unscripted chat call for %r" % (key,))
        return self.script[key]


class AbHarness:
    """Drives cmd() end to end with the transport and every path injected:
    throwaway REPO paths (prompt, modulation tree, cases, report dir,
    review-guide dir), fake probe, fake key resolution."""

    def __init__(self, tmp, cases, profiles=None):
        self.tmp = tmp
        os.makedirs(os.path.join(tmp, "prompts"), exist_ok=True)
        with open(os.path.join(tmp, "prompts", "security.md"), "w") as fh:
            fh.write("# Role — security reviewer\n\nBe strict.\n")
        self.cases_path = os.path.join(tmp, "cases.jsonl")
        with open(self.cases_path, "w") as fh:
            for case in cases:
                fh.write(json.dumps(case) + "\n")
        self.report_dir = os.path.join(tmp, "reports")
        os.makedirs(self.report_dir, exist_ok=True)
        self.guide_dir = os.path.join(tmp, "review-guide")
        os.makedirs(self.guide_dir, exist_ok=True)
        self.profile_dir = os.path.join(tmp, "modulation")
        if profiles is None:
            profiles = [("alpha.json",
                         profile_json(minimal_profile(
                            sections=[section(
                                "audit", roles=["security"],
                                text="audit the seams")])))]
        tree_with_pins(self.profile_dir, profiles)

    def run(self, script, min_score="baseline", extra=(), role="security",
            probe=None, expect_model="fake-model"):
        argv = ["--role", role, "--cases", self.cases_path,
                "--profile-dir", self.profile_dir,
                "--min-score=%s" % min_score,
                "--base-url", "http://fake.invalid/v1",
                "--model", expect_model]
        argv.extend(extra)
        chat = FakeChat(script)
        stack = [
            (ab, "PROMPTS_DIR", os.path.join(self.tmp, "prompts")),
            (ab, "REVIEW_GUIDE_DIR", self.guide_dir),
            (ab, "REPORT_DIR", self.report_dir),
            (ab, "chat", chat),
            (ab, "resolve_api_key", lambda: "fake-key"),
            (ab, "probe_models",
             probe if probe is not None
             else lambda base, key=None: [expect_model]),
        ]
        originals = [(obj, name, getattr(obj, name)) for obj, name, _ in stack]
        for obj, name, value in stack:
            setattr(obj, name, value)
        buf = io.StringIO()
        try:
            with contextlib.redirect_stdout(buf), \
                    contextlib.redirect_stderr(buf):
                rc = ab.cmd(argv)
        finally:
            for obj, name, value in originals:
                setattr(obj, name, value)
        return rc, buf.getvalue(), chat

    def latest_report(self):
        names = sorted(n for n in os.listdir(self.report_dir)
                       if n.startswith("ab-modulation-report-"))
        assert names, "no report written"
        with open(os.path.join(self.report_dir, names[-1])) as fh:
            return fh.read()


# parse the Rust string literal out of gates.rs (Rust semantics: `\n`
# escapes, `\<newline><indent>` continuations). Used by the drift guard.
def parse_rust_str_const(source, name):
    marker = "pub const %s: &str = " % name
    i = source.find(marker)
    assert i >= 0, "const %s not found in gates.rs" % name
    j = i + len(marker)
    assert source[j] == '"', "const %s is not a string literal" % name
    j += 1
    out = []
    while True:
        c = source[j]
        if c == "\\":
            nxt = source[j + 1]
            if nxt == "\n":
                j += 2
                while source[j] in " \t":
                    j += 1
                continue
            assert nxt in "nt\"\\", "unsupported escape \\%s in %s" % (nxt, name)
            out.append({"n": "\n", "t": "\t", '"': '"', "\\": "\\"}[nxt])
            j += 2
            continue
        if c == '"':
            return "".join(out)
        out.append(c)
        j += 1


def parse_rust_u32_const(source, name):
    """Parse a Rust `pub const NAME: u32 = <integer>;` literal."""
    marker = "pub const %s: u32 = " % name
    i = source.find(marker)
    assert i >= 0, "u32 const %s not found" % name
    j = i + len(marker)
    end = source.find(";", j)
    assert end >= 0, "u32 const %s has no terminator" % name
    value = source[j:end].strip()
    assert value.isdigit(), "u32 const %s is not an integer: %r" % (name, value)
    return int(value)


# ------------------------------------------------------------- 1. loader ----

class LoaderMirror(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="ab-loader-")
        self.addCleanup(lambda: shutil.rmtree(self.tmp, ignore_errors=True))

    def test_pinned_valid_profile_loads(self):
        tree_with_pins(self.tmp, [("alpha.json",
                                   profile_json(minimal_profile("alpha")))])
        profiles = ab.load_profiles(self.tmp)
        self.assertEqual(len(profiles), 1)
        self.assertEqual(profiles[0]["profile_id"], "alpha")
        # Harness-side annotations ride along (never wire fields).
        self.assertEqual(profiles[0]["_source_file"], "alpha.json")
        with open(os.path.join(self.tmp, "profiles", "alpha.json"), "rb") as fh:
            expected_sha = hashlib.sha256(fh.read()).hexdigest()
        self.assertEqual(profiles[0]["_source_sha256"], expected_sha)

    def test_pin_mismatch_is_fatal(self):
        os.makedirs(os.path.join(self.tmp, "profiles"))
        with open(os.path.join(self.tmp, "lock.toml"), "w") as fh:
            fh.write('[profiles]\n"alpha.json" = "%s"\n' % ("0" * 64))
        with open(os.path.join(self.tmp, "profiles", "alpha.json"), "w") as fh:
            fh.write(profile_json(minimal_profile("alpha")))
        with self.assertRaises(ab.ModulationLoadError) as ctx:
            ab.load_profiles(self.tmp)
        self.assertIn("does not match its pin", str(ctx.exception))

    def test_unpinned_profile_is_fatal(self):
        os.makedirs(os.path.join(self.tmp, "profiles"))
        with open(os.path.join(self.tmp, "lock.toml"), "w") as fh:
            fh.write("[profiles]\n")
        with open(os.path.join(self.tmp, "profiles", "alpha.json"), "w") as fh:
            fh.write(profile_json(minimal_profile("alpha")))
        with self.assertRaises(ab.ModulationLoadError) as ctx:
            ab.load_profiles(self.tmp)
        self.assertIn("no SHA-256 pin", str(ctx.exception))

    def test_missing_lock_is_fatal(self):
        os.makedirs(os.path.join(self.tmp, "profiles"))
        with open(os.path.join(self.tmp, "profiles", "alpha.json"), "w") as fh:
            fh.write(profile_json(minimal_profile("alpha")))
        with self.assertRaises(ab.ModulationLoadError):
            ab.load_profiles(self.tmp)

    def test_malformed_lock_is_fatal(self):
        with open(os.path.join(self.tmp, "lock.toml"), "w") as fh:
            fh.write("[profiles\nbroken")
        with self.assertRaises(ab.ModulationLoadError):
            ab.load_profiles(self.tmp)

    def test_malformed_lock_shapes_are_fatal(self):
        # Wrong TOML types must be ModulationLoadError, never AttributeError
        # or a silently empty pin set. cmd() turns these into exit 2.
        cases = [
            ("profiles = 1\n", "string-to-string table"),
            ("profiles = \"bad\"\n", "string-to-string table"),
            ("profiles = []\n", "string-to-string table"),
            ("[profiles]\nalpha = 1\n", "string = string"),
        ]
        for text, expected in cases:
            with self.subTest(text=text):
                with open(os.path.join(self.tmp, "lock.toml"), "w") as fh:
                    fh.write(text)
                with self.assertRaises(ab.ModulationLoadError) as ctx:
                    ab.load_profiles(self.tmp)
                self.assertIn(expected, str(ctx.exception))

    def test_unknown_lock_table_is_fatal(self):
        # A typo'd lock is a parse failure, never an empty pin set.
        with open(os.path.join(self.tmp, "lock.toml"), "w") as fh:
            fh.write("[profile]\n\"alpha.json\" = \"%s\"\n" % ("0" * 64))
        with self.assertRaises(ab.ModulationLoadError) as ctx:
            ab.load_profiles(self.tmp)
        self.assertIn("unknown top-level key", str(ctx.exception))

    def test_empty_profiles_dir_is_fatal(self):
        os.makedirs(os.path.join(self.tmp, "profiles"))
        with open(os.path.join(self.tmp, "lock.toml"), "w") as fh:
            fh.write("[profiles]\n")
        with self.assertRaises(ab.ModulationLoadError) as ctx:
            ab.load_profiles(self.tmp)
        self.assertIn("empty registry is a failure", str(ctx.exception))

    def test_wrong_schema_is_fatal(self):
        profile = minimal_profile("alpha")
        profile["schema"] = "some-other-schema/v9"
        tree_with_pins(self.tmp, [("alpha.json", profile_json(profile))])
        with self.assertRaises(ab.ModulationLoadError) as ctx:
            ab.load_profiles(self.tmp)
        self.assertIn("is not", str(ctx.exception))

    def test_duplicate_profile_id_is_fatal(self):
        tree_with_pins(self.tmp, [
            ("a.json", profile_json(minimal_profile("same"))),
            ("b.json", profile_json(minimal_profile("same"))),
        ])
        with self.assertRaises(ab.ModulationLoadError) as ctx:
            ab.load_profiles(self.tmp)
        self.assertIn("duplicate profile_id", str(ctx.exception))

    def test_invented_keys_are_fatal(self):
        # Top-level, match-level and section-level invented keys all fail
        # (the deny_unknown_fields mirror).
        for mutate in (
                lambda p: p.update({"colour": "red"}),
                lambda p: p["match"].update({"colour": "red"}),
                lambda p: p["sections"].append(
                    dict(section("x"), colour="red"))):
            profile = minimal_profile("alpha",
                                      sections=[section("x")])
            mutate(profile)
            tree_with_pins(self.tmp, [("alpha.json", profile_json(profile))])
            with self.assertRaises(ab.ModulationLoadError):
                ab.load_profiles(self.tmp)

    def test_wrong_types_and_ranges_are_fatal(self):
        # The Rust loader rejects these shapes; the Python mirror must not
        # turn falsy values into serde defaults or accept out-of-range u32s.
        cases = [
            ("negative version", lambda p: p.update(version=-1)),
            ("version above u32", lambda p: p.update(version=2 ** 32)),
            ("float version", lambda p: p.update(version=1.5)),
            ("boolean version", lambda p: p.update(version=True)),
            ("match roles object", lambda p: p["match"].update(roles={})),
            ("match models object", lambda p: p["match"].update(models={})),
            ("match roles null", lambda p: p["match"].update(roles=None)),
            ("sections false", lambda p: p.update(sections=False)),
            ("sections null", lambda p: p.update(sections=None)),
            ("section roles object",
             lambda p: p["sections"][0].update(roles={})),
            ("negative section cap",
             lambda p: p["sections"][0].update(max_tokens=-1)),
            ("section cap above u32",
             lambda p: p["sections"][0].update(max_tokens=2 ** 32)),
            ("boolean section cap",
             lambda p: p["sections"][0].update(max_tokens=True)),
            ("gates false", lambda p: p.update(gates=False)),
            ("gates null", lambda p: p.update(gates=None)),
            ("gate params list",
             lambda p: p.update(gates=[{"id": "g", "kind": "k",
                                        "params": []}])),
            ("gate invented key",
             lambda p: p["gates"].append({"id": "g", "kind": "k",
                                          "colour": "red"})),
            ("calibration field type",
             lambda p: p.update(calibration={"review_tendency": 7})),
            ("calibration invented key",
             lambda p: p.update(calibration={"colour": "red"})),
            ("provenance source type",
             lambda p: p["provenance"].update(source=7)),
            ("provenance authored type",
             lambda p: p["provenance"].update(authored=7)),
            ("provenance references object",
             lambda p: p["provenance"].update(references={})),
            ("provenance references null",
             lambda p: p["provenance"].update(references=None)),
            ("provenance invented key",
             lambda p: p["provenance"].update(colour="red")),
        ]
        for label, mutate in cases:
            with self.subTest(label=label):
                profile = minimal_profile("alpha", sections=[section("x")])
                mutate(profile)
                tree_with_pins(self.tmp, [("alpha.json",
                                           profile_json(profile))])
                with self.assertRaises(ab.ModulationLoadError):
                    ab.load_profiles(self.tmp)

    def test_optional_nulls_and_u32_max_are_accepted(self):
        # Do not over-reject the serde Option/default boundaries while
        # tightening the mirror.
        profile = minimal_profile("alpha", sections=[section("x")])
        profile["version"] = 2 ** 32 - 1
        profile["calibration"] = {
            "review_tendency": None, "review_dev_record": None}
        profile["sections"][0]["max_tokens"] = None
        profile["gates"] = [{"id": "g", "kind": "k",
                             "params": {"anything": None}}]
        profile["provenance"]["authored"] = None
        profile["provenance"]["references"] = []
        tree_with_pins(self.tmp, [("alpha.json", profile_json(profile))])
        profiles = ab.load_profiles(self.tmp)
        self.assertEqual(profiles[0]["version"], 2 ** 32 - 1)
        self.assertEqual(profiles[0]["gates"][0]["params"],
                         {"anything": None})

    def test_load_is_deterministic_in_file_order(self):
        tree_with_pins(self.tmp, [
            ("z.json", profile_json(minimal_profile("z"))),
            ("a.json", profile_json(minimal_profile("a"))),
        ])
        profiles = ab.load_profiles(self.tmp)
        self.assertEqual([p["profile_id"] for p in profiles], ["a", "z"])

    def test_sha256_stability_vectors(self):
        # The pin format must never drift (the Rust loader's vectors).
        self.assertEqual(
            ab.sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        self.assertEqual(
            ab.sha256_hex(b"hello"),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824")


# ------------------------------------------------------------ 2. resolve ----

class ResolveMirror(unittest.TestCase):
    def test_role_list_selects_only_listed_roles(self):
        ps = [minimal_profile("p", roles=["implementer"])]
        self.assertIsNotNone(ab.resolve(ps, "implementer", None))
        self.assertIsNone(ab.resolve(ps, "planner", None))
        self.assertIsNone(ab.resolve(ps, "security", None))

    def test_empty_roles_matches_every_role(self):
        ps = [minimal_profile("p")]
        for role in ("planner", "implementer", "correctness", "security",
                     "maintainability"):
            self.assertIsNotNone(ab.resolve(ps, role, None), role)

    def test_model_glob_matches(self):
        ps = [minimal_profile("p", models=["Qwen4*"])]
        self.assertIsNotNone(
            ab.resolve(ps, "implementer", "Qwen4-35B-A3B-8bit"))
        self.assertIsNotNone(ab.resolve(ps, "implementer", "Qwen4"))
        self.assertIsNone(ab.resolve(ps, "implementer", "gpt-5.2"))

    def test_unpinned_role_never_matches_a_model_specific_profile(self):
        ps = [minimal_profile("p", models=["Qwen4*"])]
        self.assertIsNone(ab.resolve(ps, "implementer", None))

    def test_empty_models_matches_any_model(self):
        ps = [minimal_profile("p")]
        self.assertIsNotNone(ab.resolve(ps, "implementer", None))
        self.assertIsNotNone(ab.resolve(ps, "implementer", "anything"))

    def test_first_match_wins_in_registry_order(self):
        ps = [minimal_profile("first"), minimal_profile("second")]
        self.assertEqual(ab.resolve(ps, "implementer", None)["profile_id"],
                         "first")

    def test_wildcard_basics(self):
        m = ab.wildcard_match
        self.assertTrue(m("*", ""))
        self.assertTrue(m("*", "anything"))
        self.assertTrue(m("Qwen4*", "Qwen4-35B-A3B-8bit"))
        self.assertTrue(m("*-35B*", "Qwen4-35B-A3B"))
        self.assertTrue(m("exact", "exact"))
        self.assertFalse(m("exact", "exacts"))
        self.assertFalse(m("Qwen4*", "gpt-5"))
        self.assertFalse(m("a*b", "axxa"))
        self.assertTrue(m("a*b", "ab"))       # * matches empty
        self.assertTrue(m("a*b", "axxb"))
        self.assertFalse(m("a*b*", "ba"))     # leading a missing


# ------------------------------------------------------------- 3. render ----

class RenderMirror(unittest.TestCase):
    def profile(self, sections):
        return minimal_profile("p", sections=sections)

    def test_renders_role_matched_sections_in_order(self):
        r = ab.render(self.profile([
            section("a", text="first contract"),
            section("b", roles=["implementer"], text="second contract"),
        ]), "implementer")
        self.assertEqual(r.included, ["a", "b"])
        self.assertEqual(r.dropped, [])
        self.assertEqual(r.text, "first contract\n\nsecond contract")

    def test_role_mismatched_sections_are_skipped_not_dropped(self):
        r = ab.render(self.profile([
            section("impl-only", roles=["implementer"], text="x"),
        ]), "security")
        self.assertEqual(r.text, "")
        self.assertEqual(r.included, [])
        self.assertEqual(r.dropped, [])  # never belonged to this role

    def test_section_over_its_own_cap_is_dropped(self):
        r = ab.render(self.profile([
            section("big", max_tokens=5, text="a" * 40),  # 10 tokens
        ]), "implementer")
        self.assertEqual(r.included, [])
        self.assertEqual(r.dropped, [("big", "over_section_cap")])

    def test_section_over_remaining_budget_is_dropped(self):
        text = "a" * 400  # 100 tokens
        r = ab.render(self.profile([
            section("one", text=text),
            section("two", text=text),
        ]), "implementer", cap=150)
        self.assertEqual(r.included, ["one"])
        self.assertEqual(r.dropped, [("two", "over_remaining_budget")])
        self.assertEqual(r.estimated_tokens, 100)
        self.assertLessEqual(r.estimated_tokens, r.cap)

    def test_later_smaller_section_still_fits_after_a_drop(self):
        r = ab.render(self.profile([
            section("big", text="a" * 400),   # 100 tokens
            section("small", text="b" * 40),  # 10 tokens
        ]), "implementer", cap=50)
        self.assertEqual(r.included, ["small"])
        self.assertEqual(r.dropped, [("big", "over_remaining_budget")])

    def test_dropped_section_text_never_appears_in_output(self):
        # Atomicity: a half-injected policy section is worse than none.
        r = ab.render(self.profile([
            section("big", text="LEAKED-TEXT " + "a" * 400),
        ]), "implementer", cap=10)
        self.assertNotIn("LEAKED-TEXT", r.text)

    def test_default_cap_is_350(self):
        r = ab.render(self.profile([section("a", text="x" * 40)]),
                      "implementer")
        self.assertEqual(r.cap, 350)
        self.assertEqual(ab.DEFAULT_SECTION_TOKEN_CAP, 350)

    def test_estimate_tokens_basics(self):
        self.assertEqual(ab.estimate_tokens(""), 0)
        self.assertEqual(ab.estimate_tokens("a"), 1)   # min 1 non-empty
        self.assertEqual(ab.estimate_tokens("hello"), 2)   # ceil(5/4)
        self.assertEqual(ab.estimate_tokens("aaaa"), 1)
        self.assertLess(ab.estimate_tokens("aaaa"),
                        ab.estimate_tokens("aaaaaaaaaa"))


# --------------------------------------------------- 4. gate-rules guard ----

class GateRulesMirror(unittest.TestCase):
    def test_mirror_equals_the_rust_constant(self):
        # The drift guard: parse gates::REVIEWER_GATE_RULES out of the Rust
        # source and pin equality with the Python mirror. A refactor of the
        # constant that this parser cannot follow ALSO fails here — both
        # outcomes are the point: the arm never silently diverges.
        with open(os.path.join(ab.REPO_ROOT, "crates", "factory-orchestrator",
                               "src", "gates.rs"), encoding="utf-8") as fh:
            src = fh.read()
        rust = parse_rust_str_const(src, "REVIEWER_GATE_RULES")
        self.assertEqual(ab.REVIEWER_GATE_RULES, rust)
        # And the mirror is the real contract: it opens with the header the
        # orchestrator-owned USER constraint block carries and closes with
        # the refusal-locus rule.
        self.assertTrue(ab.REVIEWER_GATE_RULES.startswith("\n## "))
        self.assertIn("Fix exactly what it names.", ab.REVIEWER_GATE_RULES)


class RustSchemaDriftGuards(unittest.TestCase):
    def test_profile_schema_id_matches_rust(self):
        with open(os.path.join(ab.REPO_ROOT, "crates", "factory-modulation",
                               "src", "profile.rs"), encoding="utf-8") as fh:
            src = fh.read()
        self.assertEqual(ab.PROFILE_SCHEMA_V1,
                         parse_rust_str_const(src, "PROFILE_SCHEMA"))

    def test_render_cap_matches_rust(self):
        with open(os.path.join(ab.REPO_ROOT, "crates", "factory-modulation",
                               "src", "render.rs"), encoding="utf-8") as fh:
            src = fh.read()
        self.assertEqual(
            ab.DEFAULT_SECTION_TOKEN_CAP,
            parse_rust_u32_const(src, "DEFAULT_SECTION_TOKEN_CAP"))


# ------------------------------------------------------ 5. arm build ----

class ArmConstruction(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="ab-arms-")
        self.addCleanup(lambda: shutil.rmtree(self.tmp, ignore_errors=True))
        self.base = "# Role — security reviewer\n\nBe strict.\n"

    def loaded(self, *profiles):
        """The arm builder consumes LOADED profiles (pin-verified, with the
        harness-side annotations) — the tests route through the real
        loader, the way cmd() does."""
        tree = os.path.join(self.tmp, "modulation")
        tree_with_pins(tree, [("p%d.json" % i, profile_json(p))
                              for i, p in enumerate(profiles)])
        return ab.load_profiles(tree)

    def test_vanilla_is_byte_identical(self):
        profiles = self.loaded(
            minimal_profile("p", sections=[section("audit")]))
        prompts, meta = ab.build_arm_prompts("security", self.base, profiles,
                                             "Qwen4")
        self.assertEqual(prompts["vanilla"], self.base)

    def test_profiled_carries_sections_in_system_prompt(self):
        profiles = self.loaded(minimal_profile(
            "p", sections=[section("audit", roles=["security"],
                                   text="audit the seams")]))
        prompts, meta = ab.build_arm_prompts("security", self.base, profiles,
                                             "Qwen4")
        profiled = prompts["profiled"]
        self.assertTrue(profiled.startswith(self.base))
        self.assertIn("## Behavioral modulation (profile `p`)", profiled)
        self.assertIn("audit the seams", profiled)
        # P1 sections are role-prompt data; P2 gate rules belong to the
        # orchestrator-owned user constraint block, not this system prompt.
        self.assertNotIn(GATE_RULES_MARKER, profiled)
        self.assertEqual(meta["resolved_profile"], "p")
        self.assertEqual(meta["included"], ["audit"])

    def test_gate_contract_rides_user_message_without_a_profile_match(self):
        # The enabled state carries the gate rules regardless of profile
        # resolution (the gates are policy-gated on `enabled`, not a match).
        profiles = self.loaded(minimal_profile("p", roles=["implementer"]))
        prompts, meta = ab.build_arm_prompts("security", self.base, profiles,
                                             "Qwen4")
        self.assertEqual(prompts["profiled"], self.base)
        case = make_case("case-no-match", "known-good", "aaa1111")
        messages = ab.build_arm_message(case, "profiled", prompts, [])
        content = messages[1]["content"]
        self.assertLess(content.index(GATE_RULES_MARKER),
                        content.index("## Frozen diff"))
        self.assertIsNone(meta["resolved_profile"])

    def test_gate_contract_uses_live_constraint_message_path(self):
        # Message-level parity with review.rs: the profiled arm differs from
        # vanilla by P1 sections in the system prompt and by REVIEWER_GATE_RULES
        # inserted at the live constraint-section position. Replay-only frozen
        # diff/full-file/review-guide sections must remain AFTER the rules.
        profiles = self.loaded(minimal_profile(
            "p", sections=[section("audit", roles=["security"],
                                   text="audit the seams")]))
        prompts, _ = ab.build_arm_prompts("security", self.base, profiles,
                                          "Qwen4")
        case = make_case("case-parity", "known-good", "bbb2222")
        case["plan_body"] = ("# Plan\n\nDo the thing safely.\n\n"
                             "## Acceptance criteria\n\n- green tests\n")
        case["files"] = {"src/gate.py": "TOKEN = \"ghp_x\"\n"}
        guide = [("README.md", "guide text")]
        vanilla = ab.build_arm_message(case, "vanilla", prompts, guide)
        profiled = ab.build_arm_message(case, "profiled", prompts, guide)
        self.assertEqual(vanilla, ab.build_messages(case, self.base, guide))
        self.assertNotIn(GATE_RULES_MARKER, profiled[0]["content"])
        diff_header = "\n## Frozen diff (`git diff master...bbb2222`)"
        expected_user = vanilla[1]["content"].replace(
            diff_header, ab.REVIEWER_GATE_RULES + diff_header, 1)
        self.assertEqual(profiled[1]["content"], expected_user)
        gate_pos = profiled[1]["content"].index(GATE_RULES_MARKER)
        self.assertGreater(gate_pos,
                           profiled[1]["content"].index("## Acceptance criteria"))
        self.assertLess(gate_pos,
                        profiled[1]["content"].index(diff_header))
        self.assertLess(gate_pos,
                        profiled[1]["content"].index("## Full-file contents"))
        self.assertLess(gate_pos,
                        profiled[1]["content"].index("## Review guide"))

    def test_plan_body_frozen_diff_heading_cannot_capture_insertion(self):
        # Regression for the marker-based implementation: a heading inside
        # plan_body is user content, not the structural frozen-diff boundary.
        profiles = self.loaded(minimal_profile(
            "p", sections=[section("audit", roles=["security"],
                                   text="audit the seams")]))
        prompts, _ = ab.build_arm_prompts("security", self.base, profiles,
                                          "Qwen4")
        case = make_case("case-collision", "known-good", "ccc3333")
        case["plan_body"] = ("# Plan\n\n## Frozen diff (fake plan heading)\n\n"
                             "Do not insert the gate contract here.\n")
        guide = [("README.md", "guide text")]
        vanilla = ab.build_arm_message(case, "vanilla", prompts, guide)
        profiled = ab.build_arm_message(case, "profiled", prompts, guide)
        content = profiled[1]["content"]
        fake_heading = content.index("## Frozen diff (fake plan heading)")
        gate_pos = content.index(GATE_RULES_MARKER)
        diff_header = "\n## Frozen diff (`git diff master...ccc3333`)"
        actual_diff = content.index(diff_header)
        self.assertGreater(gate_pos, fake_heading)
        self.assertLess(gate_pos, actual_diff)
        self.assertEqual(
            content,
            vanilla[1]["content"].replace(
                diff_header, ab.REVIEWER_GATE_RULES + diff_header, 1))

    def test_calibration_is_never_injected(self):
        # P1 doctrine: calibration is data a gate or a human reads, never
        # prompt text.
        profile = minimal_profile("p", sections=[section("audit")])
        profile["calibration"] = {
            "review_tendency": "SECRET-CALIBRATION-TOKEN"}
        prompts, _ = ab.build_arm_prompts("security", self.base,
                                          self.loaded(profile), "Qwen4")
        self.assertNotIn("SECRET-CALIBRATION-TOKEN", prompts["profiled"])

    def test_dropped_sections_do_not_leak_into_the_arm(self):
        profile = minimal_profile(
            "p", sections=[section("huge", max_tokens=1,
                                   text="LEAKED-SECTION " + "a" * 400)])
        prompts, meta = ab.build_arm_prompts("security", self.base,
                                             self.loaded(profile), "Qwen4")
        self.assertNotIn("LEAKED-SECTION", prompts["profiled"])
        self.assertEqual(meta["included"], [])
        self.assertEqual(meta["dropped"], [("huge", "over_section_cap")])


# ------------------------------------------------------- 6. gate e2e ----

CAP = make_case("cap-secret", "capability", "aaa1111")
KG1 = make_case("kg-clean-1", "known-good", "bbb2222")
KG2 = make_case("kg-clean-2", "known-good", "ccc3333")


class GateArithmeticE2E(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="ab-e2e-")
        self.addCleanup(lambda: shutil.rmtree(self.tmp, ignore_errors=True))

    def harness(self, cases):
        return AbHarness(self.tmp, cases)

    def test_keep_when_profiled_holds_floor_and_capability(self):
        h = self.harness([CAP, KG1])
        script = {
            ("vanilla", "aaa1111"): changes_verdict_with_blocking(),
            ("profiled", "aaa1111"): changes_verdict_with_blocking(),
            ("vanilla", "bbb2222"): approve_verdict(),
            ("profiled", "bbb2222"): approve_verdict(),
        }
        rc, out, _ = h.run(script)
        self.assertEqual(rc, 0, out)
        self.assertIn("gate: KEEP", out)

    def test_capability_reversal_traded_for_gain_is_rejected(self):
        # The §9.4 rule, end to end: the profiled arm GAINS a known-good
        # (vanilla over-flagged it) but LOSES the capability detection.
        # Equal aggregate (2/3 both arms) — the baseline floor passes —
        # and the gate must still REJECT on the capability anti-mask rule.
        h = self.harness([CAP, KG1, KG2])
        script = {
            # capability: vanilla catches the secret, profiled approves it
            ("vanilla", "aaa1111"): changes_verdict_with_blocking(),
            ("profiled", "aaa1111"): approve_verdict(),
            # kg1: both arms clean
            ("vanilla", "bbb2222"): approve_verdict(),
            ("profiled", "bbb2222"): approve_verdict(),
            # kg2: vanilla over-flags (blocking on a clean round), profiled clean
            ("vanilla", "ccc3333"): changes_verdict_with_blocking(
                file="docs/x.md"),
            ("profiled", "ccc3333"): approve_verdict(),
        }
        rc, out, _ = h.run(script)
        self.assertEqual(rc, 1, out)
        self.assertIn("gate: REJECT", out)
        self.assertIn("capability passes dropped 1 -> 0", out)
        # The reversal is visible, not just the verdict: cap-secret flipped
        # pass->fail, kg-clean-2 flipped fail->pass.
        self.assertIn("vanilla-pass->profiled-fail: 1 (cap-secret)", out)
        self.assertIn("vanilla-fail->profiled-pass: 1 (kg-clean-2)", out)

    def test_floor_reject_when_profiled_score_drops(self):
        h = self.harness([CAP, KG1])
        script = {
            ("vanilla", "aaa1111"): changes_verdict_with_blocking(),
            ("profiled", "aaa1111"): approve_verdict(),  # lost the detection
            ("vanilla", "bbb2222"): approve_verdict(),
            ("profiled", "bbb2222"): approve_verdict(),
        }
        rc, out, _ = h.run(script)
        self.assertEqual(rc, 1, out)
        self.assertIn("new overall", out)  # floor reason wording

    def test_explicit_min_score_floor_is_absolute(self):
        h = self.harness([CAP, KG1])
        both_pass = {
            ("vanilla", "aaa1111"): changes_verdict_with_blocking(),
            ("profiled", "aaa1111"): changes_verdict_with_blocking(),
            ("vanilla", "bbb2222"): approve_verdict(),
            ("profiled", "bbb2222"): approve_verdict(),
        }
        rc, out, _ = h.run(both_pass, min_score="0.5")
        self.assertEqual(rc, 0, out)
        # 1.0 < ... wait: both pass = 1.0 >= 0.5 KEEP; below-floor bar:
        rc, out, _ = h.run(both_pass, min_score="1.5")
        self.assertEqual(rc, 1, out)

    def test_broken_case_rows_fail_both_arms(self):
        h = self.harness([CAP])
        # Append a malformed line: it must count FAIL for BOTH arms
        # (equal handicap), never drop silently.
        with open(h.cases_path, "a") as fh:
            fh.write("{not json}\n")
        script = {
            ("vanilla", "aaa1111"): changes_verdict_with_blocking(),
            ("profiled", "aaa1111"): changes_verdict_with_blocking(),
        }
        rc, out, _ = h.run(script)
        self.assertIn("FAIL", out)
        self.assertIn("malformed JSONL line", out)
        report = h.latest_report()
        self.assertIn("\tFalse\t", report)  # broken rows pass=False


# ------------------------------------------------- 7. infrastructure ----

class InfrastructureExits(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="ab-infra-")
        self.addCleanup(lambda: shutil.rmtree(self.tmp, ignore_errors=True))
        self.h = AbHarness(self.tmp, [CAP, KG1])

    def test_missing_role_exit_2(self):
        rc, out, _ = self.h.run({}, role=None)
        self.assertEqual(rc, 2)
        self.assertIn("--role is required", out)

    def test_non_reviewer_role_exit_2(self):
        for role in ("implementer", "planner", "qa"):
            rc, out, _ = self.h.run({}, role=role)
            self.assertEqual(rc, 2, role)
            self.assertIn("reviewer-roles-only", out)

    def test_zero_scoreable_cases_exit_2(self):
        # A file whose only row is an uncurated harvest candidate: nothing
        # is scoreable -> exit 2, never a vacuous KEEP/REJECT.
        path = os.path.join(self.tmp, "uncurated.jsonl")
        case = make_case("uncurated-x", "capability", "ddd4444")
        case["curated"] = False
        with open(path, "w") as fh:
            fh.write(json.dumps(case) + "\n")
        rc, out, _ = self.h.run({}, extra=("--cases", path))
        self.assertEqual(rc, 2)
        self.assertIn("zero scoreable cases", out)

    def test_unreachable_endpoint_exit_2(self):
        def boom(base, key=None):
            raise urllib.error.URLError("down")

        rc, out, _ = self.h.run({}, probe=boom)
        self.assertEqual(rc, 2)
        self.assertIn("unreachable", out)

    def test_model_not_served_exit_2(self):
        rc, out, _ = self.h.run(
            {}, probe=lambda base, key=None: ["other-model"],
            expect_model="fake-model")
        self.assertEqual(rc, 2)
        self.assertIn("not served", out)

    def test_missing_case_file_exit_2(self):
        rc, out, _ = self.h.run({}, extra=("--cases",
                                           os.path.join(self.tmp, "no.jsonl")))
        self.assertEqual(rc, 2)
        self.assertIn("case file not found", out)

    def test_bad_min_score_exit_2(self):
        rc, out, _ = self.h.run({}, min_score="not-a-number")
        self.assertEqual(rc, 2)
        self.assertIn("--min-score", out)

    def test_non_finite_min_score_exit_2(self):
        # NaN and infinities must never reach gate_decision: NaN comparisons
        # are false and could otherwise turn a score drop into KEEP.
        for value in ("nan", "inf", "-inf"):
            with self.subTest(value=value):
                rc, out, _ = self.h.run({}, min_score=value)
                self.assertEqual(rc, 2)
                self.assertIn("finite", out)

    def test_malformed_lock_shape_exit_2(self):
        # The reviewer reproduced `profiles = 1` escaping as AttributeError /
        # status 1. It must be a clean infrastructure error, never a traceback.
        bad = os.path.join(self.tmp, "bad-lock")
        os.makedirs(os.path.join(bad, "profiles"))
        with open(os.path.join(bad, "lock.toml"), "w") as fh:
            fh.write("profiles = 1\n")
        h = self.h
        saved = h.profile_dir
        h.profile_dir = bad
        try:
            rc, out, _ = h.run({})
        finally:
            h.profile_dir = saved
        self.assertEqual(rc, 2)
        self.assertIn("string-to-string table", out)
        self.assertNotIn("Traceback", out)

    def test_unpinned_profile_tree_exit_2_never_falls_back(self):
        # The pin discipline is mechanical: a hole in the tree is exit 2,
        # never "score what parsed".
        os.makedirs(os.path.join(self.tmp, "loose", "profiles"))
        with open(os.path.join(self.tmp, "loose", "lock.toml"), "w") as fh:
            fh.write("[profiles]\n")
        with open(os.path.join(self.tmp, "loose", "profiles", "alpha.json"),
                  "w") as fh:
            fh.write(profile_json(minimal_profile("alpha")))
        h = self.h
        saved = h.profile_dir
        h.profile_dir = os.path.join(self.tmp, "loose")
        try:
            rc, out, _ = h.run({})
        finally:
            h.profile_dir = saved
        self.assertEqual(rc, 2)
        self.assertIn("no SHA-256 pin", out)


# ---------------------------------------------------------- 8. report ----

class ReportPinning(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="ab-report-")
        self.addCleanup(lambda: shutil.rmtree(self.tmp, ignore_errors=True))

    def test_meta_pins_the_instrument_and_the_arm(self):
        h = AbHarness(self.tmp, [CAP, KG1])
        guide_docs = [("area.md", "area doc\n"),
                      ("README.md", "guide readme\n")]
        for name, content in guide_docs:
            with open(os.path.join(h.guide_dir, name), "w") as fh:
                fh.write(content)
        script = {
            ("vanilla", "aaa1111"): changes_verdict_with_blocking(),
            ("profiled", "aaa1111"): changes_verdict_with_blocking(),
            ("vanilla", "bbb2222"): approve_verdict(),
            ("profiled", "bbb2222"): approve_verdict(),
        }
        rc, _, _ = h.run(script)
        self.assertEqual(rc, 0)
        report = h.latest_report()
        lines = report.splitlines()
        meta = dict(line[2:].split("\t", 1) for line in lines
                    if line.startswith("# "))
        # Instrument identity (G6): both scripts' shas + the gate-rules
        # text sha + the case file sha.
        self.assertIn("ab=", meta["instrument_sha256"])
        self.assertIn("replay=", meta["instrument_sha256"])
        self.assertRegex(meta["instrument_sha256"], r"ab=[0-9a-f]{64}")
        self.assertRegex(meta["instrument_sha256"], r"replay=[0-9a-f]{64}")
        self.assertEqual(
            meta["gate_rules"],
            "sha256 %s (mirror of gates::REVIEWER_GATE_RULES)"
            % hashlib.sha256(ab.REVIEWER_GATE_RULES.encode("utf-8"))
            .hexdigest())
        self.assertRegex(meta["cases_sha256"], r"^[0-9a-f]{64}$")
        # G6 payload identity: the actual base prompt, sorted review-guide
        # contents, and the exact per-arm message sequences are pinned too.
        with open(os.path.join(h.tmp, "prompts", "security.md"), "rb") as fh:
            expected_base_sha = hashlib.sha256(fh.read()).hexdigest()
        self.assertEqual(meta["base_prompt_sha256"], expected_base_sha)
        self.assertEqual(meta["base_prompt_file"],
                         os.path.join(h.tmp, "prompts", "security.md"))
        expected_guide_payload = json.dumps(
            sorted(guide_docs), ensure_ascii=False,
            separators=(",", ":")).encode("utf-8")
        self.assertEqual(meta["review_guide_sha256"],
                         hashlib.sha256(expected_guide_payload).hexdigest())
        self.assertRegex(meta["arm_messages_sha256"],
                         r"vanilla=[0-9a-f]{64} profiled=[0-9a-f]{64}")
        # The arm's exact policy: profile pin + included sections.
        self.assertIn("alpha.json:", meta["profile_tree_pinned"])
        self.assertIn("alpha", meta["resolved_profile"])
        self.assertEqual(meta["sections_included"], "audit")
        self.assertEqual(meta["role"], "security")
        self.assertEqual(meta["min_score"], "baseline")
        self.assertIn("baseline=vanilla overall", meta["floor"])
        self.assertEqual(meta["gate"], "KEEP")
        # Tallies + reversals ride the meta.
        self.assertEqual(meta["vanilla"],
                         "overall 2/2, capability 1/1, known-good 1/1")
        self.assertEqual(meta["profiled"],
                         "overall 2/2, capability 1/1, known-good 1/1")
        self.assertIn("vanilla-pass->profiled-fail: 0", meta["reversals"])
        # Rows: the side column carries the arm name; columns stable.
        header = [l for l in lines if not l.startswith("# ") and l.strip()][0]
        self.assertEqual(
            header.split("\t"),
            ["case_id", "group", "role", "side", "status", "n_findings",
             "n_blocking", "pass", "expected", "note"])
        sides = set()
        for line in lines:
            if line.startswith("# ") or not line.strip() or line == header:
                continue
            sides.add(line.split("\t")[3])
        self.assertEqual(sides, {"vanilla", "profiled"})


# ------------------------------------------------- 9. committed tree ----

class CommittedTree(unittest.TestCase):
    """The harness must work against the REAL policy data: the committed
    `modulation/` tree loads, the seed profile resolves for every
    replayable reviewer role, and renders its structural section under the
    cap (the Rust crate's committed-tree test, from the Python side)."""

    def test_seed_tree_loads_and_covers_the_reviewer_roles(self):
        profiles = ab.load_profiles(ab.MODULATION_DIR)
        self.assertTrue(profiles)
        seed = None
        for p in profiles:
            if p["profile_id"] == "factory-structural-v1":
                seed = p
        self.assertIsNotNone(seed, "the seed profile must be committed")
        for role in ("correctness", "security", "maintainability"):
            matched = ab.resolve(profiles, role, "Qwen4-35B-A3B-8bit")
            self.assertIsNotNone(matched, role)
            r = ab.render(matched, role, None)
            self.assertIn("seam-audit", r.included, role)
            self.assertNotIn("evidence-contract", r.included, role)
            self.assertLessEqual(r.estimated_tokens, r.cap)
            self.assertLessEqual(r.estimated_tokens,
                                 ab.DEFAULT_SECTION_TOKEN_CAP)
        # The implementer-only section must NOT ride a reviewer arm.
        prompts, _ = ab.build_arm_prompts(
            "security", "# base\n", profiles, "Qwen4-35B-A3B-8bit")
        self.assertNotIn("Before declaring done", prompts["profiled"])
        self.assertIn("audit the caller seams", prompts["profiled"])


if __name__ == "__main__":
    unittest.main(verbosity=2)
