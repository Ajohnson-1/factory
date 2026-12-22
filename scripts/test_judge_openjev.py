#!/usr/bin/env python3
"""Pinned behavior of the OpenJev judge's confidence routing (gap G10).

stdlib unittest only (NO pytest): run with plain `python3
scripts/test_judge_openjev.py`, following scripts/test_check_pr_policy.py
conventions (importlib module load, no package context).

OFFLINE only: the judge's three seams — http_get_json, http_post_json,
resolve_api_key — are stubbed, so the suite never touches the network or the
LAN model server. End-to-end cases drive main() against a 3-record JSONL
fixture in a temp dir with report_dir (the documented test seam) pointed at
that same temp dir.

Pinned surface:
- parse_answers keeps the four per-answer confidences (the verdict answer's
  included, not just the score fields') and their minimum as min_conf;
  missing/NaN/non-numeric confidence degrades to None (never 0); out-of-range
  clamps via answer_confidence; the rationale format is unchanged; the
  fail-soft note path is unchanged.
- flag_state: 'yes' iff min_conf < tau (strict), 'no' when >= tau, '?' when
  no confidence is available.
- record_outcome_label: outcome_regressions -> 'regressed' (any state);
  empty + Merged -> 'clean'; else 'unlabeled'.
- the report TSV carries min_conf/flagged columns and ends with the
  '#'-prefixed spot-check section (flag summary + precision line, or
  'not measurable' when no flagged record carries a label); stdout stays
  pure TSV; grep -v '^#' recovers strict TSV.
- --confidence-threshold validates to [0, 1]; values outside exit 2.
- never-gate invariants: exit codes and the reachability gate unchanged; a
  single failed /systemone call stays fail-soft (blank row, flagged '?',
  run continues, exit 0); --post-hoc still appends rank_score last.
"""

import contextlib
import csv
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
            "verdict": verdict, "rationale": "openjev: fixture",
            "confidences": {}, "min_conf": None}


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
        # The report file's TSV rows mirror stdout exactly; master's G10
        # spot-check section (a blank line then '#' lines) is appended after,
        # so stdout stays pure TSV (`grep -v '^#'` recovers the rows).
        tsv = self.tsv_lines()
        self.assertEqual(tsv[:len(lines)], lines)
        for extra in tsv[len(lines):]:
            self.assertTrue(extra == "" or extra.startswith("#"),
                            "non-TSV line in report: %r" % extra)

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
RECORD = {
    "task_id": "g1-fixture",
    "repo": "fixture/repo",
    "prompt": "Do the thing and prove it works.",
    "tier": "tier3",
    "state": "Merged",
    "events": [
        {"seq": 1, "event": {"type": "scope_drift_detected", "detail": "G1-LEAK-MARKER drift"}},
        {"seq": 2, "event": {"type": "task_escalated", "detail": "G1-LEAK-MARKER escalation"}},
    ],
    "plan_versions": [{"version": 1}],
    "runs": [{"run_id": "r1"}],
    "findings": [{"finding": {"severity": "major"}}],
    "verdicts": [{"reviewer": "r", "approved": True}],
    "escalations": [{"reason": "budget_cap"}],
    "outcome_regressions": [
        {"summary": "G1-LEAK-MARKER: shipped behavior regressed X", "severity": "major"},
    ],
}

EVIDENCE_KEYS = (
    "task_id", "repo", "prompt", "tier",
    "scope_drift_event_count", "escalation_event_count",
    "escalation_count", "findings_by_severity", "verdicts_summary",
    "plan_version_count", "run_count",
)


class DigestLabelLeakage(unittest.TestCase):
    def test_digest_carries_no_label_fields(self):
        digest = judge.build_digest(RECORD)
        self.assertNotIn("outcome_regressions", digest)
        self.assertNotIn("final_state", digest)
        for key in EVIDENCE_KEYS:
            self.assertIn(key, digest)
        # The digest still does its job: counts derive from events[].
        self.assertEqual(digest["scope_drift_event_count"], 1)
        self.assertEqual(digest["escalation_event_count"], 1)
        self.assertEqual(digest["escalation_count"], 1)
        self.assertEqual(digest["findings_by_severity"], {"major": 1})
        self.assertEqual(digest["verdicts_summary"], {"approved": 1})
        self.assertEqual(digest["plan_version_count"], 1)
        self.assertEqual(digest["run_count"], 1)


