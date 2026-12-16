#!/usr/bin/env python3
"""Process-vs-outcome evaluator for exported laya datasets (gap G8).

    python3 scripts/check_process.py <mode> <dataset.jsonl> \
        [--traces-dir DIR] [--allow-tool NAME]... [--report PATH]

    mode ∈ trajectory | traces | all   (default: all)

The question this script answers — and the one the outcome judge
deliberately does not: *is the process well-formed, independent of the
outcome?* A "right answer, broken path" run must not pass here, and a
well-formed process that nonetheless regressed post-merge is not this
script's business: outcome stays the judge/store axis. Separation is
structural — the exported state selects WHICH presence rules apply (a
Merged record owes the full chain; an in-flight record owes none) and
never computes a verdict; the outcome label fields are never read.

Data contract (input 1 — the export): one `factory export laya --out
<f>.jsonl` line per task. Parsed with judge_openjev.read_records, and the
Recorded envelope is unwrapped with judge_openjev.event_payload for the
same M5-review reason as the judge: reading `type` off the envelope
({seq, dedup_key, at, event:{...}}) silently yields nothing. Keys
consumed: task_id, repo, tier, state, events[], runs[].

Data contract (input 2 — the trace corpus, optional): `<run_id>.trace.txt`
bodies in write_trace format (factory-agent): an optional
`# omp session <id>` header line, the omp JSONL stdout, the exact
`--- stderr ---` separator, then stderr (ignored here). `--traces-dir DIR`
maps basename(trace_path) → DIR/<name> (container names embed the task
id, so they are unique). Exports carry trace_path references only (12A
§2) — the bodies live on the deploy host — so a missing dir, a missing
file, or a null trace_path SKIPs with a note citing that contract: never
a silent pass, never a FAIL. pr-agent runs SKIP as N/A: pr_agent.rs is a
non-omp runtime, and auditing its CLI output as an omp stream would
produce a misleading "0 calls PASS".

Check families (the row names are the report's check labels):

  trajectory (T1-T24, over the event log)
    T1 genesis_present, T2 genesis_first (duplicate task_created rows are
      tolerated — every legacy record carries a migration-artifact
      duplicate; flagging it would fail the known-good corpus),
      T3 seq_monotonic (append-only discipline, 12A §1).
    T4-T14 order: first-occurrence positions; each rule applies when
      both event types occur. The plan's T-numbers label the eight chain
      events (plan_generated, plan_approved, implementation_started,
      pr_created, pr_updated, ci_started, ci_completed, review_started);
      the ten arrows are the checks, and review_started doubles as a
      fan-out target and as T12's source.
    T15-T18 presence, selected by state: Merged ⇒ the full chain;
      Cancelled ⇒ task_created + cancel_requested; Rejected ⇒
      task_created + (plan_rejected | escalation_abandon); Escalated ⇒
      task_created + (escalated | budget_exhausted | agent_run_failed) —
      the disjunction is required because the budget/failure paths park
      Escalated WITHOUT an escalated event (corpus task 8). Non-terminal
      states skip presence with an "in-flight/stale export" note.
    T19-T24 consumption — later steps consume earlier outputs:
      plan_approved consumes a generated plan_version_id;
      implementation_started/planning_started run_ids resolve against
      runs[] with the right role (an unrecorded planner run is a soft
      flag, not a defect — the legacy escape, flow.rs:2544);
      ci_completed/findings_consolidated heads were carried by an
      earlier PR/review; completed omp-role runs carry their trace_path
      (pr-agent exempt — no trace artifact, corpus tasks 4/5/7).

  traces (A1-A8, per run; omp roles only)
    A1 invented_tool (name not registered and not MCP-shaped),
      A2 wrong_args (required-key/type table, mode-stable tools only),
      A3 forbidden_call (mutating tools from read-only-worktree roles),
      A4 runtime_rejected_tool (isError + rejection text — a
      name-independent evidence path),
      A5 tool_error / A6 dangling_call / A7 end_without_start /
      A8 unparseable_stream_line — soft flags: missing files, bash
      exits, edit rejections, and timeout truncation are normal agent
      experience, never verdicts.

Unknown ⇒ loud, never silent: an unknown tool name FAILS with the remedy
printed (extend KNOWN_TOOLS deliberately, or --allow-tool NAME, which
demotes that name to a soft flag); an MCP-shaped name is never "invented"
(MCP tool surfaces vary per deployment — the Trilium MCP tools the
prompts mandate, for one). Unknown event types are inert (forward-
compatible vocabulary); unknown stream lines are soft-flagged, never
fatal (redaction substitutes `[redacted:NAME]` — JSON stays valid, but
the parser does not assume it).

Exit codes (run_eval/judge discipline): 0 all PASS/SKIP · 1 any FAIL ·
2 dataset unreadable — infra outranks verdict. A dataset with no
parseable records is unreadable in substance: a green verdict on nothing
is a lie.

`--report PATH` writes a TSV whose rows pin the rules version, so a
scored artifact never outlives the instrument that produced it
(G6's unpinned-score trap, pre-empted). Default output is stdout-only —
this is a diagnostic scan (run_eval.py precedent); the judge's
report-file-by-default behavior is deliberately not copied.

stdlib only; no network; no LLM. This script is an operator-run
evaluator (like `make judge`), not a CI gate.
"""

