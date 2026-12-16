#!/usr/bin/env python3
"""Pinned behavior of the judge digest's cost/latency inputs (scripts/judge_openjev.py).

stdlib unittest only (NO pytest): run with plain `python3 scripts/test_judge_openjev.py`
from the repo root or the scripts/ directory — the sibling judge is discovered
beside this file, the same way test_check_pr_policy.py discovers its judge.

G12 (gap report 2026-12-14, cost/latency bucket): the digest carries
tokens_total/duration_secs_total summed over runs[], and the TSV report gains
both columns. The load-bearing contract is UNKNOWN-vs-ZERO: a field no run
carries (pre-2026-12-15 exports have no duration_secs key; unfinished runs
carry nulls) stays None and renders an EMPTY cell — never 0, never "None".
"""

import importlib.util
import os
import unittest

_HERE = os.path.dirname(os.path.abspath(__file__))


def _load_judge():
    path = os.path.join(_HERE, "judge_openjev.py")
    spec = importlib.util.spec_from_file_location("judge_under_test", path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


judge = _load_judge()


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