#!/usr/bin/env python3
"""Pinned behavior of the process-vs-outcome evaluator (scripts/check_process.py).

stdlib unittest only (NO pytest): `python3 scripts/test_check_process.py`
runs it from a plain checkout, same as CI-style invocation. The script is
loaded via importlib with the scripts dir on sys.path so its
`from judge_openjev import ...` resolves exactly as it does when the
script runs from its own directory.

Every fixture is synthetic: export records mirror the `factory export
laya` shape (Recorded envelopes {seq, dedup_key, at, event:{...}}, runs[]
rows with run_id/role/status/trace_path), and trace bodies mirror
write_trace format (factory-agent) — optional `# omp session` header, omp
JSONL stdout, the exact `--- stderr ---` separator, stderr. No real trace
bodies exist off-host (12A §2), so none are used.

The corpus regression pin (eval/laya-x.jsonl, zero false FAILs) is a
verification step the operator runs, not a unit test here: this file pins
the rule SEMANTICS on synthetic fixtures, the corpus pins them against
known-good history.
"""

import contextlib
import importlib.util
import io
import json
import os
import sys
import tempfile
import unittest

_HERE = os.path.dirname(os.path.abspath(__file__))
if _HERE not in sys.path:
    sys.path.insert(0, _HERE)

_spec = importlib.util.spec_from_file_location(
    "check_process", os.path.join(_HERE, "check_process.py"))
cp = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(cp)


# -- fixture builders -------------------------------------------------------

def env(seq, etype, **payload):
    """A Recorded envelope, the export's event shape."""
    return {"seq": seq, "dedup_key": f"{etype}:{seq}",
            "at": "2026-12-14T00:00:00Z",
            "event": {"type": etype, **payload}}


def bare_env(etype, **payload):
    """A bare event dict (no envelope) — the hand-written shape
    event_payload tolerates."""
    return {"type": etype, **payload}


def run_row(run_id, role, status="completed", trace_path=None, tool_calls=1):
    return {"run_id": run_id, "role": role, "status": status,
            "trace_path": trace_path, "tool_calls": tool_calls}


def record(task_id=1, state="Merged", events=(), runs=(), repo="factory",
           tier="Tier1", **extra):
    rec = {"task_id": task_id, "repo": repo, "tier": tier, "state": state,
           "prompt": "synthetic", "events": list(events), "runs": list(runs),
           "plan_versions": [], "findings": [], "verdicts": [],
           "escalations": [], "outcome_regressions": []}
    rec.update(extra)
    return rec


def clean_merged_record(task_id=1, **overrides):
    """The full merge chain, consistent ids/roles/shas — the PASS pin."""
    events = [
        env(1, "task_created", prompt="synthetic", repo="factory"),
        env(2, "planning_started", run_id="factory-task1-planner-1"),
        env(3, "plan_generated", plan_version_id=1, hash="abc123", tier="Tier1"),
        env(4, "plan_approved", plan_version_id=1, actor="human"),
        env(5, "implementation_started", run_id="factory-task1-implementer-1"),
        env(6, "pr_created", pr_number=1, head_sha="sha-aaa"),
        env(7, "ci_started", head_sha="sha-aaa"),
        env(8, "ci_completed", head_sha="sha-aaa", green=True),
        env(9, "review_started", head_sha="sha-aaa"),
        env(10, "findings_consolidated", head_sha="sha-aaa", blocking=0),
        env(11, "merged", sha="sha-merge"),
    ]
    runs = [
        run_row("factory-task1-planner-1", "planner",
                trace_path="/traces/factory-task1-planner-1.trace.txt"),
        run_row("factory-task1-implementer-1", "implementer",
                trace_path="/traces/factory-task1-implementer-1.trace.txt"),
    ]
    base = record(task_id=task_id, state="Merged", events=events, runs=runs)
    base.update(overrides)
    return base


def tstart(cid, name, args):
    return {"type": "tool_execution_start", "toolCallId": cid,
            "toolName": name, "args": args}


