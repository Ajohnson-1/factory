#!/usr/bin/env python3
"""Pinned behavior of the P3 review-side behavior harvest
(scripts/harvest_behaviors.py).

stdlib unittest only (NO pytest): run with plain
`python3 scripts/test_harvest_behaviors.py`, following
scripts/test_judge_openjev.py conventions (importlib module load, no package
context).

OFFLINE only: the harvest is pure over the export records it is handed (no
network, no DB, no trace corpus), so every case drives the join functions
directly against a synthetic `factory export laya` record, and the
end-to-end cases drive main() against a temp-dir fixture through the
documented `out_dir` test seam.

Pinned surface (the contracts the modulation profiles are authored on):

* `regression_kind` — the structured `kind` field is the contract (§9.7);
  a pre-P3 legacy row falls back to the detector's summary prefix and is
  FLAGGED `summary_prefix`, never passed off as contracted; an unrecognized
  classification is `none`, never guessed.
* `review_round_heads` — the `review_started` head order is the round
  backbone; a log without it degrades to the verdicts' own heads.
* `harvest_task` — the §9.7 first-pass vs post-dissent split, the §8.4
  approved-then-patched flag, and the over-approval (approved-with-blocking)
  seam.
* `summarize` — the per-reviewer approved-then-patched rate, with a None
  rate (never a divide-by-zero) for a reviewer who approved nothing.
* `latest_export` — full tranche exports win over samples and laya.
* `main` — writes one parseable JSON object per task, in export order.
"""

import glob
import importlib.util
import json
import os
import sys
import tempfile
import unittest

_HERE = os.path.dirname(os.path.abspath(__file__))
if _HERE not in sys.path:
    sys.path.insert(0, _HERE)


