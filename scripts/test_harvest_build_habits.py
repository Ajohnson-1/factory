#!/usr/bin/env python3
"""Pinned behavior of the P3 build-side habit harvest
(scripts/harvest_build_habits.py).

stdlib unittest only (NO pytest): run with plain
`python3 scripts/test_harvest_build_habits.py`, following
scripts/test_judge_openjev.py / test_harvest_behaviors.py conventions
(importlib module load, no package context).

OFFLINE only: every case drives the pure detectors against synthetic trace
fixtures written to a temp dir (the real corpus lives on /mnt/coldStorage and
is never touched here).

Pinned surface — the contracts the modulation profiles are authored on:

* parse_trace — start/end joined by toolCallId in start order; the `# omp
  session` header, torn lines, and the exact stderr separator handled;
  result_text captured for errors only; assistant model/token tail captured.
* shell_patch — heredoc-write / sed -i / perl -pi / inline-interpreter-write
  classify; a READ-mode `open(` and a scratch redirect do NOT (the §7.3
  over-count + the read-only-reviewer false positives this harvest exists to
  avoid); heredoc bodies are stripped before classification.
* serial_reads — consecutive reads streak; an interleaved non-read resets.
* edit errors — "anchors to lines ... never displayed" counts as an anchor
  mismatch; a range-restatement counts as a partial write; same-file anchor
  streaks are keyed by edit target and reset only by that file's success or
  non-anchor failure.
* hygiene — conflict markers + debug leftovers in written content.
* green_regression — a test that fails after an earlier pass is a regression;
  the exit status is read from details.exitCode (isError alone is not trusted
  for a non-zero test exit).
* summarize — per-role and per-model folding; main — one parseable record per
  trace, with null DB fields and a warning when the DB is unavailable.
"""

import importlib.util
import json
import os
import sqlite3
import sys
import tempfile
import unittest

_HERE = os.path.dirname(os.path.abspath(__file__))
if _HERE not in sys.path:
    sys.path.insert(0, _HERE)


