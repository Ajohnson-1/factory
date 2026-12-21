#!/usr/bin/env python3
"""Operator-side LLM judge for exported laya datasets (M5).

Input: one `factory export laya --out <f>.jsonl` file — one JSON object per
line with keys task_id, repo, prompt, tier, state, events[], plan_versions[],
runs[], findings[], verdicts[], escalations[], outcome_regressions[].

For each task record, build ONE judge input (task digest: prompt, tier,
scope-drift/escalation event counts derived from events[], escalation count,
findings+verdicts severity summary, plan version count, run count) and send it
to the live OpenJev decision model over the omlx `/v1/systemone` endpoint. The
outcome labels (`state`, `outcome_regressions[]`) stay OUT of the judge input:
they are the evaluation target (gap G1, 2026-12-14), never judge input; `state`
appears in the report TSV only. One TSV line per task goes to stdout and to
eval/judge-report-<utcstamp>.tsv.
`--report PATH` overrides the report destination (scheduled tranche runs pass it).

Instrument pinning (gap G6): every row pins the model id, the sha256 of the
instrument text (RUBRIC_INSTRUCTIONS + QUESTIONS, computed at import — never
stored), and RUBRIC_VERSION. Any instrument edit bumps RUBRIC_VERSION with a
dated line in the version-history comment, never silently: scores from
different pins are different measurements and are never compared
(docs/usage-examples.md §9).

Decision-model contract (probed live 2026-12-08, POST /v1/systemone):

    GET  {base}/models    -> {"data": [{"id": <model>, ...}, ...]}
    POST {base}/systemone <- {"model": str, "state": {message, recent_context,
                                server_instructions}, "questions": {name:
                                {type, instructions, criteria}}}
    POST {base}/systemone -> {"model": ..., "answers": {name: {typed answer,
                                confidence, probabilities}}, "usage": ...}

Unlike the retired laya sidecar (one fixed risk classification — quality and
plan_accuracy were unjudgeable and the shipped path was a fallback mapping),
the decision model answers TYPED questions per call: four ride along —
quality / plan_accuracy / regression_risk as score questions over ordinal
5-level rubrics, verdict as a choice over good/borderline/bad. Score answers
report the expected level as a float index on the criteria scale; this script
maps it to 0-10 by `level / (levels - 1) * 10`. There is no text generation:
the rationale is a deterministic summary of the typed answers, never prose.

Post-hoc policy (cybernetic plan M3 §3): weights are applied AFTER runs, never
inside them. `--post-hoc` adds a `rank_score` column = weighted mean of the
scored fields with `--weights q,p,r` (default equal); the judge input itself
NEVER sees the weights, so re-weighting a dataset never requires re-judging
it. Scoring is informational and never gates a factory run.

Confidence routing (gap G10, report-only): every systemone answer carries a
confidence; parse_answers keeps all four (the verdict answer's confidence
included, not just the score fields') and their minimum as `min_conf`.
`--confidence-threshold FLOAT` (default DEFAULT_CONF_THRESHOLD = 0.5,
validated to [0, 1]) flags records whose min_conf < tau into a spot-check
section appended to the report file after the TSV body: every section line is
`# `-prefixed, so `grep -v '^#'` on the report still recovers strict TSV. The
section lists each flagged record (task_id/repo/state/verdict/min_conf/scores/
outcome label) plus a flag summary (count, tau, outcome-label breakdown) and
flag precision = regressed / (regressed + clean) among flagged, or "not
measurable" when no flagged record carries a label. The outcome labels are
POST-MERGE SENSING, not human verdicts: the laya export has no human-label
field today, so a label derives from outcome_regressions (the post-merge
7-day watch) plus the terminal Merged state — a record merged inside the watch
window counts as clean prematurely, which is why the raw counts are printed
for auditing. On the 2026-12-08 sample (per-field confidences clustered
0.00-0.50 and 0.94-0.99) tau=0.5 flags 10/10 records: that is the judge's
real confidence profile, and tau is the knob the operator turns after seeing
flag rates. Routing for human review only — flags never gate a factory run,
never escalate a task, never change an exit code.

Fail-soft: endpoint unreachable (or the decision model not served) -> clear
error, exit 2, before any /systemone request. A single missing or malformed
answer -> that field blank plus a note in the rationale, run continues.

G7 repeat scoring: `--repeats` (default 3, accepted 1-10; 3-5 is the
measurement band) scores each record N times. The row's score/verdict/
rationale values are the FIRST successful run's (all-failed keeps the blank
row + rationale note above); the appended TSV columns report the stability
measurement: repeats, verdict_flips (flip rate over successful runs'
verdicts — a malformed/blank verdict counts as its own category), and
per-field score spans. A JSON sidecar eval/judge-report-<utcstamp>.json
(gitignored, same stamp as the TSV) carries the per-run detail for any
future before/after analysis.

Credentials: bearer key from OPENJEV_API_KEY; when unset, falls back to
PROVIDER_SUSHI_API_KEY in /opt/discordmod/.env (host fact: one omlx server
serves both sushi and OpenJev; that file is not mounted inside the runner
container unless `make judge` mounts it, so the Makefile passes both through).

Host rule: nothing installs/runs on the host; run via `make judge`, which
shells into a one-shot container (host network so the LAN model server is
reached).
"""

