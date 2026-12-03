#!/usr/bin/env python3
"""Operator-side LLM judge for exported laya datasets (M5).

Input: one `factory export laya --out <f>.jsonl` file — one JSON object per
line with keys task_id, repo, prompt, tier, state, events[], plan_versions[],
runs[], findings[], verdicts[], escalations[], outcome_regressions[].

For each task record, build ONE judge prompt (task prompt, tier, final state,
outcome_regressions as the ground-truth label, scope-drift/escalation event
counts derived from events[], findings+verdicts severity summary, plan version
count) and send it to the live DiscordMod laya sidecar. One TSV line per task
goes to stdout and to eval/judge-report-<utcstamp>.tsv.

Sidecar contract (probed live 2026-12-02, GET /openapi.json + POST /evaluate):

    GET  /health    -> {"status":"ok","model":"convaiinnovations/laya-typed-decisions"}
    POST /evaluate  <- {"input": {"content": str, "context": [...],
                                  "server_instructions": str}, "model": {...}}
    POST /evaluate  -> {"score": 0..1, "confidence": 0..1,
                        "categories": [...], "rationale": str}

There is NO chat/completions pass-through: the sidecar is fixed classification
(typed risk + category; the model never generates text — the rationale is a
deterministic summary). FALLBACK (documented, this is the shipped path):
the judge prompt above is sent as `input.content` anyway. If the reply's
`rationale` ever carries a strict JSON score block (`{"quality": ...}`), it is
parsed and used in full. Otherwise the reply is interpreted as the typed
classification it is: regression_risk = sidecar score x 10 (its rubric IS a
risk rubric), verdict from categories/score, quality and plan_accuracy left
blank (laya cannot judge them today), rationale = raw reply. A reply that is
not even the documented JSON shape is malformed: score fields blank, rationale
= raw reply text, run continues.

Post-hoc policy (cybernetic plan M3 §3): weights are applied AFTER runs, never
inside them. `--post-hoc` adds a `rank_score` column = weighted mean of the
scored fields with `--weights q,p,r` (default equal); the judge prompt itself
NEVER sees the weights, so re-weighting a dataset never requires re-judging
it. Scoring is informational and never gates a factory run.

Fail-soft: sidecar unreachable -> clear error, exit 2, before any /evaluate
request. Malformed single reply -> blank scores + raw reply, continue.

Host rule: nothing installs/runs on the host; run via `make judge`, which
shells into a one-shot container (host network so 127.0.0.1:8788 is reached).
"""

import argparse
import json
import os
import re
import sys
import urllib.error
import urllib.request
from datetime import datetime, timezone

DEFAULT_BASE_URL = "http://127.0.0.1:8788"
HEALTH_TIMEOUT = 5.0
EVALUATE_TIMEOUT = 120.0

SERVER_INSTRUCTIONS = (
    "You are a post-run judge for the factory self-mod pipeline. Reply with "
    "ONLY one strict JSON object: {\"quality\": 0-10, \"plan_accuracy\": 0-10, "
    "\"regression_risk\": 0-10, \"verdict\": \"good|borderline|bad\", "
    "\"rationale\": \"one paragraph\"}. No prose outside the JSON."
)

JUDGE_PROMPT_TEMPLATE = """\
You are a post-run judge for the factory self-mod pipeline. Score the completed
task record below against this rubric:

- quality: 0-10 — how well the final state fulfills the task prompt.
- plan_accuracy: 0-10 — how well the plan versions tracked the work actually done.
- regression_risk: 0-10 — risk that the shipped result regresses behavior
  (outcome_regressions is the ground-truth label; 0 = none regressed, 10 = all did).

TASK RECORD (JSON):
{record}

Reply with ONLY this strict JSON object, no prose:
{{"quality": <0-10>, "plan_accuracy": <0-10>, "regression_risk": <0-10>, "verdict": "good|borderline|bad", "rationale": "<one paragraph>"}}
"""

