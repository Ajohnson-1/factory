#!/usr/bin/env python3
"""Pinned behavior of scripts/judge_alignment.py (gap G2 alignment pack).

stdlib unittest only (NO pytest), the test_check_pr_policy.py convention:
`python3 scripts/test_judge_alignment.py` from the checkout, fully offline.

Covers what the offline surface can prove: split determinism (the md5 salt
is the spec), the seed matrix on synthetic exports (merged+regression →
FAIL; merged clean+elapsed → PASS; window not elapsed → provisional;
non-Merged → no seed; reclassified FP → human finding row; self-filed FP →
excluded+counted; idempotent re-seed; human-rows-persist + human-overrides-
machine), Cohen's kappa on hand-computed pairs (known-value closed forms),
metric math on hand-built confusion matrices incl. zero-denominator `n/a`
and Wilson bounds, ingest validation (bad label/duplicate/blank/header),
pack worksheet evidence fields, argv normalization (both invocation
shapes), and the report pre-flight fail-soft exit 2 (the one live-endpoint
behavior verifiable without credentials).

What this does NOT cover: a live /systemone round trip (the endpoint's
answer shape is probed by the first operator run; the pre-flight exit-2
ladder is the pinned offline behavior) and the TUI/CLI export Rust side
(covered by `make test`).
"""

import contextlib
import io
import json
import os
import shutil
import sys
import tempfile
import unittest
from datetime import datetime, timedelta, timezone

_HERE = os.path.dirname(os.path.abspath(__file__))
if _HERE not in sys.path:
    sys.path.insert(0, _HERE)

import judge_alignment as ja  # noqa: E402

NOW = datetime(2026, 12, 15, 12, 0, 0, tzinfo=timezone.utc)
ISO = "%Y-%m-%dT%H:%M:%SZ"


def stamp(dt):
    return dt.strftime(ISO)


def iso_days_ago(days):
    return stamp(NOW - timedelta(days=days))


def make_record(task_id, state="Merged", repo="testrepo", merged_at=None,
                regressions=None, findings=None, prompt="do the thing",
                escalations=None):
    """A synthetic export record shaped exactly like `factory export laya`."""
    events = []
    if merged_at is not None:
        events.append({
            "seq": 1,
            "dedup_key": "task:%d:merged" % task_id,
            "at": merged_at,
            "event": {"type": "merged", "sha": "abc123def"},
        })
    return {
        "task_id": task_id,
        "repo": repo,
        "prompt": prompt,
        "tier": "Tier1",
        "state": state,
        "events": events,
        "plan_versions": [{"id": 1, "hash": "h" * 40, "tier": "Tier1",
                           "body": "the plan body", "scope_paths": [],
                           "protected_path_decls": []}],
        "runs": [{"attempt": 1, "role": "implementer", "status": "completed",
                  "started_at": "2026-12-01T00:00:00+00:00",
                  "finished_at": "2026-12-01T01:00:00+00:00",
                  "tokens": 100, "tool_calls": None,
                  "trace_path": "/traces/task-%d.trace.txt" % task_id,
                  "detail": None, "run_id": "r%d" % task_id}],
        "findings": findings or [],
        "verdicts": [],
        "escalations": escalations or [],
        "outcome_regressions": regressions or [],
    }


def make_finding(finding_id, reviewer="correctness", cls="blocking_defect",
                 reclassified_by=None, head_sha="sha1"):
    return {
        "id": finding_id,
        "head_sha": head_sha,
        "finding": {
            "reviewer": reviewer, "head_sha": head_sha,
            "file": "src/a.rs", "line": 3, "severity": "minor",
            "class": cls, "rationale": "the rationale text",
            "suggested_fix": None,
        },
        "reclassified_by": reclassified_by,
    }


REGISTRY = """\
[[repos]]
name = "testrepo"
outcome_watch_days = 7

[[repos]]
name = "optoutrepo"
outcome_watch_days = 0
"""


