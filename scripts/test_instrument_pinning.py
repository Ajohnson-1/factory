#!/usr/bin/env python3
"""Contract pin for gap G6: instrument identity on every judge score.

stdlib unittest only (NO pytest): run `python3 scripts/test_instrument_pinning.py`
from the checkout — same convention as test_check_pr_policy.py. All tests are
offline; run_cases is driven through monkeypatched fakes, restored in tearDown.

What is pinned:
- instrument_sha(): deterministic, text-sensitive, dict-key-order-insensitive
  (sort_keys), list-order-sensitive — the canonical-JSON contract both
  instruments' shas rest on.
- judge_openjev: INSTRUCTIONS_SHA is DERIVED from the instrument text at
  import (never hardcoded) and moves when ONE criterion moves (the
  anti-silent-drift guard); RUBRIC_VERSION matches v<N>-<YYYY-MM-DD>;
  TSV_COLUMNS order; tsv_row() places model/instructions_sha/rubric_version
  at the declared positions, pins fail-soft (empty-score) rows, and appends
  rank_score last under post_hoc.
- run_eval: its own derived sha (different from the judge's — different
  instrument), version format, and run_cases() printing one instrument
  header plus the three pins on every case-attributed line (PASS and
  out-of-band FAIL with the JUDGE DRIFT marker still last; the malformed-
  JSONL line, which attributes no score, stays unpinned).
"""

import contextlib
import copy
import hashlib
import io
import json
import os
import re
import sys
import tempfile
import unittest

_HERE = os.path.dirname(os.path.abspath(__file__))
if _HERE not in sys.path:
    sys.path.insert(0, _HERE)

import judge_openjev
import run_eval

JUDGE = judge_openjev
EVAL = run_eval

VERSION_RE = re.compile(r"^v\d+-\d{4}-\d{2}-\d{2}$")
HEX64_RE = re.compile(r"^[0-9a-f]{64}$")


def fake_record(**over):
    rec = {"task_id": "task-1", "repo": "discordmod", "tier": "3",
           "state": "Merged"}
    rec.update(over)
    return rec


def fake_score(**over):
    sc = {"quality": "8", "plan_accuracy": "7", "regression_risk": "9",
          "verdict": "good", "rationale": "openjev: quality=8/10 | verdict=good"}
    sc.update(over)
    return sc


class InstrumentShaTest(unittest.TestCase):
    """The shared helper's canonical-JSON contract."""

    def test_deterministic(self):
        self.assertEqual(JUDGE.instrument_sha("a", "b"),
                         JUDGE.instrument_sha("a", "b"))

    def test_text_sensitive(self):
        self.assertNotEqual(JUDGE.instrument_sha("a", "b"),
                            JUDGE.instrument_sha("a", "b2"))

    def test_dict_key_order_insensitive(self):
        self.assertEqual(JUDGE.instrument_sha({"x": 1, "y": 2}),
                         JUDGE.instrument_sha({"y": 2, "x": 1}))

    def test_list_order_sensitive(self):
        self.assertNotEqual(JUDGE.instrument_sha(["a", "b"]),
                            JUDGE.instrument_sha(["b", "a"]))


class JudgePinningTest(unittest.TestCase):
    """judge_openjev: derived sha, version format, TSV shape."""

    def test_sha_derived_from_instrument_text(self):
        expected = hashlib.sha256(json.dumps(
            [JUDGE.RUBRIC_INSTRUCTIONS, JUDGE.QUESTIONS],
            sort_keys=True, ensure_ascii=False, separators=(",", ":")
        ).encode("utf-8")).hexdigest()
        self.assertEqual(JUDGE.INSTRUCTIONS_SHA, expected)
        self.assertRegex(JUDGE.INSTRUCTIONS_SHA, HEX64_RE)

    def test_sha_moves_when_one_criterion_moves(self):
        questions = copy.deepcopy(JUDGE.QUESTIONS)
        criteria = questions["quality"]["criteria"]
        criteria[2] = criteria[2] + " (reworded)"
        self.assertNotEqual(
            JUDGE.instrument_sha(JUDGE.RUBRIC_INSTRUCTIONS, questions),
            JUDGE.INSTRUCTIONS_SHA)

    def test_version_format(self):
        self.assertRegex(JUDGE.RUBRIC_VERSION, VERSION_RE)

    def test_tsv_columns_order(self):
        self.assertEqual(JUDGE.TSV_COLUMNS, [
            "task_id", "repo", "tier", "state", "model", "instructions_sha",
            "rubric_version", "quality", "plan_accuracy", "regression_risk",
            "verdict", "rationale",
        ])

    def test_tsv_row_positions_and_pins(self):
        cols = list(JUDGE.TSV_COLUMNS)
        cells = JUDGE.tsv_row(fake_record(), fake_score(), cols,
                              "TestModel").split("\t")
        self.assertEqual(len(cells), len(cols))
        self.assertEqual(cells[:4], ["task-1", "discordmod", "3", "Merged"])
        self.assertEqual(cells[4], "TestModel")
        self.assertEqual(cells[5], JUDGE.INSTRUCTIONS_SHA)
        self.assertEqual(cells[6], JUDGE.RUBRIC_VERSION)
        self.assertEqual(cells[7], "8")
        self.assertEqual(cells[8], "7")
        self.assertEqual(cells[9], "9")
        self.assertEqual(cells[10], "good")
        self.assertTrue(cells[11].startswith("openjev:"))

    def test_tsv_row_pins_failsoft_rows(self):
        blank = {"quality": "", "plan_accuracy": "", "regression_risk": "",
                 "verdict": "", "rationale": "[judge request failed: boom]"}
        cols = list(JUDGE.TSV_COLUMNS)
        cells = JUDGE.tsv_row(fake_record(), blank, cols,
                              "TestModel").split("\t")
        self.assertEqual(cells[4], "TestModel")
        self.assertEqual(cells[5], JUDGE.INSTRUCTIONS_SHA)
        self.assertEqual(cells[6], JUDGE.RUBRIC_VERSION)
        self.assertEqual(cells[7:10], ["", "", ""])
        self.assertEqual(cells[11], "[judge request failed: boom]")

    def test_tsv_row_post_hoc_appends_rank_score_last(self):
        cols = list(JUDGE.TSV_COLUMNS) + ["rank_score"]
        cells = JUDGE.tsv_row(fake_record(), fake_score(), cols, "TestModel",
                              post_hoc=True,
                              weights=(1.0, 1.0, 1.0)).split("\t")
        self.assertEqual(len(cells), len(cols))
        self.assertEqual(cells[-1], "8")  # (8+7+9)/3, renormalized
        self.assertEqual(cells[5], JUDGE.INSTRUCTIONS_SHA)
        self.assertEqual(cells[6], JUDGE.RUBRIC_VERSION)