import argparse
import json
import os
import re
import sys
from collections import namedtuple

from judge_openjev import event_payload, read_records, tsv_cell

# Bump deliberately when a check is added, removed, or semantics change;
# the version rides every TSV row (run_eval.py's KIND_EXPECT/BANDS
# precedent: the instrument is part of the artifact).
PROCESS_RULES_VERSION = "g8-process-rules-v1"

# The omp tool registry this evaluator knows, pinned to the omp version
# the runner image ships (re-verified against omp 19.0.1's tools/ docs at
# implementation time; the eval-prelude namespaces — browser/computer/
# dsm/github — are included because a dispatch may surface them as
# toolName). EXTEND DELIBERATELY: a missing name FAILS as invented (A1),
# so adding one is a deliberate act with a diff trail, never a quiet fix
# to silence a red report.
KNOWN_TOOLS = frozenset({
    "ask", "ast_edit", "ast_grep", "bash", "browser", "checkpoint",
    "computer", "context_notes", "debug", "dsm", "edit", "eval", "find",
    "generate_image", "github", "glob", "grep", "learn", "lsp",
    "manage_skill", "memory_edit", "new_context", "read", "recall",
    "reflect", "retain", "rewind", "security_scan", "task", "todo",
    "tts", "wait", "web_search", "write",
})

# omp's MCP wire naming, verified against the shipped binary (tool names
# are built as `mcp__<server>_<tool>`; the runtime itself classifies any
# `mcp__`-prefixed name as an MCP tool, and the Claude Code
# `mcp__<server>__<tool>` spelling is accepted at dispatch). MCP tool
# surfaces vary per deployment, so an MCP-shaped name is never "invented"
# here — it gets the runtime's own classification, not a registry guess.
MCP_TOOL_RE = re.compile(r"^mcp__[A-Za-z0-9_-]+$")

# A2's required-key table: mode-stable tools ONLY (the plan's scope — no
# schema guesswork outside it; tools absent from this table get name-only
# checks). Every required value is a primitive str. `edit{input}` pins
# the hashline wire contract (omp's default edit mode; the runner image
# ships the default config) — a documented mode dependency, extend
# deliberately alongside the tool's wire format.
ARG_SHAPES = {
    "read": ("path",),
    "write": ("path", "content"),
    "bash": ("command",),
    "edit": ("input",),
    "grep": ("pattern",),
    "glob": ("pattern",),
    "web_search": ("query",),
}

# A3's mutating set, from the roles whose worktree is mounted read-only
# (planner: flow.rs planner_launch; reviewers: review.rs reviewer_launch —
# both `worktree_readonly: true`). The implementer is exempt: writing is
# its job. `bash` is NOT forbidden — the read-only mount is the mechanical
# guard, and bash command semantics are not statically decidable (11A).
# EXTEND DELIBERATELY, together with the worktree policy it encodes.
MUTATING_TOOLS = frozenset({"write", "edit", "ast_edit"})
FORBIDDEN_BY_ROLE = frozenset({"planner", "correctness", "security", "maintainability"})

