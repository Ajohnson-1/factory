#!/usr/bin/env python3
"""Pinned behavior of the standing error-analysis tool (scripts/error_analysis.py).

Six groups, stdlib unittest, plain `python3 scripts/test_error_analysis.py`
(no docker, no network — the scripts/test_check_pr_policy.py precedent):

1. Taxonomy drift guard — parse crates/factory-core/src/event.rs and assert
   the script's FailureKind/EscalationReason constants match the enum
   variants (wire snake_case). factory-core is frozen, but the guard is
   cheap and honest.
2. Coding rules on synthetic records — infra failure + infra_fault packet,
   outcome regression (harm 3, deduped array/event), interrupted streaks
   (signal, never a failure code), unknown vocabulary (signal, no crash).
3. Sampling determinism — same seed+files → identical sample; n larger than
   the population → the whole population.
4. Report math on a fixed tranche fixture — occurrences/records/mean/sum
   harm, rank ordering, harm_override replacing the machine default, human
   codes additive.
5. `code` re-run preserves the human sections (machine regenerates).
6. add-cases — only resolution:"fixed" records emit; emitted rows carry
   id/kind/title/verdictText/expected_band∈{high,mid,low}; duplicate ids
   dedup on append; rows satisfy run_eval.py's case contract (own
   expected_band → scored, never SKIP).
"""

import contextlib
import importlib.util
import io
import json
import os
import re
import sys
import tempfile
import unittest

_HERE = os.path.dirname(os.path.abspath(__file__))
REPO_ROOT = os.path.dirname(_HERE)
EVENT_RS = os.path.join(REPO_ROOT, "crates", "factory-core", "src", "event.rs")


def _load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


sys.path.insert(0, _HERE)  # run_eval.py imports judge_openjev by name
ea = _load("error_analysis", os.path.join(_HERE, "error_analysis.py"))
run_eval = _load("run_eval", os.path.join(_HERE, "run_eval.py"))


def camel_to_snake(name):
    return re.sub(r"(?<!^)(?=[A-Z])", "_", name).lower()


def enum_variants(source, enum_name):
    """Unit-variant names of `pub enum <enum_name> { ... }` in Rust source."""
    m = re.search(r"pub enum %s \{(.*?)\n\}" % enum_name, source, re.DOTALL)
    assert m, "enum %s not found" % enum_name
    variants = []
    for line in m.group(1).splitlines():
        line = line.strip()
        if line.startswith("///") or line.startswith("//") or not line:
            continue
        vm = re.match(r"^([A-Z]\w*),?$", line)
        if vm:
            variants.append(vm.group(1))
    return variants


def write_jsonl(path, records):
    with open(path, "w", encoding="utf-8") as fh:
        for rec in records:
            fh.write(json.dumps(rec) + "\n")


def read_jsonl(path):
    rows = []
    with open(path, "r", encoding="utf-8") as fh:
        for line in fh:
            line = line.strip()
            if line:
                rows.append(json.loads(line))
    return rows


class TaxonomyDriftGuard(unittest.TestCase):
    """The script's frozen constants must match event.rs (both enums)."""

    @classmethod
    def setUpClass(cls):
        with open(EVENT_RS, "r", encoding="utf-8") as fh:
            cls.source = fh.read()

    def test_failure_kinds_match_event_rs(self):
        variants = enum_variants(self.source, "FailureKind")
        self.assertTrue(variants, "no FailureKind variants parsed")
        self.assertEqual(set(ea.FAILURE_KINDS),
                         {camel_to_snake(v) for v in variants})

    def test_escalation_reasons_match_event_rs(self):
        variants = enum_variants(self.source, "EscalationReason")
        self.assertTrue(variants, "no EscalationReason variants parsed")
        self.assertEqual(set(ea.ESCALATION_REASONS),
                         {camel_to_snake(v) for v in variants})

    def test_packet_crosswalk_only_maps_existing_variants(self):
        enum_wire = {camel_to_snake(v) for v in
                     enum_variants(self.source, "EscalationReason")}
        for packet_reason, enum_variant in ea.PACKET_TO_ENUM.items():
            self.assertIn(packet_reason, ea.KNOWN_PACKET_REASONS)
            self.assertIn(enum_variant, enum_wire,
                          "%r mapped to non-existent enum variant %r"
                          % (packet_reason, enum_variant))
        # The four packet reasons without an enum variant stay unmapped.
        for unmapped in ("factory_merge_guard", "outcome_regression",
                         "regulator_fault", "overhead_alert"):
            self.assertIn(unmapped, ea.KNOWN_PACKET_REASONS)
            self.assertNotIn(unmapped, ea.PACKET_TO_ENUM)