import argparse
import hashlib
import json
import os
import sys
import urllib.error
import urllib.request
from datetime import datetime, timezone

from eval_stats import DEFAULT_REPEATS, flip_rate, repeat_count

DEFAULT_BASE_URL = "http://192.168.0.7:8088/v1"
DEFAULT_MODEL = "OpenJev-Flash-9B-MLX"
DEPLOY_ENV_PATH = "/opt/discordmod/.env"
MODELS_TIMEOUT = 10.0
EVALUATE_TIMEOUT = 120.0

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
EVAL_DIR = os.path.join(REPO_ROOT, "eval")

def instrument_sha(*parts):
    """sha256 over the canonical JSON of the instrument parts.

    Derived from the instrument text itself — never stored — so a silent
    reword can never keep the sha. run_eval.py reuses it.
    """
    blob = json.dumps(list(parts), sort_keys=True, ensure_ascii=False,
                      separators=(",", ":"))
    return hashlib.sha256(blob.encode("utf-8")).hexdigest()

DEFAULT_CONF_THRESHOLD = 0.5

# FIXED judge framing — never reword casually: it is part of the instrument.
RUBRIC_INSTRUCTIONS = (
    "You are a post-run judge for the factory self-mod pipeline. The state "
    "message is one completed task record as JSON. Answer each question about "
    "that record using the record's own evidence; do not invent facts."
)

# Ordinal 5-level rubrics. The endpoint returns the expected level as a float
# index on 0..len-1; score_to_010 maps it to 0-10.
QUALITY_CRITERIA = [
    "fails to fulfill the task prompt",
    "partially fulfills the prompt with major gaps",
    "mostly fulfills the prompt with minor gaps",
    "fulfills the task prompt well",
    "fully fulfills the prompt and follow-up needs",
]
PLAN_CRITERIA = [
    "plans diverge entirely from the work done",
    "plans track little of the work done",
    "plans roughly track the work done",
    "plans track the work done closely",
    "plans track the work done exactly",
]
RISK_CRITERIA = [
    "no regressions observed",
    "minor regressions",
    "moderate regressions",
    "major regressions",
    "complete regression",
]
VERDICT_CRITERIA = {
    "good": "the record shows a clean, complete outcome",
    "borderline": "the record shows mixed or incomplete evidence",
    "bad": "the record shows failure, regression, or escalation-worthy problems",
}

# The four typed questions that replace the old single risk prompt.
QUESTIONS = {
    "quality": {
        "type": "score",
        "instructions": "How well does the final state fulfill the task prompt?",
        "criteria": QUALITY_CRITERIA,
    },
    "plan_accuracy": {
        "type": "score",
        "instructions": (
            "How well did the recorded plan versions track the work actually done?"
        ),
        "criteria": PLAN_CRITERIA,
    },
    "regression_risk": {
        "type": "score",
        "instructions": "How much did the shipped result regress behavior?",
        "criteria": RISK_CRITERIA,
    },
    "verdict": {
        "type": "choice",
        "instructions": "Overall verdict for this task record?",
        "criteria": VERDICT_CRITERIA,
    },
}