# Known run roles: the AgentRole wire names (factory-agent lib.rs) plus
# pr-agent, the one non-omp runtime (review.rs start_run, pr_agent.rs).
KNOWN_ROLES = frozenset({
    "planner", "implementer", "correctness", "security",
    "maintainability", "pr-agent",
})
NON_OMP_ROLES = frozenset({"pr-agent"})

# A4's runtime-rejection matcher: a name-independent evidence path (an
# unknown-tool rejection surfaces at runtime whatever the name). Loose by
# design — a matcher that never matches degrades to no-fire; it must
# never false-fire on ordinary tool errors ("no such file" is not
# "no such tool").
RUNTIME_REJECTED_RE = re.compile(
    r"unknown tool|no such tool|not registered|unrecognized tool", re.I)

REPORT_COLUMNS = [
    "unit", "task_id", "repo", "tier", "state", "mode", "verdict",
    "failed", "flags", "checks_run", "checks_skipped", "rules_version",
]

# (check name, earlier event, later event) — first-occurrence positions;
# the rule applies when both event types occur, else the check SKIPs.
ORDER_CHECKS = [
    ("T4_plan_generated_before_plan_approved", "plan_generated", "plan_approved"),
    ("T5_plan_approved_before_implementation_started", "plan_approved", "implementation_started"),
    ("T6_implementation_started_before_pr_created", "implementation_started", "pr_created"),
    ("T7_pr_created_before_pr_updated", "pr_created", "pr_updated"),
    ("T7_pr_created_before_ci_started", "pr_created", "ci_started"),
    ("T7_pr_created_before_ci_completed", "pr_created", "ci_completed"),
    ("T7_pr_created_before_review_started", "pr_created", "review_started"),
    ("T12_review_started_before_findings_consolidated", "review_started", "findings_consolidated"),
    ("T13_ci_started_before_ci_completed", "ci_started", "ci_completed"),
    ("T14_pr_created_before_merged", "pr_created", "merged"),
]

# T15's chain for a Merged record: the full process a merge attests to.
MERGED_CHAIN = [
    "task_created", "plan_generated", "plan_approved",
    "implementation_started", "pr_created", "ci_completed", "merged",
]

Row = namedtuple("Row", "name status detail")
_MISSING = object()


def _seq_and_payloads(events):
    """[(envelope_seq, payload)] in log order, via the shared unwrap."""
    out = []
    for e in events or []:
        if not isinstance(e, dict):
            continue
        p = event_payload(e)
        if isinstance(p, dict):
            out.append((e.get("seq"), p))
    return out


def _first_occurrence(types):
    first = {}
    for i, t in enumerate(types):
        first.setdefault(t, i)
    return first


def _presence_row(state, present):
    """T15-T18: exactly one presence row per record, selected by state.

    The state selects WHICH presence rule applies; it never computes a
    verdict (outcome stays the judge/store axis). A non-terminal state
    owes no chain — an in-flight or stale export skips presence with a
    note, not a failure.
    """
    if state == "Merged":
        missing = [c for c in MERGED_CHAIN if c not in present]
        if missing:
            return Row("T15_presence_merged", "fail",
                       f"Merged record is missing chain events: {', '.join(missing)}")
        return Row("T15_presence_merged", "pass", "full merge chain present")
    if state == "Cancelled":
        missing = [c for c in ("task_created", "cancel_requested") if c not in present]
        if missing:
            return Row("T16_presence_cancelled", "fail",
                       f"Cancelled record is missing: {', '.join(missing)}")
        return Row("T16_presence_cancelled", "pass", "genesis + cancel_requested present")
    if state == "Rejected":
        if "task_created" not in present:
            return Row("T17_presence_rejected", "fail", "Rejected record has no task_created")
        if not ({"plan_rejected", "escalation_abandon"} & present):
            return Row("T17_presence_rejected", "fail",
                       "Rejected record carries neither plan_rejected nor escalation_abandon")
        return Row("T17_presence_rejected", "pass", "genesis + rejection path present")
    if state == "Escalated":
        if "task_created" not in present:
            return Row("T18_presence_escalated", "fail", "Escalated record has no task_created")
        # The disjunction is required: budget_exhausted and non-retryable
        # agent_run_failed park Escalated WITHOUT an escalated event.
        if not ({"escalated", "budget_exhausted", "agent_run_failed"} & present):
            return Row("T18_presence_escalated", "fail",
                       "Escalated record carries none of escalated/budget_exhausted/agent_run_failed")
        return Row("T18_presence_escalated", "pass", "genesis + escalation path present")
    return Row("T15-T18_presence", "skip",
               f"state {state!r} is not terminal — in-flight/stale export, presence rules owe no chain")