class EvalPinningTest(unittest.TestCase):
    """run_eval: own derived instrument identity."""

    def test_sha_derived_and_distinct_from_judge(self):
        expected = JUDGE.instrument_sha(EVAL.SERVER_INSTRUCTIONS,
                                        EVAL.PROBE_INSTRUCTIONS)
        self.assertEqual(EVAL.INSTRUCTIONS_SHA, expected)
        self.assertRegex(EVAL.INSTRUCTIONS_SHA, HEX64_RE)
        self.assertNotEqual(EVAL.INSTRUCTIONS_SHA, JUDGE.INSTRUCTIONS_SHA)

    def test_version_format(self):
        self.assertRegex(EVAL.RUBRIC_VERSION, VERSION_RE)


class RunCasesPinningTest(unittest.TestCase):
    """run_cases() output shape through fakes — no network."""

    def setUp(self):
        self._saved = {}
        self._patch("http_get_json", self.fake_get)
        self._patch("http_post_json", self.fake_post)
        self._patch("resolve_api_key", lambda: "test-key")
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.cases_path = os.path.join(self._tmp.name, "cases.jsonl")
        with open(self.cases_path, "w", encoding="utf-8") as fh:
            # in-band PASS: MANUAL -> low band [0.00, 0.45), fake score 0.10
            fh.write(json.dumps({"id": "case-pass", "kind": "MANUAL",
                                 "title": "docs approve",
                                 "verdictText": "clean"}) + "\n")
            # out-of-band FAIL: VERIFY:FAIL -> high band [0.72, 1.001), 0.20
            fh.write(json.dumps({"id": "case-fail", "kind": "VERIFY:FAIL",
                                 "title": "ci red",
                                 "verdictText": "broken"}) + "\n")
            # malformed line: identifies a file line, attributes no score,
            # must stay UNPINNED
            fh.write('{"id": "case-broken"\n')

    def tearDown(self):
        for name, value in self._saved.items():
            setattr(EVAL, name, value)

    def _patch(self, name, value):
        self._saved[name] = getattr(EVAL, name)
        setattr(EVAL, name, value)

    def fake_get(self, url, timeout, api_key=None):
        return {"data": [{"id": EVAL.DEFAULT_MODEL}]}

    def fake_post(self, url, payload, timeout, api_key=None):
        noul = 0.10 if "docs approve" in payload["state"]["message"] else 0.20
        return {"answers": {"probe": {"noul": noul}}}

    def test_header_and_every_case_line_pinned(self):
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            code = EVAL.run_cases("http://fake.invalid/v1", self.cases_path)
        self.assertEqual(code, 1)  # the out-of-band FAIL + malformed line
        lines = buf.getvalue().splitlines()

        pin = "model=%s instructions_sha=%s rubric_version=%s" % (
            EVAL.DEFAULT_MODEL, EVAL.INSTRUCTIONS_SHA, EVAL.RUBRIC_VERSION)

        # exactly one instrument header, printed after the model-up gate
        gate = [i for i, l in enumerate(lines)
                if l.startswith("cases: decision model ")][0]
        headers = [i for i, l in enumerate(lines)
                   if l.startswith("cases: instrument ")]
        self.assertEqual(len(headers), 1)
        self.assertEqual(lines[headers[0]], "cases: instrument " + pin)
        self.assertEqual(headers[0], gate + 1)

        # PASS + FAIL case lines carry the three pins
        case_lines = [l for l in lines if re.match(r"^cases: (PASS|FAIL|SKIP) case-", l)]
        self.assertEqual(len(case_lines), 2)
        self.assertTrue(case_lines[0].startswith("cases: PASS case-pass"))
        self.assertIn(pin, case_lines[0])
        self.assertTrue(case_lines[1].startswith("cases: FAIL case-fail"))
        self.assertIn(pin, case_lines[1])
        # drift marker still last on the out-of-band FAIL
        self.assertTrue(case_lines[1].endswith(
            "<- JUDGE DRIFT: retune or investigate"))

        # the malformed-JSONL line attributes no score: unpinned
        malformed = [l for l in lines if "malformed JSONL line" in l]
        self.assertEqual(len(malformed), 1)
        self.assertNotIn("instructions_sha", malformed[0])


if __name__ == "__main__":
    unittest.main()