#!/usr/bin/env python3
"""Pinned behavior of the repeat-scored cases scan + compare mode
(scripts/run_eval.py) and the shared stats (scripts/eval_stats.py) — G7.

stdlib unittest only (NO pytest): run as `python3 scripts/test_run_eval.py`,
same shape as test_check_pr_policy.py. Hermetic — NO network: run_eval's
http_get_json / http_post_json / resolve_api_key are monkeypatched at module
level, and every cases/report file lives in a tempfile dir.

Module discovery: the scripts dir goes onto sys.path before exec'ing
run_eval via importlib (run_eval imports judge_openjev, which imports
eval_stats), so the suite verifies the same code the CLI runs — from the
checkout, not a copy.

Pinned invariants (the plan's acceptance criteria):
- `--repeats N` (default 3, accepted 1-10) posts N /systemone requests per
  case; an errored run stops that case's remaining repeats.
- Gate UNCHANGED: every run in band => PASS/exit 0; ANY out-of-band or
  errored run => FAIL/exit 1; SKIP/malformed/invalid-band and the /models
  exit-2 gate behave exactly as before.
- Case lines keep the `cases: PASS|FAIL|SKIP <id>` prefix and add
  scores/flip/stable; the closing summary adds stability + per-kind flips.
- The persisted report is schema 1 (runs with score/in_band/error,
  flip_rate, stable, summary incl. flip_rate_by_kind).
- compare: exact two-sided McNemar on discordant pairs; exit 2 on
  missing/malformed/schema-mismatched/duplicate-id reports; model/base_url
  mismatch warns but exits 0.
- eval_stats vectors: flip_rate and the hand-computed exact binomials.
"""

import contextlib
import importlib.util
import io
import json
import os
import sys
import tempfile
import unittest
import urllib.error

_HERE = os.path.dirname(os.path.abspath(__file__))
if _HERE not in sys.path:
    sys.path.insert(0, _HERE)

import eval_stats  # noqa: E402  (scripts dir on sys.path)