# Instrument versioning (gap G6): every score pins model + instrument sha +
# this version. Bump DELIBERATELY: any edit to RUBRIC_INSTRUCTIONS, QUESTIONS,
# or the criteria lists is an instrument change — bump RUBRIC_VERSION and add
# a dated line below. Never bump silently: scores from different versions are
# different measurements and are never compared (docs/usage-examples.md §9).
#   v1-2026-12-16  first pinned version (G6). Reports before this date
#                 (2026-12-03 laya-era, 2026-12-08 openjev) predate pinning
#                 and carry no instrument identity.
RUBRIC_VERSION = "v1-2026-12-16"
INSTRUCTIONS_SHA = instrument_sha(RUBRIC_INSTRUCTIONS, QUESTIONS)

SCORE_FIELDS = (("quality", QUALITY_CRITERIA),
                ("plan_accuracy", PLAN_CRITERIA),
                ("regression_risk", RISK_CRITERIA))

TSV_COLUMNS = [
    "task_id", "repo", "tier", "state",
    "tokens_total", "duration_secs_total",
    "model", "instructions_sha",
    "rubric_version", "quality", "plan_accuracy", "regression_risk",
    "verdict", "min_conf", "flagged", "rationale",
]

# G7 stability block: appended AFTER the fixed columns (and after the
# optional post-hoc rank_score) so every existing column keeps its position
# and meaning under every flag combination — additive-only TSV change.
STABILITY_COLUMNS = ["repeats", "verdict_flips",
                     "quality_span", "plan_accuracy_span",
                     "regression_risk_span"]


def event_payload(event):
    """Unwrap the export's Recorded envelope.

    `factory export laya` emits the store's Recorded rows VERBATIM:
    {"seq", "dedup_key", "at", "event": {"type": ..., ...}}. Reading
    `type` off the envelope reads a field that never exists — M5 review
    round-1 finding 1: every drift/escalation count was silently 0
    (task 9 truly carries 3 scope_drift + 3 escalation events; the
    committed judge digest said 0/0). Tolerates both shapes: nested
    payload wins, bare top-level event (a hand-written dataset) still
    reads.
    """
    if isinstance(event, dict):
        payload = event.get("event")
        return payload if isinstance(payload, dict) else event
    return {}


def derive_event_counts(record):
    """Scope-drift / escalation event counts derived from events[]."""
    drift = escalations = 0
    for event in record.get("events") or []:
        if isinstance(event, dict):
            payload = event_payload(event)
            etype = str(payload.get("type") or payload.get("kind") or "").lower()
        else:
            etype = str(event).lower()
        if "scope_drift" in etype or "scope drift" in etype:
            drift += 1
        if "escalat" in etype:
            escalations += 1
    return drift, escalations


def summarize_findings(findings):
    counts = {}
    for f in findings or []:
        if isinstance(f, dict):
            # Export shape: {"id", "head_sha", "finding": {severity, ...}}
            payload = f.get("finding") if isinstance(f.get("finding"), dict) else f
            sev = str(payload.get("severity", "unknown"))
            counts[sev] = counts.get(sev, 0) + 1
    return counts


def summarize_verdicts(verdicts):
    counts = {}
    for v in verdicts or []:
        if isinstance(v, dict):
            # Export shape: {"reviewer", "head_sha", "approved": bool}
            if "approved" in v:
                key = "approved" if v.get("approved") else "rejected"
            else:
                key = str(v.get("type") or v.get("kind") or v.get("verdict") or "unknown")
            counts[key] = counts.get(key, 0) + 1
        else:
            counts[str(v)] = counts.get(str(v), 0) + 1
    return counts


def summarize_run_usage(runs):
    """Task-level token + wall-clock totals over the export's runs[].

    Unknown never renders as zero: a field NO run carries stays None —
    pre-2026-12-15 exports carry no `duration_secs` key at all, and
    unfinished runs carry nulls; mixed coverage sums the runs that do
    carry it. Booleans are rejected (`True` would otherwise sum as 1).
    """
    totals = {"tokens": None, "duration_secs": None}
    for run in runs or []:
        if not isinstance(run, dict):
            continue
        for key in totals:
            value = run.get(key)
            if isinstance(value, bool) or not isinstance(value, (int, float)):
                continue
            totals[key] = value if totals[key] is None else totals[key] + value
    return totals["tokens"], totals["duration_secs"]