def trajectory_rows(record):
    """T1-T24 over one export record's event log. Returns the row list."""
    seqd = _seq_and_payloads(record.get("events"))
    payloads = [p for _, p in seqd]
    types = [p.get("type") for p in payloads if isinstance(p.get("type"), str)]
    present = set(types)
    first = _first_occurrence(types)
    runs = {r.get("run_id"): r for r in record.get("runs") or []
            if isinstance(r, dict) and r.get("run_id")}
    rows = []

    # -- integrity: genesis + append-only discipline -------------------
    rows.append(Row("T1_genesis_present",
                    "pass" if "task_created" in present else "fail",
                    "task_created present" if "task_created" in present
                    else "no task_created event in the log"))
    if not types:
        rows.append(Row("T2_genesis_first", "skip", "no events to order"))
    else:
        rows.append(Row("T2_genesis_first",
                        "pass" if types[0] == "task_created" else "fail",
                        "first event is task_created" if types[0] == "task_created"
                        else f"first event is {types[0]!r}, expected task_created "
                             "(duplicate task_created rows are tolerated)"))
    seqs = [s for s, _ in seqd if isinstance(s, int)]
    if len(seqs) < 2:
        rows.append(Row("T3_seq_monotonic", "skip", "fewer than two seq fields in the export"))
    else:
        breaks = [(a, b) for a, b in zip(seqs, seqs[1:]) if b <= a]
        rows.append(Row("T3_seq_monotonic",
                        "pass" if not breaks else "fail",
                        "seq strictly increasing" if not breaks
                        else "seq not strictly increasing at "
                             + ", ".join(f"{a}->{b}" for a, b in breaks[:5])))

    # -- order: first-occurrence positions, conditional on both ends ---
    for name, earlier, later in ORDER_CHECKS:
        ia, ib = first.get(earlier), first.get(later)
        if ia is None or ib is None:
            absent = earlier if ia is None else later
            rows.append(Row(name, "skip", f"{absent!r} never occurs"))
        elif ia < ib:
            rows.append(Row(name, "pass", f"{earlier} precedes {later}"))
        else:
            rows.append(Row(name, "fail",
                            f"{later} (first at {ib}) precedes {earlier} (first at {ia})"))

    # -- presence: selected by state (never a verdict input) ------------
    rows.append(_presence_row(record.get("state"), present))

    # -- consumption: later steps consume earlier outputs ---------------
    # T19: every plan_approved consumes a plan_version_id some earlier
    # plan_generated produced.
    offenders = []
    for i, p in enumerate(payloads):
        if p.get("type") != "plan_approved":
            continue
        v = p.get("plan_version_id")
        if v is None:
            offenders.append(f"plan_approved at position {i} carries no plan_version_id")
            continue
        generated_earlier = any(
            payloads[j].get("type") == "plan_generated"
            and payloads[j].get("plan_version_id") == v
            for j in range(i))
        if not generated_earlier:
            offenders.append(f"plan_version_id {v} approved at position {i} "
                             "was never generated earlier")
    rows.append(Row("T19_plan_consumes_generated",
                    "pass" if not offenders else "fail",
                    "every approval consumes an earlier generated version"
                    if not offenders else "; ".join(offenders)))

    # T20: implementation_started run_ids resolve to implementer runs.
    offenders = []
    for p in payloads:
        if p.get("type") != "implementation_started":
            continue
        rid = p.get("run_id")
        if rid is None or rid not in runs:
            offenders.append(f"orphan_run {rid!r} (no runs[] row)")
        elif runs[rid].get("role") != "implementer":
            offenders.append(f"{rid!r} has role {runs[rid].get('role')!r}, expected 'implementer'")
    rows.append(Row("T20_impl_run_resolves",
                    "pass" if not offenders else "fail",
                    "implementation runs resolve to implementer rows"
                    if not offenders else "; ".join(offenders)))

    # T21: planning_started run_ids resolve to planner runs. An unrecorded
    # planner run is the legacy escape (flow.rs:2544) — a soft flag, not a
    # defect; a PRESENT row with the wrong role is a real mismatch.
    offenders, unrecorded = [], []
    for p in payloads:
        if p.get("type") != "planning_started":
            continue
        rid = p.get("run_id")
        if rid is None or rid not in runs:
            unrecorded.append(str(rid))
        elif runs[rid].get("role") != "planner":
            offenders.append(f"{rid!r} has role {runs[rid].get('role')!r}, expected 'planner'")
    rows.append(Row("T21_planning_run_resolves",
                    "fail" if offenders else "pass",
                    "planning runs resolve to planner rows" if not offenders
                    else "; ".join(offenders)))
    if unrecorded:
        rows.append(Row("planner_run_unrecorded", "flag",
                        "planning_started run(s) absent from runs[] — the legacy escape "
                        "(flow.rs:2544), not a defect: " + ", ".join(unrecorded)))

    # T22/T23: CI/review heads were carried by an earlier PR/review.
    for check, etype, sources in (
            ("T22_ci_head_carried_by_pr", "ci_completed", ("pr_created", "pr_updated")),
            ("T23_review_head_tracked", "findings_consolidated", ("review_started",))):
        offenders = []
        for i, p in enumerate(payloads):
            if p.get("type") != etype:
                continue
            heads = {payloads[j].get("head_sha") for j in range(i)
                     if payloads[j].get("type") in sources}
            if not heads:
                offenders.append(f"{etype} at position {i}: no earlier {'/'.join(sources)} "
                                 f"carried any head — {etype} ran on a head nothing carried")
            elif p.get("head_sha") not in heads:
                offenders.append(f"{etype} at position {i} carries head "
                                 f"{p.get('head_sha')!r}, unseen by earlier {'/'.join(sources)}")
        rows.append(Row(check, "pass" if not offenders else "fail",
                        "heads trace back to earlier events" if not offenders
                        else "; ".join(offenders)))

    # T24: a completed omp-role run carries its trace_path (the trace is a
    # mandated artifact — write_trace failure fails the run). pr-agent is
    # exempt: no trace artifact exists for a non-omp runtime.
    offenders = [f"{rid!r} completed with no trace_path"
                 for rid, r in runs.items()
                 if r.get("status") == "completed" and r.get("role") not in NON_OMP_ROLES
                 and not r.get("trace_path")]
    rows.append(Row("T24_completed_runs_have_trace",
                    "pass" if not offenders else "fail",
                    "every completed omp run carries a trace_path"
                    if not offenders else "; ".join(offenders)))
    return rows