SCORE_BLOCK_RE = re.compile(r"\{[^{}]*\"quality\"[^{}]*\}", re.DOTALL)

TSV_COLUMNS = [
    "task_id", "repo", "tier", "state", "quality",
    "plan_accuracy", "regression_risk", "verdict", "rationale",
]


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


def build_judge_prompt(record):
    """Fixed judge prompt: one per task record; weights NEVER appear here."""
    drift, escalations_from_events = derive_event_counts(record)
    digest = {
        "task_id": record.get("task_id"),
        "repo": record.get("repo"),
        "prompt": record.get("prompt"),
        "tier": record.get("tier"),
        "final_state": record.get("state"),
        "outcome_regressions": record.get("outcome_regressions") or [],
        "scope_drift_event_count": drift,
        "escalation_event_count": escalations_from_events,
        "escalation_count": len(record.get("escalations") or []),
        "findings_by_severity": summarize_findings(record.get("findings")),
        "verdicts_summary": summarize_verdicts(record.get("verdicts")),
        "plan_version_count": len(record.get("plan_versions") or []),
        "run_count": len(record.get("runs") or []),
    }
    return JUDGE_PROMPT_TEMPLATE.format(
        record=json.dumps(digest, ensure_ascii=False, indent=1)
    )


def http_get_json(url, timeout):
    req = urllib.request.Request(url, headers={"Accept": "application/json"})
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        if resp.status != 200:
            raise urllib.error.HTTPError(url, resp.status, "non-200 health", resp.headers, b"")
        return json.loads(resp.read().decode("utf-8"))


def http_post_json(url, payload, timeout):
    body = json.dumps(payload).encode("utf-8")
    req = urllib.request.Request(
        url, data=body, headers={"Content-Type": "application/json"}, method="POST"
    )
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        raw = resp.read().decode("utf-8")
    try:
        return json.loads(raw), raw
    except (ValueError, TypeError):
        return None, raw


def clamp_score(value):
    try:
        score = float(value)
    except (TypeError, ValueError):
        return None
    if score != score:  # NaN
        return None
    return max(0.0, min(10.0, score))


def parse_reply(reply_json, raw_text):
    """Reply -> dict(quality, plan_accuracy, regression_risk, verdict, rationale).

    1. strict JSON score block anywhere in `rationale` -> authoritative;
    2. documented typed-classification reply -> fallback mapping (see docstring);
    3. anything else -> malformed: blank scores, raw reply as rationale.
    """
    blank = {"quality": "", "plan_accuracy": "", "regression_risk": "",
             "verdict": "", "rationale": ""}
    if not isinstance(reply_json, dict):
        out = dict(blank)
        out["rationale"] = raw_text
        return out

    # 1) JSON score block in the rationale (future generative sidecar).
    text = reply_json.get("rationale")
    if isinstance(text, str):
        m = SCORE_BLOCK_RE.search(text)
        if m:
            try:
                block = json.loads(m.group(0))
            except ValueError:
                block = None
            if isinstance(block, dict):
                q = clamp_score(block.get("quality"))
                p = clamp_score(block.get("plan_accuracy"))
                r = clamp_score(block.get("regression_risk"))
                fmt = lambda v: "" if v is None else ("%g" % v)
                verdict = block.get("verdict")
                verdict = verdict if verdict in ("good", "borderline", "bad") else ""
                return {
                    "quality": fmt(q), "plan_accuracy": fmt(p),
                    "regression_risk": fmt(r), "verdict": verdict,
                    "rationale": str(block.get("rationale", text)),
                }

    # 2) documented fixed-classification fallback.
    if "score" in reply_json:
        try:
            risk = clamp_score(float(reply_json["score"]) * 10.0)
        except (TypeError, ValueError):
            risk = None
        categories = reply_json.get("categories") or []
        if risk is None:
            verdict = ""
        elif categories or risk >= 7.0:
            verdict = "bad"
        elif risk >= 4.0:
            verdict = "borderline"
        else:
            verdict = "good"
        return {
            "quality": "", "plan_accuracy": "",
            "regression_risk": "" if risk is None else ("%g" % risk),
            "verdict": verdict,
            "rationale": str(text if isinstance(text, str) else raw_text),
        }

    # 3) malformed reply — fail-soft, continue.
    out = dict(blank)
    out["rationale"] = raw_text
    return out


