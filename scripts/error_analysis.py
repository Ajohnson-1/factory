#!/usr/bin/env python3
"""Standing quarterly error analysis for factory traces (gap G4).

Anecdote-free error analysis over `factory export laya` datasets: sample
exported task records, code each one against the frozen taxonomies
(`EscalationReason` + `FailureKind` in crates/factory-core/src/event.rs and
the failure-mode table in docs/specs/13A §7), emit a failure-mode
frequency-by-harm table, and make every fixed failure's trace addable to
eval/cases.jsonl as a regression case. The standing procedure this tool
serves is documented in docs/error-analysis.md (quarterly, with
docs/ops-quarterly.md).

Subcommands (stdlib only, no network, no docker):

    sample   --files GLOB [--n 100] [--seed 0] [--out F]
             deterministic seeded sample over sorted (export, task_id)
             keys; one `export_path<TAB>task_id` line per record. The
             course's ~100-trace floor is the default n; a population
             smaller than n samples the whole population (the honest
             first tranche).

    code     FILES... [--sample F] [--out F] [--quarter Q]
             machine-code every sampled record (or all records of FILES
             without --sample) into a tranche JSONL,
             eval/coding-<quarter>-tranche-NN.jsonl by default. Re-run
             regenerates the `machine` section and PRESERVES the `human`
             sections (merge by record key) — human content is never
             overwritten by the tool.

    report   --tranche F [--out F]
             merge machine+human codes (human codes additive,
             harm_override replaces the machine default) and emit the
             frequency-by-harm table: per code — occurrences (underlying
             packet rows/events), records (distinct tasks), mean_harm,
             sum_harm, rank = occurrences x mean_harm, record ids. TSV to
             stdout and eval/error-analysis-report-<utcstamp>.tsv, plus
             an open-signals appendix (the human-coder worklist).

    add-cases --tranche F [--dry-run | --out F | --append eval/cases.jsonl]
             for tranche records marked resolution:"fixed" (operator
             knowledge — nothing in an export says "fixed"), emit
             eval/cases.jsonl-format regression cases: id
             trace-<task_id>-<export-stem>, kind TRACE:<PRIMARY>,
             expected_band from the frozen TRACE_BANDS map. Cases carry
             their own band, so run_eval.py scores them without change
             (run_eval.py is deliberately untouched). --append dedups on
             existing case ids.

Coding vocabularies — two escalation vocabularies, never force-mapped:

  * `event:escalated:<reason>` — the frozen `EscalationReason` enum
    (event.rs, wire snake_case) as it appears verbatim in `escalated`
    event payloads.
  * `packet:<reason>` — the free-form stable strings the orchestrator
    writes into the `escalations` table (what `escalations[]` ships):
    budget_cap, security_finding, factory_merge_guard, pr_closed,
    infra_fault, outcome_regression, regulator_fault, overhead_alert.
    Four of those have NO enum variant (factory-core is frozen); known
    packet reasons that DO have a variant are crosswalked in
    PACKET_TO_ENUM, unmapped ones keep their packet code forever.
  * `failure:<FailureKind>` — agent_run_failed event kinds, verbatim.
  * `13A:<n>` — the mechanically detectable rows of the 13A §7
    failure-mode table (1 protected-paths-undeclared, 6 infra fault,
    7 regulator fault, 8 merge guard). Rows 2-5 and 9 need PR-diff
    inspection or host logs — human-only, never coded here.
  * `outcome:regression` — outcome_regressions[] rows / OutcomeRegression
    events, deduped by observed_sha; a packet row with reason
    outcome_regression is noted, not double-counted.
  * `signal:<name>` — unreconciled failure evidence, also listed in the
    record's open_signals for open coding (interrupted-run streaks
    without an infra_fault packet — Interrupted is NOT a failure, 12A —
    red CI, lease churn, unknown vocabulary, plan_rejected /
    changes_requested counts).

Harm rubric (machine default per record; a human harm_override always
wins): H3 outcome harm (outcome:regression or packet:factory_merge_guard —
merged-then-regressed / boundary breach); H2 escalation harm (any
escalation code — the task parked for a human); H1 recoverable failure
(any failure:/13A:/signal: code); H0 no failure signal. Priority
H3 > H2 > H1 > H0.

Trace bodies are host-only (12A §2): exports ship runs[].trace_path
references, never bodies. Opening a trace for a flagged record is an
inherently human, on-host step — stated in docs/error-analysis.md, never
faked here.

Run from the repo root with plain python3 (no Makefile/CI change; the
scripts/test_check_pr_policy.py precedent covers plain-python3 script
tests): `python3 scripts/test_error_analysis.py` is the pinned contract.
"""