class AlignmentTestCase(unittest.TestCase):
    """Base: tempdir + patched module paths + captured stdout/stderr."""

    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="judge-alignment-test-")
        self.labels_path = os.path.join(self.tmp, "labels.jsonl")
        self.finding_labels_path = os.path.join(self.tmp, "finding-labels.jsonl")
        self.packets_dir = os.path.join(self.tmp, "packets")
        self.align_dir = os.path.join(self.tmp, "alignment")
        self.registry_path = os.path.join(self.tmp, "repos.toml")
        with open(self.registry_path, "w", encoding="utf-8") as fh:
            fh.write(REGISTRY)
        self.export_path = os.path.join(self.tmp, "export.jsonl")
        self._saved = {}
        for name, value in (
            ("LABELS_PATH", self.labels_path),
            ("FINDING_LABELS_PATH", self.finding_labels_path),
            ("PACKETS_DIR", self.packets_dir),
            ("ALIGN_DIR", self.align_dir),
            ("REGISTRY_PATH", self.registry_path),
        ):
            self._saved[name] = getattr(ja, name)
            setattr(ja, name, value)
        self.out = io.StringIO()
        self.err = io.StringIO()

    def tearDown(self):
        for name, value in self._saved.items():
            setattr(ja, name, value)
        shutil.rmtree(self.tmp, ignore_errors=True)

    def write_export(self, records):
        with open(self.export_path, "w", encoding="utf-8") as fh:
            for record in records:
                fh.write(json.dumps(record) + "\n")
        return self.export_path

    def read_labels(self):
        if not os.path.exists(self.labels_path):
            return []
        with open(self.labels_path, "r", encoding="utf-8") as fh:
            return [json.loads(line) for line in fh if line.strip()]

    def run_main(self, argv):
        with contextlib.redirect_stdout(self.out), contextlib.redirect_stderr(self.err):
            return ja.main(argv)

    def stdout(self):
        return self.out.getvalue()

    def stderr(self):
        return self.err.getvalue()


# ---------------------------------------------------------------- split ----

class SplitTests(AlignmentTestCase):
    def test_split_is_deterministic_and_matches_the_salt_spec(self):
        # The formula IS the spec: md5("alignment-v1:<task_id>") % 10 < 7.
        for task_id in range(1, 11):
            expected = "dev" if int(
                __import__("hashlib").md5(
                    ("alignment-v1:%d" % task_id).encode()).hexdigest(), 16
            ) % 10 < 7 else "test"
            self.assertEqual(ja.split_for(task_id), expected)
            self.assertEqual(ja.split_for(task_id), expected, "stable across calls")

    def test_known_task_assignments_and_both_populations_exist(self):
        # Pinned against the committed export's tasks (2026-12-15).
        self.assertEqual(ja.split_for(1), "test")
        self.assertEqual(ja.split_for(2), "dev")
        self.assertEqual(ja.split_for(7), "dev")
        self.assertEqual(ja.split_for(9), "test")
        splits = {ja.split_for(t) for t in range(1, 101)}
        self.assertEqual(splits, {"dev", "test"})

    def test_effective_label_human_wins_over_machine_regardless_of_order(self):
        machine = {"task_id": 5, "question": "quality", "label": "PASS",
                   "labeler": ja.MACHINE_LABELER, "label_kind": "machine"}
        human = {"task_id": 5, "question": "quality", "label": "FAIL",
                 "labeler": "alice", "label_kind": "human"}
        for order in ([machine, human], [human, machine]):
            eff = ja.effective_labels(order)
            self.assertEqual(eff[(5, "quality")]["label"], "FAIL")
            self.assertEqual(eff[(5, "quality")]["label_kind"], "human")
        # Latest human row wins among humans.
        newer = dict(human, label="PASS")
        eff = ja.effective_labels([human, newer])
        self.assertEqual(eff[(5, "quality")]["label"], "PASS")
        # Machine alone is the fallback.
        eff = ja.effective_labels([machine])
        self.assertEqual(eff[(5, "quality")]["label"], "PASS")


# ----------------------------------------------------------------- seed ----

