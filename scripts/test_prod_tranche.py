#!/usr/bin/env python3
"""Contract tests for the G9 production tranche (scripts/prod_tranche.py).

stdlib unittest only (NO pytest), same shape as test_check_pr_policy.py:

    python3 scripts/test_prod_tranche.py

Offline and deterministic: the e2e cases serve a FAKE OpenJev-shaped
endpoint on 127.0.0.1 (GET /v1/models + POST /v1/systemone, the documented
typed-answer shape) — no LAN host, no live judge. The judge subprocess
inherits OPENJEV_MODEL=fake-model (restored in tearDown).

The instrument pin (InstrumentPin) is the fixed-instrument discipline made
mechanical: RUBRIC_INSTRUCTIONS / QUESTIONS / build_digest hashes pinned
to values generated from judge_openjev.py BEFORE the --report flag was
added. If anyone rewords the instrument without updating the pins
deliberately, these tests fail.
"""

import contextlib
import hashlib
import json
import os
import shutil
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import judge_openjev as judge
import prod_tranche


def _synthetic_records(n=5):
    """Minimal export-shaped records (the keys build_digest/read_records use)."""
    records = []
    for i in range(1, n + 1):
        records.append({
            "task_id": i,
            "repo": "discordmod",
            "prompt": "tranche e2e fixture %d" % i,
            "tier": "Tier1",
            "state": "Merged",
            "events": [],
            "plan_versions": [],
            "runs": [],
            "findings": [],
            "verdicts": [],
            "escalations": [],
            "outcome_regressions": [],
        })
    return records


def _write_export(path, records):
    with open(path, "w", encoding="utf-8") as fh:
        for record in records:
            fh.write(json.dumps(record, ensure_ascii=False) + "\n")


@contextlib.contextmanager
def captured_streams():
    """Capture fd 1/2 — in-process prints AND the judge subprocess output.

    Yields (stdout_path, stderr_path); read them after the block.
    """
    out_fd, out_path = tempfile.mkstemp(prefix="tranche-out-")
    err_fd, err_path = tempfile.mkstemp(prefix="tranche-err-")
    saved_out = os.dup(1)
    saved_err = os.dup(2)
    try:
        os.dup2(out_fd, 1)
        os.dup2(err_fd, 2)
        os.close(out_fd)
        os.close(err_fd)
        yield out_path, err_path
    finally:
        sys.stdout.flush()
        sys.stderr.flush()
        os.dup2(saved_out, 1)
        os.dup2(saved_err, 2)
        os.close(saved_out)
        os.close(saved_err)


def _read(path):
    with open(path, "r", encoding="utf-8", errors="replace") as fh:
        return fh.read()


class _FakeJudgeHandler(BaseHTTPRequestHandler):
    """Serves the documented systemone contract; verdicts cycle per request.

    state (set per test): {"n": request count, "verdicts": [cycle]}.
    Scores are FIXED (quality level 3, plan_accuracy 4, regression_risk 1
    on the 5-level rubrics) so the e2e means are exact: 3/4*10=7.5,
    4/4*10=10, 1/4*10=2.5.
    """

    state = None

    def log_message(self, fmt, *args):
        pass  # silence per-request logging

    def _send(self, code, obj):
        body = json.dumps(obj).encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path.rstrip("/") == "/v1/models":
            self._send(200, {"data": [{"id": "fake-model"}]})
            return
        self._send(404, {"error": "not found"})

    def do_POST(self):
        if self.path.rstrip("/") != "/v1/systemone":
            self._send(404, {"error": "not found"})
            return
        length = int(self.headers.get("Content-Length") or 0)
        try:
            payload = json.loads(self.rfile.read(length) or b"{}")
        except ValueError:
            self._send(400, {"error": "bad json"})
            return
        if not isinstance(payload.get("questions"), dict) or \
                not isinstance(payload.get("state"), dict):
            self._send(400, {"error": "bad systemone request shape"})
            return
        n = self.state["n"]
        self.state["n"] = n + 1
        verdict = self.state["verdicts"][n % len(self.state["verdicts"])]
        self._send(200, {
            "model": payload.get("model", "fake-model"),
            "answers": {
                "quality": {"score": 3, "confidence": 0.9},
                "plan_accuracy": {"score": 4, "confidence": 0.8},
                "regression_risk": {"score": 1, "confidence": 0.7},
                "verdict": {"choice": verdict, "confidence": 0.95},
            },
            "usage": {},
        })


