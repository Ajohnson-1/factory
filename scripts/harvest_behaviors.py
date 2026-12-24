#!/usr/bin/env python3
"""P3 of the modulation plan (plans/pi-modulator-modulation-plan-2026-12-23.md):
the review-side behavior harvest — the first slice of the `harvest_behaviors`
deliverable.

The factory already records everything this needs. Every reviewer verdict
lands in `review_verdicts`, every post-merge outcome observation in the
event log, every finding in `findings`, and `agent_runs` carries per-run
wall time + tokens. `factory export laya` serializes all four per task. This
script joins those streams and produces the per-model behavior dataset the
modulation profiles are authored FROM — the factory's own production data,
not someone else's model benchmark (§3 P3: "author profiles from our own
production traces, not from someone else's model benchmark").

Scope of THIS slice (review-side first, per §7.4.3):

* verdict-vs-round attribution — a verdict's `head_sha` maps to the review
  round that reviewed it (the `review_started` head order), splitting
  FIRST-PASS approvals from POST-DISSSENT approvals. §9.7: the state machine
  gates on `blocking == 0` (state.rs), not unanimity, so non-approving
  verdicts coexist with advance — the modulation question differs in each,
  and a tranche of "all approved" tasks can hide 45 non-approving verdicts.
* the approved-then-patched rate per reviewer (§8.4): tasks a reviewer
  approved that later carried an outcome regression, split by the STRUCTURED
  regression classification (§9.7) — the event's `kind` field when present,
  the detector's machine-generated summary prefix flagged `summary_prefix`
  for pre-P3 legacy rows. The dataset never lets an inferred classification
  pass as a contracted one.
* the over-approval seam (§7.2/§9.7): a verdict that approved a head carrying
  a `blocking`-severity finding — the demotion-gate observable, the factory's
  own echo of PathGuided's Qwen4 "logs real defects as non-blocking notes
  while approving defective PRs".
* per-run wall time + token tails from `agent_runs` (the export's `runs`,
  DB-derived — §8.5: wall time comes from the DB, never the traces; the
  deliberation-tail signature of §7.4.4).
* modulation telemetry counts (`ModulationResolved`, `VerdictGateRefused`) —
  zero while modulation is dark, populated the moment it is on. These are the
  records P1/P2 already emit "for the P3 harvest" (event.rs).

The build-side habit detectors over the JSONL traces (shell-patching streaks,
serial single-file reads, edit-anchor mismatches, truncated writes,
pre-commit hygiene, green→regression cycles — §3 P3) are the NEXT slice; they
extend this script over the trace corpus. The model dimension is likewise a
trace join: the export's runs carry no model, and the fleet is single-model
(Qwen4) until `[repos.models]` pins diverge (§7.1).

Output: `eval/behaviors-<stamp>.jsonl`, one record per task (a regenerated
artifact, gitignored like the tranche exports), plus a per-reviewer summary
on stdout. stdlib only (mirrors `judge_openjev.py`); the dataset feeds the
alignment loop's labeling and the profile-authoring decision.

Usage:
    python3 scripts/harvest_behaviors.py [EXPORT] [--out PATH]
    make harvest                       # newest full tranche/laya export
    make harvest ARGS='eval/tranche-X.jsonl --out eval/behaviors-Y.jsonl'
"""

import argparse
import glob
import json
import os
import sys
from datetime import datetime, timezone

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

# The severity a finding must carry to count as "blocking" for the
# over-approval seam. The factory's severity enum (factory-agent
# lib.rs) is {blocking, major, minor, security, info}; the state machine's
# `blocking == 0` gate reads the `blocking` tier, so that is the seam this
# harvest mirrors. `major`/`security` are reported separately, never folded
# in — the demotion gate (§8.3) is about the blocking tier specifically.
BLOCKING_SEVERITY = "blocking"

# The detector's machine-generated summary prefixes (factory-github
# detect_outcome_regression): `revert {sha7}: …` / `follow-up fix {sha7}: …`.
# Used ONLY to classify pre-P3 legacy rows that carry no structured `kind`;
# the structured field is the contract (§9.7), this is the flagged fallback.
_SUMMARY_REVERT_PREFIX = "revert "
_SUMMARY_FOLLOWUP_PREFIX = "follow-up fix "


def read_records(path):
    """Read a `factory export laya` JSONL file, skipping malformed lines.

    Same discipline as `judge_openjev.read_records`: a corrupt line is a
    warning, never a crash — the harvest reports on what it can read.
    """
    records = []
    with open(path, "r", encoding="utf-8") as fh:
        for lineno, line in enumerate(fh, 1):
            line = line.strip()
            if not line:
                continue
            try:
                records.append(json.loads(line))
            except ValueError as err:
                print("warning: %s:%d: malformed JSONL line skipped (%s)"
                      % (path, lineno, err), file=sys.stderr)
    return records