class SeedTests(AlignmentTestCase):
    def seed(self, records):
        self.write_export(records)
        code = self.run_main(["seed", self.export_path])
        self.assertEqual(code, 0, self.stderr())
        return self.read_labels()

    def test_merged_with_regression_seeds_fail_with_observed_sha(self):
        rows = self.seed([make_record(
            7, merged_at=iso_days_ago(14),
            regressions=[{"observed_sha": "443a2b7", "summary": "follow-up fix"},
                         {"observed_sha": "other", "summary": "second"}])])
        self.assertEqual(len(rows), 1)
        row = rows[0]
        self.assertEqual((row["task_id"], row["question"], row["label"]),
                         (7, "regression_risk", "FAIL"))
        self.assertEqual(row["label_kind"], "machine")
        self.assertEqual(row["labeler"], ja.MACHINE_LABELER)
        self.assertEqual(row["provenance"]["observed_sha"], "443a2b7")
        self.assertEqual(row["provenance"]["merged_at"],
                         iso_days_ago(14))
        self.assertEqual(row["provenance"]["watch_days"], 7)
        self.assertTrue(row["provenance"]["window_elapsed"])
        self.assertEqual(row["rubric"], "v1")
        self.assertEqual(row["split"], ja.split_for(7))

    def test_merged_clean_elapsed_seeds_pass(self):
        rows = self.seed([make_record(1, merged_at=iso_days_ago(14))])
        self.assertEqual(rows[0]["label"], "PASS")
        self.assertTrue(rows[0]["provenance"]["window_elapsed"])
        self.assertNotIn("provisional", rows[0]["provenance"])

    def test_merged_clean_window_not_elapsed_seeds_provisional_pass(self):
        rows = self.seed([make_record(2, merged_at=iso_days_ago(1))])
        self.assertEqual(rows[0]["label"], "PASS")
        self.assertFalse(rows[0]["provenance"]["window_elapsed"])
        self.assertTrue(rows[0]["provenance"]["provisional"])

    def test_watch_days_zero_repo_is_elapsed(self):
        rows = self.seed([make_record(3, repo="optoutrepo",
                                      merged_at=iso_days_ago(0))])
        self.assertEqual(rows[0]["label"], "PASS")
        self.assertTrue(rows[0]["provenance"]["window_elapsed"])
        self.assertEqual(rows[0]["provenance"]["watch_days"], 0)

    def test_non_merged_tasks_get_no_regression_seed(self):
        rows = self.seed([
            make_record(4, state="Received"),
            make_record(5, state="Escalated",
                        regressions=[{"observed_sha": "x", "summary": "s"}]),
        ])
        self.assertEqual(rows, [], "the outcome sensor only covers merged tasks")

    def test_reclassified_finding_becomes_human_finding_label(self):
        rows = self.seed([make_record(
            6, state="Merged", merged_at=iso_days_ago(14),
            findings=[make_finding(11, reviewer="security",
                                   cls="false_positive",
                                   reclassified_by="stirmmy")])])
        # One machine regression row; the finding row lives in the second file.
        self.assertEqual(len(rows), 1)
        self.assertTrue(os.path.exists(self.finding_labels_path))
        with open(self.finding_labels_path, encoding="utf-8") as fh:
            finding_rows = [json.loads(line) for line in fh if line.strip()]
        self.assertEqual(len(finding_rows), 1)
        row = finding_rows[0]
        self.assertEqual((row["task_id"], row["finding_id"]), (6, 11))
        self.assertEqual(row["label"], "false_positive")
        self.assertEqual(row["labeler"], "human:stirmmy")
        self.assertEqual(row["label_kind"], "human")
        self.assertEqual(row["reviewer"], "security")

    def test_self_filed_fp_is_excluded_and_counted(self):
        self.write_export([make_record(
            8, state="Merged", merged_at=iso_days_ago(14),
            findings=[make_finding(12, cls="false_positive", reclassified_by=None),
                      make_finding(13, cls="human_question", reclassified_by=None)])])
        with contextlib.redirect_stdout(self.out), contextlib.redirect_stderr(self.err):
            machine_rows, finding_rows, stats = ja.seed_machine_labels(
                ja.read_records(self.export_path), ja.load_registry(), now=NOW)
        self.assertEqual(finding_rows, [], "no human acted — never a label")
        self.assertEqual(stats["self_filed_fp"], 1)
        self.assertEqual(stats["reclassified_fp"], 0)
        self.assertEqual(stats["findings"], 2)
        self.assertEqual(len(machine_rows), 1)

    def test_reseed_is_idempotent_and_preserves_human_rows(self):
        self.write_export([make_record(1, merged_at=iso_days_ago(14)),
                           make_record(7, merged_at=iso_days_ago(14),
                                       regressions=[{"observed_sha": "443a2b7",
                                                     "summary": "s"}])])
        # A human row that seed must never touch.
        human = {"task_id": 1, "question": "quality", "label": "FAIL",
                 "labeler": "alice", "label_kind": "human"}
        ja.write_jsonl(self.labels_path, [human])
        self.run_main(["seed", self.export_path])
        first = self.read_labels()
        self.run_main(["seed", self.export_path])
        second = self.read_labels()

        def fingerprint(rows):
            return sorted(
                (r["task_id"], r["question"], r["label"], r["labeler"],
                 r["label_kind"])
                for r in rows)

        self.assertEqual(fingerprint(first), fingerprint(second),
                         "re-seed adds nothing")
        self.assertEqual(len(second), 3, "1 human + 2 machine, no duplicates")
        self.assertIn(human, second, "human rows persist untouched")
        # Human overrides machine in the effective view.
        eff = ja.effective_labels(second)
        self.assertEqual(eff[(1, "quality")]["label_kind"], "human")
        self.assertEqual(eff[(1, "regression_risk")]["label"], "PASS")
        self.assertEqual(eff[(1, "regression_risk")]["label_kind"], "machine")

    def test_reseed_of_unchanged_export_is_byte_stable(self):
        """Acceptance: re-running seed on an unchanged export adds nothing —
        not even timestamp churn. labels.jsonl is tracked, so a
        timestamp-only rewrite would dirty the tree (self-driver
        dirty-check); unchanged rows keep their original labeled_at."""
        self.write_export([make_record(
            1, merged_at=iso_days_ago(14),
            findings=[make_finding(11, cls="false_positive",
                                   reclassified_by="stirmmy")])])
        self.run_main(["seed", self.export_path])
        with open(self.labels_path, "rb") as fh:
            first_labels = fh.read()
        with open(self.finding_labels_path, "rb") as fh:
            first_findings = fh.read()
        self.run_main(["seed", self.export_path])
        with open(self.labels_path, "rb") as fh:
            self.assertEqual(fh.read(), first_labels,
                             "labels.jsonl must be byte-identical on re-seed")
        with open(self.finding_labels_path, "rb") as fh:
            self.assertEqual(fh.read(), first_findings,
                             "finding-labels.jsonl must be byte-identical "
                             "on re-seed")

    def test_changed_seed_content_gets_a_fresh_timestamp(self):
        """Carryover is for IDENTICAL rows only: a row whose content
        actually changed on export refresh must not keep a stale timestamp."""
        old_row = {
            "task_id": 1, "question": "regression_risk", "label": "PASS",
            "labeler": ja.MACHINE_LABELER, "label_kind": "machine",
            "provenance": {"merged_at": iso_days_ago(14), "watch_days": 7,
                           "window_elapsed": True},
            "split": ja.split_for(1), "labeled_at": "2020-01-01T00:00:00Z",
            "rubric": "v1",
        }
        ja.write_jsonl(self.labels_path, [old_row])
        # Identical content -> the old timestamp carries over.
        self.write_export([make_record(1, merged_at=iso_days_ago(14))])
        self.run_main(["seed", self.export_path])
        self.assertEqual(self.read_labels()[0]["labeled_at"],
                         "2020-01-01T00:00:00Z")
        # Content changed (a regression appeared) -> fresh timestamp.
        self.write_export([make_record(
            1, merged_at=iso_days_ago(14),
            regressions=[{"observed_sha": "x", "summary": "s"}])])
        self.run_main(["seed", self.export_path])
        row = self.read_labels()[0]
        self.assertEqual(row["label"], "FAIL")
        self.assertNotEqual(row["labeled_at"], "2020-01-01T00:00:00Z")

    def test_seed_prints_the_honest_counts(self):
        self.seed([make_record(1, merged_at=iso_days_ago(14)),
                   make_record(2, merged_at=iso_days_ago(1)),
                   make_record(3, merged_at=iso_days_ago(14),
                               regressions=[{"observed_sha": "x", "summary": "s"}]),
                   make_record(4, state="Received")])
        out = self.stdout()
        self.assertIn("3 machine regression_risk row(s)", out)
        self.assertIn("1 FAIL", out)
        self.assertIn("1 provisional", out)
        self.assertIn("1 non-Merged", out)