def _load_run_eval():
    path = os.path.join(_HERE, "run_eval.py")
    spec = importlib.util.spec_from_file_location("run_eval_under_test", path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


run_eval = _load_run_eval()


def reply(score):
    """One well-formed /systemone reply carrying a noul score."""
    return {"answers": {"probe": {"noul": score}}}


class FakeSystemone:
    """Queued /systemone replies: dicts are returned, exceptions raised."""

    def __init__(self, replies):
        self.replies = list(replies)
        self.calls = 0

    def __call__(self, url, payload, timeout, api_key=None):
        self.calls += 1
        item = self.replies.pop(0)
        if isinstance(item, BaseException):
            raise item
        return item


def case(cid, kind="VERIFY:FAIL", **extra):
    d = {"id": cid, "kind": kind, "title": "title " + cid,
         "verdictText": "verdict text " + cid}
    d.update(extra)
    return d


def write_cases(tmpdir, entries):
    """Write a cases JSONL: dicts are serialized, strings written raw
    (a raw string is how a malformed line is seeded)."""
    path = os.path.join(tmpdir, "cases.jsonl")
    with open(path, "w", encoding="utf-8") as fh:
        for entry in entries:
            fh.write((entry if isinstance(entry, str) else json.dumps(entry)) + "\n")
    return path


class RunCasesTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.report = os.path.join(self.tmp.name, "report", "cases-report-test.json")
        # hermetic: no key resolution, no network
        self._patch(run_eval, "resolve_api_key", lambda: "test-key")
        self._patch(run_eval, "http_get_json",
                    lambda url, timeout, api_key=None:
                        {"data": [{"id": run_eval.DEFAULT_MODEL}]})

    def _patch(self, mod, name, value):
        original = getattr(mod, name)
        setattr(mod, name, value)
        self.addCleanup(setattr, mod, name, original)

    def scan(self, cases_entries, replies, repeats=3):
        cases_path = write_cases(self.tmp.name, cases_entries)
        fake = FakeSystemone(replies)
        self._patch(run_eval, "http_post_json", fake)
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = run_eval.run_cases("http://fake/v1", cases_path, repeats,
                                      self.report)
        return code, out.getvalue(), err.getvalue(), fake

    def test_repeats_three_posts_and_stable_pass_line(self):
        code, out, _, fake = self.scan(
            [case("c1")], [reply(0.768), reply(0.770), reply(0.765)], repeats=3)
        self.assertEqual(code, 0)
        self.assertEqual(fake.calls, 3)
        line = next(l for l in out.splitlines() if l.startswith("cases: PASS"))
        self.assertTrue(line.startswith("cases: PASS c1 —"))
        self.assertIn("scores=0.7680,0.7700,0.7650", line)
        self.assertIn("flip=0.00 stable", line)
        self.assertNotIn("JUDGE DRIFT", line)

    def test_any_run_out_of_band_fails_case(self):
        code, out, _, fake = self.scan(
            [case("c1")], [reply(0.768), reply(0.71), reply(0.768)], repeats=3)
        self.assertEqual(code, 1)
        self.assertEqual(fake.calls, 3)
        line = next(l for l in out.splitlines() if l.startswith("cases: FAIL"))
        self.assertTrue(line.startswith("cases: FAIL c1 —"))
        self.assertIn("flip=0.33 UNSTABLE", line)
        self.assertIn("<- JUDGE DRIFT", line)

    def test_error_run_stops_remaining_repeats_and_fails(self):
        code, out, _, fake = self.scan(
            [case("c1")],
            [reply(0.768), urllib.error.URLError("dead endpoint"),
             reply(0.768), reply(0.768)],
            repeats=4)
        self.assertEqual(code, 1)
        # the error stopped this case's remaining repeats (no timeout burn)
        self.assertEqual(fake.calls, 2)
        line = next(l for l in out.splitlines() if l.startswith("cases: FAIL"))
        self.assertIn("scores=0.7680,ERR", line)
        # the agreeing in-band run is NOT a stability claim while a run errored
        self.assertIn("flip=0.00 UNSTABLE", line)
        with open(self.report, encoding="utf-8") as fh:
            report = json.load(fh)
        runs = report["cases"][0]["runs"]
        self.assertEqual(len(runs), 2)
        self.assertEqual(runs[0], {"score": 0.768, "in_band": True})
        self.assertIn("error", runs[1])
        self.assertFalse(report["cases"][0]["stable"])

    def test_skip_malformed_invalid_band_paths_unchanged(self):
        code, out, _, fake = self.scan(
            [case("ok"),
             {"id": "skip1", "kind": "MYSTERY", "title": "t", "verdictText": "v"},
             "{not json",
             case("badband", expected_band="ultra")],
            [reply(0.768), reply(0.768), reply(0.768)],
            repeats=1)
        self.assertEqual(code, 1)  # malformed + invalid band both FAIL
        lines = out.splitlines()
        self.assertTrue(any(l.startswith("cases: SKIP skip1 —") for l in lines))
        self.assertTrue(any(l.startswith("cases: FAIL ") and "malformed JSONL" in l
                            for l in lines))
        self.assertTrue(any(l.startswith("cases: FAIL badband —")
                            and "expected band" in l for l in lines))
        # only the scorable case posts, once
        self.assertEqual(fake.calls, 1)
        with open(self.report, encoding="utf-8") as fh:
            report = json.load(fh)
        self.assertEqual(report["summary"]["cases"], 4)
        self.assertEqual(report["summary"]["failed"], 2)
        self.assertEqual(report["summary"]["skipped"], 1)

    def test_models_gate_failure_exits_2_and_writes_no_report(self):
        def dead(url, timeout, api_key=None):
            raise urllib.error.URLError("connection refused")

        self._patch(run_eval, "http_get_json", dead)
        cases_path = write_cases(self.tmp.name, [case("c1")])
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = run_eval.run_cases("http://fake/v1", cases_path, 3, self.report)
        self.assertEqual(code, 2)
        self.assertIn("endpoint unreachable", out.getvalue())
        self.assertFalse(os.path.exists(self.report))

    def test_report_schema_and_summary(self):
        code, _, _, _ = self.scan(
            [case("c1", kind="VERIFY:FAIL"), case("c2", kind="QA:FAIL")],
            [reply(0.768), reply(0.768), reply(0.768),   # c1 stable pass
             reply(0.907), reply(0.71), reply(0.907)],   # c2 flips, FAIL
            repeats=3)
        self.assertEqual(code, 1)
        with open(self.report, encoding="utf-8") as fh:
            report = json.load(fh)
        self.assertEqual(report["schema"], 1)
        self.assertEqual(report["model"], run_eval.DEFAULT_MODEL)
        self.assertEqual(report["base_url"], "http://fake/v1")
        self.assertEqual(report["repeats"], 3)
        self.assertIn("cases.jsonl", report["cases_path"])
        c1, c2 = report["cases"]
        self.assertEqual(c1["status"], "pass")
        self.assertEqual(len(c1["runs"]), 3)
        self.assertEqual(c1["runs"][0], {"score": 0.768, "in_band": True})
        self.assertEqual(c1["flip_rate"], 0.0)
        self.assertTrue(c1["stable"])
        self.assertEqual(c2["status"], "fail")
        self.assertAlmostEqual(c2["flip_rate"], 1.0 / 3.0)
        self.assertFalse(c2["stable"])
        summary = report["summary"]
        self.assertEqual(summary["cases"], 2)
        self.assertEqual(summary["failed"], 1)
        self.assertEqual(summary["skipped"], 0)
        self.assertEqual(summary["stable"], 1)
        self.assertAlmostEqual(summary["mean_flip_rate"], 1.0 / 6.0)
        self.assertAlmostEqual(summary["flip_rate_by_kind"]["QA:FAIL"], 1.0 / 3.0)
        self.assertEqual(summary["flip_rate_by_kind"]["VERIFY:FAIL"], 0.0)

    def test_closing_summary_reports_stability_and_per_kind_flip(self):
        code, out, _, _ = self.scan(
            [case("c1", kind="VERIFY:FAIL")], [reply(0.768)] * 3, repeats=3)
        self.assertEqual(code, 0)
        self.assertIn("cases: 0 failure(s)", out)
        self.assertIn("cases: stability: 1/1 stable; mean flip 0.00; "
                      "per-kind flip: VERIFY:FAIL=0.00", out)

    def test_main_threads_repeats_and_report_path(self):
        cases_path = write_cases(self.tmp.name, [case("c1")])
        report = os.path.join(self.tmp.name, "main-report.json")
        self._patch(run_eval, "cases_report_path", lambda stamp: report)
        fake = FakeSystemone([reply(0.768), reply(0.768), reply(0.768)])
        self._patch(run_eval, "http_post_json", fake)
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = run_eval.main(["cases", "--cases", cases_path,
                                  "--repeats", "3"])
        self.assertEqual(code, 0)
        self.assertEqual(fake.calls, 3)
        self.assertTrue(os.path.exists(report))


class RepeatCountTest(unittest.TestCase):
    def test_accepts_one_through_ten(self):
        for value in range(1, 11):
            self.assertEqual(eval_stats.repeat_count(str(value)), value)

    def test_rejects_out_of_range_and_garbage(self):
        import argparse
        for bad in ("0", "11", "-1", "abc", ""):
            with self.assertRaises(argparse.ArgumentTypeError):
                eval_stats.repeat_count(bad)


class EvalStatsTest(unittest.TestCase):
    def test_flip_rate_vectors(self):
        # all runs agree (any value) => 0.0 = stable (pass^k)
        self.assertEqual(eval_stats.flip_rate(["a", "a", "a"]), 0.0)
        self.assertEqual(eval_stats.flip_rate([True, True, True]), 0.0)
        # 2-of-3 agreement => 1/3; 1-of-2 => 1/2
        self.assertAlmostEqual(eval_stats.flip_rate([True, True, False]), 1.0 / 3.0)
        self.assertEqual(eval_stats.flip_rate([True, False]), 0.5)
        # all-disagree over 3 categories => minority fraction
        self.assertAlmostEqual(eval_stats.flip_rate([1, 2, 3]), 2.0 / 3.0)
        self.assertIsNone(eval_stats.flip_rate([]))

    def test_mcnemar_exact_matches_hand_computed_binomials(self):
        # X ~ Binomial(b+c, 0.5); p = 2 * P(X >= max(b,c)), capped at 1.0.
        self.assertEqual(eval_stats.mcnemar_exact(0, 0), 1.0)
        self.assertEqual(eval_stats.mcnemar_exact(3, 0), 0.25)      # 2*C(3,3)/2^3
        self.assertEqual(eval_stats.mcnemar_exact(2, 0), 0.5)       # 2*C(2,2)/2^2
        self.assertEqual(eval_stats.mcnemar_exact(6, 0), 0.03125)   # 2*C(6,6)/2^6
        self.assertEqual(eval_stats.mcnemar_exact(6, 1), 0.125)     # 2*(C(7,6)+C(7,7))/2^7
        # Symmetric discordance is no evidence of change: the tail is a SUM
        # (2*11/16 = 1.375 for b=c=2), capped at 1.0 — NOT the single term
        # 2*C(4,2)/2^4 = 0.75. (The plan's 0.75 pin for (2,2) dropped the
        # X=3,4 tail terms; the capped tail is the exact value.)
        self.assertEqual(eval_stats.mcnemar_exact(2, 2), 1.0)
        self.assertEqual(eval_stats.mcnemar_exact(1, 1), 1.0)


class CompareTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)

    @staticmethod
    def case(cid, status):
        return {"id": cid, "kind": "VERIFY:FAIL", "band": "high",
                "status": status, "runs": [], "flip_rate": None, "stable": False}

    def write_report(self, name, cases, model="m", base_url="http://fake/v1",
                     schema=1):
        path = os.path.join(self.tmp.name, name)
        with open(path, "w", encoding="utf-8") as fh:
            json.dump({"schema": schema, "model": model, "base_url": base_url,
                       "cases": cases}, fh)
        return path

    def compare(self, before, after):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = run_eval.run_compare(before, after)
        return code, out.getvalue(), err.getvalue()

    def test_mcnemar_b2_c0_p050(self):
        before = self.write_report("before.json", [
            self.case("a", "fail"), self.case("b", "fail"), self.case("c", "pass")])
        after = self.write_report("after.json", [
            self.case("a", "pass"), self.case("b", "pass"), self.case("c", "pass")])
        code, out, _ = self.compare(before, after)
        self.assertEqual(code, 0)
        self.assertIn("a fail->pass (improved)", out)
        self.assertIn("b fail->pass (improved)", out)
        self.assertIn("b=2 (fail->pass) c=0 (pass->fail)", out)
        self.assertIn("p=0.5", out)
        self.assertIn("no significant change", out)
        self.assertIn("BEFORE 1/3, AFTER 3/3", out)

    def test_mcnemar_b6_c0_significant_improvement(self):
        before = self.write_report("before.json",
                                   [self.case("c%d" % i, "fail") for i in range(6)])
        after = self.write_report("after.json",
                                  [self.case("c%d" % i, "pass") for i in range(6)])
        code, out, _ = self.compare(before, after)
        self.assertEqual(code, 0)
        self.assertIn("p=0.03125", out)
        self.assertIn("significant change (improved)", out)

    def test_mcnemar_six_regressions_significant(self):
        before = self.write_report("before.json",
                                   [self.case("c%d" % i, "pass") for i in range(6)])
        after = self.write_report("after.json",
                                  [self.case("c%d" % i, "fail") for i in range(6)])
        code, out, _ = self.compare(before, after)
        self.assertEqual(code, 0)
        self.assertIn("p=0.03125", out)
        self.assertIn("significant change (regressed)", out)

    def test_unpaired_and_skip_excluded(self):
        before = self.write_report("before.json", [
            self.case("r", "pass"), self.case("s", "skip"),
            self.case("only-before", "pass")])
        after = self.write_report("after.json", [
            self.case("r", "fail"), self.case("s", "skip"),
            self.case("only-after", "fail")])
        code, out, _ = self.compare(before, after)
        self.assertEqual(code, 0)
        self.assertIn("r pass->fail (regressed)", out)
        self.assertIn("unpaired s (BEFORE=skip, AFTER=skip)", out)
        self.assertIn("unpaired only-before (BEFORE=pass, AFTER=missing)", out)
        self.assertIn("unpaired only-after (BEFORE=missing, AFTER=fail)", out)
        self.assertIn("b=0 (fail->pass) c=1 (pass->fail)", out)
        # one discordant pair is no evidence: p = 2 * P(X >= 1) = 1.0
        self.assertIn("p=1", out)
        self.assertIn("no significant change", out)
        self.assertIn("BEFORE 1/1, AFTER 0/1", out)

    def test_missing_malformed_schema_and_duplicate_ids_exit_2(self):
        good = self.write_report("good.json", [self.case("a", "pass")])
        code, _, err = self.compare(os.path.join(self.tmp.name, "nope.json"), good)
        self.assertEqual(code, 2)
        self.assertIn("cannot read", err)

        bad_json = os.path.join(self.tmp.name, "bad.json")
        with open(bad_json, "w", encoding="utf-8") as fh:
            fh.write("{not json")
        code, _, err = self.compare(bad_json, good)
        self.assertEqual(code, 2)
        self.assertIn("not valid JSON", err)

        wrong_schema = self.write_report("wrong.json", [self.case("a", "pass")],
                                         schema=2)
        code, _, err = self.compare(wrong_schema, good)
        self.assertEqual(code, 2)
        self.assertIn("schema-1", err)

        dupes = self.write_report("dupes.json",
                                  [self.case("a", "pass"), self.case("a", "fail")])
        code, _, err = self.compare(dupes, good)
        self.assertEqual(code, 2)
        self.assertIn("duplicate case id", err)

    def test_model_and_base_url_mismatch_warn_but_exit_0(self):
        before = self.write_report("before.json", [self.case("a", "pass")],
                                   model="old", base_url="http://a/v1")
        after = self.write_report("after.json", [self.case("a", "pass")],
                                  model="new", base_url="http://b/v1")
        code, out, err = self.compare(before, after)
        self.assertEqual(code, 0)
        self.assertIn("cross-model comparison is not provable", err)
        self.assertIn("cross-base_url comparison is not provable", err)
        self.assertIn("McNemar", out)

    def test_main_dispatches_compare(self):
        before = self.write_report("before.json", [self.case("a", "fail")])
        after = self.write_report("after.json", [self.case("a", "pass")])
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = run_eval.main(["compare", before, after])
        self.assertEqual(code, 0)
        self.assertIn("a fail->pass (improved)", out.getvalue())


class ArgValidationTest(unittest.TestCase):
    def _exit_code(self, argv):
        with contextlib.redirect_stderr(io.StringIO()), \
                contextlib.redirect_stdout(io.StringIO()):
            try:
                run_eval.main(argv)
            except SystemExit as exit_:
                return exit_.code
        return None  # main returned without exiting

    def test_repeats_out_of_range_exits_2(self):
        for bad in ("0", "11", "abc"):
            self.assertEqual(self._exit_code(["cases", "--repeats", bad]), 2, bad)

    def test_compare_needs_exactly_two_files(self):
        self.assertEqual(self._exit_code(["compare"]), 2)
        self.assertEqual(self._exit_code(["compare", "one.json"]), 2)
        self.assertEqual(self._exit_code(
            ["compare", "a.json", "b.json", "c.json"]), 2)

    def test_other_modes_take_no_files(self):
        self.assertEqual(self._exit_code(["cases", "stray.json"]), 2)


if __name__ == "__main__":
    unittest.main(verbosity=2)