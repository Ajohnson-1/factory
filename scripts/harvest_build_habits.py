#!/usr/bin/env python3
"""P3 build-side habit harvest (modulation plan §3 P3, §7.4.3 "build-side
second").

The review-side harvest (`harvest_behaviors.py`) joins the laya export —
verdicts, findings, regressions. This is the OTHER half of P3: the build-side
habit detectors over the factory's per-run JSONL **traces** (the omp
`--mode json` event streams under `FACTORY_TRACES_DIR`). pi-modulator's
primitives are detectors over exactly that tool-call stream; this ports the
*detection rules* as pure post-hoc functions (§3 P3: "no runtime hooks
needed — post-hoc analysis").

Detectors (per run):

* shell_patch — bash commands that patch/write files through the shell
  (`cat <<EOF >`, `sed -i`, `perl -pi`, inline interpreters writing files)
  instead of the native edit/write tools. Heredoc BODIES are stripped before
  classification and scratch redirects (`> /tmp/...`, `> /dev/null`) excluded,
  so the body content and scratch writes never count as patch signals — the
  §7.3 throwaway regex over-counted exactly that way; this tokenizes.
* serial_reads — streaks of consecutive `read` calls (the serial single-file
  lookup habit: one read per turn instead of batching).
* edit_errors — edit-tool rejections, split into anchor/hunk/payload
  mismatches (`anchor_mismatch`) and range/partial-write rejections
  (`partial_write`: "the body restates lines", "range is off"). omp's edit
  patch format rejects a payload that does not match the file; both are
  build-habit signals (§3 P3 detectors 3 and 4). Anchor mismatches also
  produce per-file streaks: interleaved edits to other files do not reset
  them, while a successful or non-anchor edit of the same file does.
* hygiene — conflict markers (`<<<<<<<` / `>>>>>>>`) and debug leftovers
  (`dbg!`, `console.log`, `debugger`, `breakpoint(`) in the content the run
  wrote or edited (§3 P3 detector 5: pre-commit hygiene).
* green_regression — a test command that passed earlier in the run and fails
  later (§3 P3 detector 6: regression-after-green). The trace corpus makes
  this a COMMAND-LEVEL upper bound, not a test-result tracker: a test
  command's exit status is rarely recorded (`details.exitCode` /
  `details.trace.status` are usually absent), `isError` reflects the
  whole-command exit so a piped `cargo test | grep` masks the test result,
  and real test failures ride isError=false (measured: 0 of 28 real test
  failures set it). The layered signal (isError, then exitCode, then
  trace.status) is best-effort; `unknown_exit` is reported per run so the
  dataset never over-claims — 0 regressions does not mean no regressions.

Plus the §7.3 baseline signals: tool-call count, bash share, edit/write
failure counts.

Each record carries the last assistant `model` and `token_tail` (the last
assistant message's `usage.totalTokens`, with the same component fallback as
`factory-agent`) plus DB-derived `tokens`, `duration_secs`, and run timestamps
from `agent_runs` (§8.5). If the DB is unavailable, the harvest warns and
leaves DB fields `None`; wall time is never inferred from inconsistent trace
timestamps.

Output: `eval/build-habits-<stamp>.jsonl` (one record per run, gitignored
like the tranche exports) + per-role and per-model summaries on stdout.
stdlib only (mirrors `judge_openjev.py` / `harvest_behaviors.py`).

Usage:
    python3 scripts/harvest_build_habits.py [TRACE_DIR_OR_FILE] [--db PATH] [--out PATH]
    make harvest-build                   # newest FACTORY_TRACES_DIR corpus
    make harvest-build ARGS='/mnt/coldStorage/factory-traces --out eval/x.jsonl'
"""

import argparse
import json
import os
import re
import sqlite3
import sys
from datetime import datetime, timezone

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

# Default corpus location: the daemon's trace dir (compose.yaml
# FACTORY_TRACES_DIR). Overridable by env or the positional argument.
DEFAULT_TRACE_DIR = os.environ.get("FACTORY_TRACES_DIR") or "/mnt/coldStorage/factory-traces"
DEFAULT_DB = os.environ.get("FACTORY_DB") or "/var/lib/factory/factory.sqlite3"

# --- shell-patch tokenization ------------------------------------------------

