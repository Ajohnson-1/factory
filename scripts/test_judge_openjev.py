#!/usr/bin/env python3
"""Pinned behavior of the repeat-scored dataset judge (scripts/judge_openjev.py) — G7.

stdlib unittest only (NO pytest): run as `python3 scripts/test_judge_openjev.py`,
same shape as test_check_pr_policy.py. Hermetic — NO network: evaluate_record /
http_get_json / resolve_api_key are monkeypatched at module level, and EVAL_DIR
is redirected into a tempfile dir so the TSV + JSON sidecar never touch the
repo tree.

Module discovery: the scripts dir goes onto sys.path before exec'ing
judge_openjev via importlib (it imports eval_stats), so the suite verifies the
same code the CLI runs — from the checkout, not a copy.

Pinned invariants (the plan's acceptance criteria):
- `--repeats N` (default 3, accepted 1-10) runs N evaluate_record calls per
  record; the loop continues on failure (today's fail-soft).
- TSV: exactly one row per record; the fixed 9 columns keep position and
  meaning (FIRST successful run's values); all-failed keeps the blank row +
  `[judge request failed]` rationale note; the stability block
  (repeats, verdict_flips, quality_span, plan_accuracy_span,
  regression_risk_span) is appended last, after any post-hoc rank_score.
- verdict_flips: flip rate over successful runs' verdicts; a blank/malformed
  verdict counts as its own category; zero successful runs => blank.
- Sidecar eval/judge-report-<stamp>.json: schema 1, per-run detail +
  flips/stable; same stamp as the TSV.
- stderr summary: `N task(s) -> report; K verdict-unstable, mean flip X.XX;
  F failed run(s)`.
- --post-hoc rank_score values unchanged under repeats.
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


def _load_judge():
    path = os.path.join(_HERE, "judge_openjev.py")
    spec = importlib.util.spec_from_file_location("judge_under_test", path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


judge = _load_judge()


def score(quality="5", plan="7.5", risk="2.5", verdict="good"):
    """One parsed-answer dict in parse_answers' shape (string values)."""
    return {"quality": quality, "plan_accuracy": plan, "regression_risk": risk,
            "verdict": verdict, "rationale": "openjev: fixture"}


class FakeEvaluate:
    """Queued evaluate_record results: dicts are returned, exceptions raised."""

    def __init__(self, replies):
        self.replies = list(replies)
        self.calls = 0

    def __call__(self, base_url, model, api_key, digest):
        self.calls += 1
        item = self.replies.pop(0)
        if isinstance(item, BaseException):
            raise item
        return item


class JudgeRepeatsTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        # hermetic: no key resolution, no network, reports into the tmp dir
        self._patch(judge, "resolve_api_key", lambda: "test-key")
        models = {judge.DEFAULT_MODEL,
                  os.environ.get("OPENJEV_MODEL", judge.DEFAULT_MODEL)}
        self._patch(judge, "http_get_json",
                    lambda url, timeout, api_key=None:
                        {"data": [{"id": m} for m in sorted(models)]})
        self._patch(judge, "EVAL_DIR", self.tmp.name)
        self.dataset = os.path.join(self.tmp.name, "dataset.jsonl")

    def _patch(self, mod, name, value):
        original = getattr(mod, name)
        setattr(mod, name, value)
        self.addCleanup(setattr, mod, name, original)

    def write_dataset(self, *records):
        with open(self.dataset, "w", encoding="utf-8") as fh:
            for record in records:
                fh.write(json.dumps(record) + "\n")
        return self.dataset

    def run_judge(self, replies, extra=()):
        fake = FakeEvaluate(replies)
        self._patch(judge, "evaluate_record", fake)
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = judge.main([self.dataset, *extra])
        return code, out.getvalue(), err.getvalue(), fake

    def _report_file(self, suffix):
        paths = [os.path.join(self.tmp.name, name) for name in os.listdir(self.tmp.name)
                 if name.startswith("judge-report-") and name.endswith(suffix)]
        self.assertEqual(len(paths), 1, paths)
        return paths[0]

    def tsv_lines(self):
        with open(self._report_file(".tsv"), encoding="utf-8") as fh:
            return fh.read().splitlines()

    def sidecar(self):
        with open(self._report_file(".json"), encoding="utf-8") as fh:
            return json.load(fh)

    @staticmethod
    def row_dict(header, row_line):
        return dict(zip(header, row_line.split("\t")))

    def test_stable_verdicts_flip_zero_and_sidecar(self):
        self.write_dataset({"task_id": "t1", "repo": "factory", "tier": "2",
                            "state": "done"})
        code, out, err, fake = self.run_judge([score(), score(), score()])
        self.assertEqual(code, 0)
        self.assertEqual(fake.calls, 3)  # --repeats default is 3
        lines = out.splitlines()
        header = lines[0].split("\t")
        self.assertEqual(header, judge.TSV_COLUMNS + judge.STABILITY_COLUMNS)
        row = self.row_dict(header, lines[1])
        self.assertEqual(row["repeats"], "3")
        self.assertEqual(row["verdict_flips"], "0.00")
        self.assertEqual(row["quality_span"], "0")
        self.assertEqual(row["plan_accuracy_span"], "0")
        self.assertEqual(row["regression_risk_span"], "0")
        self.assertIn("1 task(s)", err)
        self.assertIn("0 verdict-unstable", err)
        self.assertIn("mean flip 0.00", err)
        self.assertIn("0 failed run(s)", err)
        sidecar = self.sidecar()
        self.assertEqual(sidecar["schema"], 1)
        self.assertEqual(sidecar["repeats"], 3)
        record = sidecar["records"][0]
        self.assertEqual(len(record["runs"]), 3)
        self.assertEqual(record["runs"][0]["score"]["verdict"], "good")
        self.assertEqual(record["verdict_flips"], 0.0)
        self.assertTrue(record["stable"])

    def test_flipping_verdicts_counted_unstable(self):
        self.write_dataset({"task_id": "t1", "repo": "r", "tier": "1",
                            "state": "done"})
        code, out, err, _ = self.run_judge(
            [score(verdict="good"), score(verdict="borderline"),
             score(verdict="good")])
        self.assertEqual(code, 0)
        header = out.splitlines()[0].split("\t")
        row = self.row_dict(header, out.splitlines()[1])
        # good/borderline/good: 1 - 2/3
        self.assertEqual(row["verdict_flips"], "0.33")
        self.assertIn("1 verdict-unstable", err)
        self.assertIn("mean flip 0.33", err)
        record = self.sidecar()["records"][0]
        self.assertAlmostEqual(record["verdict_flips"], 1.0 / 3.0)
        self.assertFalse(record["stable"])

    def test_blank_verdict_counts_as_its_own_category(self):
        self.write_dataset({"task_id": "t1", "repo": "r", "tier": "1",
                            "state": "done"})
        code, out, _, _ = self.run_judge(
            [score(verdict="good"), score(verdict=""), score(verdict="good")])
        header = out.splitlines()[0].split("\t")
        row = self.row_dict(header, out.splitlines()[1])
        # instability, not silence: the blank verdict is its own category
        self.assertEqual(row["verdict_flips"], "0.33")

    def test_row_takes_first_successful_run(self):
        self.write_dataset({"task_id": "t1", "repo": "r", "tier": "1",
                            "state": "done"})
        replies = [urllib.error.URLError("dead"),
                   score(quality="8", verdict="bad"),
                   score(quality="2", verdict="good")]
        code, out, err, fake = self.run_judge(replies)
        self.assertEqual(code, 0)
        self.assertEqual(fake.calls, 3)  # fail-soft: the loop continues
        header = out.splitlines()[0].split("\t")
        row = self.row_dict(header, out.splitlines()[1])
        self.assertEqual(row["quality"], "8")  # FIRST success, not the last
        self.assertEqual(row["verdict"], "bad")
        # flips over the two successful verdicts only: bad vs good -> 0.5
        self.assertEqual(row["verdict_flips"], "0.50")
        self.assertEqual(row["quality_span"], "6")
        self.assertIn("1 failed run(s)", err)
        runs = self.sidecar()["records"][0]["runs"]
        self.assertIn("error", runs[0])
        self.assertEqual(runs[1]["score"]["verdict"], "bad")

    def test_all_runs_failed_keeps_blank_row_and_note(self):
        self.write_dataset({"task_id": "t1", "repo": "r", "tier": "1",
                            "state": "done"})
        code, out, err, fake = self.run_judge(
            [urllib.error.URLError("boom"), ValueError("malformed"),
             urllib.error.URLError("dead")])
        self.assertEqual(code, 0)  # fail-soft: the judge never gates
        self.assertEqual(fake.calls, 3)  # every repeat attempted, loop continued
        header = out.splitlines()[0].split("\t")
        row = self.row_dict(header, out.splitlines()[1])
        self.assertEqual(row["quality"], "")
        self.assertEqual(row["plan_accuracy"], "")
        self.assertEqual(row["regression_risk"], "")
        self.assertEqual(row["verdict"], "")
        self.assertIn("[judge request failed: <urlopen error boom>]", row["rationale"])
        self.assertEqual(row["verdict_flips"], "")
        self.assertEqual(row["quality_span"], "")
        self.assertIn("3 failed run(s)", err)
        record = self.sidecar()["records"][0]
        self.assertFalse(record["stable"])
        self.assertIsNone(record["verdict_flips"])

    def test_one_row_per_record(self):
        self.write_dataset({"task_id": "t1", "repo": "r", "tier": "1",
                            "state": "done"},
                           {"task_id": "t2", "repo": "r", "tier": "1",
                            "state": "done"})
        code, out, _, fake = self.run_judge([score()] * 6)
        self.assertEqual(fake.calls, 6)  # 2 records x 3 repeats
        lines = out.splitlines()
        self.assertEqual(len(lines), 3)  # header + one row per record
        self.assertEqual([line.split("\t")[0] for line in lines[1:]],
                         ["t1", "t2"])
        # the TSV file mirrors stdout exactly
        self.assertEqual(self.tsv_lines(), lines)

    def test_post_hoc_header_and_rank_score_unchanged_under_repeats(self):
        self.write_dataset({"task_id": "t1", "repo": "r", "tier": "1",
                            "state": "done"})
        code, out, _, _ = self.run_judge([score(), score(), score()],
                                         extra=["--post-hoc", "--repeats", "3"])
        header = out.splitlines()[0].split("\t")
        self.assertEqual(header,
                         judge.TSV_COLUMNS + ["rank_score"] + judge.STABILITY_COLUMNS)
        row = self.row_dict(header, out.splitlines()[1])
        # equal weights over quality=5, plan=7.5, risk=2.5 -> 5
        self.assertEqual(row["rank_score"], "5")
        # rank_score behavior unchanged under repeats: one run scores the same
        _, out1, _, _ = self.run_judge([score()],
                                       extra=["--post-hoc", "--repeats", "1"])
        row1 = self.row_dict(header, out1.splitlines()[1])
        self.assertEqual(row1["rank_score"], "5")

    def test_sidecar_provenance(self):
        self.write_dataset({"task_id": "t1", "repo": "r", "tier": "1",
                            "state": "done"})
        self.run_judge([score(), score()], extra=["--repeats", "2"])
        sidecar = self.sidecar()
        self.assertEqual(
            sidecar["model"],
            os.environ.get("OPENJEV_MODEL", judge.DEFAULT_MODEL))
        self.assertEqual(sidecar["base_url"],
                         os.environ.get("OPENJEV_BASE_URL") or judge.DEFAULT_BASE_URL)
        self.assertEqual(sidecar["repeats"], 2)
        self.assertEqual(sidecar["dataset"], self.dataset)

    def test_sidecar_shares_the_tsv_stamp(self):
        self.write_dataset({"task_id": "t1", "repo": "r", "tier": "1",
                            "state": "done"})
        self.run_judge([score()] * 3)
        tsv = self._report_file(".tsv")
        sidecar_path = self._report_file(".json")
        self.assertEqual(os.path.basename(tsv).replace(".tsv", ".json"),
                         os.path.basename(sidecar_path))


class JudgeArgValidationTest(unittest.TestCase):
    def test_repeats_validation_exits_2(self):
        for bad in ("0", "11", "abc"):
            with self.assertRaises(SystemExit) as ctx:
                with contextlib.redirect_stderr(io.StringIO()):
                    judge.main(["dataset.jsonl", "--repeats", bad])
            self.assertEqual(ctx.exception.code, 2, bad)

    def test_repeats_one_is_accepted_by_the_parser(self):
        # validator boundary: 1 passes repeat_count (the scan then fails at
        # the reachability gate — no network in this test env, exit 2 either
        # way; what is pinned here is that parsing got PAST --repeats).
        import eval_stats
        self.assertEqual(eval_stats.repeat_count("1"), 1)


if __name__ == "__main__":
    unittest.main(verbosity=2)