class _FakeServerCase(unittest.TestCase):
    """Starts the fake judge on 127.0.0.1:0; OPENJEV_MODEL=fake-model."""

    def setUp(self):
        self._saved_model = os.environ.get("OPENJEV_MODEL")
        os.environ["OPENJEV_MODEL"] = "fake-model"
        _FakeJudgeHandler.state = {
            "n": 0,
            "verdicts": ["good", "good", "borderline", "bad", "good"],
        }
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), _FakeJudgeHandler)
        self.base_url = "http://127.0.0.1:%d/v1" % self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever,
                                       daemon=True)
        self.thread.start()
        self.addCleanup(self._shutdown)

    def _shutdown(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)
        if self._saved_model is None:
            os.environ.pop("OPENJEV_MODEL", None)
        else:
            os.environ["OPENJEV_MODEL"] = self._saved_model


class SampleSize(unittest.TestCase):
    def test_floor_one(self):
        self.assertEqual(prod_tranche.sample_size(10, 0.05), 1)

    def test_five_percent_of_100(self):
        self.assertEqual(prod_tranche.sample_size(100, 0.05), 5)

    def test_ceil(self):
        self.assertEqual(prod_tranche.sample_size(7, 0.10), 1)

    def test_empty_population_zero(self):
        self.assertEqual(prod_tranche.sample_size(0, 0.05), 0)

    def test_exact_despite_binary_float(self):
        # 0.07 * 100 is 7.000000000000001 in binary floats — the Decimal
        # path must still say 7, not 8.
        self.assertEqual(prod_tranche.sample_size(100, 0.07), 7)

    def test_band_warning(self):
        self.assertTrue(prod_tranche.band_warning(0.25))
        self.assertTrue(prod_tranche.band_warning(0.005))
        self.assertTrue(prod_tranche.band_warning(1.0))
        self.assertFalse(prod_tranche.band_warning(0.05))
        self.assertFalse(prod_tranche.band_warning(0.01))
        self.assertFalse(prod_tranche.band_warning(0.10))


class FractionValidation(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="tranche-val-")
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.export_path = os.path.join(self.tmp, "tranche-val.jsonl")
        _write_export(self.export_path, _synthetic_records(2))

    def _run(self, *extra, env=None):
        argv = ["--export", self.export_path,
                "--report", os.path.join(self.tmp, "r.tsv"),
                "--summary", os.path.join(self.tmp, "s.tsv")] + list(extra)
        saved = {}
        for key, value in (env or {}).items():
            saved[key] = os.environ.get(key)
            if value is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = value
        try:
            with captured_streams() as (out_path, err_path):
                rc = prod_tranche.main(argv)
            return rc, _read(out_path), _read(err_path)
        finally:
            for key, value in saved.items():
                if value is None:
                    os.environ.pop(key, None)
                else:
                    os.environ[key] = value

    def test_zero_fraction_exit2(self):
        rc, _, err = self._run("--fraction", "0")
        self.assertEqual(rc, 2)
        self.assertIn("fraction must be in (0, 1]", err)

    def test_negative_fraction_exit2(self):
        rc, _, _ = self._run("--fraction", "-0.1")
        self.assertEqual(rc, 2)

    def test_above_one_exit2(self):
        rc, _, _ = self._run("--fraction", "1.5")
        self.assertEqual(rc, 2)

    def test_unparsable_fraction_exit2(self):
        rc, _, err = self._run("--fraction", "abc")
        self.assertEqual(rc, 2)
        self.assertIn("fraction must be a number", err)

    def test_env_zero_exit2(self):
        # FACTORY_EVAL_SAMPLE_FRACTION=0 -> exit 2, no service impact.
        rc, _, err = self._run(env={"FACTORY_EVAL_SAMPLE_FRACTION": "0"})
        self.assertEqual(rc, 2)
        self.assertIn("fraction", err)

    def test_missing_export_exit2(self):
        argv = ["--export", os.path.join(self.tmp, "nope.jsonl"),
                "--report", os.path.join(self.tmp, "r.tsv"),
                "--summary", os.path.join(self.tmp, "s.tsv")]
        with captured_streams() as (out_path, err_path):
            rc = prod_tranche.main(argv)
        self.assertEqual(rc, 2)
        self.assertIn("export not found", _read(err_path))
        self.assertFalse(os.path.exists(os.path.join(self.tmp, "s.tsv")))