# Heredoc start: `<<EOF`, `<<-EOF`, `<<'EOF'`, `<<"EOF"`. Group 2 is the
# delimiter word the body terminates on.
HEREDOC_RE = re.compile(r"<<-?\s*(['\"]?)([A-Za-z_]\w*)\1")

# An output redirect that is NOT `>&`/`2>` fd duplication.
REDIRECT_RE = re.compile(r">>?\s*(?![&])")

# Inline interpreter file-WRITE signatures. A bare `open(` is NOT a signal —
# `open(f,'rb')` / `open(f).read()` are reads, and a read-only reviewer's
# `python3 -c "...open(...)...print(...)"` analysis must not count as a
# shell patch (§7.3: reviewers' failure mode is not tooling habits). Only a
# write-mode open or an explicit file-write function qualifies.
INTERP_RE = re.compile(r"\b(?:python3?|node|ruby|deno|bun)\b")
INTERP_FLAG_RE = re.compile(r"(?:^|\s)-[ce](?:\s|$)")
INTERP_WRITE_RE = re.compile(
    r"open\s*\([^)]*,\s*['\"][wax]"   # open(path, 'w'/'a'/'x'...)
    r"|mode\s*=\s*['\"][wax]"          # open(path, mode='w')
    r"|writeFile|appendFile|fs\.write|FileWriter")

# In-place edit flags for sed/perl: `-i`, `-i.bak`, combined clusters like
# perl's `-pi`/`-ni` (the `-i` rides inside a short-flag group), and
# `--in-place`. The tool-name check in classify_shell_patch keeps this from
# firing on e.g. `grep -i`.
INPLACE_RE = re.compile(r"(?:^|\s)-[A-Za-z]*i(?:\.[\w.]+)?(?:\s|$)|--in-place")

# Redirect targets that are scratch, not a source file (§7.3 over-count fix).
SCRATCH_PREFIXES = ("/tmp/", "/dev/", "/private/tmp", "/var/folders/")


def strip_heredoc_bodies(command):
    """Remove heredoc bodies, keeping the opening line (the `<<EOF >` structure).

    The body is file CONTENT, not a command — classifying it would let a
    `sed`/`open` string inside the payload masquerade as a patch command. The
    opening line is kept so the heredoc-write structure is still visible.
    """
    out = []
    delim = None
    for line in command.split("\n"):
        if delim is not None:
            if line.strip() == delim:
                delim = None
            continue
        m = HEREDOC_RE.search(line)
        if m:
            delim = m.group(2)
        out.append(line)
    return "\n".join(out)


def _scratch_only_redirect(cmd):
    """True when every `>` target is a scratch path (never a source file)."""
    targets = re.findall(r">>?\s*([^\s|;&]+)", cmd)
    if not targets:
        return False
    return all(
        t.startswith(SCRATCH_PREFIXES) or "scratch" in t for t in targets)


def _has_inplace_flag(cmd, tool):
    """True when `tool`'s OWN leading flags carry an in-place `-i`.

    Scoped to the tool's flag run (the `-` tokens right after `sed`/`perl`,
    up to the first non-flag argument) instead of the whole command, so
    `grep -i ... | sed -n` and `sed -n | grep -i` do not fire on each other's
    `-i`. A read-only reviewer's inspection commands (`sed -n 'p' | grep -i`)
    are exactly what this must not flag (§7.3: reviewers' failure mode is not
    tooling habits).
    """
    pat = re.compile(r"\b%s\b((?:\s+-{1,2}[A-Za-z.-]*)+)" % re.escape(tool))
    return any(INPLACE_RE.search(m.group(1)) for m in pat.finditer(cmd))


def classify_shell_patch(cmd):
    """Classify a heredoc-stripped bash command, or None.

    Ordered so the heredoc-write structure wins over an in-body keyword; the
    categories are the §3 P3 shell-patch shapes.
    """
    if HEREDOC_RE.search(cmd) and REDIRECT_RE.search(cmd) \
            and not _scratch_only_redirect(cmd):
        return "heredoc_write"
    if _has_inplace_flag(cmd, "sed"):
        return "sed_inplace"
    if _has_inplace_flag(cmd, "perl"):
        return "perl_inplace"
    if INTERP_RE.search(cmd) and INTERP_FLAG_RE.search(cmd) \
            and INTERP_WRITE_RE.search(cmd):
        return "inline_interpreter"
    return None


# --- edit-error categorization ------------------------------------------------