def _load():
    path = os.path.join(_HERE, "harvest_build_habits.py")
    spec = importlib.util.spec_from_file_location("build_habits_under_test", path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


h = _load()


# --- trace fixture builders ----------------------------------------------------

def write_trace(dirpath, name, events, header=True):
    path = os.path.join(dirpath, name)
    with open(path, "w", encoding="utf-8") as fh:
        if header:
            fh.write("# omp session 00000000-test\n")
        for ev in events:
            fh.write(json.dumps(ev) + "\n")
    return path


def write_run_db(dirpath, rows):
    path = os.path.join(dirpath, "factory.sqlite3")
    conn = sqlite3.connect(path)
    conn.execute("""CREATE TABLE agent_runs (
        run_id TEXT PRIMARY KEY, trace_path TEXT, tokens INTEGER,
        duration_secs INTEGER, started_at TEXT, finished_at TEXT, status TEXT
    )""")
    conn.executemany("INSERT INTO agent_runs VALUES (?, ?, ?, ?, ?, ?, ?)", rows)
    conn.commit()
    conn.close()
    return path

def start(cid, tool, **args):
    return {"type": "tool_execution_start", "toolCallId": cid,
            "toolName": tool, "args": args}


def end(cid, tool, error=False, text="", exit_code=None):
    ev = {"type": "tool_execution_end", "toolCallId": cid, "toolName": tool,
          "isError": error}
    result = {"content": [{"type": "text", "text": text}] if text else []}
    if exit_code is not None:
        result["details"] = {"exitCode": exit_code}
    ev["result"] = result
    return ev


def calls_from(events):
    """Parse an in-memory event list through a temp trace file."""
    with tempfile.TemporaryDirectory() as d:
        path = write_trace(d, "factory-task1-implementer-1.trace.txt", events)
        return h.parse_trace(path)[0]


# --- parse_trace ----------------------------------------------------------------

class ParseTraceTest(unittest.TestCase):
    def test_joins_start_end_by_call_id_in_start_order(self):
        calls = calls_from([
            start("a", "bash", command="ls"),
            end("a", "bash", exit_code=0),
            start("b", "read", path="x.rs"),
            end("b", "read"),
        ])
        self.assertEqual([c["tool"] for c in calls], ["bash", "read"])
        self.assertEqual(calls[0]["args"], {"command": "ls"})
        self.assertFalse(calls[0]["error"])

    def test_skips_header_and_malformed_lines(self):
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "factory-task2-planner-1.trace.txt")
            with open(path, "w", encoding="utf-8") as fh:
                fh.write("# omp session xyz\n")
                fh.write("not json at all\n")
                fh.write(json.dumps(start("a", "bash", command="ls")) + "\n")
                fh.write("{truncated\n")  # torn append-only line
                fh.write(json.dumps(end("a", "bash", exit_code=0)) + "\n")
            calls, _ = h.parse_trace(path)
        self.assertEqual(len(calls), 1)
        self.assertEqual(calls[0]["tool"], "bash")

    def test_stops_at_stderr_separator(self):
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "factory-task2-planner-1.trace.txt")
            with open(path, "w", encoding="utf-8") as fh:
                fh.write(json.dumps(start("stdout", "read", path="x")) + "\n")
                fh.write("--- stderr ---\n")
                fh.write(json.dumps(start("stderr", "bash", command="sed -i 's/a/b/' f")) + "\n")
            calls, _ = h.parse_trace(path)
        self.assertEqual([c["tool"] for c in calls], ["read"])
        self.assertEqual(h.detect_shell_patch(calls)["total"], 0)

    def test_extracts_last_assistant_model_and_token_tail(self):
        with tempfile.TemporaryDirectory() as d:
            path = write_trace(d, "factory-task2-planner-1.trace.txt", [
                {"type": "message_start", "message": {
                    "role": "assistant", "model": "model-a",
                    "provider": "provider-a", "usage": {"totalTokens": 10}}},
                {"type": "message_end", "message": {
                    "role": "assistant", "model": "model-b",
                    "provider": "provider-b",
                    "usage": {"input": 2, "output": 3, "cacheRead": 4, "cacheWrite": 5}}},
            ])
            _, metadata = h.parse_trace(path)
        self.assertEqual(metadata, {
            "model": "model-b", "provider": "provider-b", "token_tail": 14})

    def test_error_captures_result_text_success_does_not(self):
        calls = calls_from([
            start("a", "edit", input="[f.rs#AB]"),
            end("a", "edit", error=True, text="anchors to lines 3 that never displayed"),
            start("b", "read", path="x"),
            end("b", "read", text="a huge successful payload"),
        ])
        self.assertTrue(calls[0]["error"])
        self.assertIn("never displayed", calls[0]["result_text"])
        # The success's result_text is NOT materialized (perf: skip the join).
        self.assertEqual(calls[1]["result_text"], "")


# --- shell_patch -----------------------------------------------------------------