class CodingRules(unittest.TestCase):
    def test_infra_failure_and_packet_code_to_13a_row6(self):
        rec = {
            "task_id": 1, "state": "Escalated", "repo": "x",
            "events": [
                {"event": {"type": "agent_run_failed",
                           "kind": "infrastructure", "run_id": "r1"}},
            ],
            "escalations": [{"reason": "infra_fault", "summary": "infra dies"}],
            "outcome_regressions": [], "findings": [],
        }
        codes, counts, harm, _ev, signals = ea.code_record(rec)
        self.assertIn("failure:infrastructure", codes)
        self.assertIn("packet:infra_fault", codes)
        self.assertIn("13A:6", codes)  # infra_fault packet -> 13A row 6
        self.assertEqual(counts["packet:infra_fault"], 1)
        self.assertEqual(counts["13A:6"], 1)  # packet row, no interrupts
        self.assertEqual(harm, ea.HARM_H2)  # escalation harm
        self.assertEqual(signals, [])

    def test_outcome_regression_harm3_deduped_across_sources(self):
        rec = {
            "task_id": 7, "state": "Merged", "repo": "x",
            "events": [
                {"event": {"type": "outcome_regression",
                           "observed_sha": "443a2b7" + "0" * 33,
                           "summary": "follow-up fix touched PR files"}},
            ],
            "escalations": [], "findings": [],
            "outcome_regressions": [{"observed_sha": "443a2b7" + "0" * 33,
                                     "summary": "follow-up fix touched PR files"}],
        }
        codes, counts, harm, _ev, _sg = ea.code_record(rec)
        self.assertIn("outcome:regression", codes)
        self.assertEqual(counts["outcome:regression"], 1,
                         "array+event of the same sha must count once")
        self.assertEqual(harm, ea.HARM_H3)
        # A packet row with reason outcome_regression is noted, not
        # double-counted as outcome:regression.
        rec2 = dict(rec, escalations=[{"reason": "outcome_regression",
                                       "summary": "note"}])
        codes2, counts2, harm2, _ev2, _sg2 = ea.code_record(rec2)
        self.assertIn("packet:outcome_regression", codes2)
        self.assertEqual(counts2["outcome:regression"], 1)
        self.assertEqual(harm2, ea.HARM_H3)

    def test_interrupted_streak_is_signal_not_failure(self):
        rec = {
            "task_id": 3, "state": "Merged", "repo": "x",
            "events": [
                {"event": {"type": "agent_run_interrupted",
                           "run_id": "r1",
                           "reason": {"signaled": {"signal": "SIGTERM"}}}},
                {"event": {"type": "agent_run_interrupted",
                           "run_id": "r2",
                           "reason": {"process_exit": {"code": None}}}},
            ],
            "escalations": [], "findings": [], "outcome_regressions": [],
        }
        codes, counts, harm, _ev, signals = ea.code_record(rec)
        self.assertIn("signal:interrupted_streak", codes)
        self.assertIn("13A:6", codes)  # interrupted-run streak -> row 6
        self.assertEqual(counts["signal:interrupted_streak"], 2)
        self.assertFalse([c for c in codes if c.startswith("failure:")],
                         "Interrupted is NOT a failure (12A): %s" % codes)
        self.assertEqual(harm, ea.HARM_H1)
        self.assertTrue(signals, "interrupted streak must land in open_signals")
        self.assertTrue(any("Interrupted" in s for s in signals))

    def test_unknown_vocabulary_signals_without_crash(self):
        rec = {
            "task_id": 9, "state": "Escalated", "repo": "x",
            "events": [
                {"event": {"type": "escalated", "reason": "brand_new_enum"}},
                {"event": {"type": "agent_run_failed", "kind": "mystery"}},
            ],
            "escalations": [{"reason": "brand_new_packet", "summary": "?"}],
            "findings": [], "outcome_regressions": [],
        }
        codes, _counts, harm, _ev, signals = ea.code_record(rec)
        self.assertIn("signal:unknown_escalation_reason", codes)
        self.assertIn("signal:unknown_failure_kind", codes)
        self.assertNotIn("event:escalated:brand_new_enum", codes)
        self.assertNotIn("packet:brand_new_packet", codes)
        self.assertEqual(len(signals), 3)  # 2 escalation + 1 failure unknown
        self.assertEqual(harm, ea.HARM_H1)

    def test_red_ci_and_lease_churn_signals(self):
        rec = {
            "task_id": 4, "state": "AwaitingMerge", "repo": "x",
            "events": [
                {"event": {"type": "ci_completed", "green": False,
                           "head_sha": "a" * 40}},
                {"event": {"type": "lease_expired", "previous_owner": "d1"}},
                {"event": {"type": "lease_expired", "previous_owner": "d2"}},
            ],
            "escalations": [], "findings": [], "outcome_regressions": [],
        }
        codes, counts, harm, _ev, signals = ea.code_record(rec)
        self.assertIn("signal:red_ci", codes)
        self.assertIn("signal:lease_expired_churn", codes)
        self.assertEqual(counts["signal:red_ci"], 1)
        self.assertEqual(counts["signal:lease_expired_churn"], 2)
        self.assertEqual(harm, ea.HARM_H1)
        self.assertEqual(len(signals), 2)

    def test_clean_record_is_h0_without_codes(self):
        rec = {
            "task_id": 2, "state": "Received", "repo": "x",
            "events": [{"event": {"type": "task_created", "repo": "x"}}],
            "escalations": [], "findings": [], "outcome_regressions": [],
        }
        codes, counts, harm, _ev, signals = ea.code_record(rec)
        self.assertEqual(codes, [])
        self.assertEqual(counts, {})
        self.assertEqual(harm, ea.HARM_H0)
        self.assertEqual(signals, [])

    def test_primary_code_and_bands(self):
        # H3 outcome beats H2 escalations; ties alphabetical.
        self.assertEqual(ea.primary_code(
            ["packet:budget_cap", "outcome:regression"]), "outcome:regression")
        self.assertEqual(ea.primary_code(
            ["packet:security_finding", "event:escalated:security_finding"]),
            "event:escalated:security_finding")
        self.assertEqual(ea.band_for_primary("outcome:regression"), "high")
        self.assertEqual(ea.band_for_primary(
            "event:escalated:security_finding"), "high")  # escalation class
        self.assertEqual(ea.band_for_primary("packet:infra_fault"), "mid")
        self.assertEqual(ea.band_for_primary("failure:ci"), "mid")
        self.assertEqual(ea.band_for_primary(
            "event:scope_drift:something"), "mid")
        self.assertEqual(ea.band_for_primary("failure:agent"), "mid")  # default
        for band in ("high", "mid", "low"):
            self.assertIn(band, run_eval.BANDS)