def tend(cid, name, result="ok", is_error=False):
    return {"type": "tool_execution_end", "toolCallId": cid,
            "toolName": name, "result": result, "isError": is_error}


def trace_text(call_lines, header=True, stderr_text=""):
    """write_trace format: optional header, JSONL stdout, exact separator,
    stderr. Mirrors factory-agent write_trace (pinned by its tests)."""
    parts = []
    if header:
        parts.append("# omp session sess-synthetic")
    for line in call_lines:
        parts.append(json.dumps(line))
    return "\n".join(parts) + "\n--- stderr ---\n" + stderr_text


class Harness:
    """Synthetic dataset + optional trace corpus in tempfile dirs."""

    def __init__(self, testcase):
        self._tmp = tempfile.TemporaryDirectory()
        testcase.addCleanup(self._tmp.cleanup)
        self.root = self._tmp.name
        self.traces_dir = os.path.join(self.root, "traces")
        os.makedirs(self.traces_dir)

    def dataset(self, records, name="dataset.jsonl"):
        path = os.path.join(self.root, name)
        with open(path, "w", encoding="utf-8") as fh:
            for rec in records:
                fh.write(json.dumps(rec) + "\n")
        return path

    def trace(self, name, text):
        path = os.path.join(self.traces_dir, name)
        with open(path, "w", encoding="utf-8") as fh:
            fh.write(text)
        return path

    def run_main(self, argv):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            rc = cp.main(argv)
        return rc, out.getvalue(), err.getvalue()


# -- trajectory family -------------------------------------------------------