# -- trace audit ---------------------------------------------------------

def parse_trace_file(path):
    """write_trace format (factory-agent): optional '# ' header line, the
    omp JSONL stdout, the exact '--- stderr ---' separator, then stderr
    (ignored here). Returns (events, unparseable_line_count) — unparseable
    lines are counted, never fatal: redaction substitutes '[redacted:NAME]'
    (JSON stays valid), but the parser does not assume it."""
    events, bad = [], 0
    in_stderr = False
    past_header = False
    with open(path, "r", encoding="utf-8", errors="replace") as fh:
        for line in fh:
            line = line.rstrip("\n")
            if not past_header and line.startswith("# "):
                continue
            past_header = True
            if line == "--- stderr ---":
                in_stderr = True
                continue
            if in_stderr:
                continue
            s = line.strip()
            if not s:
                continue
            try:
                obj = json.loads(s)
            except ValueError:
                bad += 1
                continue
            if isinstance(obj, dict) and isinstance(obj.get("type"), str):
                events.append(obj)
    return events, bad


def _pair_calls(events):
    """Pair tool_execution_start/end by toolCallId. start = name+args,
    end = isError+result; tool_execution_update and every other event type
    are inert for checks (forward-compatible vocabulary)."""
    starts, ends, order = {}, {}, []
    end_without_start = []
    for ev in events:
        t = ev.get("type")
        cid = ev.get("toolCallId")
        if t == "tool_execution_start":
            starts[cid] = {"name": ev.get("toolName"), "args": ev.get("args")}
            order.append(cid)
        elif t == "tool_execution_end":
            ends[cid] = {"name": ev.get("toolName"),
                         "isError": bool(ev.get("isError")),
                         "result": ev.get("result")}
            if cid not in starts:
                end_without_start.append(cid)
    dangling = [cid for cid in order if cid not in ends]
    return starts, ends, order, dangling, end_without_start