# ---------------------------------------------------------------- kappa ----

class KappaTests(AlignmentTestCase):
    def test_cohens_kappa_known_values(self):
        # Hand-computed closed forms.
        # A: P,P,F,F  B: P,F,F,F -> po=3/4, pe=.5*.25+.5*.75=.5 -> kappa=.5
        kappa, po, pe, n = ja.cohens_kappa(
            [("PASS", "PASS"), ("PASS", "FAIL"), ("FAIL", "FAIL"), ("FAIL", "FAIL")])
        self.assertEqual(n, 4)
        self.assertAlmostEqual(po, 0.75)
        self.assertAlmostEqual(pe, 0.5)
        self.assertAlmostEqual(kappa, 0.5)
        # Perfect agreement -> 1.0
        kappa, _, _, _ = ja.cohens_kappa([("PASS", "PASS"), ("FAIL", "FAIL")])
        self.assertAlmostEqual(kappa, 1.0)
        # Degenerate marginals: both constant on PASS -> 1.0 by convention.
        kappa, po, pe, _ = ja.cohens_kappa([("PASS", "PASS"), ("PASS", "PASS")])
        self.assertAlmostEqual(pe, 1.0)
        self.assertAlmostEqual(kappa, 1.0)
        # Degenerate marginals with disagreement -> 0.0.
        kappa, _, _, _ = ja.cohens_kappa([("PASS", "PASS"), ("PASS", "FAIL")])
        self.assertEqual(kappa, 0.0)
        # Empty -> all None.
        self.assertEqual(ja.cohens_kappa([]), (None, None, None, 0))

    def test_interpretation_thresholds(self):
        self.assertIn("strong", ja.kappa_interpretation(0.85))
        self.assertIn("acceptable", ja.kappa_interpretation(0.7))
        self.assertIn("insufficient", ja.kappa_interpretation(0.4))
        self.assertIn("n/a", ja.kappa_interpretation(None))

    def _human_row(self, task_id, labeler, label, question="quality"):
        return {"task_id": task_id, "question": question, "label": label,
                "labeler": labeler, "label_kind": "human"}

    def test_kappa_computes_pairs_and_excludes_machine_rows(self):
        rows = [self._human_row(t, "alice", lab)
                for t, lab in ((1, "PASS"), (2, "FAIL"), (3, "PASS"), (4, "FAIL"))]
        rows += [self._human_row(t, "bob", lab)
                 for t, lab in ((1, "PASS"), (2, "FAIL"), (3, "FAIL"), (4, "PASS"))]
        # A machine row that would poison the math if it leaked in.
        rows.append({"task_id": 1, "question": "quality", "label": "FAIL",
                     "labeler": ja.MACHINE_LABELER, "label_kind": "machine"})
        ja.write_jsonl(self.labels_path, rows)
        code = self.run_main(["kappa"])
        self.assertEqual(code, 0, self.stderr())
        out = self.stdout()
        self.assertIn("alice vs bob", out)
        self.assertIn("n=4", out)
        self.assertIn("kappa=0.0000", out)  # po=pe=0.5 -> kappa=0
        self.assertNotIn("machine:outcome_regressions", out)

    def test_kappa_empty_subset_prints_backlog_not_error(self):
        ja.write_jsonl(self.labels_path, [
            self._human_row(1, "alice", "PASS"),
            self._human_row(2, "alice", "FAIL"),
            {"task_id": 1, "question": "regression_risk", "label": "PASS",
             "labeler": ja.MACHINE_LABELER, "label_kind": "machine"},
        ])
        code = self.run_main(["kappa"])
        self.assertEqual(code, 0, "backlog is not an error")
        out = self.stdout()
        self.assertIn("no double-labeled item(s)", out)
        self.assertIn("backlog", out.lower())

    def test_kappa_with_no_human_rows_at_all(self):
        code = self.run_main(["kappa"])
        self.assertEqual(code, 0)
        self.assertIn("no human label rows", self.stdout())