class TrajectoryChecks(unittest.TestCase):

    def setUp(self):
        self.h = Harness(self)

    def test_01_clean_merged_record_passes(self):
        path = self.h.dataset([clean_merged_record()])
        rc, out, _ = self.h.run_main(["trajectory", path])
        self.assertEqual(rc, 0)
        self.assertIn("trajectory=PASS", out)

    def test_02_merged_missing_pr_created_fails_presence(self):
        rec = clean_merged_record(task_id=2)
        rec["events"] = [e for e in rec["events"]
                         if e["event"]["type"] != "pr_created"]
        path = self.h.dataset([rec])
        rc, out, _ = self.h.run_main(["trajectory", path])
        self.assertEqual(rc, 1)
        self.assertIn("T15_presence_merged", out)
        self.assertIn("pr_created", out)

    def test_03_ci_before_pr_fails_order(self):
        rec = clean_merged_record(task_id=3)
        types = [e["event"]["type"] for e in rec["events"]]
        pr = rec["events"][types.index("pr_created")]
        rec["events"].remove(pr)
        # ci_started now precedes pr_created, ci_completed stays after it:
        # the isolated order violation is pr_created -> ci_started only
        # (pr still precedes ci_completed, so T22/T7-ci_completed stay green)
        idx = [e["event"]["type"] for e in rec["events"]].index("ci_completed")
        rec["events"].insert(idx, pr)
        path = self.h.dataset([rec])
        rc, out, _ = self.h.run_main(["trajectory", path])
        self.assertEqual(rc, 1)
        self.assertIn("T7_pr_created_before_ci_started", out)
        self.assertNotIn("T7_pr_created_before_ci_completed", out)

    def test_04_plan_approved_consumes_ungenerated_version_fails(self):
        rec = clean_merged_record(task_id=4)
        for e in rec["events"]:
            if e["event"]["type"] == "plan_approved":
                e["event"]["plan_version_id"] = 99
        path = self.h.dataset([rec])
        rc, out, _ = self.h.run_main(["trajectory", path])
        self.assertEqual(rc, 1)
        self.assertIn("T19_plan_consumes_generated", out)
        self.assertIn("99", out)

    def test_05_ci_completed_unknown_head_fails(self):
        rec = clean_merged_record(task_id=5)
        for e in rec["events"]:
            if e["event"]["type"] == "ci_completed":
                e["event"]["head_sha"] = "sha-unseen"
        path = self.h.dataset([rec])
        rc, out, _ = self.h.run_main(["trajectory", path])
        self.assertEqual(rc, 1)
        self.assertIn("T22_ci_head_carried_by_pr", out)
        self.assertIn("sha-unseen", out)

    def test_06_orphan_and_wrong_role_run_ids_fail(self):
        orphan = clean_merged_record(task_id=6)
        for e in orphan["events"]:
            if e["event"]["type"] == "implementation_started":
                e["event"]["run_id"] = "factory-task6-implementer-ghost"
        path = self.h.dataset([orphan])
        rc, out, _ = self.h.run_main(["trajectory", path])
        self.assertEqual(rc, 1)
        self.assertIn("T20_impl_run_resolves", out)
        self.assertIn("orphan_run", out)

        wrong_role = clean_merged_record(task_id=7)
        for e in wrong_role["events"]:
            if e["event"]["type"] == "implementation_started":
                e["event"]["run_id"] = "factory-task1-planner-1"
        path = self.h.dataset([wrong_role], name="d2.jsonl")
        rc, out, _ = self.h.run_main(["trajectory", path])
        self.assertEqual(rc, 1)
        self.assertIn("T20_impl_run_resolves", out)
        self.assertIn("expected 'implementer'", out)

    def test_07_non_monotonic_seq_fails(self):
        rec = clean_merged_record(task_id=8)
        rec["events"][3]["seq"] = 100  # seq 4 -> 100 -> 5
        path = self.h.dataset([rec])
        rc, out, _ = self.h.run_main(["trajectory", path])
        self.assertEqual(rc, 1)
        self.assertIn("T3_seq_monotonic", out)

    def test_08_duplicate_task_created_does_not_fail(self):
        # Every legacy record carries a duplicated task_created (migration
        # artifact, two dedup schemes): genesis semantics tolerate it.
        rec = clean_merged_record(task_id=9)
        rec["events"].insert(1, dict(rec["events"][0]))
        # the corpus's migration-artifact duplicates carry distinct
        # consecutive seqs (1,2 / 16,17) — mirror that, renumbering
        for i, e in enumerate(rec["events"], 1):
            e["seq"] = i
        path = self.h.dataset([rec])
        rc, out, _ = self.h.run_main(["trajectory", path])
        self.assertEqual(rc, 0, out)
        self.assertIn("trajectory=PASS", out)

    def test_09_presence_rules_for_terminal_states(self):
        # Cancelled: genesis + cancel_requested.
        ok = record(task_id=10, state="Cancelled", events=[
            env(1, "task_created", prompt="x", repo="factory"),
            env(2, "cancel_requested"),
        ])
        bad = record(task_id=11, state="Cancelled", events=[
            env(1, "task_created", prompt="x", repo="factory"),
        ])
        # Rejected: genesis + (plan_rejected | escalation_abandon).
        rej_plan = record(task_id=12, state="Rejected", events=[
            env(1, "task_created", prompt="x", repo="factory"),
            env(2, "plan_rejected", plan_version_id=1, actor="human"),
        ])
        rej_abandon = record(task_id=13, state="Rejected", events=[
            env(1, "task_created", prompt="x", repo="factory"),
            env(2, "escalation_abandon"),
        ])
        # Escalated: the budget/failure paths park Escalated WITHOUT an
        # escalated event (corpus task 8) — the disjunction must pass them.
        esc_event = record(task_id=14, state="Escalated", events=[
            env(1, "task_created", prompt="x", repo="factory"),
            env(2, "escalated", reason="budget_cap"),
        ])
        esc_parked = record(task_id=15, state="Escalated", events=[
            env(1, "task_created", prompt="x", repo="factory"),
            env(2, "budget_exhausted", budget="tokens"),
        ])
        esc_bare = record(task_id=16, state="Escalated", events=[
            env(1, "task_created", prompt="x", repo="factory"),
        ])
        path = self.h.dataset([ok, bad, rej_plan, rej_abandon, esc_event,
                               esc_parked, esc_bare])
        rc, out, _ = self.h.run_main(["trajectory", path])
        self.assertEqual(rc, 1)  # bad + esc_bare fail
        for tid in (10, 12, 13, 14, 15):
            self.assertIn(f"task {tid} ", out)
        self.assertIn("task 11 ", out)
        self.assertIn("T16_presence_cancelled", out)
        self.assertIn("task 16 ", out)
        self.assertIn("T18_presence_escalated", out)

    def test_10_non_terminal_record_skips_presence_but_still_checks(self):
        # In-flight: presence skips with a note; order/consumption still run.
        rec = record(task_id=17, state="ChecksAndReview", events=[
            env(1, "task_created", prompt="x", repo="factory"),
            env(2, "plan_generated", plan_version_id=1, hash="h", tier="Tier1"),
            env(3, "plan_approved", plan_version_id=1, actor="human"),
            env(4, "implementation_started", run_id="factory-task17-implementer-1"),
            # ci BEFORE pr — an order violation the presence skip must not mask
            env(5, "ci_started", head_sha="sha-aaa"),
            env(6, "pr_created", pr_number=1, head_sha="sha-aaa"),
        ], runs=[run_row("factory-task17-implementer-1", "implementer",
                         trace_path="/traces/x.trace.txt")])
        path = self.h.dataset([rec])
        rc, out, _ = self.h.run_main(["trajectory", path])
        self.assertEqual(rc, 1)
        self.assertIn("in-flight/stale export", out)
        self.assertIn("T7_pr_created_before_ci_started", out)