class PayloadLabelLeakage(unittest.TestCase):
    def test_judge_payload_has_no_label_signals(self):
        payload = judge.build_payload("m", judge.build_digest(RECORD))
        blob = json.dumps(payload)
        low = blob.lower()
        self.assertNotIn("outcome_regressions", blob)
        self.assertNotIn("final_state", blob)
        self.assertNotIn("G1-LEAK-MARKER", blob)
        self.assertNotIn("Merged", blob)  # the record's state value
        self.assertNotIn("ground-truth", low)
        self.assertNotIn("ground truth", low)

    def test_digest_never_sees_weights(self):
        # Post-hoc contract (M3 §3): weights/rank_score are applied after
        # runs, never inside them — the wire payload carries neither.
        payload = judge.build_payload("m", judge.build_digest(RECORD))
        low = json.dumps(payload).lower()
        for token in ("weights", "post_hoc", "rank_score"):
            self.assertNotIn(token, low)


class QuestionInstrumentShape(unittest.TestCase):
    def test_regression_risk_instruction_has_no_ground_truth_wording(self):
        question = judge.QUESTIONS["regression_risk"]
        instructions = question["instructions"].lower()
        self.assertNotIn("outcome_regressions", instructions)
        self.assertNotIn("ground-truth", instructions)
        self.assertNotIn("ground truth", instructions)
        self.assertEqual(question["type"], "score")
        self.assertIs(question["criteria"], judge.RISK_CRITERIA)
        # Instrument shape pin: four questions, fixed types and criteria sizes.
        self.assertEqual(
            {name: (q["type"], len(q["criteria"]))
             for name, q in judge.QUESTIONS.items()},
            {
                "quality": ("score", 5),
                "plan_accuracy": ("score", 5),
                "regression_risk": ("score", 5),
                "verdict": ("choice", 3),
            },
        )


class ReportOutputKeepsTarget(unittest.TestCase):
    def test_report_output_keeps_state_target(self):
        # The label stays an evaluation target in the report output: the TSV
        # keeps its `state` column (schema otherwise unchanged).
        self.assertIn("state", judge.TSV_COLUMNS)
# Canned systemone answers; confidence values chosen so the arithmetic below
# is checkable by hand: min_conf = 0.09 (verdict) for LOW, 0.94 for HIGH,
# absent for NO_CONF.
ANSWERS_LOW = {
    "quality": {"score": 1.0, "confidence": 0.10},
    "plan_accuracy": {"score": 3.0, "confidence": 0.95},
    "regression_risk": {"score": 4.0, "confidence": 0.169},
    "verdict": {"choice": "good", "confidence": 0.09},
}
ANSWERS_HIGH = {
    "quality": {"score": 4.0, "confidence": 0.97},
    "plan_accuracy": {"score": 4.0, "confidence": 0.94},
    "regression_risk": {"score": 0.0, "confidence": 0.99},
    "verdict": {"choice": "good", "confidence": 0.98},
}
ANSWERS_NO_CONF = {
    "quality": {"score": 2.0},
    "plan_accuracy": {"score": 2.0},
    "regression_risk": {"score": 2.0},
    "verdict": {"choice": "borderline"},
}

# 3-record fixture: (1) low-confidence + regression label, (2) high-confidence
# Merged (clean label), (3) no confidence in any answer.
RECORDS = [
    {"task_id": 1, "repo": "discordmod", "state": "Received",
     "outcome_regressions": [{"type": "OutcomeRegression", "note": "stub"}]},
    {"task_id": 2, "repo": "discordmod", "state": "Merged",
     "outcome_regressions": []},
    {"task_id": 3, "repo": "discordmod", "state": "Received",
     "outcome_regressions": []},
]
ANSWERS_BY_TASK = {1: ANSWERS_LOW, 2: ANSWERS_HIGH, 3: ANSWERS_NO_CONF}