class SamplingDeterminism(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="ea-sample-")
        self.f1 = os.path.join(self.tmp, "laya-a.jsonl")
        self.f2 = os.path.join(self.tmp, "laya-b.jsonl")
        write_jsonl(self.f1, [{"task_id": i, "state": "Merged", "repo": "x",
                               "events": [], "escalations": [],
                               "findings": [], "outcome_regressions": []}
                              for i in range(1, 6)])
        write_jsonl(self.f2, [{"task_id": i, "state": "Merged", "repo": "x",
                               "events": [], "escalations": [],
                               "findings": [], "outcome_regressions": []}
                              for i in range(11, 16)])

    def run_sample(self, out, n=100, seed=0):
        rc = ea.main(["sample", "--files", os.path.join(self.tmp, "laya-*.jsonl"),
                      "--n", str(n), "--seed", str(seed), "--out", out])
        self.assertEqual(rc, 0)
        return read_jsonl  # noqa (kept for symmetry)

    def test_same_seed_same_files_identical_sample(self):
        o1 = os.path.join(self.tmp, "s1.tsv")
        o2 = os.path.join(self.tmp, "s2.tsv")
        self.run_sample(o1, n=3, seed=7)
        self.run_sample(o2, n=3, seed=7)
        with open(o1) as a, open(o2) as b:
            self.assertEqual(a.read(), b.read())
        # Different seed -> (almost certainly) a different draw.
        o3 = os.path.join(self.tmp, "s3.tsv")
        self.run_sample(o3, n=3, seed=8)
        with open(o1) as a, open(o3) as b:
            self.assertNotEqual(a.read(), b.read())

    def test_n_above_population_takes_everything(self):
        out = os.path.join(self.tmp, "all.tsv")
        self.run_sample(out, n=100)
        with open(out) as fh:
            lines = [l for l in fh.read().splitlines() if l]
        self.assertEqual(len(lines), 10)  # 5 + 5 records
        keys = sorted(tuple(l.split("\t")) for l in lines)
        expected = sorted([(self.f1, str(i)) for i in range(1, 6)] +
                          [(self.f2, str(i)) for i in range(11, 16)])
        self.assertEqual(keys, expected)

    def test_task_ids_collision_across_exports_kept_distinct(self):
        # laya-a task 1 and laya-b task 1 are DIFFERENT records (key = stem+id).
        out = os.path.join(self.tmp, "collide.tsv")
        self.run_sample(out, n=100)
        with open(out) as fh:
            text = fh.read()
        self.assertIn("%s\t1\n" % self.f1, text)
        self.assertIn("%s\t11\n" % self.f2, text)