# Ordered; the first match wins (partial-write rejections are checked first so
# a range error is never also counted as a bare anchor error).
EDIT_CATEGORIES = [
    (r"restates lines|would write lines|range is off|too short to be the full",
     "partial_write"),
    # The dominant rejection: the edit anchors to lines the run never saw
    # ("This edit anchors to lines X that [file#hash] never displayed") — a
    # guessed anchor, the core edit-anchor-mismatch habit (§3 P3 detector 3).
    (r"anchors to lines|never displayed", "anchor_lines_unseen"),
    (r"anchor line", "anchor_conflict"),
    (r"hunk or file header|looks like a hunk", "hunk_parse"),
    (r"payload line has no preceding hunk", "payload_no_header"),
    (r"PLACEHOLDER", "placeholder"),
    (r"`-` rows are not valid", "invalid_row"),
]
# The anchor-side categories sum to `anchor_mismatch`; the range-side one is
# `partial_write`.
ANCHOR_CATEGORIES = {"anchor_lines_unseen", "anchor_conflict", "hunk_parse",
                     "payload_no_header", "placeholder", "invalid_row"}


# --- hygiene ------------------------------------------------------------------

# Unambiguous git conflict markers (`=======` alone is ambiguous — markdown
# heading underlines — so it is not a signal on its own).
CONFLICT_MARKERS = ("<<<<<<<", ">>>>>>>")
DEBUG_RES = [
    r"\bdbg!\s*[!(]",
    r"\btrace!\s*[!(]",
    r"\bconsole\.log\s*\(",
    r"\bdebugger\b",
    r"\bbreakpoint\s*\(",
]

# --- green→regression ---------------------------------------------------------

TEST_CMD_RE = re.compile(
    r"\b(?:cargo\s+(?:test|nextest)|make\s+test|pytest|python3?\s+-m\s+pytest"
    r"|npm\s+(?:run\s+)?test|yarn\s+test|pnpm\s+test|go\s+test|jest|vitest)\b")


# --- trace parsing -------------------------------------------------------------

def extract_result_text(result):
    """Join the text items of a tool result's content[] (error messages ride
    here)."""
    if not isinstance(result, dict):
        return ""
    content = result.get("content")
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        parts = [it.get("text") for it in content
                 if isinstance(it, dict) and it.get("type") == "text"
                 and isinstance(it.get("text"), str)]
        return "\n".join(parts)
    return ""


def usage_token_count(usage):
    """Total tokens from one omp usage object, using the factory fallback."""
    total = usage.get("totalTokens")
    if isinstance(total, int) and not isinstance(total, bool):
        return total
    count = 0
    for key in ("input", "output", "cacheRead", "cacheWrite"):
        value = usage.get(key)
        if isinstance(value, int) and not isinstance(value, bool):
            count += value
    return count


def parse_trace(path):
    """Return (ordered tool calls, trace metadata) from one trace file.

    Joins `tool_execution_start` (toolName + args) with its matching
    `tool_execution_end` (isError + result) by toolCallId, preserving start
    order. A `# omp session ...` header and malformed/partial lines are
    skipped (traces are append-only; a torn last line is normal). The exact
    `--- stderr ---` separator ends stdout; stderr is never parsed as events.
    Metadata records the last assistant model/provider and its token tail.
    """
    calls = []
    by_id = {}
    metadata = {"model": None, "provider": None, "token_tail": None}
    with open(path, "r", encoding="utf-8", errors="replace") as fh:
        for line in fh:
            line = line.rstrip("\n")
            if line == "--- stderr ---":
                break
            line = line.strip()
            if not line or line.startswith("#"):
                continue
            try:
                ev = json.loads(line)
            except ValueError:
                continue
            if not isinstance(ev, dict):
                continue
            message = ev.get("message")
            if isinstance(message, dict) and message.get("role") == "assistant":
                model = message.get("model")
                if isinstance(model, str):
                    metadata["model"] = model
                provider = message.get("provider")
                if isinstance(provider, str):
                    metadata["provider"] = provider
                usage = message.get("usage")
                if isinstance(usage, dict):
                    metadata["token_tail"] = usage_token_count(usage)
            etype = ev.get("type")
            if etype == "tool_execution_start":
                call = {
                    "tool": ev.get("toolName"),
                    "args": ev.get("args") or {},
                    "error": False,
                    "result_text": "",
                    "details": None,
                }
                cid = ev.get("toolCallId")
                if cid is not None:
                    by_id[cid] = call
                calls.append(call)
            elif etype == "tool_execution_end":
                cid = ev.get("toolCallId")
                call = by_id.get(cid)
                if call is None:
                    call = {"tool": ev.get("toolName"), "args": {},
                            "error": False, "result_text": "", "details": None}
                    if cid is not None:
                        by_id[cid] = call
                    calls.append(call)
                call["error"] = bool(ev.get("isError"))
                result = ev.get("result")
                if isinstance(result, dict):
                    call["details"] = result.get("details")
                if call["error"]:
                    # The joined result text is only consumed by the
                    # edit-error analysis; skipping it for the (vast majority)
                    # successful calls keeps a full-corpus run at seconds
                    # instead of ~a minute (tool results can be 100s of KB).
                    call["result_text"] = extract_result_text(result)
    return calls, metadata