@contextlib.contextmanager
def judge_env():
    """Keep the judge's env reads deterministic: OPENJEV_MODEL must not leak
    in from the host (main() reads it; the stub serves DEFAULT_MODEL)."""
    keys = ("OPENJEV_MODEL", "OPENJEV_BASE_URL", "OPENJEV_API_KEY")
    saved = {k: os.environ.get(k) for k in keys}
    try:
        for k in keys:
            os.environ.pop(k, None)
        yield
    finally:
        for k, v in saved.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v


@contextlib.contextmanager
def stubbed_judge(answers_by_task, fail_tasks=()):
    """Patch the judge's three seams; no network, no LAN model server."""
    def fake_get(url, timeout, api_key=None):
        return {"data": [{"id": judge.DEFAULT_MODEL}]}

    def fake_post(url, payload, timeout, api_key=None):
        digest = json.loads(payload["state"]["message"])
        if digest["task_id"] in fail_tasks:
            raise urllib.error.URLError("stub: endpoint dead for this call")
        # systemone contract: the reply JSON wraps answers under "answers"
        return {"answers": answers_by_task[digest["task_id"]]}, ""

    saved = (judge.http_get_json, judge.http_post_json, judge.resolve_api_key)
    judge.http_get_json = fake_get
    judge.http_post_json = fake_post
    judge.resolve_api_key = lambda: None
    try:
        yield
    finally:
        (judge.http_get_json, judge.http_post_json,
         judge.resolve_api_key) = saved


def run_main(records, answers_by_task, extra_args=(), fail_tasks=()):
    """One main() pass on a temp-dir dataset; returns
    (exit_code, stdout, stderr, report_text)."""
    with tempfile.TemporaryDirectory() as tmp:
        dataset = os.path.join(tmp, "dataset.jsonl")
        with open(dataset, "w", encoding="utf-8") as fh:
            for rec in records:
                fh.write(json.dumps(rec) + "\n")
        out, err = io.StringIO(), io.StringIO()
        with stubbed_judge(answers_by_task, fail_tasks), judge_env():
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                code = judge.main([dataset, *extra_args], report_dir=tmp)
        reports = [p for p in os.listdir(tmp) if p.startswith("judge-report-") and p.endswith(".tsv")]
        assert len(reports) == 1, reports
        with open(os.path.join(tmp, reports[0]), encoding="utf-8") as fh:
            report_text = fh.read()
        return code, out.getvalue(), err.getvalue(), report_text


class ParseConfidences(unittest.TestCase):
    def test_extracts_all_four_including_verdict_and_min(self):
        parsed = judge.parse_answers(ANSWERS_LOW)
        self.assertEqual(parsed["confidences"], {
            "quality": 0.10, "plan_accuracy": 0.95,
            "regression_risk": 0.169, "verdict": 0.09})
        self.assertEqual(parsed["min_conf"], 0.09)

    def test_rationale_format_unchanged(self):
        parsed = judge.parse_answers(ANSWERS_LOW)
        self.assertEqual(parsed["rationale"],
            "openjev: quality=2.5/10 (conf 0.10) | "
            "plan_accuracy=7.5/10 (conf 0.95) | "
            "regression_risk=10/10 (conf 0.17) | verdict=good")

    def test_missing_confidence_is_none_not_zero(self):
        parsed = judge.parse_answers(ANSWERS_NO_CONF)
        self.assertEqual(set(parsed["confidences"].values()), {None})
        self.assertIsNone(parsed["min_conf"])

    def test_nan_and_non_numeric_confidence_degrade(self):
        answers = {
            "quality": {"score": 2.0, "confidence": float("nan")},
            "plan_accuracy": {"score": 2.0, "confidence": "high"},
            "regression_risk": {"score": 2.0, "confidence": 0.8},
            "verdict": {"choice": "good"},
        }
        parsed = judge.parse_answers(answers)
        self.assertIsNone(parsed["confidences"]["quality"])
        self.assertIsNone(parsed["confidences"]["plan_accuracy"])
        self.assertEqual(parsed["confidences"]["regression_risk"], 0.8)
        self.assertIsNone(parsed["confidences"]["verdict"])
        self.assertEqual(parsed["min_conf"], 0.8)

    def test_out_of_range_confidence_clamped(self):
        answers = dict(ANSWERS_HIGH)
        answers["quality"] = {"score": 4.0, "confidence": 1.5}
        parsed = judge.parse_answers(answers)
        self.assertEqual(parsed["confidences"]["quality"], 1.0)
        # the clamped 1.0 does not become the min; 0.94 still does
        self.assertEqual(parsed["min_conf"], 0.94)

    def test_fail_soft_note_path_unchanged(self):
        parsed = judge.parse_answers({})
        self.assertIn("quality: answer missing or malformed", parsed["rationale"])
        self.assertIn("verdict: answer missing or malformed", parsed["rationale"])
        self.assertEqual(parsed["quality"], "")
        self.assertEqual(parsed["verdict"], "")
        self.assertIsNone(parsed["min_conf"])
        self.assertEqual(set(parsed["confidences"].values()), {None})