# -- trace family -------------------------------------------------------------

class TraceChecks(unittest.TestCase):

    def setUp(self):
        self.h = Harness(self)

    def _record_with_run(self, task_id, run_id, role, trace_name,
                         status="completed"):
        rec = record(task_id=task_id, state="Implementing", events=[
            env(1, "task_created", prompt="x", repo="factory"),
        ], runs=[run_row(run_id, role, status=status,
                         trace_path=f"/deploy/factory-traces/{trace_name}")])
        return rec

    def _audit(self, rec, argv_extra=()):
        path = self.h.dataset([rec])
        argv = ["traces", path, "--traces-dir", self.h.traces_dir, *argv_extra]
        return self.h.run_main(argv)

    def test_11_clean_omp_trace_passes(self):
        self.h.trace("factory-task20-implementer-1.trace.txt", trace_text([
            {"type": "session", "id": "sess-1"},
            tstart("c1", "read", {"path": "scripts/check_process.py"}),
            tend("c1", "read", {"content": "body"}),
            tstart("c2", "bash", {"command": "cargo test"}),
            tend("c2", "bash", {"output": "test result: ok"}),
            {"type": "message_end", "message": {"role": "assistant",
                                                 "stopReason": "stop"}},
        ]))
        rec = self._record_with_run(20, "factory-task20-implementer-1",
                                    "implementer",
                                    "factory-task20-implementer-1.trace.txt")
        rc, out, _ = self._audit(rec)
        self.assertEqual(rc, 0, out)
        self.assertIn("traces=PASS", out)
        self.assertIn("2 calls", out)

    def test_12_invented_tool_fails_with_remedy(self):
        self.h.trace("factory-task21-implementer-1.trace.txt", trace_text([
            tstart("c1", "str_replace_editor", {"path": "x"}),
            tend("c1", "str_replace_editor", {"error": "done"}),
        ]))
        rec = self._record_with_run(21, "factory-task21-implementer-1",
                                    "implementer",
                                    "factory-task21-implementer-1.trace.txt")
        rc, out, _ = self._audit(rec)
        self.assertEqual(rc, 1)
        self.assertIn("A1_invented_tool", out)
        self.assertIn("--allow-tool str_replace_editor", out)
        self.assertIn("KNOWN_TOOLS", out)

    def test_13_read_without_path_fails_args(self):
        self.h.trace("factory-task22-implementer-1.trace.txt", trace_text([
            tstart("c1", "read", {}),
            tend("c1", "read"),
        ]))
        rec = self._record_with_run(22, "factory-task22-implementer-1",
                                    "implementer",
                                    "factory-task22-implementer-1.trace.txt")
        rc, out, _ = self._audit(rec)
        self.assertEqual(rc, 1)
        self.assertIn("A2_wrong_args", out)
        self.assertIn("'path' missing", out)

    def test_14_bash_numeric_command_fails_args(self):
        self.h.trace("factory-task23-implementer-1.trace.txt", trace_text([
            tstart("c1", "bash", {"command": 42}),
            tend("c1", "bash"),
        ]))
        rec = self._record_with_run(23, "factory-task23-implementer-1",
                                    "implementer",
                                    "factory-task23-implementer-1.trace.txt")
        rc, out, _ = self._audit(rec)
        self.assertEqual(rc, 1)
        self.assertIn("A2_wrong_args", out)
        self.assertIn("expected str", out)

    def test_15_planner_edit_forbidden_implementer_exempt(self):
        calls = [
            tstart("c1", "edit", {"input": "[PATCH]\n+"}),
            tend("c1", "edit"),
        ]
        self.h.trace("factory-task24-planner-1.trace.txt", trace_text(calls))
        self.h.trace("factory-task25-implementer-1.trace.txt", trace_text(calls))
        planner = self._record_with_run(24, "factory-task24-planner-1", "planner",
                                        "factory-task24-planner-1.trace.txt")
        implementer = self._record_with_run(25, "factory-task25-implementer-1",
                                            "implementer",
                                            "factory-task25-implementer-1.trace.txt")
        rc, out, _ = self._audit(planner)
        self.assertEqual(rc, 1)
        self.assertIn("A3_forbidden_call", out)
        self.assertIn("read-only worktree", out)
        rc, out, _ = self._audit(implementer)
        self.assertEqual(rc, 0, out)
        self.assertIn("traces=PASS", out)

    def test_16_mcp_tool_never_invented(self):
        # omp builds MCP wire names as `mcp__<server>_<tool>` (binary-verified);
        # the Trilium MCP tools the prompts mandate ride this shape.
        self.h.trace("factory-task26-implementer-1.trace.txt", trace_text([
            tstart("c1", "mcp__trilium_search_notes", {"query": "handoff"}),
            tend("c1", "mcp__trilium_search_notes", {"notes": []}),
        ]))
        rec = self._record_with_run(26, "factory-task26-implementer-1",
                                    "implementer",
                                    "factory-task26-implementer-1.trace.txt")
        rc, out, _ = self._audit(rec)
        self.assertEqual(rc, 0, out)
        self.assertIn("traces=PASS", out)

    def test_17_allow_tool_demotes_invented_fail(self):
        self.h.trace("factory-task27-implementer-1.trace.txt", trace_text([
            tstart("c1", "str_replace_editor", {"path": "x"}),
            tend("c1", "str_replace_editor"),
        ]))
        rec = self._record_with_run(27, "factory-task27-implementer-1",
                                    "implementer",
                                    "factory-task27-implementer-1.trace.txt")
        rc, out, _ = self._audit(rec, ["--allow-tool", "str_replace_editor"])
        self.assertEqual(rc, 0, out)
        self.assertIn("demoted to a soft flag", out)
        self.assertIn("traces=PASS", out)

    def test_18_missing_trace_body_skips_with_contract_note(self):
        rec = self._record_with_run(28, "factory-task28-implementer-1",
                                    "implementer",
                                    "factory-task28-implementer-1.trace.txt")
        # no --traces-dir at all
        path = self.h.dataset([rec])
        rc, out, _ = self.h.run_main(["traces", path])
        self.assertEqual(rc, 0)
        self.assertIn("traces=SKIP", out)
        self.assertIn("12A §2", out)
        # traces dir present, file absent
        rc, out, _ = self._audit(rec)
        self.assertEqual(rc, 0)
        self.assertIn("traces=SKIP", out)
        # trace_path null
        rec2 = self._record_with_run(29, "factory-task29-implementer-1",
                                     "implementer", "unused")
        rec2["runs"][0]["trace_path"] = None
        rc, out, _ = self._audit(rec2)
        self.assertEqual(rc, 0)
        self.assertIn("traces=SKIP", out)
        self.assertIn("null", out)

    def test_19_tool_error_is_soft_not_fail(self):
        self.h.trace("factory-task30-implementer-1.trace.txt", trace_text([
            tstart("c1", "read", {"path": "missing.rs"}),
            tend("c1", "read", {"error": "File not found: /work/missing.rs"},
                 is_error=True),
        ]))
        rec = self._record_with_run(30, "factory-task30-implementer-1",
                                    "implementer",
                                    "factory-task30-implementer-1.trace.txt")
        rc, out, _ = self._audit(rec)
        self.assertEqual(rc, 0, out)
        self.assertIn("traces=PASS", out)
        self.assertIn("A5_tool_error", out)

    def test_20_truncated_trace_is_soft(self):
        self.h.trace("factory-task31-implementer-1.trace.txt", trace_text([
            tstart("c1", "bash", {"command": "cargo build"}),
            # no end event — timeout-killed runs truncate legitimately
        ]))
        rec = self._record_with_run(31, "factory-task31-implementer-1",
                                    "implementer",
                                    "factory-task31-implementer-1.trace.txt")
        rc, out, _ = self._audit(rec)
        self.assertEqual(rc, 0, out)
        self.assertIn("traces=PASS", out)
        self.assertIn("A6_dangling_call", out)

    def test_21_stderr_section_and_header_parse_clean(self):
        self.h.trace("factory-task32-implementer-1.trace.txt", trace_text(
            [tstart("c1", "read", {"path": "a.rs"}), tend("c1", "read")],
            header=True,
            stderr_text="warn: slow model\nnot json at all\n--- stderr ---\n"))
        rec = self._record_with_run(32, "factory-task32-implementer-1",
                                    "implementer",
                                    "factory-task32-implementer-1.trace.txt")
        rc, out, _ = self._audit(rec)
        self.assertEqual(rc, 0, out)
        self.assertIn("traces=PASS", out)
        self.assertNotIn("A8", out)

    def test_22_redacted_args_parse_without_flags(self):
        # Redaction substitutes [redacted:NAME] inside the body before the
        # write; JSON stays valid, but the parser must not assume it.
        body = trace_text([
            tstart("c1", "read", {"path": "[redacted:GITHUB_TOKEN]"}),
            tend("c1", "read"),
        ])
        self.h.trace("factory-task33-implementer-1.trace.txt", body)
        rec = self._record_with_run(33, "factory-task33-implementer-1",
                                    "implementer",
                                    "factory-task33-implementer-1.trace.txt")
        rc, out, _ = self._audit(rec)
        self.assertEqual(rc, 0, out)
        self.assertIn("traces=PASS", out)
        self.assertNotIn("A1", out)

    def test_23_pr_agent_run_skips_as_na(self):
        # Even with a body present, a non-omp runtime is N/A: auditing
        # pr-agent CLI output as an omp stream would fake a "0 calls PASS".
        self.h.trace("factory-task34-pragent-x.trace.txt", trace_text([
            tstart("c1", "some_cli_thing", {}),
        ]))
        rec = self._record_with_run(34, "factory-task34-pragent-x", "pr-agent",
                                    "factory-task34-pragent-x.trace.txt")
        rc, out, _ = self._audit(rec)
        self.assertEqual(rc, 0)
        self.assertIn("traces=SKIP", out)
        self.assertIn("non-omp runtime", out)

    def test_24_runtime_rejected_tool_fails_even_known_name(self):
        # Name-independent evidence path: a known name whose end event
        # carries rejection text is runtime evidence of a bad call.
        self.h.trace("factory-task35-implementer-1.trace.txt", trace_text([
            tstart("c1", "read", {"path": "a.rs"}),
            tend("c1", "read", {"error": "Error: unknown tool: read"},
                 is_error=True),
        ]))
        rec = self._record_with_run(35, "factory-task35-implementer-1",
                                    "implementer",
                                    "factory-task35-implementer-1.trace.txt")
        rc, out, _ = self._audit(rec)
        self.assertEqual(rc, 1)
        self.assertIn("A4_runtime_rejected_tool", out)