class SelectionDeterminism(unittest.TestCase):
    def setUp(self):
        self.records = _synthetic_records(20)

    def test_same_day_stamp_and_fraction_reproduce(self):
        a = prod_tranche.select_sample(self.records, 5, "20261216T000000Z", 0.05)
        b = prod_tranche.select_sample(self.records, 5, "20261216T235959Z", 0.05)
        self.assertEqual([r["task_id"] for r in a],
                         [r["task_id"] for r in b])

    def test_membership_and_k_respected(self):
        sampled = prod_tranche.select_sample(self.records, 3,
                                             "20261216T000000Z", 0.15)
        ids = [r["task_id"] for r in sampled]
        self.assertEqual(len(ids), 3)
        self.assertTrue(set(ids) <= set(r["task_id"] for r in self.records))
        self.assertEqual(ids, sorted(ids))

    def test_k_ge_population_takes_all_sorted(self):
        sampled = prod_tranche.select_sample(self.records, 25,
                                             "20261216T000000Z", 1.0)
        self.assertEqual([r["task_id"] for r in sampled], list(range(1, 21)))


class Summarize(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="tranche-sum-")
        self.addCleanup(shutil.rmtree, self.tmp, True)

    def _write_report(self, rows):
        path = os.path.join(self.tmp, "report.tsv")
        with open(path, "w", encoding="utf-8") as fh:
            fh.write("\t".join(judge.TSV_COLUMNS) + "\n")
            for row in rows:
                fh.write("\t".join(row) + "\n")
        return path

    def test_counts_and_means_with_blanks(self):
        rows = [
            ["1", "discordmod", "Tier1", "Merged", "7.5", "10", "2.5",
             "good", "openjev: fixture"],
            ["2", "discordmod", "Tier1", "Merged", "10", "7.5", "5",
             "good", "openjev: fixture"],
            ["3", "factory", "Tier1", "Escalated", "2.5", "5", "10",
             "borderline", "openjev: fixture"],
            ["4", "factory", "Tier2", "Received", "5", "2.5", "7.5",
             "bad", "openjev: fixture"],
            # blank verdict (not scored) + blank score cells (skipped):
            ["5", "factory", "Tier1", "Planning", "", "10", "", "",
             "openjev: fixture"],
        ]
        summary = prod_tranche.summarize_report(self._write_report(rows))
        self.assertEqual(summary["scored"], 4)
        self.assertEqual(summary["good"], 2)
        self.assertEqual(summary["borderline"], 1)
        self.assertEqual(summary["bad"], 1)
        self.assertEqual(summary["quality_mean"], "6.25")  # (7.5+10+2.5+5)/4
        self.assertEqual(summary["plan_accuracy_mean"], "7")  # 35/5
        self.assertEqual(summary["regression_risk_mean"], "6.25")

    def test_empty_body_zeros(self):
        summary = prod_tranche.summarize_report(self._write_report([]))
        for key in ("scored", "good", "borderline", "bad"):
            self.assertEqual(summary[key], 0)
        for key in ("quality_mean", "plan_accuracy_mean",
                    "regression_risk_mean"):
            self.assertEqual(summary[key], "")