class FlagState(unittest.TestCase):
    def test_below_tau_yes(self):
        self.assertEqual(judge.flag_state(0.49, 0.5), "yes")

    def test_equal_tau_no_strict_comparison(self):
        self.assertEqual(judge.flag_state(0.5, 0.5), "no")

    def test_above_tau_no(self):
        self.assertEqual(judge.flag_state(0.9, 0.5), "no")

    def test_no_confidence_is_question_mark(self):
        self.assertEqual(judge.flag_state(None, 0.5), "?")


class OutcomeLabel(unittest.TestCase):
    def test_regressions_win_over_any_state(self):
        self.assertEqual(judge.record_outcome_label(
            {"state": "Merged", "outcome_regressions": [{"x": 1}]}), "regressed")
        self.assertEqual(judge.record_outcome_label(
            {"state": "Received", "outcome_regressions": [{"x": 1}]}), "regressed")

    def test_merged_without_regressions_is_clean(self):
        self.assertEqual(judge.record_outcome_label(
            {"state": "Merged", "outcome_regressions": []}), "clean")

    def test_other_states_and_missing_keys_unlabeled(self):
        self.assertEqual(judge.record_outcome_label(
            {"state": "Received", "outcome_regressions": []}), "unlabeled")
        self.assertEqual(judge.record_outcome_label({}), "unlabeled")