class ShellPatchTest(unittest.TestCase):
    def _cat(self, cmd):
        return h.classify_shell_patch(h.strip_heredoc_bodies(cmd))

    def test_sed_and_perl_inplace(self):
        self.assertEqual(self._cat("sed -i 's/a/b/' file.rs"), "sed_inplace")
        self.assertEqual(self._cat("sed --in-place 's/a/b/' f"), "sed_inplace")
        self.assertEqual(self._cat("perl -pi -e 's/a/b/' f"), "perl_inplace")

    def test_plain_sed_read_is_not_a_patch(self):
        self.assertIsNone(self._cat("sed -n '1,10p' file.rs"))
        self.assertIsNone(self._cat("cat file.rs"))

    def test_grep_dash_i_does_not_trigger_sed_inplace(self):
        # The read-only reviewer's inspection shape: a `sed -n` read piped
        # through `grep -i`. The `-i` belongs to grep, not sed, so this is
        # NOT a shell patch (the whole-command regex false-positived here).
        self.assertIsNone(self._cat("sed -n '495,545p' f.rs | grep -i foo"))
        self.assertIsNone(self._cat("grep -rn x . | grep -i y; sed -n 'p' f"))
        # ...while a real `sed -i` still classifies.
        self.assertEqual(self._cat("sed -i 's/a/b/' f.rs"), "sed_inplace")

    def test_heredoc_write_to_a_file(self):
        cmd = "cat <<EOF > src/new.rs\nfn main() {}\nEOF"
        self.assertEqual(self._cat(cmd), "heredoc_write")

    def test_heredoc_to_a_pipe_is_not_a_file_write(self):
        # `cat <<EOF | grep` has no `>` redirect -> not a heredoc_write.
        self.assertIsNone(self._cat("cat <<EOF | grep foo\nbar\nEOF"))

    def test_scratch_redirect_excluded(self):
        # The §7.3 over-count: a redirect to /tmp is scratch, never a patch.
        self.assertIsNone(self._cat("cat <<EOF > /tmp/scratch.rs\nx\nEOF"))
        self.assertIsNone(self._cat("echo hi > /dev/null"))

    def test_inline_interpreter_write_vs_read(self):
        # A write-mode open IS a shell patch...
        self.assertEqual(
            self._cat("python3 -c \"open('f.rs','w').write('x')\""),
            "inline_interpreter")
        self.assertEqual(
            self._cat("node -e \"require('fs').writeFileSync('f','x')\""),
            "inline_interpreter")
        # ...but a read-mode open (the read-only reviewer's analysis) is NOT.
        self.assertIsNone(
            self._cat("python3 -c \"import tomllib; print(tomllib.load(open('r.toml','rb')))\""))
        self.assertIsNone(
            self._cat("python3 -c \"print(open('data.jsonl').read())\""))

    def test_heredoc_body_is_stripped_before_classification(self):
        # A `sed`/`open` string INSIDE the heredoc body must not classify.
        cmd = "cat <<EOF > out.txt\nrun sed -i and open('f','w') inside the body\nEOF"
        # The opening line is a heredoc_write; the body's sed must not leak.
        self.assertEqual(self._cat(cmd), "heredoc_write")
        stripped = h.strip_heredoc_bodies(cmd)
        self.assertNotIn("sed -i", stripped)
        self.assertNotIn("open(", stripped)


# --- serial_reads ----------------------------------------------------------------

class SerialReadsTest(unittest.TestCase):
    def test_consecutive_reads_streak(self):
        calls = calls_from([
            start("1", "read", path="a"), end("1", "read"),
            start("2", "read", path="b"), end("2", "read"),
            start("3", "read", path="c"), end("3", "read"),
            start("4", "bash", command="ls"), end("4", "bash"),
        ])
        r = h.detect_serial_reads(calls)
        self.assertEqual(r["read_count"], 3)
        self.assertEqual(r["max_streak"], 3)
        self.assertEqual(r["serial_reads"], 3)  # all three in a >=2 streak

    def test_interleaved_non_read_resets_the_streak(self):
        calls = calls_from([
            start("1", "read", path="a"), end("1", "read"),
            start("2", "edit", input="x"), end("2", "edit"),
            start("3", "read", path="b"), end("3", "read"),
        ])
        r = h.detect_serial_reads(calls)
        self.assertEqual(r["max_streak"], 1)
        self.assertEqual(r["serial_reads"], 0)  # no streak of >=2


# --- edit errors ------------------------------------------------------------------