# --------------------------------------------------------------- metrics ---

class MetricTests(AlignmentTestCase):
    def test_confusion_matrix_positive_class_is_fail(self):
        tp, fp, tn, fn = ja.confusion_matrix([
            ("FAIL", "FAIL"),  # tp
            ("FAIL", "PASS"),  # fn
            ("PASS", "FAIL"),  # fp
            ("PASS", "PASS"),  # tn
        ])
        self.assertEqual((tp, fp, tn, fn), (1, 1, 1, 1))

    def test_metrics_hand_computed(self):
        # tp=3 fp=1 tn=2 fn=4: TPR=3/7, TNR=2/3, precision=3/4, F1=6/11.
        m = ja.metrics_from_counts(3, 1, 2, 4)
        self.assertEqual(m["n"], 10)
        self.assertAlmostEqual(m["tpr"], 3 / 7)
        self.assertAlmostEqual(m["tnr"], 2 / 3)
        self.assertAlmostEqual(m["precision"], 3 / 4)
        self.assertAlmostEqual(m["recall"], 3 / 7)
        self.assertAlmostEqual(m["f1"], 6 / 11)

    def test_undefined_rates_are_none_never_zero(self):
        # No FAIL-labeled items -> TPR/recall/F1 undefined.
        m = ja.metrics_from_counts(0, 0, 5, 0)
        self.assertIsNone(m["tpr"])
        self.assertIsNone(m["recall"])
        self.assertIsNone(m["f1"])
        self.assertEqual(m["tnr"], 1.0)
        # No predicted-FAIL items -> precision undefined.
        m = ja.metrics_from_counts(0, 0, 0, 3)
        self.assertIsNone(m["precision"])
        self.assertEqual(m["tpr"], 0.0)
        self.assertIsNone(m["f1"])
        # All zero -> everything undefined.
        m = ja.metrics_from_counts(0, 0, 0, 0)
        self.assertEqual(m["n"], 0)
        for key in ("tpr", "tnr", "precision", "recall", "f1"):
            self.assertIsNone(m[key])

    def test_wilson_bounds_known_values(self):
        lo, hi = ja.wilson95(5, 10)
        self.assertAlmostEqual(lo, 0.2366, delta=1e-3)
        self.assertAlmostEqual(hi, 0.7634, delta=1e-3)
        lo, hi = ja.wilson95(0, 10)
        self.assertAlmostEqual(lo, 0.0)
        self.assertAlmostEqual(hi, 0.2775, delta=1e-3)
        lo, hi = ja.wilson95(10, 10)
        self.assertAlmostEqual(hi, 1.0)
        self.assertGreater(lo, 0.6)
        self.assertIsNone(ja.wilson95(0, 0), "n=0 -> None, never 0/0")


    def test_parse_binary_answer_contract_and_fallback(self):
        self.assertEqual(ja.parse_binary_answer({"choice": "PASS"}), "PASS")
        self.assertEqual(ja.parse_binary_answer({"choice": "FAIL"}), "FAIL")
        # Documented fallback: noul >= 0.5 -> PASS (assumption 4).
        self.assertEqual(ja.parse_binary_answer({"noul": 0.7}), "PASS")
        self.assertEqual(ja.parse_binary_answer({"noul": 0.3}), "FAIL")
        self.assertEqual(ja.parse_binary_answer({"noul": 0.5}), "PASS")
        # Unusable answers blank (fail-soft per record).
        self.assertIsNone(ja.parse_binary_answer({"choice": "MAYBE"}))
        self.assertIsNone(ja.parse_binary_answer({}))
        self.assertIsNone(ja.parse_binary_answer("PASS"))
        self.assertIsNone(ja.parse_binary_answer(None))