def parse_trace_name(stem):
    """role / task / attempt from a trace stem.

    `factory-task43-planner-1` -> task 43, role planner, attempt 1. The
    foreman diag traces (`factory-foreman-diag-1`) carry no task; their role
    is the middle segment. Anything else keeps the whole stem as the role.
    """
    m = re.match(r"^factory-task(\d+)-(.+)-(\d+)$", stem)
    if m:
        return {"task": int(m.group(1)), "role": m.group(2),
                "attempt": int(m.group(3))}
    m = re.match(r"^factory-(.+)-(\d+)$", stem)
    if m:
        return {"task": None, "role": m.group(1), "attempt": int(m.group(2))}
    return {"task": None, "role": stem, "attempt": None}


# --- detectors -----------------------------------------------------------------

def baseline_signals(calls):
    total = len(calls)
    bash = sum(1 for c in calls if c["tool"] == "bash")
    return {
        "tool_calls": total,
        "bash_calls": bash,
        "bash_share": round(bash / total, 3) if total else 0.0,
        "edit_failures": sum(1 for c in calls
                             if c["tool"] == "edit" and c["error"]),
        "write_failures": sum(1 for c in calls
                              if c["tool"] == "write" and c["error"]),
    }


def detect_shell_patch(calls):
    counts = {"heredoc_write": 0, "sed_inplace": 0, "perl_inplace": 0,
              "inline_interpreter": 0}
    heredoc_uses = 0
    for c in calls:
        if c["tool"] != "bash":
            continue
        cmd = c["args"].get("command")
        if not isinstance(cmd, str):
            continue
        if HEREDOC_RE.search(cmd):
            heredoc_uses += 1
        cat = classify_shell_patch(strip_heredoc_bodies(cmd))
        if cat:
            counts[cat] += 1
    return {"total": sum(counts.values()), "by_category": counts,
            "heredoc_uses": heredoc_uses}


def detect_serial_reads(calls):
    max_streak = 0
    cur = 0
    serial = 0
    read_count = 0
    for c in calls:
        if c["tool"] == "read":
            read_count += 1
            cur += 1
            continue
        if cur >= 2:
            serial += cur
        max_streak = max(max_streak, cur)
        cur = 0
    if cur >= 2:
        serial += cur
    max_streak = max(max_streak, cur)
    return {"read_count": read_count, "max_streak": max_streak,
            "serial_reads": serial}


def edit_file(c):
    """The edit target from omp's path arg or `[file#hash]` patch header."""
    args = c["args"]
    path = args.get("path")
    if isinstance(path, str) and path:
        return path
    patch = args.get("input")
    if isinstance(patch, str):
        header = patch.split("\n", 1)[0].strip()
        match = re.match(r"^\[(.*)#[0-9A-Fa-f]+\]$", header)
        if match:
            return match.group(1)
    return None


def analyze_edit_errors(calls):
    by_category = {}
    edit_errors = 0
    streaks = {}
    max_by_file = {}
    max_streak = 0
    for c in calls:
        if c["tool"] != "edit":
            continue
        file = edit_file(c)
        if not c["error"]:
            if file is not None:
                streaks[file] = 0
            continue
        edit_errors += 1
        cat = "other"
        for pat, name in EDIT_CATEGORIES:
            if re.search(pat, c["result_text"]):
                cat = name
                break
        by_category[cat] = by_category.get(cat, 0) + 1
        if file is None:
            continue
        if cat in ANCHOR_CATEGORIES:
            streaks[file] = streaks.get(file, 0) + 1
            max_by_file[file] = max(max_by_file.get(file, 0), streaks[file])
            max_streak = max(max_streak, streaks[file])
        else:
            # A successful edit or a non-anchor failure resets only this file.
            streaks[file] = 0
    return {
        "total": edit_errors,
        "anchor_mismatch": sum(v for k, v in by_category.items()
                               if k in ANCHOR_CATEGORIES),
        "partial_write": by_category.get("partial_write", 0),
        "by_category": by_category,
        "anchor_mismatch_streaks": {
            "max_streak": max_streak,
            "by_file": max_by_file,
        },
    }