class EditErrorTest(unittest.TestCase):
    def test_anchor_never_displayed_is_an_anchor_mismatch(self):
        calls = calls_from([
            start("1", "edit", input="[f.rs#AB]"),
            end("1", "edit", error=True,
                text="This edit anchors to lines 958 of f.rs that [f.rs#AB] never displayed"),
        ])
        r = h.analyze_edit_errors(calls)
        self.assertEqual(r["total"], 1)
        self.assertEqual(r["anchor_mismatch"], 1)
        self.assertEqual(r["partial_write"], 0)

    def test_range_restatement_is_a_partial_write(self):
        calls = calls_from([
            start("1", "edit", input="[f.rs#AB]"),
            end("1", "edit", error=True,
                text="`PUT 5.=8:` rejected: the body restates lines next to the range"),
        ])
        r = h.analyze_edit_errors(calls)
        self.assertEqual(r["partial_write"], 1)
        self.assertEqual(r["anchor_mismatch"], 0)

    def test_same_file_streak_with_interleaved_other_file(self):
        anchor = "This edit anchors to lines 3 that never displayed"
        calls = calls_from([
            start("1", "edit", input="[f.rs#AB]"),
            end("1", "edit", error=True, text=anchor),
            start("2", "edit", input="[f.rs#CD]"),
            end("2", "edit", error=True, text=anchor),
            start("3", "edit", input="[g.rs#AB]"),
            end("3", "edit", error=True, text=anchor),
            start("4", "edit", input="[f.rs#EF]"),
            end("4", "edit", error=True, text=anchor),
        ])
        streaks = h.analyze_edit_errors(calls)["anchor_mismatch_streaks"]
        self.assertEqual(streaks["max_streak"], 3)
        self.assertEqual(streaks["by_file"], {"f.rs": 3, "g.rs": 1})

    def test_same_file_reset_on_success_or_partial_write(self):
        anchor = "This edit anchors to lines 3 that never displayed"
        calls = calls_from([
            start("1", "edit", input="[f.rs#AB]"),
            end("1", "edit", error=True, text=anchor),
            start("2", "edit", input="[f.rs#CD]"),
            end("2", "edit", error=True, text="range is off"),
            start("3", "edit", input="[f.rs#EF]"),
            end("3", "edit", error=True, text=anchor),
            start("4", "edit", input="[f.rs#12]"),
            end("4", "edit"),
            start("5", "edit", input="[f.rs#34]"),
            end("5", "edit", error=True, text=anchor),
        ])
        streaks = h.analyze_edit_errors(calls)["anchor_mismatch_streaks"]
        self.assertEqual(streaks["max_streak"], 1)
        self.assertEqual(streaks["by_file"], {"f.rs": 1})

    def test_successful_edit_is_not_an_error(self):
        calls = calls_from([
            start("1", "edit", input="[f.rs#AB]"),
            end("1", "edit", error=False, text="ok"),
        ])
        self.assertEqual(h.analyze_edit_errors(calls)["total"], 0)


# --- hygiene ---------------------------------------------------------------------

class HygieneTest(unittest.TestCase):
    def test_conflict_marker_and_debug_leftover_in_written_content(self):
        calls = calls_from([
            start("1", "write", path="f.rs",
                  content="fn x() {\n<<<<<<< HEAD\n}\n"),
            end("1", "write"),
            start("2", "write", path="g.js",
                  content="console.log('debug')\n"),
            end("2", "write"),
            start("3", "write", path="h.rs", content="clean code\n"),
            end("3", "write"),
        ])
        r = h.detect_hygiene(calls)
        self.assertEqual(r["conflict_markers"], 1)
        self.assertEqual(r["debug_leftovers"], 1)

    def test_debug_leftover_in_edit_added_lines(self):
        # omp's edit patch: `+` rows are the added content.
        calls = calls_from([
            start("1", "edit", input="[f.rs#AB]\nPUT >3:\n+dbg!(x);\n+let y = 1;"),
            end("1", "edit"),
        ])
        self.assertEqual(h.detect_hygiene(calls)["debug_leftovers"], 1)

    def test_clean_content_has_no_signals(self):
        calls = calls_from([
            start("1", "write", path="f.rs", content="fn main() {\n    println!(\"hi\");\n}\n"),
            end("1", "write"),
        ])
        r = h.detect_hygiene(calls)
        self.assertEqual(r["conflict_markers"], 0)
        self.assertEqual(r["debug_leftovers"], 0)


# --- green_regression -------------------------------------------------------------

