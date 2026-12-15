#!/usr/bin/env python3
"""Pinned behavior: the OpenJev judge input carries no outcome labels (gap G1).

stdlib unittest only (NO pytest), same convention as test_check_pr_policy.py.
Run: `python3 scripts/test_judge_openjev.py`.

The judge grades process evidence; the outcome labels (record `state`,
`outcome_regressions[]`) are the evaluation target and must NEVER ride in the
judge payload (research gap G1, 2026-12-14: label leakage — the judge was
grading with its own answer key). These tests pin:

1. build_digest drops final_state/outcome_regressions but keeps every
   evidence field (task_id, repo, prompt, tier, drift/escalation counts,
   escalation_count, findings_by_severity, verdicts_summary, plan_version_count,
   run_count) and still computes the event counts.
2. The serialized systemone payload (digest + rubric framing + questions)
   contains no label field name, no state value from the record, no
   ground-truth wording, and no weights/rank_score tokens (post-hoc design,
   M3 §3: weights are applied AFTER runs, never inside them).
3. The regression_risk question names no record field and no ground-truth
   wording; the four-question instrument keeps its shape (score/score/score/
   choice over 5/5/5/3 criteria).
4. The report TSV keeps `state` as the evaluation-target column.

Fixture: a synthetic export-shaped record with state="Merged" and one non-empty
outcome_regressions whose summary carries a unique marker token, plus one
scope_drift and one escalation event in Recorded-envelope shape.
"""

import importlib.util
import json
import os
import unittest

_HERE = os.path.dirname(os.path.abspath(__file__))


def _load_judge():
    path = os.path.join(_HERE, "judge_openjev.py")
    spec = importlib.util.spec_from_file_location("judge_openjev_under_test", path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


judge = _load_judge()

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


if __name__ == "__main__":
    unittest.main(verbosity=2)