class EndToEnd(unittest.TestCase):
    def test_default_threshold_is_half(self):
        self.assertEqual(judge.DEFAULT_CONF_THRESHOLD, 0.5)

    def test_report_shape_and_precision(self):
        code, out, err, report = run_main(
            RECORDS, ANSWERS_BY_TASK, ["--confidence-threshold", "0.5"])
        self.assertEqual(code, 0)

        # stdout stays pure TSV: no '#' lines, uniform csv width
        self.assertNotIn("#", out)
        lines = out.strip().split("\n")
        header = lines[0].split("\t")
        self.assertEqual(header, judge.TSV_COLUMNS + judge.STABILITY_COLUMNS)
        for row in csv.reader(io.StringIO(out), delimiter="\t"):
            self.assertEqual(len(row), len(header))

        rows = {row[0]: row for row in (line.split("\t") for line in lines[1:])}
        self.assertEqual(rows["1"][header.index("min_conf")], "0.09")
        self.assertEqual(rows["1"][header.index("flagged")], "yes")
        self.assertEqual(rows["2"][header.index("min_conf")], "0.94")
        self.assertEqual(rows["2"][header.index("flagged")], "no")
        self.assertEqual(rows["3"][header.index("min_conf")], "")
        self.assertEqual(rows["3"][header.index("flagged")], "?")

        # spot-check section: header, routing note, column row, the one
        # flagged record, summary, precision (1 regressed / 1 labeled = 1)
        self.assertIn(
            "# --- spot-check: low-confidence records for human review "
            "(min_conf < 0.5) ---", report)
        self.assertIn(
            "# routing for human review only — informational; never gates a "
            "factory run, never escalates a task.", report)
        self.assertIn(
            "# task_id\trepo\tstate\tverdict\tmin_conf\tquality\t"
            "plan_accuracy\tregression_risk\toutcome_label", report)
        self.assertIn(
            "1\tdiscordmod\tReceived\tgood\t0.09\t2.5\t7.5\t10\tregressed",
            report)
        self.assertIn(
            "# flag summary: 1/3 records flagged (tau=0.5); flagged outcome "
            "labels: 1 regressed, 0 clean, 0 unlabeled", report)
        self.assertIn(
            "# flag precision (regressed / (regressed + clean) among flagged): 1",
            report)

        # grep -v '^#' recovers strict TSV (header + rows, no blanks)
        strict = [line for line in report.splitlines()
                  if line and not line.startswith("#")]
        self.assertEqual(len(strict), 4)
        for row in csv.reader(io.StringIO("\n".join(strict)), delimiter="\t"):
            self.assertEqual(len(row), len(header))

        # stderr summary carries the flag count
        self.assertIn("(1 flagged low-conf, tau=0.5)", err)

    def test_no_labels_precision_not_measurable(self):
        records = [{"task_id": 7, "repo": "r", "state": "Received",
                    "outcome_regressions": []}]
        code, out, err, report = run_main(records, {7: ANSWERS_LOW})
        self.assertEqual(code, 0)
        self.assertIn(
            "# flag summary: 1/1 records flagged (tau=0.5); flagged outcome "
            "labels: 0 regressed, 0 clean, 1 unlabeled", report)
        self.assertIn(
            "# flag precision: not measurable (0 flagged records carry an "
            "outcome label)", report)

    def test_threshold_out_of_range_exits_2(self):
        for bad in ("1.5", "-0.1", "abc", "nan"):
            with self.subTest(bad=bad):
                err = io.StringIO()
                with judge_env(), contextlib.redirect_stderr(err):
                    with self.assertRaises(SystemExit) as ctx:
                        judge.main(["dataset.jsonl",
                                    "--confidence-threshold", bad])
                self.assertEqual(ctx.exception.code, 2)
                self.assertIn("--confidence-threshold", err.getvalue())

    def test_reachability_gate_unchanged(self):
        def dead_get(url, timeout, api_key=None):
            raise urllib.error.URLError("no route to host")

        saved = judge.http_get_json
        judge.http_get_json = dead_get
        try:
            with tempfile.TemporaryDirectory() as tmp:
                dataset = os.path.join(tmp, "dataset.jsonl")
                with open(dataset, "w", encoding="utf-8") as fh:
                    fh.write(json.dumps(RECORDS[0]) + "\n")
                err = io.StringIO()
                with judge_env(), contextlib.redirect_stderr(err):
                    code = judge.main([dataset], report_dir=tmp)
        finally:
            judge.http_get_json = saved
        self.assertEqual(code, 2)
        self.assertIn("unreachable", err.getvalue())

    def test_failed_judge_call_stays_fail_soft(self):
        records = [RECORDS[0],
                   {"task_id": 4, "repo": "discordmod", "state": "Received",
                    "outcome_regressions": []}]
        code, out, err, report = run_main(
            records, {4: ANSWERS_LOW}, fail_tasks=(1,))
        self.assertEqual(code, 0)
        lines = out.strip().split("\n")
        header = lines[0].split("\t")
        rows = {row[0]: row for row in (line.split("\t") for line in lines[1:])}
        # failed call: blank scores, no confidence -> flagged '?' not 'no'
        self.assertEqual(rows["1"][header.index("quality")], "")
        self.assertEqual(rows["1"][header.index("min_conf")], "")
        self.assertEqual(rows["1"][header.index("flagged")], "?")
        self.assertIn("[judge request failed:",
                      rows["1"][header.index("rationale")])
        # the surviving record still flags normally; '?' is not counted
        self.assertEqual(rows["4"][header.index("flagged")], "yes")
        self.assertIn(
            "# flag summary: 1/2 records flagged (tau=0.5); flagged outcome "
            "labels: 0 regressed, 0 clean, 1 unlabeled", report)
        # the failed call is not spot-checked (it never got a verdict)
        _, _, section = report.partition("\n# --- spot-check")
        self.assertNotIn("1\tdiscordmod", section)

    def test_post_hoc_shape_unchanged(self):
        code, out, err, report = run_main(
            RECORDS[:1], {1: ANSWERS_LOW}, ["--post-hoc"])
        self.assertEqual(code, 0)
        lines = out.strip().split("\n")
        header = lines[0].split("\t")
        self.assertEqual(header, judge.TSV_COLUMNS + ["rank_score"] + judge.STABILITY_COLUMNS)
        # equal weights -> mean of the three scored fields: (2.5+7.5+10)/3
        self.assertEqual(lines[1].split("\t")[header.index("rank_score")], "6.667")