class GreenRegressionTest(unittest.TestCase):
    def test_fail_after_a_pass_is_a_regression(self):
        calls = calls_from([
            start("1", "bash", command="cargo test"), end("1", "bash", exit_code=0),
            start("2", "bash", command="make test"), end("2", "bash", exit_code=101),
        ])
        r = h.detect_green_regression(calls)
        self.assertEqual(r["test_runs"], 2)
        self.assertEqual(r["test_failures"], 1)
        self.assertEqual(r["regressions"], 1)

    def test_failure_before_any_pass_is_not_a_regression(self):
        calls = calls_from([
            start("1", "bash", command="cargo test"), end("1", "bash", exit_code=101),
            start("2", "bash", command="cargo test"), end("2", "bash", exit_code=0),
        ])
        r = h.detect_green_regression(calls)
        self.assertEqual(r["test_failures"], 1)
        self.assertEqual(r["regressions"], 0)

    def test_non_test_command_is_ignored(self):
        calls = calls_from([
            start("1", "bash", command="cargo build"), end("1", "bash", exit_code=1),
        ])
        r = h.detect_green_regression(calls)
        self.assertEqual(r["test_runs"], 0)

    def test_exit_status_layered_over_iserror(self):
        # isError alone is false for a non-zero test exit; details.exitCode
        # is the authoritative signal.
        c = {"error": False, "details": {"exitCode": 101}}
        self.assertEqual(h.bash_exit_status(c), 101)
        # isError true forces a failure regardless.
        self.assertEqual(h.bash_exit_status({"error": True, "details": None}), 1)
        # trace.status fallback when exitCode is absent.
        c = {"error": False, "details": {"trace": json.dumps({"status": 101})}}
        self.assertEqual(h.bash_exit_status(c), 101)
        # no signal -> None (counted as unknown, never guessed).
        self.assertIsNone(h.bash_exit_status({"error": False, "details": None}))


# --- trace name / baseline / summarize / main -------------------------------------