def written_content(c):
    """The file content a write/edit call puts on disk."""
    args = c["args"]
    if c["tool"] == "write":
        v = args.get("content")
        return v if isinstance(v, str) else ""
    if c["tool"] == "edit":
        v = args.get("input")
        if isinstance(v, str):
            # omp's edit patch: `+`-prefixed rows are the added content.
            return "\n".join(l[1:] for l in v.split("\n")
                             if l.startswith("+"))
    return ""


def detect_hygiene(calls):
    conflict = 0
    debug = 0
    for c in calls:
        if c["tool"] not in ("edit", "write"):
            continue
        content = written_content(c)
        if not content:
            continue
        if any(m in content for m in CONFLICT_MARKERS):
            conflict += 1
        if any(re.search(p, content) for p in DEBUG_RES):
            debug += 1
    return {"conflict_markers": conflict, "debug_leftovers": debug}


def bash_exit_status(c):
    """Best-effort exit status: details.exitCode, else details.trace.status,
    else the isError flag. None when the trace carries no usable signal."""
    if c["error"]:
        return 1
    details = c["details"]
    if isinstance(details, dict):
        ec = details.get("exitCode")
        if isinstance(ec, int):
            return ec
        trace = details.get("trace")
        if isinstance(trace, str):
            try:
                t = json.loads(trace)
            except ValueError:
                t = None
            if isinstance(t, dict) and isinstance(t.get("status"), int):
                return t["status"]
    return None


def detect_green_regression(calls):
    seen_green = False
    regressions = 0
    test_runs = test_failures = unknown = 0
    for c in calls:
        if c["tool"] != "bash":
            continue
        cmd = c["args"].get("command")
        if not isinstance(cmd, str) or not TEST_CMD_RE.search(cmd):
            continue
        test_runs += 1
        status = bash_exit_status(c)
        if status is None:
            unknown += 1
            continue
        if status != 0:
            test_failures += 1
            if seen_green:
                regressions += 1
        else:
            seen_green = True
    return {"test_runs": test_runs, "test_failures": test_failures,
            "regressions": regressions, "unknown_exit": unknown}


# --- harvest -------------------------------------------------------------------

def trace_stem(path):
    name = os.path.basename(path)
    if name.endswith(".trace.txt"):
        return name[: -len(".trace.txt")]
    return name


def load_agent_runs(path):
    """Read run accounting read-only, indexed by run id and trace stem."""
    if not os.path.exists(path):
        raise FileNotFoundError("no factory DB at %s" % path)
    conn = sqlite3.connect("file:%s?mode=ro" % path, uri=True)
    try:
        rows = conn.execute(
            "SELECT run_id, trace_path, tokens, duration_secs, started_at, "
            "finished_at, status FROM agent_runs").fetchall()
    finally:
        conn.close()
    by_id = {}
    by_trace = {}
    for run_id, trace_path, tokens, duration_secs, started_at, finished_at, status in rows:
        meta = {
            "run_id": run_id,
            "tokens": tokens,
            "duration_secs": duration_secs,
            "started_at": started_at,
            "finished_at": finished_at,
            "run_status": status,
        }
        by_id[run_id] = meta
        if trace_path:
            by_trace[trace_stem(trace_path)] = meta
    return {"by_id": by_id, "by_trace": by_trace}


def harvest_run(path, run_meta=None):
    """One trace file -> one behavior record, joined to DB run accounting."""
    stem = trace_stem(path)
    calls, trace_meta = parse_trace(path)
    rec = {"trace": os.path.basename(path)}
    rec.update(parse_trace_name(stem))
    rec.update(trace_meta)
    rec.update({
        "run_id": None,
        "tokens": None,
        "duration_secs": None,
        "started_at": None,
        "finished_at": None,
        "run_status": None,
    })
    if run_meta is not None:
        rec.update(run_meta)
    rec.update(baseline_signals(calls))
    rec["shell_patch"] = detect_shell_patch(calls)
    rec["serial_reads"] = detect_serial_reads(calls)
    rec["edit_errors"] = analyze_edit_errors(calls)
    rec["hygiene"] = detect_hygiene(calls)
    rec["green_regression"] = detect_green_regression(calls)
    return rec