class SummarizeRunUsageTests(unittest.TestCase):
    def test_totals_when_fields_present(self):
        runs = [
            {"tokens": 100, "duration_secs": 60},
            {"tokens": 50, "duration_secs": 90},
        ]
        self.assertEqual(judge.summarize_run_usage(runs), (150, 150))

    def test_field_no_run_carries_stays_none(self):
        # Pre-G12 export shape: tokens present, duration_secs key absent.
        tokens, duration = judge.summarize_run_usage([{"tokens": 10}])
        self.assertEqual(tokens, 10)
        self.assertIsNone(duration, "unknown duration is None, never 0")

    def test_empty_or_missing_runs_are_unknown_not_zero(self):
        for runs in ([], None):
            self.assertEqual(
                judge.summarize_run_usage(runs), (None, None), f"runs={runs!r}"
            )

    def test_null_bool_and_non_numeric_values_skipped(self):
        runs = [
            {"tokens": None, "duration_secs": None},  # unfinished run
            {"tokens": True},  # bool would otherwise sum as 1
            {"tokens": "12"},  # non-numeric never sums
            {"tokens": 7, "duration_secs": 5},
        ]
        self.assertEqual(judge.summarize_run_usage(runs), (7, 5))

    def test_mixed_coverage_sums_known_runs(self):
        runs = [
            {"tokens": 100, "duration_secs": 30},
            {"tokens": 200},  # no duration on this run
        ]
        self.assertEqual(judge.summarize_run_usage(runs), (300, 30))


class BuildDigestTests(unittest.TestCase):
    def test_digest_carries_totals(self):
        record = {"task_id": 1, "runs": [{"tokens": 5, "duration_secs": 2}]}
        digest = judge.build_digest(record)
        self.assertEqual(digest["tokens_total"], 5)
        self.assertEqual(digest["duration_secs_total"], 2)

    def test_digest_unknown_never_zero(self):
        digest = judge.build_digest({"task_id": 1})
        self.assertIsNone(digest["tokens_total"])
        self.assertIsNone(digest["duration_secs_total"])

    def test_digest_old_export_shape_no_duration_key(self):
        # eval/laya-x.jsonl-era record: runs carry tokens only.
        record = {"task_id": 2, "runs": [{"tokens": 900}, {"tokens": 100}]}
        digest = judge.build_digest(record)
        self.assertEqual(digest["tokens_total"], 1000)
        self.assertIsNone(digest["duration_secs_total"])


class TsvTests(unittest.TestCase):
    def test_columns_pin_new_cost_latency_columns_after_state(self):
        cols = judge.TSV_COLUMNS
        self.assertIn("tokens_total", cols)
        self.assertIn("duration_secs_total", cols)
        # Header-keyed reports: insertion after `state` keeps every
        # existing consumer's column lookup intact.
        self.assertEqual(cols.index("tokens_total"), cols.index("state") + 1)
        self.assertEqual(
            cols.index("duration_secs_total"), cols.index("state") + 2
        )

    def test_none_renders_empty_cell_never_none_string(self):
        self.assertEqual(judge.tsv_number(None), "")
        self.assertEqual(judge.tsv_number(150), "150")
        self.assertEqual(judge.tsv_number(12.5), "12.5")


if __name__ == "__main__":
    unittest.main(verbosity=2)