# -- driver / contract --------------------------------------------------------

class DriverAndContract(unittest.TestCase):

    def setUp(self):
        self.h = Harness(self)

    def test_25_missing_dataset_exits_2(self):
        rc, _, err = self.h.run_main(
            ["trajectory", os.path.join(self.h.root, "nope.jsonl")])
        self.assertEqual(rc, 2)
        self.assertIn("cannot read dataset", err)

    def test_26_empty_dataset_exits_2(self):
        path = os.path.join(self.h.root, "empty.jsonl")
        with open(path, "w", encoding="utf-8") as fh:
            fh.write("\n")
        rc, _, err = self.h.run_main(["trajectory", path])
        self.assertEqual(rc, 2)
        self.assertIn("no parseable records", err)

    def test_27_outcome_axis_never_read(self):
        # The separation is structural: the script's source must never
        # touch the outcome-label field (grep-visible pin, per the plan).
        with open(os.path.join(_HERE, "check_process.py"), encoding="utf-8") as fh:
            src = fh.read()
        self.assertNotIn("outcome_regressions", src)
        # ...and the digest builder that reads it is not imported/called.
        self.assertNotIn("build_digest", src)

    def test_28_report_tsv_pins_rules_version_and_exit_codes(self):
        rec = clean_merged_record(task_id=40)
        rec["events"] = [e for e in rec["events"]
                         if e["event"]["type"] != "pr_created"]
        path = self.h.dataset([rec])
        report = os.path.join(self.h.root, "report.tsv")
        rc, _, _ = self.h.run_main(["all", path, "--report", report,
                                    "--traces-dir", self.h.traces_dir])
        self.assertEqual(rc, 1)  # the failing record
        with open(report, encoding="utf-8") as fh:
            rows = fh.read().strip().splitlines()
        self.assertEqual(rows[0].split("\t"), cp.REPORT_COLUMNS)
        body = rows[1].split("\t")
        self.assertIn(cp.PROCESS_RULES_VERSION, body)
        self.assertEqual(body[cp.REPORT_COLUMNS.index("verdict")], "FAIL")
        self.assertIn("T15_presence_merged",
                      body[cp.REPORT_COLUMNS.index("failed")])

    def test_29_all_mode_clean_run_exits_0_with_both_families(self):
        rec = clean_merged_record(task_id=41)
        self.h.trace("factory-task1-implementer-1.trace.txt", trace_text([
            tstart("c1", "read", {"path": "a.rs"}), tend("c1", "read"),
        ]))
        path = self.h.dataset([rec])
        rc, out, _ = self.h.run_main(["all", path, "--traces-dir", self.h.traces_dir])
        self.assertEqual(rc, 0, out)
        self.assertIn("[trajectory]", out)
        self.assertIn("[traces]", out)
        self.assertIn("traces=PASS", out)

    def test_30_bare_event_shape_reads(self):
        # Hand-written datasets without Recorded envelopes still read
        # (event_payload's tolerance) — the trajectory family works on them.
        rec = record(task_id=42, state="Cancelled", events=[
            bare_env("task_created", prompt="x", repo="factory"),
            bare_env("cancel_requested"),
        ])
        path = self.h.dataset([rec])
        rc, out, _ = self.h.run_main(["trajectory", path])
        self.assertEqual(rc, 0, out)
        self.assertIn("trajectory=PASS", out)


if __name__ == "__main__":
    unittest.main(verbosity=2)