def evaluate_record(base_url, prompt):
    payload = {
        "input": {
            "content": prompt,
            "context": [],
            "server_instructions": SERVER_INSTRUCTIONS,
        },
        "model": {},
    }
    url = base_url.rstrip("/") + "/evaluate"
    reply_json, raw_text = http_post_json(url, payload, EVALUATE_TIMEOUT)
    return parse_reply(reply_json, raw_text)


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


def tsv_cell(value):
    return str(value).replace("\t", " ").replace("\r", " ").replace("\n", " ")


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


def main(argv=None):
    ap = argparse.ArgumentParser(
        description="Judge a laya dataset export via the laya sidecar (operator-side, informational).")
    ap.add_argument("dataset", help="path to a `factory export laya` .jsonl file")
    ap.add_argument("--base-url", default=DEFAULT_BASE_URL,
                    help="laya sidecar base URL (default %(default)s)")
    ap.add_argument("--post-hoc", action="store_true",
                    help="append a weighted rank_score column (weights applied AFTER runs, M3)")
    ap.add_argument("--weights", type=parse_weights, default="1,1,1",
                    metavar="q,p,r", help="quality/plan/regression weights for rank_score (default equal)")
    args = ap.parse_args(argv)
    # parse_weights returned a list when given, keep default tuple otherwise
    weights = args.weights if isinstance(args.weights, list) else [1.0, 1.0, 1.0]

    # Reachability gate: fail before any /evaluate request.
    try:
        health = http_get_json(args.base_url.rstrip("/") + "/health", HEALTH_TIMEOUT)
        print("judge: sidecar up at %s (model=%s)"
              % (args.base_url, health.get("model", "?")), file=sys.stderr)
    except (urllib.error.URLError, OSError, ValueError) as err:
        print("error: laya sidecar unreachable at %s/health: %s\n"
              "       start it (docker compose -f /opt/discordmod/docker-compose.yml up -d laya) "
              "or pass --base-url" % (args.base_url, err), file=sys.stderr)
        return 2

    columns = list(TSV_COLUMNS) + (["rank_score"] if args.post_hoc else [])
    header = "\t".join(columns)
    print(header)

    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    repo_root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    report_path = os.path.join(repo_root, "eval", "judge-report-%s.tsv" % stamp)
    os.makedirs(os.path.dirname(report_path), exist_ok=True)

    rows_out = []
    for record in read_records(args.dataset):
        prompt = build_judge_prompt(record)
        try:
            score = evaluate_record(args.base_url, prompt)
        except (urllib.error.URLError, OSError, ValueError) as err:
            # a single failed call is fail-soft, but the sidecar going fully
            # dead mid-run is worth repeating loudly:
            print("warning: %s: /evaluate failed (%s)"
                  % (record.get("task_id"), err), file=sys.stderr)
            score = {"quality": "", "plan_accuracy": "", "regression_risk": "",
                     "verdict": "", "rationale": "[judge request failed: %s]" % err}
        row = {
            "task_id": record.get("task_id", ""),
            "repo": record.get("repo", ""),
            "tier": record.get("tier", ""),
            "state": record.get("state", ""),
        }
        row.update(score)
        if args.post_hoc:
            row["rank_score"] = rank_score(row, weights)
        rows_out.append("\t".join(tsv_cell(row[c]) for c in columns))

    body = "\n".join(rows_out)
    if body:
        print(body)
    with open(report_path, "w", encoding="utf-8") as fh:
        fh.write(header + "\n")
        for line in rows_out:
            fh.write(line + "\n")
    print("judge: %d task(s) -> %s" % (len(rows_out), report_path), file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