class E2EFakeJudge(_FakeServerCase):
    def test_full_tranche_rc0_exact_report_and_summary(self):
        tmp = tempfile.mkdtemp(prefix="tranche-e2e-")
        self.addCleanup(shutil.rmtree, tmp, True)
        export_path = os.path.join(tmp, "tranche-e2e.jsonl")
        _write_export(export_path, _synthetic_records(5))
        report_path = os.path.join(tmp, "prod-report.tsv")
        summary_path = os.path.join(tmp, "summary.tsv")

        with captured_streams() as (out_path, err_path):
            rc = prod_tranche.main([
                "--export", export_path,
                "--stamp", "20261216T000000Z",
                "--fraction", "1.0",
                "--report", report_path,
                "--summary", summary_path,
                "--base-url", self.base_url,
            ])
        self.assertEqual(rc, 0)

        # sampled file: all 5, sorted by task_id, next to the export.
        sampled_path = prod_tranche.sampled_path_for(export_path)
        self.assertTrue(os.path.isfile(sampled_path))
        with open(sampled_path, encoding="utf-8") as fh:
            sampled_ids = [json.loads(line)["task_id"]
                           for line in fh if line.strip()]
        self.assertEqual(sampled_ids, [1, 2, 3, 4, 5])

        # report: judge header + 5 rows, exact score/verdict values.
        with open(report_path, encoding="utf-8") as fh:
            rows = [line.rstrip("\n").split("\t") for line in fh if line.strip()]
        self.assertEqual(rows[0], judge.TSV_COLUMNS)
        self.assertEqual(len(rows), 6)
        for row in rows[1:]:
            self.assertEqual(row[4], "7.5")  # quality level 3 -> 3/4*10
            self.assertEqual(row[5], "10")   # plan_accuracy level 4 -> 4/4*10
            self.assertEqual(row[6], "2.5")  # regression_risk level 1 -> 1/4*10
        verdicts = [row[7] for row in rows[1:]]
        self.assertEqual(verdicts, ["good", "good", "borderline", "bad", "good"])

        # summary: header on creation + one exact row.
        with open(summary_path, encoding="utf-8") as fh:
            lines = fh.read().splitlines()
        self.assertEqual(lines[0], "\t".join(prod_tranche.SUMMARY_COLUMNS))
        self.assertEqual(lines[1], "\t".join([
            "20261216T000000Z", "1", "5", "5", "5", "3", "1", "1",
            "7.5", "10", "2.5", report_path]))

        # stdout: the one greppable summary line.
        stdout = _read(out_path)
        self.assertIn("prod-tranche: stamp=20261216T000000Z", stdout)
        for fragment in ("population=5", "sampled=5", "scored=5",
                         "good=3", "borderline=1", "bad=1",
                         "quality_mean=7.5", "plan_accuracy_mean=10",
                         "regression_risk_mean=2.5",
                         "report=%s" % report_path):
            self.assertIn(fragment, stdout)


class E2EDeadEndpoint(unittest.TestCase):
    def test_judge_down_rc2_no_summary_row(self):
        tmp = tempfile.mkdtemp(prefix="tranche-dead-")
        self.addCleanup(shutil.rmtree, tmp, True)
        export_path = os.path.join(tmp, "tranche-dead.jsonl")
        _write_export(export_path, _synthetic_records(5))
        report_path = os.path.join(tmp, "prod-report.tsv")
        summary_path = os.path.join(tmp, "summary.tsv")

        with captured_streams() as (out_path, err_path):
            rc = prod_tranche.main([
                "--export", export_path,
                "--fraction", "1.0",
                "--report", report_path,
                "--summary", summary_path,
                "--base-url", "http://127.0.0.1:9/v1",
            ])
        self.assertEqual(rc, 2)
        self.assertIn("unreachable", _read(err_path))
        # fail-soft: nothing appended, nothing written.
        self.assertFalse(os.path.exists(summary_path))
        self.assertFalse(os.path.exists(report_path))