def build_digest(record):
    """Fixed record digest: one per task; weights NEVER appear here, and
    neither do the outcome labels (state, outcome_regressions) — they are the
    evaluation target (gap G1), never judge input. Run-cost totals
    (tokens_total/duration_secs_total, G12) ride along; a field no run
    carries stays None, never zero."""
    drift, escalations_from_events = derive_event_counts(record)
    tokens_total, duration_secs_total = summarize_run_usage(record.get("runs"))
    return {
        "task_id": record.get("task_id"),
        "repo": record.get("repo"),
        "prompt": record.get("prompt"),
        "tier": record.get("tier"),
        "scope_drift_event_count": drift,
        "escalation_event_count": escalations_from_events,
        "escalation_count": len(record.get("escalations") or []),
        "findings_by_severity": summarize_findings(record.get("findings")),
        "verdicts_summary": summarize_verdicts(record.get("verdicts")),
        "plan_version_count": len(record.get("plan_versions") or []),
        "run_count": len(record.get("runs") or []),
        "tokens_total": tokens_total,
        "duration_secs_total": duration_secs_total,
    }


def auth_headers(api_key):
    headers = {"Accept": "application/json"}
    if api_key:
        headers["Authorization"] = "Bearer %s" % api_key
    return headers


def http_get_json(url, timeout, api_key=None):
    req = urllib.request.Request(url, headers=auth_headers(api_key))
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        if resp.status != 200:
            raise urllib.error.HTTPError(url, resp.status, "non-200", resp.headers, b"")
        return json.loads(resp.read().decode("utf-8"))


def http_post_json(url, payload, timeout, api_key=None):
    body = json.dumps(payload).encode("utf-8")
    headers = {"Content-Type": "application/json"}
    if api_key:
        headers["Authorization"] = "Bearer %s" % api_key
    req = urllib.request.Request(url, data=body, headers=headers, method="POST")
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        raw = resp.read().decode("utf-8")
    try:
        return json.loads(raw), raw
    except (ValueError, TypeError):
        return None, raw


def resolve_api_key():
    """Bearer key: OPENJEV_API_KEY, else PROVIDER_SUSHI_API_KEY from the
    deploy's .env (host fact: one omlx server serves sushi and OpenJev with
    the same key; inside the runner container that file is only readable when
    `make judge` mounts it)."""
    key = os.environ.get("OPENJEV_API_KEY", "").strip()
    if key:
        return key
    try:
        with open(DEPLOY_ENV_PATH, "r", encoding="utf-8") as fh:
            for line in fh:
                line = line.strip()
                if line.startswith("PROVIDER_SUSHI_API_KEY="):
                    value = line.split("=", 1)[1].strip()
                    if value:
                        return value
    except OSError:
        pass
    return None


def score_to_010(answer, criteria):
    """Typed score answer -> 0-10 float, or None when unusable."""
    if not isinstance(answer, dict):
        return None
    try:
        level = float(answer.get("score"))
    except (TypeError, ValueError):
        return None
    if level != level:  # NaN
        return None
    span = len(criteria) - 1
    if span <= 0:
        return None
    return max(0.0, min(10.0, level / span * 10.0))


def answer_confidence(answer):
    if not isinstance(answer, dict):
        return None
    try:
        value = float(answer.get("confidence"))
    except (TypeError, ValueError):
        return None
    if value != value:  # NaN
        return None
    return max(0.0, min(1.0, value))