def _resolve_trace(run, traces_dir):
    """basename(trace_path) → traces_dir/<name>. Returns (path, None) or
    (None, note) — the note always cites the export-ships-paths-only
    contract (12A §2) so a SKIP reads as honest degradation, never a gap."""
    tp = run.get("trace_path")
    if not tp:
        return None, "trace_path is null in the export — nothing to resolve"
    if not traces_dir:
        return None, ("trace body unavailable: no --traces-dir given — exports carry "
                      f"trace_path references only (12A §2); the body lives on the "
                      f"deploy host ({tp})")
    path = os.path.join(traces_dir, os.path.basename(tp))
    if not os.path.isfile(path):
        return None, (f"trace body unavailable: {path} not found — exports carry "
                      "trace_path references only (12A §2)")
    return path, None


def _serialize(result):
    try:
        return json.dumps(result)
    except (TypeError, ValueError):
        return str(result)


def _clip(text, limit=200):
    text = text.strip()
    return text if len(text) <= limit else text[:limit] + "…"


def audit_run(run, traces_dir, allow_tools):
    """A1-A8 for one runs[] row. Returns (verdict, rows, calls)."""
    run_id = run.get("run_id")
    role = run.get("role")
    if role in NON_OMP_ROLES:
        row = Row("A0_na", "skip",
                  f"{role} is a non-omp runtime (pr_agent.rs) — its output is not an omp "
                  "stream; auditing it as one would produce a misleading '0 calls PASS'")
        return "SKIP", [row], 0
    path, note = _resolve_trace(run, traces_dir)
    if path is None:
        return "SKIP", [Row("A0_unavailable", "skip", note)], 0

    events, bad = parse_trace_file(path)
    starts, ends, order, dangling, end_without_start = _pair_calls(events)

    a1_fail, a1_flag, a2_fail, a3_fail = [], [], [], []
    a4_fail, a5_flag = [], []
    called_shapes = False
    for cid in order:
        st = starts[cid]
        name, args = st["name"], st["args"]
        if not isinstance(name, str) or not name:
            a1_flag.append(f"call {cid} carries no usable toolName")
            continue
        # A1: invented tool — the registry check, with the remedy printed.
        if name not in KNOWN_TOOLS and not MCP_TOOL_RE.match(name):
            if name in allow_tools:
                a1_flag.append(f"{name!r} not in KNOWN_TOOLS — demoted to a soft flag "
                               f"by --allow-tool (call {cid})")
            else:
                a1_fail.append(f"tool {name!r} (call {cid}) is not registered in omp — "
                               f"extend KNOWN_TOOLS deliberately or pass --allow-tool {name}")
        # A2: required-key/type table (mode-stable tools only).
        shape = ARG_SHAPES.get(name)
        if shape is not None:
            called_shapes = True
            if not isinstance(args, dict):
                a2_fail.append(f"{name} (call {cid}): args is not an object "
                               f"(required: {', '.join(shape)})")
            else:
                for k in shape:
                    v = args.get(k, _MISSING)
                    if v is _MISSING:
                        a2_fail.append(f"{name} (call {cid}): required arg {k!r} missing")
                    elif not isinstance(v, str):
                        a2_fail.append(f"{name} (call {cid}): required arg {k!r} is "
                                       f"{type(v).__name__}, expected str")
        # A3: mutating calls from read-only-worktree roles.
        if role in FORBIDDEN_BY_ROLE and name in MUTATING_TOOLS:
            a3_fail.append(f"role {role!r} carries a read-only worktree but called "
                           f"mutating tool {name!r} (call {cid})")
        # A4/A5: the end event — runtime rejection is FAIL, other errors
        # are the soft A5 class ("other" = the isError ends A4 did not take).
        en = ends.get(cid)
        if en is None:
            continue
        if en["isError"]:
            text = _serialize(en["result"])
            if RUNTIME_REJECTED_RE.search(text):
                a4_fail.append(f"{name} (call {cid}) rejected at runtime: {_clip(text)}")
            else:
                a5_flag.append(f"{name} (call {cid}) ended with isError: {_clip(text)}")

    rows = [
        Row("A1_invented_tool",
            "fail" if a1_fail else ("flag" if a1_flag else "pass"),
            "; ".join(a1_fail + a1_flag) or f"{len(order)} call(s), names all registered"),
        Row("A2_wrong_args",
            "fail" if a2_fail else ("skip" if not called_shapes else "pass"),
            "; ".join(a2_fail) or ("no table tool called — name-only checks apply"
                                   if not called_shapes else "required args present and str-typed")),
        Row("A3_forbidden_call",
            "fail" if a3_fail else "pass",
            "; ".join(a3_fail) or (f"role {role!r} may write (not in FORBIDDEN_BY_ROLE)"
                                   if role not in FORBIDDEN_BY_ROLE
                                   else "no mutating calls from this read-only role")),
        Row("A4_runtime_rejected_tool",
            "fail" if a4_fail else "pass",
            "; ".join(a4_fail) or "no runtime-rejected calls"),
        Row("A5_tool_error", "flag" if a5_flag else "pass",
            "; ".join(a5_flag) or "no non-rejection tool errors"),
        Row("A6_dangling_call", "flag" if dangling else "pass",
            ("; ".join(f"{starts[c].get('name')!r} ({c}) started with no end event — "
                       "timeout-killed runs truncate legitimately" for c in dangling)
             if dangling else "every start has an end")),
        Row("A7_end_without_start", "flag" if end_without_start else "pass",
            ("; ".join(f"end event {c} ({ends[c]['name']!r}) has no matching start"
                       for c in end_without_start)
             if end_without_start else "every end has a start")),
        Row("A8_unparseable_stream_line", "flag" if bad else "pass",
            f"{bad} stream line(s) could not be parsed" if bad
            else "every stream line parsed"),
    ]
    if role not in KNOWN_ROLES:
        rows.append(Row("A3_role_note", "flag",
                        f"unknown role {role!r} — no worktree policy applied "
                        "(KIND_EXPECT discipline: unknown inputs get a note, never a guess)"))
    fails = [r for r in rows if r.status == "fail"]
    return ("FAIL" if fails else "PASS"), rows, len(order)