# --------------------------------------------------------------- ingest ----

class IngestTests(AlignmentTestCase):
    INBOX_HEADER = "task_id\tquestion\tlabel"

    def write_inbox(self, body):
        path = os.path.join(self.tmp, "inbox.tsv")
        with open(path, "w", encoding="utf-8") as fh:
            fh.write(self.INBOX_HEADER + "\n" + body)
        return path

    def test_valid_rows_append_human_schema(self):
        inbox = self.write_inbox("2\tquality\tPASS\n3\tregression_risk\tFAIL\n")
        code = self.run_main(["ingest", inbox, "--labeler", "alice"])
        self.assertEqual(code, 0, self.stderr())
        rows = self.read_labels()
        self.assertEqual(len(rows), 2)
        for row in rows:
            self.assertEqual(row["label_kind"], "human")
            self.assertEqual(row["labeler"], "alice")
            self.assertEqual(row["split"], ja.split_for(row["task_id"]))
            self.assertEqual(row["rubric"], "v1")
        self.assertEqual(rows[0]["label"], "PASS")
        self.assertEqual(rows[1]["question"], "regression_risk")

    def test_blank_label_skips(self):
        inbox = self.write_inbox("2\tquality\t\n3\tquality\tPASS\n")
        code = self.run_main(["ingest", inbox, "--labeler", "alice"])
        self.assertEqual(code, 0, self.stderr())
        self.assertEqual(len(self.read_labels()), 1)
        self.assertIn("1 blank row(s) skipped", self.stdout())

    def test_bad_label_is_an_error_and_writes_nothing(self):
        inbox = self.write_inbox("2\tquality\tmaybe\n")
        code = self.run_main(["ingest", inbox, "--labeler", "alice"])
        self.assertEqual(code, 1)
        self.assertIn("not PASS/FAIL", self.stderr())
        self.assertEqual(self.read_labels(), [])

    def test_unknown_question_and_task_are_errors(self):
        inbox = self.write_inbox("2\tvibes\tPASS\n")
        self.assertEqual(self.run_main(["ingest", inbox, "--labeler", "a"]), 1)
        self.assertIn("unknown question", self.stderr())
        inbox = self.write_inbox("not-a-task\tquality\tPASS\n")
        self.assertEqual(self.run_main(["ingest", inbox, "--labeler", "a"]), 1)
        self.assertIn("unknown task", self.stderr())

    def test_bad_header_is_an_error(self):
        path = os.path.join(self.tmp, "bad.tsv")
        with open(path, "w", encoding="utf-8") as fh:
            fh.write("task\tq\tl\n2\tquality\tPASS\n")
        self.assertEqual(self.run_main(["ingest", path, "--labeler", "a"]), 1)
        self.assertIn("header", self.stderr())

    def test_duplicate_refused_without_force_allowed_with(self):
        inbox = self.write_inbox("2\tquality\tPASS\n")
        self.assertEqual(self.run_main(["ingest", inbox, "--labeler", "alice"]), 0)
        code = self.run_main(["ingest", inbox, "--labeler", "alice"])
        self.assertEqual(code, 1, "duplicate (task, question, labeler) refused")
        self.assertIn("duplicate", self.stderr())
        self.assertEqual(len(self.read_labels()), 1)
        code = self.run_main(["ingest", inbox, "--labeler", "alice", "--force"])
        self.assertEqual(code, 0)
        self.assertEqual(len(self.read_labels()), 2,
                         "--force appends; the latest human row wins")
        eff = ja.effective_labels(self.read_labels())
        self.assertEqual(eff[(2, "quality")]["label"], "PASS")