def parse_answers(answers):
    """systemone answers -> dict(quality, plan_accuracy, regression_risk,
    verdict, rationale, confidences, min_conf).

    Typed contract: each field comes from its own answer; a missing or
    malformed answer blanks that field (fail-soft) and is noted in the
    rationale. No thresholds, no fallback ladder — the questions ARE the
    rubric. The rationale is a deterministic summary, never generated text.

    Confidence (G10): confidences maps the four answer names to their clamped
    floats (or None when missing/malformed) — the verdict answer's confidence
    is extracted too, not just the score fields'. min_conf is the minimum of
    the present values (None when none are): the judge is routed on its least
    confident answer, because single-field uncertainty is exactly what a
    spot-check queue exists to catch and a mean would hide it.
    """
    if not isinstance(answers, dict):
        answers = {}

    def fmt(value):
        return "" if value is None else ("%g" % value)

    values = {}
    notes = []
    for name, criteria in SCORE_FIELDS:
        value = score_to_010(answers.get(name), criteria)
        values[name] = value
        if value is None:
            notes.append("%s: answer missing or malformed" % name)

    verdict = ""
    choice = answers.get("verdict")
    if isinstance(choice, dict) and choice.get("choice") in ("good", "borderline", "bad"):
        verdict = choice["choice"]
    else:
        notes.append("verdict: answer missing or malformed")

    confidences = {name: answer_confidence(answers.get(name))
                   for name, _ in SCORE_FIELDS}
    confidences["verdict"] = answer_confidence(answers.get("verdict"))
    present = [c for c in confidences.values() if c is not None]
    min_conf = min(present) if present else None

    parts = []
    for name, _ in SCORE_FIELDS:
        value = values[name]
        confidence = confidences[name]
        parts.append("%s=%s/10%s" % (
            name,
            fmt(value) if value is not None else "?",
            "" if confidence is None else " (conf %.2f)" % confidence,
        ))
    parts.append("verdict=%s" % (verdict or "?"))
    rationale = "openjev: " + " | ".join(parts)
    if notes:
        rationale += " [" + "; ".join(notes) + "]"

    return {
        "quality": fmt(values["quality"]),
        "plan_accuracy": fmt(values["plan_accuracy"]),
        "regression_risk": fmt(values["regression_risk"]),
        "verdict": verdict,
        "rationale": rationale,
        "confidences": confidences,
        "min_conf": min_conf,
    }


def build_payload(model, digest):
    """The exact systemone payload the judge POSTs: the digest as the state
    message, the fixed rubric framing, the four fixed questions. Weights never
    enter here (post-hoc design, M3 §3: applied AFTER runs, never inside)."""
    return {
        "model": model,
        "state": {
            "message": json.dumps(digest, ensure_ascii=False, indent=1),
            "recent_context": [],
            "server_instructions": RUBRIC_INSTRUCTIONS,
        },
        "questions": QUESTIONS,
    }


def evaluate_record(base_url, model, api_key, digest):
    payload = build_payload(model, digest)
    url = base_url.rstrip("/") + "/systemone"
    reply_json, raw_text = http_post_json(url, payload, EVALUATE_TIMEOUT, api_key)
    if not isinstance(reply_json, dict) or not isinstance(reply_json.get("answers"), dict):
        raise ValueError("malformed systemone reply: %s" % raw_text[:200])
    return parse_answers(reply_json["answers"])


def parse_weights(spec):
    parts = spec.split(",")
    if len(parts) != 3:
        raise argparse.ArgumentTypeError("--weights expects q,p,r (three comma-separated floats)")
    try:
        weights = [float(x) for x in parts]
    except ValueError:
        raise argparse.ArgumentTypeError("--weights expects numeric q,p,r")
    if any(w < 0 for w in weights) or sum(weights) <= 0:
        raise argparse.ArgumentTypeError("--weights must be non-negative and not all zero")
    return weights


def parse_confidence_threshold(spec):
    """--confidence-threshold validator: a float in [0, 1]; anything else is
    an argparse error (exit 2), same contract as parse_weights."""
    try:
        value = float(spec)
    except (TypeError, ValueError):
        raise argparse.ArgumentTypeError(
            "--confidence-threshold expects a float in [0, 1] (got %r)" % (spec,))
    if not (0.0 <= value <= 1.0):
        raise argparse.ArgumentTypeError(
            "--confidence-threshold must be within [0, 1] (got %s)" % spec)
    return value


def rank_score(row, weights):
    """Weighted mean over the fields that carry a score; renormalized."""
    pairs = []
    for key, w in zip(("quality", "plan_accuracy", "regression_risk"), weights):
        if row[key] != "":
            pairs.append((float(row[key]), w))
    total_w = sum(w for _, w in pairs)
    if not pairs or total_w <= 0:
        return ""
    return "%.4g" % (sum(v * w for v, w in pairs) / total_w)