def latest_export(eval_dir):
    """The newest FULL export in `eval_dir`, or None.

    Preference order: a `tranche-*.jsonl` full export (what
    `make prod-tranche` / the weekly loop produce — the `.sampled.jsonl`
    companions are samples, never the harvest's input), else a `laya-*.jsonl`
    export. Stamps are `YYYYMMDDTHHMMSSZ`, so the basename sorts
    lexicographically = chronologically.
    """
    tranches = [p for p in glob.glob(os.path.join(eval_dir, "tranche-*.jsonl"))
                if not p.endswith(".sampled.jsonl")]
    candidates = tranches or glob.glob(os.path.join(eval_dir, "laya-*.jsonl"))
    if not candidates:
        return None
    return max(candidates, key=os.path.basename)


def regression_kind(reg):
    """Classify one exported `outcome_regression` row -> (kind, source).

    `kind` is `"revert"`, `"follow_up_fix"`, or `None`; `source` says where
    the classification came from:

    * `structured` — the event carries the P3 `kind` field (the contract,
      §9.7). Read directly, never re-derived.
    * `summary_prefix` — a pre-P3 legacy row with no `kind`; the detector's
      machine-generated summary prefix is the only evidence. Flagged so the
      dataset never lets an inferred classification pass as contracted.
    * `none` — neither: an unrecognized classification, reported as-is.
    """
    kind = reg.get("kind")
    if kind in ("revert", "follow_up_fix"):
        return kind, "structured"
    summary = reg.get("summary") or ""
    if summary.startswith(_SUMMARY_REVERT_PREFIX):
        return "revert", "summary_prefix"
    if summary.startswith(_SUMMARY_FOLLOWUP_PREFIX):
        return "follow_up_fix", "summary_prefix"
    return None, "none"


def review_round_heads(record):
    """The ordered distinct head SHAs of the task's review rounds.

    The round backbone: a `review_started` event opens a round on a head, so
    the first-appearance order of those heads IS the round order (1-based).
    A task whose log carries no `review_started` (never reviewed) falls back
    to its verdicts' own distinct heads, so attribution degrades gracefully
    instead of dropping the verdicts.
    """
    heads = []
    seen = set()
    for ev in record.get("events", []):
        event = ev.get("event", {})
        if event.get("type") == "review_started":
            head = event.get("head_sha")
            if head and head not in seen:
                seen.add(head)
                heads.append(head)
    if heads:
        return heads
    for v in record.get("verdicts", []):
        head = v.get("head_sha")
        if head and head not in seen:
            seen.add(head)
            heads.append(head)
    return heads


def attribute_verdicts(record, head_round):
    """Attach a round number + first-pass flag to every verdict.

    `round` is the 1-based position of the verdict's head in the round
    backbone; a verdict whose head is absent from the backbone (a log the
    backbone cannot explain) gets `None` rather than a guessed round.
    `first_pass` is True only for an approval in round 1 — the §9.7 split.
    """
    out = []
    for v in record.get("verdicts", []):
        head = v.get("head_sha")
        rnd = head_round.get(head)
        approved = bool(v.get("approved"))
        out.append({
            "reviewer": v.get("reviewer"),
            "head_sha": head,
            "round": rnd,
            "approved": approved,
            "first_pass": bool(approved and rnd == 1),
        })
    return out