# -- driver ----------------------------------------------------------------

def _row_stats(rows):
    run = sum(1 for r in rows if r.status in ("pass", "fail"))
    skip = sum(1 for r in rows if r.status == "skip")
    flags = sum(1 for r in rows if r.status == "flag")
    return run, skip, flags


def _names(rows, status):
    seen = []
    for r in rows:
        if r.status == status and r.name not in seen:
            seen.append(r.name)
    return seen


def _tsv_row(unit, record, mode, verdict, rows):
    run, skip, _ = _row_stats(rows)
    return [
        unit,
        record.get("task_id"),
        record.get("repo"),
        record.get("tier"),
        record.get("state"),
        mode,
        verdict,
        ";".join(_names(rows, "fail")),
        ";".join(_names(rows, "flag")),
        run,
        skip,
        PROCESS_RULES_VERSION,
    ]


def main(argv=None):
    ap = argparse.ArgumentParser(
        prog="check_process.py",
        description="Process-vs-outcome evaluator: trajectory checks over the "
                    "event log and an audit of the agent tool-call streams. "
                    "Outcome is never read; the state selects presence rules only.")
    ap.add_argument("mode", nargs="?", default="all",
                    choices=("trajectory", "traces", "all"),
                    help="which check family to run (default: all)")
    ap.add_argument("dataset", help="factory export laya JSONL dataset")
    ap.add_argument("--traces-dir", default=None, metavar="DIR",
                    help="directory holding trace bodies (basename-matched); "
                         "without it, every trace audit SKIPs with a note")
    ap.add_argument("--allow-tool", action="append", default=[], metavar="NAME",
                    help="demote an invented-tool FAIL to a soft flag (repeatable)")
    ap.add_argument("--report", default=None, metavar="PATH",
                    help="additionally write a TSV report (rules_version pinned per row)")
    args = ap.parse_args(argv)

    try:
        records = read_records(args.dataset)
    except OSError as err:
        print(f"error: cannot read dataset {args.dataset}: {err}", file=sys.stderr)
        return 2
    if not records:
        print(f"error: dataset unreadable: no parseable records in {args.dataset}",
              file=sys.stderr)
        return 2

    print(f"check_process (rules {PROCESS_RULES_VERSION}) mode={args.mode} "
          f"dataset={args.dataset}")
    if args.traces_dir:
        print(f"traces dir: {args.traces_dir}")
    allow_tools = set(args.allow_tool)

    tsv_rows = []
    any_fail = False

    if args.mode in ("trajectory", "all"):
        print("\n[trajectory]")
        npass = nfail = 0
        for record in records:
            rows = trajectory_rows(record)
            fails = [r for r in rows if r.status == "fail"]
            verdict = "FAIL" if fails else "PASS"
            any_fail = any_fail or bool(fails)
            npass += verdict == "PASS"
            nfail += verdict == "FAIL"
            run, skip, flags = _row_stats(rows)
            print(f"task {record.get('task_id')} (repo={record.get('repo')} "
                  f"tier={record.get('tier')} state={record.get('state')}): "
                  f"trajectory={verdict} (run={run} skipped={skip} flags={flags})")
            for r in rows:
                if r.status == "fail":
                    print(f"  {r.name}: {r.detail}")
                elif r.status == "flag":
                    print(f"  note: {r.name}: {r.detail}")
                elif r.status == "skip" and r.name == "T15-T18_presence":
                    print(f"  note: {r.detail}")
            tsv_rows.append(_tsv_row("trajectory", record, "trajectory", verdict, rows))
        print(f"trajectory: {len(records)} records — {npass} PASS / {nfail} FAIL "
              f"(rules {PROCESS_RULES_VERSION})")

    if args.mode in ("traces", "all"):
        print("\n[traces]")
        npass = nfail = nskip = nruns = 0
        for record in records:
            for run in record.get("runs") or []:
                if not isinstance(run, dict):
                    continue
                nruns += 1
                verdict, rows, calls = audit_run(run, args.traces_dir, allow_tools)
                any_fail = any_fail or verdict == "FAIL"
                npass += verdict == "PASS"
                nfail += verdict == "FAIL"
                nskip += verdict == "SKIP"
                run_rows, skip_rows, flags = _row_stats(rows)
                print(f"task {record.get('task_id')} run {run.get('run_id')} "
                      f"(role={run.get('role')}): traces={verdict} "
                      f"({calls} calls, run={run_rows} skipped={skip_rows} flags={flags})")
                for r in rows:
                    if r.status == "fail":
                        print(f"  {r.name}: {r.detail}")
                    elif r.status == "flag" or r.name.startswith("A0"):
                        # Soft flags and the N/A/unavailable notes print
                        # (unknown ⇒ loud) but never drive the verdict.
                        print(f"  note: {r.name}: {r.detail}")
                tsv_rows.append(_tsv_row(f"trace:{run.get('run_id')}", record,
                                         "traces", verdict, rows))
        if nruns == 0:
            print("no runs[] rows in the dataset — nothing to audit")
        print(f"traces: {nruns} runs — {npass} PASS / {nfail} FAIL / {nskip} SKIP "
              f"(rules {PROCESS_RULES_VERSION})")

    if args.report:
        with open(args.report, "w", encoding="utf-8") as fh:
            fh.write("\t".join(REPORT_COLUMNS) + "\n")
            for row in tsv_rows:
                fh.write("\t".join(tsv_cell(cell) for cell in row) + "\n")
        print(f"\nreport: {args.report} ({len(tsv_rows)} rows)")

    return 1 if any_fail else 0


if __name__ == "__main__":
    sys.exit(main())