# ----------------------------------------------------------------- pack ----

class PackTests(AlignmentTestCase):
    def test_worksheet_carries_the_required_evidence_fields(self):
        self.write_export([
            make_record(1, regressions=[{"observed_sha": "443a2b7",
                                        "summary": "follow-up fix 443a2b7"}],
                       escalations=[{"reason": "budget_cap",
                                     "summary": "## 1. What is still failing"}]),
            make_record(5, state="Escalated",
                        findings=[make_finding(11, cls="human_question")]),
        ])
        code = self.run_main(["pack", self.export_path])
        self.assertEqual(code, 0, self.stderr())
        out = self.stdout()
        self.assertIn("target 100", out)
        self.assertIn("2/100", out)  # 2 tasks vs target
        # Locate the written pair.
        packs = os.listdir(self.packets_dir)
        worksheets = [p for p in packs if p.startswith("pack-")]
        inboxes = [p for p in packs if p.startswith("inbox-")]
        self.assertEqual(len(worksheets), 1)
        self.assertEqual(len(inboxes), 1)
        with open(os.path.join(self.packets_dir, worksheets[0]), encoding="utf-8") as fh:
            sheet = fh.read()
        # Evidence fields the labeler needs from the record alone.
        self.assertIn("do the thing", sheet, "prompt")
        self.assertIn("the plan body", sheet, "plan version body")
        self.assertIn("443a2b7", sheet, "outcome regression observed_sha")
        self.assertIn("budget_cap", sheet, "escalation summary")
        self.assertIn("human_question", sheet, "finding class")
        self.assertIn("the rationale text", sheet, "finding rationale excerpt")
        self.assertIn("trace bodies do NOT ship in exports", sheet)
        self.assertIn("/traces/task-1.trace.txt", sheet, "trace_path reference")
        self.assertIn("split: dev", sheet, "split printed per task")
        self.assertIn("split: test", sheet, "split printed per task")
        # Inbox: one row per task x question, label column blank.
        with open(os.path.join(self.packets_dir, inboxes[0]), encoding="utf-8") as fh:
            lines = [line.rstrip("\n") for line in fh if line.strip()]
        self.assertEqual(lines[0], "task_id\tquestion\tlabel")
        self.assertEqual(len(lines), 1 + 2 * 3)
        for line in lines[1:]:
            cells = line.split("\t")
            self.assertEqual(len(cells), 3)
            self.assertEqual(cells[2], "", "label column blank for the human")

    def test_pack_reports_label_progress(self):
        self.write_export([make_record(1, merged_at=iso_days_ago(14))])
        self.run_main(["seed", self.export_path])  # 1 machine row on file
        self.run_main(["pack", self.export_path])
        out = self.stdout()
        self.assertIn("labels on file for these tasks: 1 item(s)", out)
        self.assertIn("regression_risk 1", out)
        self.assertIn("missing 2 of 3 slots", out)