class EmptyExport(unittest.TestCase):
    def test_zero_records_no_judge_call_zero_summary_row(self):
        tmp = tempfile.mkdtemp(prefix="tranche-empty-")
        self.addCleanup(shutil.rmtree, tmp, True)
        export_path = os.path.join(tmp, "tranche-empty.jsonl")
        open(export_path, "w").close()  # 0 records
        report_path = os.path.join(tmp, "prod-report.tsv")
        summary_path = os.path.join(tmp, "summary.tsv")

        calls = []
        original = prod_tranche.run_judge

        def _record_call(*args, **kwargs):
            calls.append((args, kwargs))
            return 0

        prod_tranche.run_judge = _record_call
        self.addCleanup(setattr, prod_tranche, "run_judge", original)

        with captured_streams() as (out_path, err_path):
            rc = prod_tranche.main([
                "--export", export_path,
                "--stamp", "20261216T000000Z",
                "--fraction", "0.05",
                "--report", report_path,
                "--summary", summary_path,
            ])
        self.assertEqual(rc, 0)
        self.assertEqual(calls, [])  # the judge must never be called
        self.assertIn("nothing to judge", _read(out_path))
        self.assertFalse(os.path.exists(report_path))
        self.assertFalse(os.path.exists(prod_tranche.sampled_path_for(export_path)))
        with open(summary_path, encoding="utf-8") as fh:
            lines = fh.read().splitlines()
        self.assertEqual(lines[0], "\t".join(prod_tranche.SUMMARY_COLUMNS))
        self.assertEqual(lines[1], "\t".join([
            "20261216T000000Z", "0.05", "0", "0", "0", "0", "0", "0",
            "", "", "", ""]))


class InstrumentPin(unittest.TestCase):
    """The fixed-instrument discipline, made mechanical.

    Hashes generated from judge_openjev.py BEFORE the --report flag was
    added (task 60, plan hash 12392604...). If any of these fails, the
    instrument changed: rewording RUBRIC_INSTRUCTIONS / QUESTIONS /
    build_digest is a deliberate act — update these pins in the same
    commit and say so in the PR body; every past report (manual and
    scheduled) was scored with the old text.
    """

    SYNTHETIC_RECORD = {
        "task_id": 42,
        "repo": "discordmod",
        "prompt": "pin fixture: verify the digest shape never drifts",
        "tier": "standard",
        "state": "Merged",
        "events": [
            {"seq": 1, "dedup_key": "e1", "at": "2026-12-01T00:00:00Z",
             "event": {"type": "scope_drift"}},
            {"seq": 2, "dedup_key": "e2", "at": "2026-12-01T00:01:00Z",
             "event": {"type": "escalation_raised"}},
            "bare_scope_drift_string",
        ],
        "plan_versions": [{"id": 1}, {"id": 2}],
        "runs": [{"id": "run-1"}],
        "findings": [
            {"id": "f1", "head_sha": "abc123",
             "finding": {"severity": "major", "summary": "pin"}},
            {"id": "f2", "head_sha": "abc123", "finding": {"severity": "minor"}},
        ],
        "verdicts": [
            {"reviewer": "qa", "head_sha": "abc123", "approved": True},
            {"reviewer": "security", "head_sha": "abc123", "approved": False},
        ],
        "escalations": [{"reason": "budget_cap", "summary": "pin fixture escalation"}],
        "outcome_regressions": [
            {"seq": 9, "event": {"type": "OutcomeRegression",
                                 "detail": "post-merge test failed"}}],
    }

    RUBRIC_SHA256 = "b1f1f57f92764a5b99b478a5f92a683c9d980f95cda118ac222020c430efe48f"
    QUESTIONS_SHA256 = "815599abc7c3a1372048160c87c26c1cca10a184aba57c55505a077a1784cb1d"
    DIGEST_SHA256 = "b7c8f773f6754c29977eff882de120bec5be967c63155e5f9d933b820495bee4"

    def _sha(self, text):
        return hashlib.sha256(text.encode("utf-8")).hexdigest()

    def test_rubric_instructions_pinned(self):
        self.assertEqual(self._sha(judge.RUBRIC_INSTRUCTIONS), self.RUBRIC_SHA256,
                         "RUBRIC_INSTRUCTIONS changed — update the pin "
                         "deliberately (see this class docstring)")

    def test_questions_pinned(self):
        canon = json.dumps(judge.QUESTIONS, sort_keys=True, ensure_ascii=False)
        self.assertEqual(self._sha(canon), self.QUESTIONS_SHA256,
                         "QUESTIONS changed — update the pin deliberately "
                         "(see this class docstring)")

    def test_build_digest_pinned(self):
        canon = json.dumps(judge.build_digest(self.SYNTHETIC_RECORD),
                           sort_keys=True, ensure_ascii=False)
        self.assertEqual(self._sha(canon), self.DIGEST_SHA256,
                         "build_digest changed — update the pin deliberately "
                         "(see this class docstring)")


if __name__ == "__main__":
    unittest.main(verbosity=2)