class MiscTest(unittest.TestCase):
    def test_parse_trace_name(self):
        self.assertEqual(
            h.parse_trace_name("factory-task43-planner-1"),
            {"task": 43, "role": "planner", "attempt": 1})
        self.assertEqual(
            h.parse_trace_name("factory-foreman-diag-2"),
            {"task": None, "role": "foreman-diag", "attempt": 2})
        self.assertEqual(h.parse_trace_name("odd-name"),
                         {"task": None, "role": "odd-name", "attempt": None})

    def test_baseline_bash_share(self):
        calls = calls_from([
            start("1", "bash", command="ls"), end("1", "bash"),
            start("2", "read", path="a"), end("2", "read"),
        ])
        b = h.baseline_signals(calls)
        self.assertEqual(b["tool_calls"], 2)
        self.assertEqual(b["bash_share"], 0.5)

    def test_summarize_folds_per_role(self):
        recs = [
            {"role": "implementer", "tool_calls": 10, "bash_share": 0.6,
             "edit_failures": 2, "write_failures": 0,
             "shell_patch": {"total": 3, "by_category": {}, "heredoc_uses": 1},
             "serial_reads": {"read_count": 4, "max_streak": 3, "serial_reads": 3},
             "edit_errors": {"total": 2, "anchor_mismatch": 2, "partial_write": 0, "by_category": {}},
             "hygiene": {"conflict_markers": 0, "debug_leftovers": 0},
             "green_regression": {"test_runs": 1, "test_failures": 0, "regressions": 0, "unknown_exit": 0}},
            {"role": "implementer", "tool_calls": 10, "bash_share": 0.4,
             "edit_failures": 0, "write_failures": 1,
             "shell_patch": {"total": 1, "by_category": {}, "heredoc_uses": 0},
             "serial_reads": {"read_count": 0, "max_streak": 0, "serial_reads": 0},
             "edit_errors": {"total": 0, "anchor_mismatch": 0, "partial_write": 0, "by_category": {}},
             "hygiene": {"conflict_markers": 0, "debug_leftovers": 0},
             "green_regression": {"test_runs": 0, "test_failures": 0, "regressions": 0, "unknown_exit": 0}},
        ]
        row = h.summarize(recs)["per_role"][0]
        self.assertEqual(row["role"], "implementer")
        self.assertEqual(row["runs"], 2)
        self.assertEqual(row["tool_calls"], 20)
        self.assertEqual(row["shell_patch_total"], 4)
        self.assertEqual(row["anchor_mismatch"], 2)
        self.assertEqual(row["max_read_streak"], 3)  # max, not sum
        # bash_share is tool_calls-weighted: (0.6*10 + 0.4*10) / 20 = 0.5
        self.assertEqual(row["bash_share"], 0.5)

    def test_summarize_folds_per_model(self):
        recs = [
            {"role": "implementer", "model": "m1", "tool_calls": 1, "bash_share": 0.0},
            {"role": "implementer", "model": "m2", "tool_calls": 1, "bash_share": 0.0},
        ]
        rows = h.summarize(recs)["per_model"]
        self.assertEqual([r["model"] for r in rows], ["m1", "m2"])
        self.assertEqual([r["runs"] for r in rows], [1, 1])

    def test_main_writes_one_record_per_trace(self):
        with tempfile.TemporaryDirectory() as d:
            trace_dir = os.path.join(d, "traces")
            os.mkdir(trace_dir)
            write_trace(trace_dir, "factory-task1-implementer-1.trace.txt", [
                {"type": "message_end", "message": {
                    "role": "assistant", "model": "Qwen4-test",
                    "provider": "Sushi", "usage": {"totalTokens": 42}}},
                start("1", "bash", command="cargo test"),
                end("1", "bash", exit_code=0),
            ])
            write_trace(trace_dir, "factory-task2-planner-1.trace.txt", [
                start("1", "read", path="a"), end("1", "read"),
            ])
            db = write_run_db(d, [
                ("spot-audit-1", "/old/factory-task1-implementer-1.trace.txt",
                 100, 12, "2026-01-01T00:00:00Z", "2026-01-01T00:00:12Z", "Completed"),
                ("factory-task2-planner-1", None, None, None,
                 "2026-01-01T00:00:00Z", None, "Running"),
            ])
            out = os.path.join(d, "out.jsonl")
            rc = h.main([trace_dir, "--db", db, "--out", out])
            self.assertEqual(rc, 0)
            with open(out, encoding="utf-8") as fh:
                recs = [json.loads(l) for l in fh if l.strip()]
            self.assertEqual(len(recs), 2)
            roles = {r["role"] for r in recs}
            self.assertEqual(roles, {"implementer", "planner"})
            by_trace = {r["trace"]: r for r in recs}
            first = by_trace["factory-task1-implementer-1.trace.txt"]
            self.assertEqual(first["model"], "Qwen4-test")
            self.assertEqual(first["token_tail"], 42)
            self.assertEqual(first["tokens"], 100)
            self.assertEqual(first["duration_secs"], 12)
            second = by_trace["factory-task2-planner-1.trace.txt"]
            self.assertIsNone(second["duration_secs"])

    def test_main_missing_db_warns_and_writes_null_run_fields(self):
        with tempfile.TemporaryDirectory() as d:
            trace_dir = os.path.join(d, "traces")
            os.mkdir(trace_dir)
            write_trace(trace_dir, "factory-task1-implementer-1.trace.txt", [
                start("1", "read", path="a"), end("1", "read"),
            ])
            out = os.path.join(d, "out.jsonl")
            rc = h.main([trace_dir, "--db", os.path.join(d, "missing.sqlite3"),
                         "--out", out])
            self.assertEqual(rc, 0)
            with open(out, encoding="utf-8") as fh:
                rec = json.loads(fh.readline())
            for field in ("run_id", "tokens", "duration_secs", "started_at",
                          "finished_at", "run_status"):
                self.assertIsNone(rec[field])

    def test_main_missing_source_is_an_error_not_a_crash(self):
        with tempfile.TemporaryDirectory() as d:
            rc = h.main([os.path.join(d, "nope")])
            self.assertEqual(rc, 1)


if __name__ == "__main__":
    unittest.main(verbosity=2)