class ReportMath(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="ea-report-")
        self.tranche = os.path.join(self.tmp, "tranche.jsonl")
        rows = [
            {"export": "fx", "export_path": "fx.jsonl", "task_id": 1,
             "repo": "x", "state": "Merged", "tier": "Tier1",
             "machine": {"codes": ["packet:budget_cap"],
                         "counts": {"packet:budget_cap": 3}, "harm": 2,
                         "evidence": []},
             "human": {"codes": [], "harm_override": None, "notes": "",
                       "coder": ""},
             "open_signals": [], "resolution": None},
            {"export": "fx", "export_path": "fx.jsonl", "task_id": 2,
             "repo": "x", "state": "Escalated", "tier": "Tier1",
             "machine": {"codes": ["failure:agent"],
                         "counts": {"failure:agent": 2}, "harm": 1,
                         "evidence": []},
             "human": {"codes": ["packet:budget_cap"], "harm_override": 3,
                       "notes": "override wins", "coder": "human"},
             "open_signals": ["1× lease_expired"], "resolution": None},
        ]
        write_jsonl(self.tranche, rows)
        self.report = os.path.join(self.tmp, "report.tsv")

    def run_report(self):
        rc = ea.main(["report", "--tranche", self.tranche, "--out", self.report])
        self.assertEqual(rc, 0)
        with open(self.report) as fh:
            return fh.read()

    def test_counts_means_ranks_and_ordering(self):
        text = self.run_report()
        lines = [l for l in text.splitlines() if l and not l.startswith("#")]
        header = lines[0].split("\t")
        self.assertEqual(header[:6],
                         ["code", "occurrences", "records", "mean_harm",
                          "sum_harm", "rank"])
        body = {}
        for line in lines[1:]:
            parts = line.split("\t")
            if len(parts) == 7:
                body[parts[0]] = parts
        # packet:budget_cap: occ 3 (row1 machine) + 1 (row2 human-only
        # default), records 2, harms [2, 3] -> mean 2.5, sum 5.0, rank 10.0
        self.assertIn("packet:budget_cap", body)
        self.assertEqual(body["packet:budget_cap"][1:6],
                         ["4", "2", "2.50", "5.0", "10.0"])
        self.assertEqual(body["packet:budget_cap"][6], "fx:1 fx:2")
        # failure:agent: occ 2, records 1, harm [3] (override) -> rank 6.0
        self.assertEqual(body["failure:agent"][1:6],
                         ["2", "1", "3.00", "3.0", "6.0"])
        # rank ordering: packet:budget_cap (10.0) before failure:agent (6.0)
        order = [l.split("\t")[0] for l in lines[1:] if l.split("\t")[0] in body]
        self.assertEqual(order, ["packet:budget_cap", "failure:agent"])

    def test_open_signals_appendix_lists_worklist(self):
        text = self.run_report()
        self.assertIn("# open_signals worklist", text)
        self.assertIn("fx:2\t1× lease_expired", text)
        self.assertIn("fx:2\thuman note: override wins", text)