def harvest_task(record):
    """One task's joined behavior record — the dataset's unit.

    Pure over the export record: no I/O, no globals, so the join is
    testable against a synthetic record (scripts/test_harvest_behaviors.py).
    """
    heads = review_round_heads(record)
    head_round = {h: i + 1 for i, h in enumerate(heads)}
    verdicts = attribute_verdicts(record, head_round)

    regressions = []
    for reg in record.get("outcome_regressions", []):
        kind, source = regression_kind(reg)
        regressions.append({
            "observed_sha": reg.get("observed_sha"),
            "kind": kind,
            "kind_source": source,
            "summary": reg.get("summary"),
        })

    # Findings by head: the blocking tier feeds the over-approval seam, and
    # the major/security tiers are reported alongside, never folded in.
    blocking_heads = set()
    major_heads = set()
    security_heads = set()
    n_findings = 0
    for f in record.get("findings", []):
        n_findings += 1
        finding = f.get("finding", {})
        head = f.get("head_sha")
        severity = finding.get("severity")
        if severity == BLOCKING_SEVERITY:
            blocking_heads.add(head)
        elif severity == "major":
            major_heads.add(head)
        elif severity == "security":
            security_heads.add(head)

    runs = []
    for r in record.get("runs", []):
        runs.append({
            "role": r.get("role"),
            "attempt": r.get("attempt"),
            "status": r.get("status"),
            "tokens": r.get("tokens"),
            "tool_calls": r.get("tool_calls"),
            "duration_secs": r.get("duration_secs"),
        })

    # Modulation telemetry (P1/P2 records "for the P3 harvest"): zero while
    # modulation is dark, the moment it is on.
    mod_resolved = mod_injected = gate_refused = gate_enforced = 0
    for ev in record.get("events", []):
        event = ev.get("event", {})
        etype = event.get("type")
        if etype == "modulation_resolved":
            mod_resolved += 1
            if event.get("injected"):
                mod_injected += 1
        elif etype == "verdict_gate_refused":
            gate_refused += 1
            if event.get("refused"):
                gate_enforced += 1

    approvals = [v for v in verdicts if v["approved"]]
    any_regression = len(regressions) > 0
    durations = [r["duration_secs"] for r in runs
                 if r["duration_secs"] is not None]
    tokens = [r["tokens"] or 0 for r in runs]

    return {
        "task_id": record.get("task_id"),
        "repo": record.get("repo"),
        "state": record.get("state"),
        "tier": record.get("tier"),
        "merged": record.get("state") == "Merged",
        "review_rounds": len(heads),
        "verdicts": verdicts,
        "n_verdicts": len(verdicts),
        "first_pass_approvals": sum(1 for v in approvals if v["round"] == 1),
        "post_dissent_approvals": sum(
            1 for v in approvals if (v["round"] or 0) >= 2),
        "dissent_present": any(not v["approved"] for v in verdicts),
        "approved": bool(approvals),
        "approved_with_blocking": any(
            v["approved"] and v["head_sha"] in blocking_heads
            for v in verdicts),
        "n_findings": n_findings,
        "n_blocking_findings": len(blocking_heads),
        "n_major_findings": len(major_heads),
        "n_security_findings": len(security_heads),
        "regressions": regressions,
        "n_regressions": len(regressions),
        "has_revert": any(r["kind"] == "revert" for r in regressions),
        "has_followup": any(r["kind"] == "follow_up_fix" for r in regressions),
        "approved_then_patched": bool(approvals) and any_regression,
        "runs": runs,
        "max_run_tokens": max(tokens) if runs else 0,
        "max_run_duration_secs": max(durations) if durations else None,
        "modulation_resolved": mod_resolved,
        "modulation_injected": mod_injected,
        "verdict_gate_refused": gate_refused,
        "verdict_gate_refused_enforced": gate_enforced,
    }


def harvest_export(records):
    """Every task record in the export, in export order."""
    return [harvest_task(r) for r in records]


def summarize(task_records):
    """Per-reviewer aggregates + corpus totals — the operator-facing rollup.

    The per-reviewer `approved_then_patched` rate (§8.4) is the headline:
    of the tasks a reviewer approved, what fraction later carried an outcome
    regression. `patch_rate` is None when the reviewer approved nothing (no
    denominator), never a divide-by-zero.
    """
    reviewers = {}
    for tr in task_records:
        regressed = tr["n_regressions"] > 0
        for v in tr["verdicts"]:
            name = v["reviewer"]
            r = reviewers.setdefault(name, {
                "approvals": 0,
                "first_pass_approvals": 0,
                "post_dissent_approvals": 0,
                "dissent": 0,
                "approved_tasks": set(),
                "patched_tasks": set(),
            })
            if v["approved"]:
                r["approvals"] += 1
                if v["round"] == 1:
                    r["first_pass_approvals"] += 1
                elif (v["round"] or 0) >= 2:
                    r["post_dissent_approvals"] += 1
                r["approved_tasks"].add(tr["task_id"])
                if regressed:
                    r["patched_tasks"].add(tr["task_id"])
            else:
                r["dissent"] += 1

    rows = []
    for name in sorted(reviewers):
        r = reviewers[name]
        approved_tasks = len(r["approved_tasks"])
        patched = len(r["patched_tasks"])
        rows.append({
            "reviewer": name,
            "approvals": r["approvals"],
            "first_pass_approvals": r["first_pass_approvals"],
            "post_dissent_approvals": r["post_dissent_approvals"],
            "dissent": r["dissent"],
            "approved_tasks": approved_tasks,
            "approved_then_patched": patched,
            "patch_rate": (patched / approved_tasks) if approved_tasks else None,
        })

    merged = [tr for tr in task_records if tr["merged"]]
    totals = {
        "tasks": len(task_records),
        "merged": len(merged),
        "with_verdicts": sum(1 for tr in task_records if tr["n_verdicts"]),
        "with_regressions": sum(1 for tr in task_records if tr["n_regressions"]),
        "approved_then_patched": sum(
            1 for tr in task_records if tr["approved_then_patched"]),
        "approved_with_blocking": sum(
            1 for tr in task_records if tr["approved_with_blocking"]),
        "first_pass_approvals": sum(tr["first_pass_approvals"] for tr in task_records),
        "post_dissent_approvals": sum(
            tr["post_dissent_approvals"] for tr in task_records),
        "modulation_resolved": sum(tr["modulation_resolved"] for tr in task_records),
        "modulation_injected": sum(tr["modulation_injected"] for tr in task_records),
        "verdict_gate_refused": sum(
            tr["verdict_gate_refused"] for tr in task_records),
        "verdict_gate_refused_enforced": sum(
            tr["verdict_gate_refused_enforced"] for tr in task_records),
    }
    return {"per_reviewer": rows, "totals": totals}