# ------------------------------------------------------- argv + report ----

class EntryTests(AlignmentTestCase):
    def test_normalize_argv_accepts_both_shapes(self):
        self.assertEqual(
            ja.normalize_argv(["seed", "x.jsonl"]), ["seed", "x.jsonl"])
        self.assertEqual(
            ja.normalize_argv(["x.jsonl", "seed"]), ["seed", "x.jsonl"])
        self.assertEqual(
            ja.normalize_argv(["x.jsonl", "report", "--split", "all"]),
            ["report", "x.jsonl", "--split", "all"])
        # A first word that is neither subcommand nor export stays put
        # (argparse reports the real error).
        self.assertEqual(ja.normalize_argv(["bogus"]), ["bogus"])

    def test_report_without_labeled_items_is_offline_clean(self):
        self.write_export([make_record(1, merged_at=iso_days_ago(14))])
        code = self.run_main(["report", self.export_path,
                              "--base-url", "http://127.0.0.1:9/v1"])
        self.assertEqual(code, 0, "nothing labeled -> backlog note, no endpoint")
        self.assertIn("nothing to judge", self.stdout())

    def test_report_preflight_fails_soft_exit_2(self):
        self.write_export([make_record(1, merged_at=iso_days_ago(14))])
        self.run_main(["seed", self.export_path])  # regression_risk labeled
        code = self.run_main(["report", self.export_path,
                              "--base-url", "http://127.0.0.1:9/v1"])
        self.assertEqual(code, 2, "unreachable endpoint -> exit 2 before any call")
        self.assertIn("unreachable", self.stderr())

    def test_report_human_only_skips_machine_seeds(self):
        # Machine-only labels + --human-only -> nothing to judge, exit 0
        # without touching the endpoint.
        self.write_export([make_record(1, merged_at=iso_days_ago(14))])
        self.run_main(["seed", self.export_path])
        code = self.run_main(["report", self.export_path, "--human-only",
                              "--base-url", "http://127.0.0.1:9/v1"])
        self.assertEqual(code, 0)
        self.assertIn("nothing to judge", self.stdout())


class FindingsTests(AlignmentTestCase):
    def test_findings_reports_precision_tranche_with_lower_bound(self):
        self.write_export([
            make_record(1, state="Merged", merged_at=iso_days_ago(14),
                        findings=[
                            make_finding(1, reviewer="correctness",
                                         cls="false_positive",
                                         reclassified_by="stirmmy"),
                            make_finding(2, reviewer="correctness"),
                            make_finding(3, reviewer="security",
                                         cls="false_positive", reclassified_by=None),
                        ]),
        ])
        code = self.run_main(["findings", self.export_path])
        self.assertEqual(code, 0, self.stderr())
        out = self.stdout()
        self.assertIn("correctness", out)
        self.assertIn("findings=2", out)
        self.assertIn("human-FP=1", out)
        self.assertIn("fp-rate=0.5000", out)
        self.assertIn("security", out)
        self.assertIn("self-filed-FP(excluded)=1", out)
        self.assertIn("LOWER BOUND", out)
        self.assertIn("G3/G11", out, "recall side named, not faked")


if __name__ == "__main__":
    unittest.main(verbosity=2)