class CodeRerunPreservesHuman(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="ea-code-")
        self.export = os.path.join(self.tmp, "laya-fx.jsonl")
        write_jsonl(self.export, [
            {"task_id": 1, "state": "Merged", "repo": "x", "tier": "Tier1",
             "events": [{"event": {"type": "agent_run_failed",
                                   "kind": "agent", "run_id": "r1"}}],
             "escalations": [], "findings": [], "outcome_regressions": []},
        ])
        self.out = os.path.join(self.tmp, "tranche.jsonl")

    def test_rerun_regenerates_machine_keeps_human(self):
        rc = ea.main(["code", self.export, "--out", self.out])
        self.assertEqual(rc, 0)
        rows = read_jsonl(self.out)
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0]["machine"]["codes"], ["failure:agent"])
        # Simulate the human pass.
        rows[0]["human"] = {"codes": ["packet:budget_cap"],
                            "harm_override": 2, "notes": "reviewed",
                            "coder": "human"}
        rows[0]["resolution"] = "fixed"
        write_jsonl(self.out, rows)
        # Re-run the machine pass over the same export.
        rc = ea.main(["code", self.export, "--out", self.out])
        self.assertEqual(rc, 0)
        after = read_jsonl(self.out)[0]
        self.assertEqual(after["human"], rows[0]["human"],
                         "human sections must survive a machine re-run")
        self.assertEqual(after["resolution"], "fixed")
        self.assertEqual(after["machine"]["codes"], ["failure:agent"])

    def test_sample_filter_codes_only_sampled(self):
        sample = os.path.join(self.tmp, "sample.tsv")
        with open(sample, "w") as fh:
            fh.write("%s\t999\n" % self.export)  # task 999 not in export
        out = os.path.join(self.tmp, "tranche2.jsonl")
        rc = ea.main(["code", "--sample", sample, "--out", out])
        self.assertNotEqual(rc, 0)  # no records match the sample
        sample2 = os.path.join(self.tmp, "sample2.tsv")
        with open(sample2, "w") as fh:
            fh.write("%s\t1\n" % self.export)
        rc = ea.main(["code", "--sample", sample2, "--out", out])
        self.assertEqual(rc, 0)
        rows = read_jsonl(out)
        self.assertEqual([r["task_id"] for r in rows], [1])