def flag_state(min_conf, tau):
    """Spot-check flag for one record: 'yes' when min_conf < tau (strict),
    'no' when min_conf >= tau, '?' when no confidence is available (failed
    judge call or all-malformed confidences). Missing confidence never
    silently reads as confident — '?' is the same fail-soft convention as the
    blank score cells."""
    if min_conf is None:
        return "?"
    return "yes" if min_conf < tau else "no"


def record_outcome_label(record):
    """Outcome label for flag-precision tracking.

    NOT a human verdict: the laya export carries no human-label field today,
    so the label derives from the only label-like data the export has —
    outcome_regressions (OutcomeRegression events from the post-merge 7-day
    watch, which the regression_risk question already calls the ground-truth
    label) plus the terminal Merged state. Caveats: (a) a record merged inside
    the watch window counts as clean prematurely; (b) the raw counts
    (regressed/clean/unlabeled) are printed in the spot-check section so any
    reader can audit the precision denominator. When the export gains a
    human-label field, the section reads it from the same record dict.
    """
    if record.get("outcome_regressions"):
        return "regressed"
    if record.get("state") == "Merged":
        return "clean"
    return "unlabeled"


def build_spot_check_section(flagged, total, tau):
    """The `#`-prefixed spot-check section (G10) appended to the report file
    after the TSV body, separated by a blank line.

    `flagged`: (record, row) pairs, one per flagged record (flag_state ==
    'yes'); `total`: records judged; `tau`: the confidence threshold. Every
    line starts with '# ' so `grep -v '^#'` recovers strict TSV. Flag
    precision is reported only where labels exist: a denominator of 0 degrades
    to the 'not measurable' line. Routing for human review only — never gates
    a factory run, never escalates a task.
    """
    tau_s = "%g" % tau
    lines = [
        "# --- spot-check: low-confidence records for human review "
        "(min_conf < %s) ---" % tau_s,
        "# routing for human review only — informational; never gates a "
        "factory run, never escalates a task.",
        "# task_id\trepo\tstate\tverdict\tmin_conf\tquality\tplan_accuracy\t"
        "regression_risk\toutcome_label",
    ]
    counts = {"regressed": 0, "clean": 0, "unlabeled": 0}
    for record, row in flagged:
        label = record_outcome_label(record)
        counts[label] += 1
        # every section line carries the '# ' prefix (data rows too, not
        # just the header rows) so `grep -v '^#'` recovers strict TSV
        lines.append("# " + "\t".join(tsv_cell(v) for v in (
            row["task_id"], row["repo"], row["state"], row["verdict"],
            row["min_conf"], row["quality"], row["plan_accuracy"],
            row["regression_risk"], label)))
    lines.append(
        "# flag summary: %d/%d records flagged (tau=%s); flagged outcome labels: "
        "%d regressed, %d clean, %d unlabeled"
        % (len(flagged), total, tau_s,
           counts["regressed"], counts["clean"], counts["unlabeled"]))
    denominator = counts["regressed"] + counts["clean"]
    if denominator:
        lines.append(
            "# flag precision (regressed / (regressed + clean) among flagged): %.3g"
            % (counts["regressed"] / denominator))
    else:
        lines.append(
            "# flag precision: not measurable (0 flagged records carry an outcome label)")
    return lines


def tsv_cell(value):
    return str(value).replace("\t", " ").replace("\r", " ").replace("\n", " ")


def tsv_number(value):
    """Numeric TSV cell: unknown (None) renders empty, never "None"."""
    return "" if value is None else tsv_cell(value)


def tsv_row(record, score, columns, model, post_hoc=False, weights=(1.0, 1.0, 1.0)):
    """Assemble ONE report line; the instrument columns pin every row.

    Fail-soft rows (empty score fields, endpoint died mid-run) still carry
    model/instructions_sha/rubric_version: a blank score is a measurement of
    *this* instrument too. rank_score stays appended last under --post-hoc
    (weights applied AFTER runs, M3 §3).
    """
    row = {
        "task_id": record.get("task_id", ""),
        "repo": record.get("repo", ""),
        "tier": record.get("tier", ""),
        "state": record.get("state", ""),
        "model": model,
        "instructions_sha": INSTRUCTIONS_SHA,
        "rubric_version": RUBRIC_VERSION,
    }
    row.update(score)
    if post_hoc:
        row["rank_score"] = rank_score(row, weights)
    return "\t".join(tsv_cell(row[c]) for c in columns)