def write_behaviors(path, task_records):
    """Write the dataset: one JSON object per line, export order."""
    with open(path, "w", encoding="utf-8") as fh:
        for tr in task_records:
            fh.write(json.dumps(tr, ensure_ascii=False, sort_keys=True) + "\n")


def print_summary(summary, export_path, out_path):
    """The operator-facing rollup on stdout (the dataset is the artifact)."""
    t = summary["totals"]
    print("P3 behavior harvest — %s" % export_path)
    print("tasks: %d (merged: %d) | with verdicts: %d | with regressions: %d "
          "| approved-then-patched: %d | approved-with-blocking: %d"
          % (t["tasks"], t["merged"], t["with_verdicts"], t["with_regressions"],
             t["approved_then_patched"], t["approved_with_blocking"]))
    print("approvals: first-pass %d | post-dissent %d"
          % (t["first_pass_approvals"], t["post_dissent_approvals"]))
    print()
    print("%-16s %9s %10s %13s %8s %14s %10s"
          % ("reviewer", "approvals", "first-pass", "post-dissent",
             "dissent", "appr+patched", "patch-rate"))
    for row in summary["per_reviewer"]:
        rate = "%.0f%%" % (100 * row["patch_rate"]) if row["patch_rate"] is not None else "-"
        print("%-16s %9d %10d %13d %8d %14d %10s"
              % (row["reviewer"], row["approvals"], row["first_pass_approvals"],
                 row["post_dissent_approvals"], row["dissent"],
                 row["approved_then_patched"], rate))
    print()
    print("modulation telemetry (dark until [repos.modulation] is on):")
    print("  ModulationResolved: %d (injected: %d) | VerdictGateRefused: %d (enforced: %d)"
          % (t["modulation_resolved"], t["modulation_injected"],
             t["verdict_gate_refused"], t["verdict_gate_refused_enforced"]))
    print()
    print("wrote %s" % out_path)


def main(argv=None, out_dir=None):
    # out_dir: test seam (scripts/test_harvest_behaviors.py points it at a
    # temp dir); default None keeps the <repo_root>/eval behavior.
    ap = argparse.ArgumentParser(
        description="P3 review-side behavior harvest: join verdicts, findings, "
                    "regressions and run stats from a `factory export laya` file "
                    "into the per-model behavior dataset (modulation plan §3 P3).")
    ap.add_argument("export", nargs="?", default=None,
                    help="path to a `factory export laya` .jsonl file "
                         "(default: the newest full eval/tranche-*.jsonl, else "
                         "eval/laya-*.jsonl)")
    ap.add_argument("--out", default=None,
                    help="write the dataset here instead of "
                         "eval/behaviors-<stamp>.jsonl")
    args = ap.parse_args(argv)

    eval_dir = out_dir if out_dir is not None else os.path.join(REPO_ROOT, "eval")
    export_path = args.export or latest_export(eval_dir)
    if not export_path or not os.path.exists(export_path):
        print("harvest: no export found — pass a path or export one "
              "(`factory export laya --out eval/tranche-X.jsonl`)", file=sys.stderr)
        return 1

    records = read_records(export_path)
    if not records:
        print("harvest: %s carried no records" % export_path, file=sys.stderr)
        return 1

    task_records = harvest_export(records)
    summary = summarize(task_records)

    out_path = args.out
    if out_path is None:
        stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
        out_path = os.path.join(eval_dir, "behaviors-%s.jsonl" % stamp)
    write_behaviors(out_path, task_records)
    print_summary(summary, export_path, out_path)
    return 0


if __name__ == "__main__":
    sys.exit(main())