class AddCases(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="ea-cases-")
        self.export = os.path.join(self.tmp, "laya-fx.jsonl")
        write_jsonl(self.export, [
            {"task_id": 7, "state": "Merged", "repo": "discordmod",
             "tier": "Tier1",
             "prompt": "Add a comment above uptime\nsecond line",
             "events": [{"event": {"type": "outcome_regression",
                                   "observed_sha": "443a2b7" + "0" * 33,
                                   "summary": "follow-up fix touched files"}}],
             "escalations": [], "findings": [],
             "outcome_regressions": [{"observed_sha": "443a2b7" + "0" * 33,
                                      "summary": "follow-up fix touched files"}],
             "runs": [{"run_id": "r1", "status": "completed"}]},
            {"task_id": 8, "state": "Escalated", "repo": "discordmod",
             "tier": "Tier1", "prompt": "Something else",
             "events": [{"event": {"type": "agent_run_failed",
                                   "kind": "agent", "run_id": "r2"}}],
             "escalations": [{"reason": "budget_cap",
                              "summary": "budget tokens exhausted"}],
             "findings": [], "outcome_regressions": [],
             "runs": [{"run_id": "r2", "status": "failed"}]},
        ])
        rows = []
        for tid, resolution in ((7, "fixed"), (8, None)):
            codes, counts, harm, ev, sg = ea.code_record(
                {"task_id": tid, "events": [], "escalations": [],
                 "findings": [], "outcome_regressions": []})
            rows.append({
                "export": "laya-fx", "export_path": self.export,
                "task_id": tid, "repo": "discordmod",
                "state": "Merged" if tid == 7 else "Escalated",
                "tier": "Tier1",
                "machine": {"codes": ["outcome:regression"] if tid == 7
                            else ["packet:budget_cap", "failure:agent"],
                            "counts": {"outcome:regression": 1} if tid == 7
                            else {"packet:budget_cap": 1, "failure:agent": 1},
                            "harm": harm, "evidence": ev},
                "human": {"codes": [], "harm_override": None, "notes": "",
                          "coder": ""},
                "open_signals": sg, "resolution": resolution,
            })
        self.tranche = os.path.join(self.tmp, "tranche.jsonl")
        write_jsonl(self.tranche, rows)

    def emit(self, extra):
        rc = ea.main(["add-cases", "--tranche", self.tranche] + extra)
        self.assertEqual(rc, 0)

    def test_only_fixed_records_emit_with_valid_shape(self):
        out = os.path.join(self.tmp, "cases-out.jsonl")
        self.emit(["--out", out])
        cases = read_jsonl(out)
        self.assertEqual(len(cases), 1, "only resolution:'fixed' emits")
        case = cases[0]
        self.assertEqual(case["id"], "trace-7-laya-fx")
        self.assertEqual(case["source"], "trace-coding")
        self.assertTrue(case["kind"].startswith("TRACE:"))
        self.assertIn("discordmod", case["title"])
        self.assertIn("Add a comment above uptime", case["title"])
        # Verdict text: the outcome-regression summary rides verbatim.
        self.assertEqual(case["verdictText"], "follow-up fix touched files")
        self.assertIn(case["expected_band"], ("high", "mid", "low"))
        self.assertEqual(case["expected_band"], "high")  # outcome:regression

    def test_digest_when_no_packet_and_not_reloadable(self):
        # Mark task 8 fixed, point its export_path at a missing file.
        rows = read_jsonl(self.tranche)
        rows[1]["resolution"] = "fixed"
        rows[1]["export_path"] = os.path.join(self.tmp, "gone.jsonl")
        tranche2 = os.path.join(self.tmp, "tranche2.jsonl")
        write_jsonl(tranche2, rows)
        out = os.path.join(self.tmp, "cases2.jsonl")
        rc = ea.main(["add-cases", "--tranche", tranche2, "--out", out])
        self.assertEqual(rc, 0)
        cases = read_jsonl(out)
        self.assertEqual(len(cases), 2)
        digest = [c for c in cases if c["id"] == "trace-8-laya-fx"][0]
        self.assertIn("[trace digest]", digest["verdictText"])
        self.assertIn("state=Escalated", digest["verdictText"])
        self.assertEqual(digest["expected_band"], "high")  # packet class

    def test_append_dedups_existing_ids(self):
        cases_path = os.path.join(self.tmp, "cases.jsonl")
        # Pre-existing case with the same id must win (dedup, not clobber).
        write_jsonl(cases_path, [
            {"id": "trace-7-laya-fx", "source": "manual", "kind": "MANUAL",
             "title": "old", "verdictText": "old", "expected_band": "low"},
        ])
        self.emit(["--append", cases_path])
        after = read_jsonl(cases_path)
        self.assertEqual(len(after), 1, "duplicate id skipped")
        self.assertEqual(after[0]["source"], "manual")
        # Now remove the collision and append again: task 7 lands, task 8
        # (still fixed from setUp? no — only task 7 is fixed in setUp) does
        # not; task 7's row is fresh.
        os.remove(cases_path)
        self.emit(["--append", cases_path])
        after = read_jsonl(cases_path)
        self.assertEqual([c["id"] for c in after], ["trace-7-laya-fx"])
        # Re-appending the same tranche is a no-op (dedup).
        self.emit(["--append", cases_path])
        self.assertEqual(len(read_jsonl(cases_path)), 1)

    def test_emitted_rows_satisfy_run_eval_contract(self):
        out = os.path.join(self.tmp, "cases-out.jsonl")
        self.emit(["--out", out])
        for case in read_jsonl(out):
            # run_eval.run_cases band resolution: expected_band present ->
            # scored, never SKIP.
            band = case.get("expected_band") or run_eval.KIND_EXPECT.get(
                case.get("kind", ""))
            self.assertIsNotNone(band,
                                 "case %s would SKIP in run_eval" % case["id"])
            self.assertIn(band, run_eval.BANDS)
            # case_content consumes title/kind/verdictText.
            content = run_eval.case_content(case)
            self.assertIn(case["title"], content)
            self.assertIn(case["verdictText"], content)
            self.assertTrue(case["kind"] in content)
            for field in ("id", "kind", "title", "verdictText"):
                self.assertIsInstance(case[field], str)
                self.assertTrue(case[field].strip(),
                                "empty %s" % field)


if __name__ == "__main__":
    unittest.main(verbosity=2)