import argparse
import glob
import json
import os
import random
import re
import sys
from collections import Counter
from datetime import datetime, timezone

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

# ---------------------------------------------------------------------------
# Taxonomy constants — frozen wire vocabularies.
#
# Sources of truth:
#   FailureKind / EscalationReason: crates/factory-core/src/event.rs (the
#   crate is frozen; scripts/test_error_analysis.py parses the enums and
#   fails if these constants drift — the guard is cheap even for frozen code).
#   Packet reasons: free-form stable strings written by the orchestrator
#   (crates/factory-cli/src/{flow,review,worker}.rs). Four packet reasons
#   (factory_merge_guard, outcome_regression, regulator_fault,
#   overhead_alert) have NO enum variant — factory-core is frozen, and the
#   worker.rs comments say so explicitly. They keep their packet codes;
#   they are never force-mapped into the enum.
# ---------------------------------------------------------------------------

FAILURE_KINDS = (
    "agent",
    "infrastructure",
    "ci",
    "test",
    "reviewer_disagreement",
    "security_escalation",
    "human_rejection",
    "budget_exhaustion",
)

ESCALATION_REASONS = (
    "loop_cap",
    "budget_cap",
    "security_finding",
    "scope_drift_unresolved",
    "reviewer_disagreement",
    "infra_fault",
    "pr_closed_unmerged",
)

# Every stable packet reason the orchestrator is known to write. A packet
# reason outside this set is unknown vocabulary -> open signal, no crash.
KNOWN_PACKET_REASONS = frozenset({
    "budget_cap",
    "security_finding",
    "factory_merge_guard",
    "pr_closed",
    "infra_fault",
    "outcome_regression",
    "regulator_fault",
    "overhead_alert",
})

# Crosswalk: packet reason -> EscalationReason wire variant, ONLY where an
# enum variant exists. Unmapped packet reasons (factory_merge_guard,
# outcome_regression, regulator_fault, overhead_alert) are absent by design.
PACKET_TO_ENUM = {
    "budget_cap": "budget_cap",
    "security_finding": "security_finding",
    "infra_fault": "infra_fault",
    "pr_closed": "pr_closed_unmerged",
}

# 13A §7 failure-mode rows that are mechanically detectable from a task
# export. Rows 2-5 and 9 need PR-diff inspection or host logs (human-only).
A13_ROW_PROTECTED_UNDECLARED = 1  # protected_paths_undeclared event
A13_ROW_INFRA_FAULT = 6           # infra_fault packet or interrupted-run streak
A13_ROW_REGULATOR_FAULT = 7       # regulator_fault packet
A13_ROW_MERGE_GUARD = 8           # factory_merge_guard packet

HARM_H3 = 3  # outcome harm: merged-then-regressed / boundary breach
HARM_H2 = 2  # escalation harm: task parked for a human
HARM_H1 = 1  # recoverable failure
HARM_H0 = 0  # no failure signal

# Frozen expected_band map for emitted TRACE:* cases (add-cases). First-
# tranche verification against the live OpenJev judge is an operator step
# with a dated note (the KIND_EXPECT calibration discipline of
# run_eval.py, 2026-12-08) — see docs/error-analysis.md §fixed-failure.
TRACE_BANDS = {
    # H3 outcome harm — fail/escalate regime.
    "outcome:regression": "high",
    "packet:factory_merge_guard": "high",
    "13A:8": "high",  # merge guard: same boundary-breach class
    # Recoverable infrastructure fault: needs-attention, not alarm.
    "packet:infra_fault": "mid",
    "13A:6": "mid",
    # Red CI / scope drift: fix-loop residue — needs-attention regime.
    "failure:ci": "mid",
    "signal:red_ci": "mid",
}
# Class rules (documented, deterministic) for primaries outside the map:
#   escalation-class primary (event:escalated:* / packet:*) -> "high"
#   primary containing "scope_drift"                        -> "mid"
#   default                                                  -> "mid"
# The default reads a fixed failure's trace as recovered breakage:
# needs-attention, never clean. A human override of the band is not part
# of the tranche contract — edit the emitted case before appending, or
# retune TRACE_BANDS deliberately with a dated note.


def utc_stamp():
    return datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")