def _load_harvest():
    path = os.path.join(_HERE, "harvest_behaviors.py")
    spec = importlib.util.spec_from_file_location("harvest_under_test", path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


harvest = _load_harvest()


def ev(etype, **fields):
    """One exported event record (the {seq,…,event} envelope laya emits)."""
    return {
        "seq": 0,
        "task_id": 1,
        "dedup_key": "",
        "at": "2026-12-01T00:00:00Z",
        "event": {"type": etype, **fields},
    }


def review_started(head):
    return ev("review_started", head_sha=head)


def verdict(reviewer, head, approved):
    return {"reviewer": reviewer, "head_sha": head, "approved": approved}


def finding(head, severity):
    return {
        "id": 1,
        "head_sha": head,
        "finding": {"severity": severity, "class": "blocking_defect",
                    "reviewer": "correctness", "file": "src/a.rs", "line": 1,
                    "rationale": "r", "suggested_fix": "s"},
        "reclassified_by": None,
    }


def regression(observed_sha, summary, kind=None):
    reg = {"observed_sha": observed_sha, "summary": summary}
    if kind is not None:
        reg["kind"] = kind
    return reg


def run(rec):
    return {"run_id": "factory-task1-%s-1" % rec["role"], "task_id": 1,
            "attempt": 1, "role": rec["role"], "status": "completed",
            "detail": None, "trace_path": "/t", "tokens": rec.get("tokens"),
            "tool_calls": rec.get("tool_calls"), "started_at": "2026-12-01T00:00:00Z",
            "finished_at": "2026-12-01T00:10:00Z",
            "duration_secs": rec.get("duration_secs")}


def export_record(**kw):
    rec = {
        "task_id": kw.pop("task_id", 1),
        "repo": kw.pop("repo", "testrepo"),
        "state": kw.pop("state", "Merged"),
        "tier": kw.pop("tier", "Tier2"),
        "prompt": "do the thing",
        "events": kw.pop("events", []),
        "plan_versions": [],
        "runs": kw.pop("runs", []),
        "findings": kw.pop("findings", []),
        "verdicts": kw.pop("verdicts", []),
        "escalations": [],
        "outcome_regressions": kw.pop("outcome_regressions", []),
    }
    assert not kw, "unknown export_record kwargs: %s" % list(kw)
    return rec


class RegressionKindTest(unittest.TestCase):
    def test_structured_kind_is_the_contract(self):
        self.assertEqual(harvest.regression_kind({"kind": "revert"}),
                         ("revert", "structured"))
        self.assertEqual(harvest.regression_kind({"kind": "follow_up_fix"}),
                         ("follow_up_fix", "structured"))

    def test_structured_wins_over_summary(self):
        # A row that carries BOTH: the structured field is the contract, the
        # summary is never re-derived over it (§9.7).
        reg = {"kind": "revert", "summary": "follow-up fix abc1234: x"}
        self.assertEqual(harvest.regression_kind(reg), ("revert", "structured"))

    def test_legacy_row_falls_back_to_summary_prefix_and_is_flagged(self):
        self.assertEqual(
            harvest.regression_kind({"summary": "revert abc1234: a revert"}),
            ("revert", "summary_prefix"))
        self.assertEqual(
            harvest.regression_kind({"summary": "follow-up fix abc1234: a fix"}),
            ("follow_up_fix", "summary_prefix"))

    def test_unrecognized_classification_is_none_never_guessed(self):
        self.assertEqual(harvest.regression_kind({"summary": "something else"}),
                         (None, "none"))
        self.assertEqual(harvest.regression_kind({}), (None, "none"))


class ReviewRoundHeadsTest(unittest.TestCase):
    def test_review_started_head_order_is_the_backbone(self):
        rec = export_record(events=[
            review_started("A"), review_started("B"),
            review_started("A"), review_started("C"),
        ])
        self.assertEqual(harvest.review_round_heads(rec), ["A", "B", "C"])

    def test_no_review_started_degrades_to_verdict_heads(self):
        rec = export_record(verdicts=[
            verdict("r", "X", True), verdict("r", "Y", False),
            verdict("r", "X", True),
        ])
        self.assertEqual(harvest.review_round_heads(rec), ["X", "Y"])

    def test_neither_yields_empty(self):
        self.assertEqual(harvest.review_round_heads(export_record()), [])


class HarvestTaskTest(unittest.TestCase):
    def test_first_pass_vs_post_dissent_split(self):
        # Two rounds. R1 approves H1 (round 1, first pass) and H2 (round 2,
        # post-dissent); R2 dissents on H1. The §9.7 split counts the
        # approvals by the round that produced them, not unanimity.
        rec = export_record(
            events=[review_started("H1"), review_started("H2")],
            verdicts=[verdict("R1", "H1", True), verdict("R2", "H1", False),
                      verdict("R1", "H2", True)],
        )
        tr = harvest.harvest_task(rec)
        self.assertEqual(tr["review_rounds"], 2)
        self.assertEqual(tr["first_pass_approvals"], 1)
        self.assertEqual(tr["post_dissent_approvals"], 1)
        self.assertTrue(tr["dissent_present"])
        by = {(v["reviewer"], v["head_sha"]): v for v in tr["verdicts"]}
        self.assertTrue(by[("R1", "H1")]["first_pass"])
        self.assertFalse(by[("R1", "H2")]["first_pass"])
        self.assertEqual(by[("R1", "H2")]["round"], 2)

    def test_verdict_head_off_the_backbone_gets_no_round(self):
        rec = export_record(
            events=[review_started("H1")],
            verdicts=[verdict("R1", "H1", True), verdict("R1", "GHOST", True)],
        )
        tr = harvest.harvest_task(rec)
        ghost = [v for v in tr["verdicts"] if v["head_sha"] == "GHOST"][0]
        self.assertIsNone(ghost["round"])
        # An off-backbone approval is still an approval, just not first-pass.
        self.assertFalse(ghost["first_pass"])
        self.assertEqual(tr["approved"], True)

    def test_approved_then_patched_with_legacy_regression(self):
        rec = export_record(
            events=[review_started("H1")],
            verdicts=[verdict("R1", "H1", True)],
            outcome_regressions=[
                regression("abc1234", "follow-up fix abc1234: a fix")],
        )
        tr = harvest.harvest_task(rec)
        self.assertTrue(tr["approved_then_patched"])
        self.assertEqual(tr["n_regressions"], 1)
        self.assertTrue(tr["has_followup"])
        self.assertFalse(tr["has_revert"])
        self.assertEqual(tr["regressions"][0]["kind_source"], "summary_prefix")

    def test_structured_revert_regression(self):
        rec = export_record(
            events=[review_started("H1")],
            verdicts=[verdict("R1", "H1", True)],
            outcome_regressions=[
                regression("def5678", "revert def5678: a revert", kind="revert")],
        )
        tr = harvest.harvest_task(rec)
        self.assertTrue(tr["has_revert"])
        self.assertEqual(tr["regressions"][0]["kind"], "revert")
        self.assertEqual(tr["regressions"][0]["kind_source"], "structured")

    def test_no_regression_means_not_patched(self):
        rec = export_record(
            events=[review_started("H1")],
            verdicts=[verdict("R1", "H1", True)],
        )
        self.assertFalse(harvest.harvest_task(rec)["approved_then_patched"])

    def test_approved_with_blocking_finding_on_the_same_head(self):
        rec = export_record(
            events=[review_started("H1")],
            verdicts=[verdict("R1", "H1", True)],
            findings=[finding("H1", "blocking")],
        )
        tr = harvest.harvest_task(rec)
        self.assertTrue(tr["approved_with_blocking"])
        self.assertEqual(tr["n_blocking_findings"], 1)

    def test_blocking_finding_on_another_head_does_not_count(self):
        rec = export_record(
            events=[review_started("H1"), review_started("H2")],
            verdicts=[verdict("R1", "H1", True)],
            findings=[finding("H2", "blocking")],
        )
        self.assertFalse(harvest.harvest_task(rec)["approved_with_blocking"])

    def test_minor_finding_is_not_the_blocking_seam(self):
        rec = export_record(
            events=[review_started("H1")],
            verdicts=[verdict("R1", "H1", True)],
            findings=[finding("H1", "minor")],
        )
        tr = harvest.harvest_task(rec)
        self.assertFalse(tr["approved_with_blocking"])
        self.assertEqual(tr["n_blocking_findings"], 0)

    def test_run_tails_come_from_the_export_runs(self):
        rec = export_record(
            events=[review_started("H1")],
            runs=[run({"role": "implementer", "tokens": 100, "duration_secs": 30}),
                  run({"role": "correctness", "tokens": 500, "duration_secs": None})],
        )
        tr = harvest.harvest_task(rec)
        self.assertEqual(tr["max_run_tokens"], 500)
        # A null duration never wins the max; the populated one does.
        self.assertEqual(tr["max_run_duration_secs"], 30)

    def test_no_runs_yields_zero_and_none_tails(self):
        tr = harvest.harvest_task(export_record())
        self.assertEqual(tr["max_run_tokens"], 0)
        self.assertIsNone(tr["max_run_duration_secs"])

    def test_modulation_telemetry_counts(self):
        rec = export_record(
            events=[
                ev("modulation_resolved", injected=False),
                ev("modulation_resolved", injected=True),
                ev("verdict_gate_refused", refused=True),
                ev("verdict_gate_refused", refused=False),
            ],
        )
        tr = harvest.harvest_task(rec)
        self.assertEqual(tr["modulation_resolved"], 2)
        self.assertEqual(tr["modulation_injected"], 1)
        self.assertEqual(tr["verdict_gate_refused"], 2)
        self.assertEqual(tr["verdict_gate_refused_enforced"], 1)


class SummarizeTest(unittest.TestCase):
    def _records(self):
        # R1 approves two tasks (one regressed); R2 dissents on one and never
        # approves -> a None patch rate.
        t1 = harvest.harvest_task(export_record(
            task_id=1, events=[review_started("H1")],
            verdicts=[verdict("R1", "H1", True)],
            outcome_regressions=[regression("a", "follow-up fix a: x")]))
        t2 = harvest.harvest_task(export_record(
            task_id=2, events=[review_started("H1")],
            verdicts=[verdict("R1", "H1", True)]))
        t3 = harvest.harvest_task(export_record(
            task_id=3, events=[review_started("H1")],
            verdicts=[verdict("R2", "H1", False)]))
        return [t1, t2, t3]

    def test_per_reviewer_patch_rate(self):
        summary = harvest.summarize(self._records())
        rows = {r["reviewer"]: r for r in summary["per_reviewer"]}
        r1 = rows["R1"]
        self.assertEqual(r1["approved_tasks"], 2)
        self.assertEqual(r1["approved_then_patched"], 1)
        self.assertEqual(r1["patch_rate"], 0.5)
        r2 = rows["R2"]
        self.assertEqual(r2["approvals"], 0)
        self.assertIsNone(r2["patch_rate"])  # never a divide-by-zero
        self.assertEqual(r2["dissent"], 1)

    def test_totals(self):
        totals = harvest.summarize(self._records())["totals"]
        self.assertEqual(totals["tasks"], 3)
        self.assertEqual(totals["with_verdicts"], 3)
        self.assertEqual(totals["with_regressions"], 1)
        self.assertEqual(totals["approved_then_patched"], 1)
        self.assertEqual(totals["first_pass_approvals"], 2)


class LatestExportTest(unittest.TestCase):
    def test_full_tranche_wins_over_sample_and_laya(self):
        with tempfile.TemporaryDirectory() as d:
            for name in ("tranche-20260101T000000Z.jsonl",
                         "tranche-20260102T000000Z.jsonl",
                         "tranche-20260102T000000Z.sampled.jsonl",
                         "laya-20260103T000000Z.jsonl"):
                open(os.path.join(d, name), "w").close()
            picked = harvest.latest_export(d)
            self.assertEqual(os.path.basename(picked),
                             "tranche-20260102T000000Z.jsonl")

    def test_falls_back_to_laya_when_no_tranche(self):
        with tempfile.TemporaryDirectory() as d:
            open(os.path.join(d, "laya-20260101T000000Z.jsonl"), "w").close()
            self.assertEqual(
                os.path.basename(harvest.latest_export(d)),
                "laya-20260101T000000Z.jsonl")

    def test_empty_dir_is_none(self):
        with tempfile.TemporaryDirectory() as d:
            self.assertIsNone(harvest.latest_export(d))


class MainEndToEndTest(unittest.TestCase):
    def test_writes_one_parseable_record_per_task_in_order(self):
        with tempfile.TemporaryDirectory() as d:
            export = os.path.join(d, "tranche-20260101T000000Z.jsonl")
            with open(export, "w", encoding="utf-8") as fh:
                fh.write(json.dumps(export_record(
                    task_id=7, events=[review_started("H1")],
                    verdicts=[verdict("R1", "H1", True)],
                    outcome_regressions=[
                        regression("a", "follow-up fix a: x")])) + "\n")
                fh.write(json.dumps(export_record(
                    task_id=9, events=[review_started("H1")],
                    verdicts=[verdict("R1", "H1", False)])) + "\n")
            out = os.path.join(d, "behaviors-test.jsonl")
            rc = harvest.main([export, "--out", out])
            self.assertEqual(rc, 0)
            with open(out, encoding="utf-8") as fh:
                lines = [json.loads(l) for l in fh if l.strip()]
            self.assertEqual([r["task_id"] for r in lines], [7, 9])
            self.assertTrue(lines[0]["approved_then_patched"])
            self.assertFalse(lines[1]["approved_then_patched"])

    def test_default_export_and_output_use_out_dir(self):
        with tempfile.TemporaryDirectory() as d:
            export = os.path.join(d, "tranche-20260101T000000Z.jsonl")
            with open(export, "w", encoding="utf-8") as fh:
                fh.write(json.dumps(export_record(task_id=1)) + "\n")
            rc = harvest.main([], out_dir=d)
            self.assertEqual(rc, 0)
            written = glob.glob(os.path.join(d, "behaviors-*.jsonl"))
            self.assertEqual(len(written), 1)

    def test_missing_export_is_an_error_not_a_crash(self):
        with tempfile.TemporaryDirectory() as d:
            rc = harvest.main([os.path.join(d, "nope.jsonl")], out_dir=d)
            self.assertEqual(rc, 1)


if __name__ == "__main__":
    unittest.main(verbosity=2)