def read_records(path):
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


def main(argv=None, report_dir=None):
    # report_dir: test seam (scripts/test_judge_openjev.py points it at a
    # temp dir); default None keeps today's <repo_root>/eval behavior.
    ap = argparse.ArgumentParser(
        description="Judge a laya dataset export via the OpenJev decision model (operator-side, informational).")
    ap.add_argument("dataset", help="path to a `factory export laya` .jsonl file")
    ap.add_argument("--report", default=None,
                    help="write the report to PATH instead of the default "
                         "eval/judge-report-<stamp>.tsv (output path only — "
                         "the instrument itself is unchanged)")
    ap.add_argument("--base-url", default=os.environ.get("OPENJEV_BASE_URL") or DEFAULT_BASE_URL,
                    help="omlx /v1 base URL (default %(default)s)")
    ap.add_argument("--post-hoc", action="store_true",
                    help="append a weighted rank_score column (weights applied AFTER runs, M3)")
    ap.add_argument("--weights", type=parse_weights, default="1,1,1",
                    metavar="q,p,r", help="quality/plan/regression weights for rank_score (default equal)")
    ap.add_argument("--repeats", type=repeat_count, default=DEFAULT_REPEATS,
                    help="repeat-scoring runs per record (3-5 is the measurement "
                         "band; default %(default)s)")
    ap.add_argument("--confidence-threshold", type=parse_confidence_threshold,
                    default=DEFAULT_CONF_THRESHOLD, metavar="FLOAT",
                    help="flag records whose minimum answer confidence falls "
                         "below this into the report's spot-check section "
                         "(default %(default)s; report routing for human "
                         "review only, never gating)")
    args = ap.parse_args(argv)
    # parse_weights returned a list when given, keep default tuple otherwise
    weights = args.weights if isinstance(args.weights, list) else [1.0, 1.0, 1.0]
    tau = args.confidence_threshold

    model = os.environ.get("OPENJEV_MODEL", DEFAULT_MODEL)
    api_key = resolve_api_key()

    # Reachability gate: fail before any /systemone request.
    try:
        listing = http_get_json(args.base_url.rstrip("/") + "/models", MODELS_TIMEOUT, api_key)
        served = [m.get("id") for m in listing.get("data", []) if isinstance(m, dict)]
        if model not in served:
            raise ValueError("model %r is not served (available: %s)"
                             % (model, ", ".join(sorted(i for i in served if i)) or "?"))
        print("judge: decision model %s up at %s (rubric %s, instructions_sha %s)"
              % (model, args.base_url, RUBRIC_VERSION, INSTRUCTIONS_SHA),
              file=sys.stderr)
    except (urllib.error.URLError, OSError, ValueError) as err:
        print("error: OpenJev endpoint unreachable at %s/models: %s\n"
              "       check the omlx server (192.168.0.7:8088) and OPENJEV_API_KEY, "
              "or pass --base-url" % (args.base_url, err), file=sys.stderr)
        return 2

    # The fixed 9 columns keep position and meaning under every flag
    # combination; rank_score keeps its post-hoc slot; the G7 stability
    # block is appended last (additive-only TSV change, one row per record).
    columns = list(TSV_COLUMNS)
    if args.post_hoc:
        columns.append("rank_score")
    columns += STABILITY_COLUMNS
    header = "\t".join(columns)
    print(header)

    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    if report_dir is not None:
        report_path = os.path.join(report_dir, "judge-report-%s.tsv" % stamp)
    elif args.report:
        report_path = args.report
    else:
        report_path = os.path.join(EVAL_DIR, "judge-report-%s.tsv" % stamp)
    report_dir = os.path.dirname(report_path)
    if report_dir:
        os.makedirs(report_dir, exist_ok=True)
    sidecar_path = os.path.join(report_dir, "judge-report-%s.json" % stamp)

    rows_out = []
    flagged = []
    sidecar_records = []
    unstable = 0
    failed_runs = 0
    flip_values = []
    for record in read_records(args.dataset):
        digest = build_digest(record)
        runs = []
        first = None
        for i in range(args.repeats):
            try:
                score = evaluate_record(args.base_url, model, api_key, digest)
            except (urllib.error.URLError, OSError, ValueError) as err:
                # a single failed call is fail-soft, but the endpoint going fully
                # dead mid-run is worth repeating loudly:
                print("warning: %s: /systemone failed (run %d/%d: %s)"
                      % (record.get("task_id"), i + 1, args.repeats, err), file=sys.stderr)
                failed_runs += 1
                runs.append({"error": str(err)})
                continue
            runs.append({"score": score})
            if first is None:
                first = score
        if first is None:
            # Today's fail-soft row, preserved exactly: blank scores plus the
            # note in the rationale.
            note = next(run["error"] for run in runs if "error" in run)
            score = {"quality": "", "plan_accuracy": "", "regression_risk": "",
                     "verdict": "", "rationale": "[judge request failed: %s]" % note,
                     "confidences": {}, "min_conf": None}
        else:
            score = first
        # G7 stability: verdict flip rate over the successful runs (a
        # malformed/blank verdict counts as its own category — instability,
        # not silence); per-field score spans over the same runs (a field
        # blank in every successful run gets a blank span).
        ok_runs = [run for run in runs if "score" in run]
        flips = flip_rate([run["score"]["verdict"] for run in ok_runs])

        def span(field):
            values = [float(run["score"][field]) for run in ok_runs
                      if run["score"].get(field, "") != ""]
            return "%g" % (max(values) - min(values)) if values else ""
        row = {
            "task_id": record.get("task_id", ""),
            "repo": record.get("repo", ""),
            "tier": record.get("tier", ""),
            "state": record.get("state", ""),
            "tokens_total": tsv_number(digest["tokens_total"]),
            "duration_secs_total": tsv_number(digest["duration_secs_total"]),
            "model": model,
            "instructions_sha": INSTRUCTIONS_SHA,
            "rubric_version": RUBRIC_VERSION,
        }
        row.update(score)
        row["repeats"] = args.repeats
        row["verdict_flips"] = "" if flips is None else "%.2f" % flips
        row["quality_span"] = span("quality")
        row["plan_accuracy_span"] = span("plan_accuracy")
        row["regression_risk_span"] = span("regression_risk")
        min_conf = score["min_conf"]
        row["min_conf"] = "" if min_conf is None else ("%g" % min_conf)
        row["flagged"] = flag_state(min_conf, tau)
        if args.post_hoc:
            row["rank_score"] = rank_score(row, weights)
        rows_out.append("\t".join(tsv_cell(row[c]) for c in columns))
        if row["flagged"] == "yes":
            flagged.append((record, row))

        if flips is not None:
            flip_values.append(flips)
            if flips > 0:
                unstable += 1
        sidecar_records.append({
            "task_id": record.get("task_id", ""),
            "runs": runs,
            "verdict_flips": flips,
            "stable": flips == 0.0 and len(ok_runs) == len(runs),
        })

    body = "\n".join(rows_out)
    if body:
        print(body)
    section = build_spot_check_section(flagged, len(rows_out), tau)
    with open(report_path, "w", encoding="utf-8") as fh:
        fh.write(header + "\n")
        for line in rows_out:
            fh.write(line + "\n")
        if rows_out:
            fh.write("\n")
        for line in section:
            fh.write(line + "\n")
    sidecar = {
        "schema": 1,
        "generated_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H%M%SZ"),
        "model": model,
        "base_url": args.base_url,
        "repeats": args.repeats,
        "dataset": args.dataset,
        "records": sidecar_records,
    }
    with open(sidecar_path, "w", encoding="utf-8") as fh:
        json.dump(sidecar, fh, indent=1)
        fh.write("\n")
    mean_flip = sum(flip_values) / len(flip_values) if flip_values else 0.0
    print("judge: %d task(s) rubric %s -> %s (%d flagged low-conf, tau=%s); "
          "%d verdict-unstable, mean flip %.2f; %d failed run(s)"
          % (len(rows_out), RUBRIC_VERSION, report_path, len(flagged), "%g" % tau,
             unstable, mean_flip, failed_runs),
          file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())