def default_quarter():
    now = datetime.now(timezone.utc)
    return "%dQ%d" % (now.year, (now.month - 1) // 3 + 1)


def summarize(text, limit=160):
    """First non-empty line of a packet summary, truncated (evidence only)."""
    if not text:
        return ""
    for line in str(text).splitlines():
        line = line.strip()
        if line:
            return line if len(line) <= limit else line[: limit - 1] + "…"
    return ""


def warn(msg):
    print("error-analysis: WARNING %s" % msg, file=sys.stderr)


# ------------------------------------------------------------- records ----


def export_stem_of(path):
    return os.path.splitext(os.path.basename(path))[0]


def iter_records(paths):
    """Yield (export_stem, export_path, task_id, record) over JSONL files.

    Malformed lines and records without a usable task_id are skipped with a
    warning — a broken export line must not kill a quarterly run.
    """
    for path in paths:
        stem = export_stem_of(path)
        try:
            fh = open(path, "r", encoding="utf-8")
        except OSError as err:
            warn("cannot open %s: %s" % (path, err))
            continue
        with fh:
            for lineno, line in enumerate(fh, 1):
                line = line.strip()
                if not line:
                    continue
                try:
                    rec = json.loads(line)
                except ValueError as err:
                    warn("%s:%d malformed JSONL (%s)" % (path, lineno, err))
                    continue
                if not isinstance(rec, dict) or rec.get("task_id") is None:
                    warn("%s:%d no task_id — skipped" % (path, lineno))
                    continue
                yield stem, path, int(rec["task_id"]), rec


def load_record(export_path, task_id):
    """Re-load one record for add-cases; None when the export is gone.

    Candidate paths: the recorded export_path as-is, repo-root-relative,
    eval/<stem>.jsonl (exports are committed under eval/).
    """
    stem = export_stem_of(export_path)
    candidates = [export_path, os.path.join(REPO_ROOT, export_path),
                  os.path.join(REPO_ROOT, "eval", stem + ".jsonl")]
    for cand in candidates:
        if not os.path.exists(cand):
            continue
        for _stem, _path, tid, rec in iter_records([cand]):
            if tid == task_id:
                return rec
    return None


# -------------------------------------------------------- machine coding ----


def code_class(code):
    """Harm class of a code (3 outcome / 2 escalation / 1 failure / 0 other).

    Human-added codes have no class here — they sort into class 0 and never
    override a machine code as primary unless nothing else exists.
    """
    if code in ("outcome:regression", "packet:factory_merge_guard"):
        return 3
    if code.startswith("event:escalated:") or code.startswith("packet:"):
        return 2
    if code.startswith(("failure:", "13A:", "signal:")):
        return 1
    return 0


def primary_code(codes):
    """Highest-harm code; ties broken alphabetically (deterministic)."""
    if not codes:
        return ""
    return sorted(codes, key=lambda c: (-code_class(c), c))[0]


def harm_of(codes):
    if "outcome:regression" in codes or "packet:factory_merge_guard" in codes:
        return HARM_H3
    if any(c.startswith("event:escalated:") or c.startswith("packet:")
           for c in codes):
        return HARM_H2
    if any(c.startswith(("failure:", "13A:", "signal:")) for c in codes):
        return HARM_H1
    return HARM_H0


def code_record(rec):
    """Machine-code one export record.

    Returns (codes, counts, harm, evidence, open_signals):
      codes  sorted deduped set of code strings;
      counts occurrences of each code in underlying packet rows/events;
      harm   H0-H3 machine default (see module docstring);
      evidence  bounded, grouped evidence lines for the tranche;
      open_signals  human-readable unresolved-evidence worklist entries.
    """
    codes = set()
    counts = Counter()
    evidence = []
    open_signals = []

    def add(code, n=1):
        codes.add(code)
        counts[code] += n

    events = [e.get("event") or {} for e in rec.get("events") or []
              if isinstance(e, dict)]

    # escalated events — enum vocabulary, reason verbatim (wire snake_case).
    for ev in events:
        if ev.get("type") != "escalated":
            continue
        reason = ev.get("reason")
        if reason not in ESCALATION_REASONS:
            add("signal:unknown_escalation_reason")
            open_signals.append(
                "escalated event with reason %r outside EscalationReason — "
                "open: new fault class? (promotion = spec change, human-only)"
                % (reason,))
            continue
        add("event:escalated:%s" % reason)
        evidence.append("escalated event: %s" % reason)

    # escalations[] packet rows — free-form stable strings, verbatim.
    packet_rows = rec.get("escalations") or []
    per_reason = {}
    for row in packet_rows:
        if not isinstance(row, dict):
            continue
        reason = row.get("reason")
        if reason not in KNOWN_PACKET_REASONS:
            add("signal:unknown_escalation_reason")
            open_signals.append(
                "escalation packet with reason %r outside the known packet "
                "vocabulary — open: new fault class? (promotion = spec "
                "change, human-only)" % (reason,))
            continue
        add("packet:%s" % reason)
        per_reason.setdefault(reason, []).append(row)
    for reason in sorted(per_reason):
        rows = per_reason[reason]
        first = summarize(rows[0].get("summary", ""))
        evidence.append("escalations: %s×%d — %s"
                        % (reason, len(rows), first))
        if reason == "outcome_regression":
            # Packet row with reason outcome_regression: noted here, NOT
            # double-counted as outcome:regression (the array/event below
            # is the single counting source).
            evidence.append(
                "note: outcome_regression packet row(s) present; counted "
                "once via outcome_regressions[]/events")

    # agent_run_failed events — FailureKind verbatim.
    fail_kinds = Counter()
    for ev in events:
        if ev.get("type") != "agent_run_failed":
            continue
        kind = ev.get("kind")
        if kind in FAILURE_KINDS:
            fail_kinds[kind] += 1
            add("failure:%s" % kind)
        else:
            add("signal:unknown_failure_kind")
            open_signals.append(
                "agent_run_failed with unknown/missing kind %r — open: "
                "what failed?" % (kind,))
    for kind in sorted(fail_kinds):
        evidence.append("agent_run_failed: %s×%d" % (kind, fail_kinds[kind]))

    # Outcome regressions — deduped across the array and the events by
    # observed_sha (the same observation ships in both views).
    or_summaries = {}
    for ev in events:
        if ev.get("type") == "outcome_regression":
            sha = ev.get("observed_sha") or "<no sha>"
            or_summaries.setdefault(sha, []).append(
                summarize(ev.get("summary", "")))
    for row in rec.get("outcome_regressions") or []:
        if isinstance(row, dict):
            sha = row.get("observed_sha") or "<no sha>"
            or_summaries.setdefault(sha, []).append(
                summarize(row.get("summary", "")))
    for sha in sorted(or_summaries):
        add("outcome:regression")
        summary = next((s for s in or_summaries[sha] if s), "")
        evidence.append("outcome_regression @%s: %s" % (sha[:8], summary))

    # 13A §7 mechanically detectable rows.
    n_interrupted = sum(1 for ev in events
                        if ev.get("type") == "agent_run_interrupted")
    has_infra_packet = "packet:infra_fault" in codes
    if any(ev.get("type") == "protected_paths_undeclared" for ev in events):
        add("13A:%d" % A13_ROW_PROTECTED_UNDECLARED)
        evidence.append("13A row 1: protected_paths_undeclared event")
    if has_infra_packet or n_interrupted:
        # Row 6: infra fault. Occurrences = underlying evidence (interrupted
        # events + infra_fault packet rows).
        add("13A:%d" % A13_ROW_INFRA_FAULT,
            n_interrupted + len(per_reason.get("infra_fault", [])))
        evidence.append(
            "13A row 6: %d interrupted event(s)%s"
            % (n_interrupted,
               " + infra_fault packet" if has_infra_packet else ""))
    if "packet:regulator_fault" in codes:
        add("13A:%d" % A13_ROW_REGULATOR_FAULT,
            len(per_reason.get("regulator_fault", [])))
        evidence.append("13A row 7: regulator_fault packet")
    if "packet:factory_merge_guard" in codes:
        add("13A:%d" % A13_ROW_MERGE_GUARD,
            len(per_reason.get("factory_merge_guard", [])))
        evidence.append("13A row 8: factory_merge_guard packet")

    # Signals — unreconciled failure evidence (also the open-coding list).
    if n_interrupted and not has_infra_packet:
        add("signal:interrupted_streak", n_interrupted)
        open_signals.append(
            "%d× agent_run_interrupted without an infra_fault packet "
            "(Interrupted≠failed, 12A) — open: what killed the run(s)?"
            % n_interrupted)
    n_red_ci = sum(1 for ev in events
                   if ev.get("type") == "ci_completed" and ev.get("green") is False)
    if n_red_ci:
        add("signal:red_ci", n_red_ci)
        open_signals.append(
            "%d× ci_completed green=false (red CI → fix loop, not "
            "escalation) — open: did the fix loop land green?" % n_red_ci)
    n_lease = sum(1 for ev in events if ev.get("type") == "lease_expired")
    if n_lease >= 2:
        add("signal:lease_expired_churn", n_lease)
        open_signals.append(
            "%d× lease_expired (daemon churn) — open: why did leases churn?"
            % n_lease)
    n_rejected = sum(1 for ev in events if ev.get("type") == "plan_rejected")
    if n_rejected:
        add("signal:plan_rejected", n_rejected)
        open_signals.append(
            "%d× plan_rejected — open: why were plans rejected?" % n_rejected)
    n_changes = sum(1 for ev in events
                    if ev.get("type") == "changes_requested")
    if n_changes:
        add("signal:changes_requested", n_changes)
        open_signals.append(
            "%d× changes_requested — open: what did humans ask to change?"
            % n_changes)

    return (sorted(codes), dict(sorted(counts.items())), harm_of(codes),
            evidence, open_signals)


def band_for_primary(primary):
    """expected_band for an emitted TRACE:* case (frozen rules above)."""
    if primary in TRACE_BANDS:
        return TRACE_BANDS[primary]
    if "scope_drift" in primary:
        return "mid"
    if primary.startswith("event:escalated:") or primary.startswith("packet:"):
        return "high"
    return "mid"


# ------------------------------------------------------------- sampling ----


def collect_population(paths):
    """Sorted (export_stem, export_path, task_id) population over paths."""
    pop = []
    seen = set()
    for stem, path, tid, _rec in iter_records(paths):
        key = (stem, tid)
        if key in seen:
            warn("duplicate record key %s in %s — kept first" % (key, path))
            continue
        seen.add(key)
        pop.append((stem, path, tid))
    pop.sort(key=lambda t: (t[0], t[2]))
    return pop


def resolve_glob(pattern):
    paths = sorted(glob.glob(pattern))
    if not paths:
        alt = sorted(glob.glob(os.path.join(REPO_ROOT, pattern)))
        if alt:
            return alt
    return paths


def cmd_sample(args):
    paths = resolve_glob(args.files)
    if not paths:
        warn("no export files match %r" % args.files)
        return 1
    pop = collect_population(paths)
    if not pop:
        warn("no records found")
        return 1
    n = min(args.n, len(pop))
    picked = random.Random(args.seed).sample(pop, n)
    lines = ["%s\t%d" % (path, tid) for _stem, path, tid in picked]
    out = "\n".join(lines) + "\n"
    if args.out:
        with open(args.out, "w", encoding="utf-8") as fh:
            fh.write(out)
        print("error-analysis: sampled %d of %d records (seed=%d) -> %s"
              % (n, len(pop), args.seed, args.out))
    else:
        sys.stdout.write(out)
        print("error-analysis: sampled %d of %d records (seed=%d)"
              % (n, len(pop), args.seed), file=sys.stderr)
    return 0


# --------------------------------------------------------------- coding ----


def next_tranche_path(quarter):
    """eval/coding-<quarter>-tranche-NN.jsonl with NN = max existing + 1."""
    existing = []
    pattern = os.path.join(REPO_ROOT, "eval", "coding-%s-tranche-*.jsonl" % quarter)
    for path in glob.glob(pattern):
        m = re.search(r"-tranche-(\d+)\.jsonl$", os.path.basename(path))
        if m:
            existing.append(int(m.group(1)))
    nn = (max(existing) + 1) if existing else 1
    return os.path.join(REPO_ROOT, "eval",
                        "coding-%s-tranche-%02d.jsonl" % (quarter, nn))


def read_sample(path):
    """Sample file -> set of (export_stem, task_id) keys."""
    keys = set()
    with open(path, "r", encoding="utf-8") as fh:
        for lineno, line in enumerate(fh, 1):
            line = line.rstrip("\n")
            if not line:
                continue
            parts = line.split("\t")
            if len(parts) != 2:
                warn("%s:%d malformed sample line — skipped" % (path, lineno))
                continue
            keys.add((export_stem_of(parts[0]), int(parts[1])))
    return keys


def read_tranche(path):
    """Tranche file -> (rows in file order, {key: row})."""
    rows, by_key = [], {}
    if not os.path.exists(path):
        return rows, by_key
    with open(path, "r", encoding="utf-8") as fh:
        for lineno, line in enumerate(fh, 1):
            line = line.strip()
            if not line:
                continue
            try:
                row = json.loads(line)
            except ValueError as err:
                warn("%s:%d malformed tranche line (%s) — skipped"
                     % (path, lineno, err))
                continue
            key = (row.get("export", ""), row.get("task_id"))
            rows.append(row)
            by_key[key] = row
    return rows, by_key


def cmd_code(args):
    if args.sample:
        sample_keys = read_sample(args.sample)
        if not sample_keys:
            warn("sample file %r carries no keys" % args.sample)
            return 1
    else:
        sample_keys = None

    files = list(args.files)
    if sample_keys is not None and not files:
        # No explicit files: read the exports the sample points at.
        seen_paths = []
        with open(args.sample, "r", encoding="utf-8") as fh:
            for line in fh:
                parts = line.rstrip("\n").split("\t")
                if len(parts) == 2 and parts[0] not in seen_paths:
                    seen_paths.append(parts[0])
        files = [p for p in seen_paths if os.path.exists(p)]
        if not files:
            warn("sample file references no existing export files")
            return 1
    if not files:
        warn("no export files given")
        return 1

    coded = {}
    for stem, path, tid, rec in iter_records(files):
        if sample_keys is not None and (stem, tid) not in sample_keys:
            continue
        codes, counts, harm, evidence, open_signals = code_record(rec)
        coded[(stem, tid)] = {
            "export": stem,
            "export_path": path,
            "task_id": tid,
            "repo": rec.get("repo", ""),
            "state": rec.get("state", ""),
            "tier": rec.get("tier", ""),
            "machine": {"codes": codes, "counts": counts,
                        "harm": harm, "evidence": evidence},
            # human/resolution are human-owned: merged from the previous
            # tranche below, never regenerated here.
            "human": {"codes": [], "harm_override": None,
                      "notes": "", "coder": ""},
            "open_signals": open_signals,
            "resolution": None,
        }
    if not coded:
        warn("no records to code (files=%s, sample=%s)" % (files, args.sample))
        return 1

    out = args.out or next_tranche_path(args.quarter or default_quarter())
    _old_rows, old_by_key = read_tranche(out)
    preserved = 0
    for key, row in coded.items():
        old = old_by_key.get(key)
        if old is not None:
            # Re-run: regenerate machine/open_signals, PRESERVE the human
            # section and resolution (human content is never overwritten).
            if isinstance(old.get("human"), dict):
                row["human"] = old["human"]
            if "resolution" in old:
                row["resolution"] = old["resolution"]
            preserved += 1
    rows = [coded[k] for k in sorted(coded)]
    with open(out, "w", encoding="utf-8") as fh:
        for row in rows:
            fh.write(json.dumps(row, ensure_ascii=False, sort_keys=False) + "\n")

    # Reconciliation summary: per-code records/occurrences + harm spread.
    tally = {}
    harm_spread = Counter()
    for row in rows:
        harm_spread[row["machine"]["harm"]] += 1
        for code in row["machine"]["codes"]:
            ent = tally.setdefault(code, [0, 0])
            ent[0] += 1
            ent[1] += row["machine"]["counts"].get(code, 0)
    print("error-analysis: coded %d record(s) -> %s (%d human section(s) preserved)"
          % (len(rows), out, preserved))
    for code in sorted(tally):
        recs, occ = tally[code]
        print("  %-42s records=%-3d occurrences=%d" % (code, recs, occ))
    print("  harm spread: %s" % ", ".join(
        "H%d×%d" % (h, n) for h, n in sorted(harm_spread.items(), reverse=True)))
    return 0


# --------------------------------------------------------------- report ----


def effective(row):
    """(codes, harm) after merging the human pass into the machine pass."""
    machine = row.get("machine") or {}
    human = row.get("human") or {}
    codes = set(machine.get("codes") or []) | set(human.get("codes") or [])
    override = human.get("harm_override")
    harm = override if override is not None else machine.get("harm", HARM_H0)
    return sorted(codes), harm


def cmd_report(args):
    _rows, by_key = read_tranche(args.tranche)
    if not by_key:
        warn("tranche %r carries no records" % args.tranche)
        return 1

    stats = {}  # code -> {"occ": int, "records": [key...], "harm": [int...]}
    for key in sorted(by_key):
        row = by_key[key]
        codes, harm = effective(row)
        rid = "%s:%s" % (row.get("export", "?"), row.get("task_id", "?"))
        machine_counts = (row.get("machine") or {}).get("counts") or {}
        for code in codes:
            ent = stats.setdefault(code, {"occ": 0, "records": [], "harm": []})
            ent["occ"] += machine_counts.get(code, 1)
            ent["records"].append(rid)
            ent["harm"].append(harm)

    table = []
    for code, ent in stats.items():
        n = len(ent["records"])
        mean_harm = sum(ent["harm"]) / n if n else 0.0
        sum_harm = float(sum(ent["harm"]))
        table.append({
            "code": code,
            "occurrences": ent["occ"],
            "records": n,
            "mean_harm": mean_harm,
            "sum_harm": sum_harm,
            "rank": ent["occ"] * mean_harm,
            "record_ids": " ".join(ent["records"]),
        })
    table.sort(key=lambda r: (-r["rank"], -r["records"], r["code"]))

    lines = ["code\toccurrences\trecords\tmean_harm\tsum_harm\trank\trecord_ids"]
    for r in table:
        lines.append("%s\t%d\t%d\t%.2f\t%.1f\t%.1f\t%s"
                     % (r["code"], r["occurrences"], r["records"],
                        r["mean_harm"], r["sum_harm"], r["rank"],
                        r["record_ids"]))
    lines.append("")
    lines.append("# open_signals worklist (human-coder backlog)")
    for key in sorted(by_key):
        row = by_key[key]
        signals = row.get("open_signals") or []
        notes = (row.get("human") or {}).get("notes", "")
        if not signals and not notes:
            continue
        rid = "%s:%s" % (row.get("export", "?"), row.get("task_id", "?"))
        for sig in signals:
            lines.append("%s\t%s" % (rid, sig))
        if notes:
            lines.append("%s\thuman note: %s" % (rid, notes))

    text = "\n".join(lines) + "\n"
    out = args.out or os.path.join(
        REPO_ROOT, "eval", "error-analysis-report-%s.tsv" % utc_stamp())
    with open(out, "w", encoding="utf-8") as fh:
        fh.write(text)
    sys.stdout.write(text)
    print("error-analysis: report -> %s" % out, file=sys.stderr)
    return 0


# ------------------------------------------------------------ add-cases ----


def build_case(row, rec):
    """One eval/cases.jsonl-format case for a resolution:'fixed' record."""
    codes, _harm = effective(row)
    primary = primary_code(codes)
    stem = row.get("export", "?")
    tid = row.get("task_id", "?")
    repo = row.get("repo", "") or stem

    title_src = ""
    if rec is not None:
        first_line = ""
        for line in str(rec.get("prompt", "")).splitlines():
            if line.strip():
                first_line = line.strip()
                break
        title_src = "%s: %s" % (repo, first_line or "task %s" % tid)
    else:
        title_src = "%s: trace of task %s" % (repo, tid)
    title = title_src if len(title_src) <= 120 else title_src[:119] + "…"

    verdict = None
    if rec is not None:
        ors = rec.get("outcome_regressions") or []
        esc = rec.get("escalations") or []
        # Prefer the summary matching the primary code class; the export is
        # already redacted at export time, so summaries ride verbatim.
        if primary == "outcome:regression" and ors:
            verdict = str(ors[0].get("summary", "")).strip() or None
        if verdict is None and esc:
            verdict = str(esc[0].get("summary", "")).strip() or None
        if verdict is None and ors:
            verdict = str(ors[0].get("summary", "")).strip() or None
    if verdict is None:
        # Deterministic digest: state, codes, run statuses, CI results,
        # drift paths (from the record when re-loadable, else the tranche).
        parts = ["[trace digest] state=%s" % row.get("state", "?"),
                 "codes=%s" % ",".join(codes)]
        if rec is not None:
            runs = ["%s=%s" % (r.get("run_id", "?"), r.get("status", "?"))
                    for r in rec.get("runs") or [] if isinstance(r, dict)]
            if runs:
                parts.append("runs: %s" % ", ".join(runs))
            ci = []
            for e in rec.get("events") or []:
                ev = e.get("event") or {}
                if ev.get("type") == "ci_completed":
                    ci.append("%s@%s" % ("green" if ev.get("green") else "red",
                                         str(ev.get("head_sha", ""))[:8]))
            if ci:
                parts.append("ci: %s" % " ".join(ci))
            drift = []
            for e in rec.get("events") or []:
                ev = e.get("event") or {}
                if ev.get("type") in ("scope_drift_detected",
                                      "protected_paths_undeclared"):
                    drift.extend(ev.get("paths") or [])
            if drift:
                parts.append("drift: %s" % ", ".join(sorted(set(drift))))
        else:
            for line in (row.get("machine") or {}).get("evidence") or []:
                parts.append(line)
        verdict = " | ".join(parts)

    return {
        "id": "trace-%s-%s" % (tid, stem),
        "source": "trace-coding",
        "card": None,
        "url": "",
        "title": title,
        "kind": "TRACE:%s" % primary,
        "layer": None,
        "why": "",
        "fix": "",
        "verdictText": verdict,
        "expected_band": band_for_primary(primary),
        # Provenance (inert to run_eval.py, which reads only
        # id/kind/title/verdictText/expected_band).
        "task_id": row.get("task_id"),
        "export": stem,
        "codes": codes,
    }


def cmd_add_cases(args):
    _rows, by_key = read_tranche(args.tranche)
    if not by_key:
        warn("tranche %r carries no records" % args.tranche)
        return 1
    fixed = [by_key[k] for k in sorted(by_key)
             if by_key[k].get("resolution") == "fixed"]
    if not fixed:
        print("error-analysis: no records with resolution:\"fixed\" — "
              "nothing to emit (resolution is operator knowledge, never in "
              "the export)")
        return 0

    cases, seen_ids = [], set()
    for row in fixed:
        rec = load_record(row.get("export_path", ""), row.get("task_id"))
        if rec is None:
            warn("export for %s:%s not re-loadable — digest-only verdictText"
                 % (row.get("export", "?"), row.get("task_id", "?")))
        case = build_case(row, rec)
        if case["id"] in seen_ids:
            warn("duplicate case id %s within emission — kept first"
                 % case["id"])
            continue
        seen_ids.add(case["id"])
        cases.append(case)

    if args.append:
        existing_ids = set()
        if os.path.exists(args.append):
            with open(args.append, "r", encoding="utf-8") as fh:
                for line in fh:
                    line = line.strip()
                    if not line:
                        continue
                    try:
                        existing_ids.add(json.loads(line).get("id"))
                    except ValueError:
                        pass
        fresh = [c for c in cases if c["id"] not in existing_ids]
        skipped = len(cases) - len(fresh)
        if fresh:
            with open(args.append, "a", encoding="utf-8") as fh:
                for case in fresh:
                    fh.write(json.dumps(case, ensure_ascii=False) + "\n")
        print("error-analysis: appended %d case(s) to %s (%d duplicate id(s) skipped)"
              % (len(fresh), args.append, skipped))
        return 0

    for case in cases:
        print("error-analysis: %s kind=%s band=%s" %
              (case["id"], case["kind"], case["expected_band"]))
        print("  title: %s" % case["title"])
        print("  verdictText: %s" % case["verdictText"])
    if args.out:
        with open(args.out, "w", encoding="utf-8") as fh:
            for case in cases:
                fh.write(json.dumps(case, ensure_ascii=False) + "\n")
        print("error-analysis: wrote %d case(s) -> %s" % (len(cases), args.out))
    if not args.dry_run and not args.out:
        warn("no --out/--append/--dry-run target — cases printed only")
    return 0


# ------------------------------------------------------------------ main ----


def main(argv=None):
    ap = argparse.ArgumentParser(prog="error_analysis.py",
                                 description=__doc__.splitlines()[0])
    sub = ap.add_subparsers(dest="cmd", required=True)

    p = sub.add_parser("sample", help="deterministic seeded sample of export records")
    p.add_argument("--files", default="eval/laya-*.jsonl",
                   help="glob of export files (default: eval/laya-*.jsonl)")
    p.add_argument("--n", type=int, default=100,
                   help="sample size (default 100, the course floor; clamped to population)")
    p.add_argument("--seed", type=int, default=0, help="sampling seed (default 0)")
    p.add_argument("--out", help="write sample lines to FILE (default stdout)")
    p.set_defaults(fn=cmd_sample)

    p = sub.add_parser("code", help="machine-code records into a tranche JSONL")
    p.add_argument("files", nargs="*", help="export JSONL files")
    p.add_argument("--sample", help="sample file from `sample`; code only sampled records")
    p.add_argument("--out", help="tranche path (default eval/coding-<quarter>-tranche-NN.jsonl)")
    p.add_argument("--quarter", help="tranche quarter label (default: current UTC quarter)")
    p.set_defaults(fn=cmd_code)

    p = sub.add_parser("report", help="frequency-by-harm table from a tranche")
    p.add_argument("--tranche", required=True, help="tranche JSONL")
    p.add_argument("--out", help="report path (default eval/error-analysis-report-<utcstamp>.tsv)")
    p.set_defaults(fn=cmd_report)

    p = sub.add_parser("add-cases",
                       help="emit eval/cases.jsonl-format cases for resolution:'fixed' records")
    p.add_argument("--tranche", required=True, help="tranche JSONL")
    p.add_argument("--dry-run", action="store_true", help="print only")
    p.add_argument("--out", help="write cases to FILE")
    p.add_argument("--append", help="append to this cases file, deduping existing ids")
    p.set_defaults(fn=cmd_add_cases)

    args = ap.parse_args(argv)
    return args.fn(args)


if __name__ == "__main__":
    sys.exit(main())