def harvest_dir(trace_dir, run_index=None):
    recs = []
    for name in sorted(os.listdir(trace_dir)):
        if not name.endswith(".trace.txt"):
            continue
        path = os.path.join(trace_dir, name)
        try:
            run_meta = None
            if run_index is not None:
                stem = trace_stem(path)
                run_meta = (run_index["by_trace"].get(stem)
                            or run_index["by_id"].get(stem))
            recs.append(harvest_run(path, run_meta))
        except OSError as err:
            print("warning: %s: unreadable (%s)" % (name, err),
                  file=sys.stderr)
    return recs


def harvest_records(source, run_index=None):
    """A trace dir or a single trace file -> records."""
    if os.path.isdir(source):
        return harvest_dir(source, run_index)
    if os.path.isfile(source):
        run_meta = None
        if run_index is not None:
            stem = trace_stem(source)
            run_meta = (run_index["by_trace"].get(stem)
                        or run_index["by_id"].get(stem))
        return [harvest_run(source, run_meta)]
    return None


# --- summary -------------------------------------------------------------------

# (label, path, mode). `path` is a tuple of nested keys (empty = the record
# top level); `mode` is how the per-run value folds into the role aggregate:
#   count        +1 per run
#   sum          add the value
#   max          keep the largest (the worst single run's streak)
#   weighted_avg value weighted by the run's tool_calls (bash share)
_SUMMARY_SIGNALS = [
    ("runs", (), "count"),
    ("tool_calls", ("tool_calls",), "sum"),
    ("bash_share", ("bash_share",), "weighted_avg"),
    ("shell_patch_total", ("shell_patch", "total"), "sum"),
    ("heredoc_uses", ("shell_patch", "heredoc_uses"), "sum"),
    ("serial_reads", ("serial_reads", "serial_reads"), "sum"),
    ("max_read_streak", ("serial_reads", "max_streak"), "max"),
    ("edit_errors", ("edit_errors", "total"), "sum"),
    ("anchor_mismatch", ("edit_errors", "anchor_mismatch"), "sum"),
    ("max_anchor_mismatch_streak", ("edit_errors", "anchor_mismatch_streaks", "max_streak"), "max"),
    ("partial_write", ("edit_errors", "partial_write"), "sum"),
    ("total_tokens", ("tokens",), "sum"),
    ("max_token_tail", ("token_tail",), "max"),
    ("total_duration_secs", ("duration_secs",), "sum"),
    ("max_duration_secs", ("duration_secs",), "max"),
    ("conflict_markers", ("hygiene", "conflict_markers"), "sum"),
    ("debug_leftovers", ("hygiene", "debug_leftovers"), "sum"),
    ("test_runs", ("green_regression", "test_runs"), "sum"),
    ("test_failures", ("green_regression", "test_failures"), "sum"),
    ("green_to_regression", ("green_regression", "regressions"), "sum"),
    ("edit_failures", ("edit_failures",), "sum"),
    ("write_failures", ("write_failures",), "sum"),
]


def _get(rec, path):
    """Walk a nested key path; 0 when any level is missing or non-numeric."""
    cur = rec
    for key in path:
        if not isinstance(cur, dict):
            return 0
        cur = cur.get(key, 0)
    return cur if isinstance(cur, (int, float)) else 0


def _summarize_groups(records, group_key, group_label):
    by_group = {}
    for r in records:
        group = r.get(group_key) or "unknown"
        agg = by_group.setdefault(group, {})
        for signal_label, path, mode in _SUMMARY_SIGNALS:
            if mode == "count":
                agg[signal_label] = agg.get(signal_label, 0) + 1
                continue
            val = _get(r, path)
            if mode == "sum":
                agg[signal_label] = agg.get(signal_label, 0) + val
            elif mode == "max":
                agg[signal_label] = max(agg.get(signal_label, val), val)
            elif mode == "weighted_avg":
                tc = r.get("tool_calls", 0)
                agg["_share_num"] = agg.get("_share_num", 0) + val * tc
                agg["_share_den"] = agg.get("_share_den", 0) + tc
    rows = []
    for group in sorted(by_group):
        agg = by_group[group]
        den = agg.pop("_share_den", 0)
        num = agg.pop("_share_num", 0)
        agg["bash_share"] = round(num / den, 3) if den else 0.0
        agg[group_label] = group
        rows.append(agg)
    return rows


def summarize(records):
    """Per-role and per-model aggregation (the §7.3 shape)."""
    return {
        "per_role": _summarize_groups(records, "role", "role"),
        "per_model": _summarize_groups(records, "model", "model"),
    }


def write_records(path, records):
    with open(path, "w", encoding="utf-8") as fh:
        for rec in records:
            fh.write(json.dumps(rec, ensure_ascii=False, sort_keys=True) + "\n")


def print_summary(summary, source, out_path):
    print("P3 build-side habit harvest — %s" % source)
    if not summary["per_role"]:
        print("no traces found")
        return
    for title, rows, group_label in (
            ("per-role", summary["per_role"], "role"),
            ("per-model", summary["per_model"], "model")):
        print(title)
        cols = [group_label, "runs", "tool_calls", "bash_share",
                "shell_patch_total", "heredoc_uses", "serial_reads",
                "edit_errors", "anchor_mismatch", "max_anchor_mismatch_streak",
                "partial_write", "conflict_markers", "debug_leftovers",
                "test_runs", "green_to_regression", "max_duration_secs",
                "max_token_tail"]
        widths = {group_label: 16}
        header = "  ".join(("%-*s" % (widths.get(c, 9), c)) for c in cols)
        print(header)
        for row in rows:
            cells = []
            for c in cols:
                v = row.get(c, 0)
                if c == "bash_share":
                    cells.append("%-*s" % (widths.get(c, 9), "%.0f%%" % (100 * v)))
                else:
                    cells.append("%-*s" % (widths.get(c, 9), str(v)))
            print("  ".join(cells))
        print()
    print("note: green_regression is a command-level upper bound — the trace")
    print("      corpus rarely records a test command's exit status and piped")
    print("      output masks the result, so unknown_exit is reported per run;")
    print("      0 regressions does not mean no regressions.")
    print("wrote %s" % out_path)


def main(argv=None, out_dir=None):
    ap = argparse.ArgumentParser(
        description="P3 build-side habit harvest: detect build-habit failure "
                    "modes in the factory's JSONL agent traces (modulation "
                    "plan §3 P3).")
    ap.add_argument("source", nargs="?", default=None,
                    help="trace dir or a single .trace.txt file "
                         "(default: $FACTORY_TRACES_DIR or "
                         "/mnt/coldStorage/factory-traces)")
    ap.add_argument("--db", default=DEFAULT_DB,
                    help="optional factory SQLite DB for agent_runs timing and "
                         "tokens; read failures warn and leave DB fields null "
                         "(default: $FACTORY_DB or /var/lib/factory/factory.sqlite3)")
    ap.add_argument("--out", default=None,
                    help="write the dataset here instead of "
                         "eval/build-habits-<stamp>.jsonl")
    args = ap.parse_args(argv)

    source = args.source or DEFAULT_TRACE_DIR
    if not os.path.exists(source):
        print("harvest-build: no trace source at %s — pass a path or set "
              "FACTORY_TRACES_DIR" % source, file=sys.stderr)
        return 1

    try:
        run_index = load_agent_runs(args.db)
    except (OSError, sqlite3.Error) as err:
        print("harvest-build: warning: cannot read agent_runs from %s (%s); "
              "emitting records with null DB fields" % (args.db, err),
              file=sys.stderr)
        run_index = None
    records = harvest_records(source, run_index)
    if records is None:
        print("harvest-build: %s is not a dir or file" % source,
              file=sys.stderr)
        return 1
    if not records:
        print("harvest-build: %s carried no .trace.txt records" % source,
              file=sys.stderr)
        return 1

    summary = summarize(records)

    eval_dir = out_dir if out_dir is not None else os.path.join(REPO_ROOT, "eval")
    out_path = args.out
    if out_path is None:
        stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
        out_path = os.path.join(eval_dir, "build-habits-%s.jsonl" % stamp)
    write_records(out_path, records)
    print_summary(summary, source, out_path)
    return 0


if __name__ == "__main__":
    sys.exit(main())