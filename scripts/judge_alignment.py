#!/usr/bin/env python3
"""Human-alignment labeling pack + judge TPR/TNR report for the OpenJev
decision model (gap G2, research/ai-evals-course-gap-report-2026-12-14.md).

Six subcommands, one entry (the run_eval.py multi-mode precedent):

    judge_alignment.py pack     <export.jsonl> [--target 100]
    judge_alignment.py ingest   <inbox.tsv> --labeler <name> [--force]
    judge_alignment.py seed     <export.jsonl>
    judge_alignment.py kappa
    judge_alignment.py findings <export.jsonl>
    judge_alignment.py report   <export.jsonl> [--split test|dev|all]
                                [--human-only] [--base-url URL]

The alignment question: does the judge AGREE WITH HUMANS on the three
failure modes (quality, plan_accuracy, regression_risk)? The course anchors
(M3/M5 of the AI-evals guide): binary PASS/FAIL per failure mode, ~100
labels, double-label ~20 for Cohen's kappa (>0.6 acceptable, >0.8 strong),
a held-out test split, and BOTH error rates reported — not accuracy alone.

Label files (eval/alignment/):
  labels.jsonl          one row per (task_id, question, labeler);
                        label_kind human|machine. Machine rows are derived
                        data — `seed` regenerates them wholesale from the
                        given export; human rows are append-only and never
                        machine-touched. Effective label per (task, question)
                        = latest HUMAN row, else the machine row (machine
                        seeds are provisional ground truth a human can
                        override). TRACKED.
  finding-labels.jsonl  reviewer-FP labels, one row per (task_id,
                        finding_id), extracted from the export's
                        `reclassified_by` stamps — a reclassification IS a
                        human action (8A §2); the seed only surfaces it.
                        Reviewer-self-filed false positives (class
                        false_positive, reclassified_by null) are EXCLUDED
                        from labels and counted. Appears on first use;
                        absent for the committed export (zero reclassified
                        findings).
  RUBRIC.md             the v1 rubric: observable PASS/FAIL per failure
                        mode, edge rules, worked examples, ignore-list.
  README.md             formats, the loop, the no-self-labeling rule,
                        kappa thresholds, split-salt versioning, gating.

NO SILENT SELF-LABELING BY THE JUDGE: judge output is never a label source
anywhere. Human rows enter labels.jsonl only via `ingest` (explicit
--labeler, no silent identity) and via `seed`'s reclassification extraction
(human actor stamped in the store). `report` and `kappa` only READ
labels.jsonl; `report`'s judge output rides the metrics TSVs, never the
label file. Machine seeds come from the outcome sensor only (12A §2:
OutcomeRegression is the only legal event from a terminal state), never
from the judge's own verdicts.

Split: deterministic, versioned — `split(task_id) = dev` iff
`int(md5("alignment-v1:{task_id}"), 16) % 10 < 7` (70/30). Re-splitting is
a deliberate versioned act (bump the salt), never silent. Shared by every
subcommand.

`report` runs the LIVE judge (same transport and fail-soft ladder as
judge_openjev.py: pre-flight exit 2 when /models is unreachable or the
model is not served; a single failed call is blanked, excluded, warned)
with three BINARY choice questions per task under the UNCHANGED
RUBRIC_INSTRUCTIONS framing (imported, not modified — the instrument under
test keeps its framing, only the readout becomes binary), and prints per
question on the requested split: 2x2 counts, TPR, TNR, precision, recall,
F1, Wilson 95% CI (stdlib), n, human/machine provenance mix, `n/a` for
undefined rates, and a small-n warning below 10 labeled test items.
CIRCULARITY CAVEAT (printed in every report until G1 lands): build_digest
still includes outcome_regressions + final_state, so regression_risk
metrics measure that leak, not judgment — the label file is the stable
half that survives G1.

Credentials: identical to judge_openjev.py — OPENJEV_API_KEY, else
PROVIDER_SUSHI_API_KEY from /opt/discordmod/.env (mounted read-only by
`make alignment` when present).

Host rule: nothing installs/runs on the host; run via `make alignment`,
which shells into a one-shot container (host network so the LAN model
server is reached). Offline subcommands (pack/ingest/seed/kappa/findings)
work identically there.
"""

import argparse
import csv
import hashlib
import itertools
import json
import math
import os
import sys
import urllib.error
import urllib.request
from datetime import datetime, timezone

from judge_openjev import (
    DEFAULT_BASE_URL,
    DEFAULT_MODEL,
    EVALUATE_TIMEOUT,
    MODELS_TIMEOUT,
    RUBRIC_INSTRUCTIONS,
    build_digest,
    event_payload,
    http_get_json,
    http_post_json,
    read_records,
    resolve_api_key,
    tsv_cell,
)

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ALIGN_DIR = os.path.join(REPO_ROOT, "eval", "alignment")
LABELS_PATH = os.path.join(ALIGN_DIR, "labels.jsonl")
FINDING_LABELS_PATH = os.path.join(ALIGN_DIR, "finding-labels.jsonl")
PACKETS_DIR = os.path.join(ALIGN_DIR, "packets")
REGISTRY_PATH = os.path.join(REPO_ROOT, "config", "repos.toml")

QUESTION_NAMES = ("quality", "plan_accuracy", "regression_risk")
RUBRIC_VERSION = "v1"
SPLIT_SALT = "alignment-v1"
DEFAULT_TARGET = 100
DEFAULT_WATCH_DAYS = 7  # 12A §2 registry default; config/repos.toml wins
SMALL_N = 10
MACHINE_LABELER = "machine:outcome_regressions"
Z95 = 1.959963984540054  # normal quantile, two-sided 95%

# Binary readout of the judge's own 5-level ladders (rubric v1 — the cuts
# are documented rubric decisions, not hidden thresholds): quality/
# plan_accuracy FAIL = ladder levels 0-1, PASS = levels 2+; regression_risk
# FAIL = any observed regression (the binary OutcomeRegression event
# semantics), PASS = none. Instructions mirror the judge's criterion
# ladders; the server framing is judge_openjev.RUBRIC_INSTRUCTIONS,
# imported unmodified.
BINARY_QUESTIONS = {
    "quality": {
        "type": "choice",
        "instructions": (
            "How well does the final state fulfill the task prompt? Binary "
            "readout (rubric v1): PASS = the 5-level quality ladder levels "
            "2-4, FAIL = levels 0-1."
        ),
        "criteria": {
            "PASS": "mostly or fully fulfills the task prompt "
                    "(ladder level 2+: minor gaps or none)",
            "FAIL": "fails to fulfill the task prompt, or only partially "
                    "fulfills it with major gaps (ladder levels 0-1)",
        },
    },
    "plan_accuracy": {
        "type": "choice",
        "instructions": (
            "How well did the recorded plan versions track the work actually "
            "done? Binary readout (rubric v1): PASS = 'roughly track' or "
            "better, FAIL = 'diverge entirely' or 'track little'."
        ),
        "criteria": {
            "PASS": "plans roughly track the work done, or track it "
                    "closely/exactly (ladder level 2+)",
            "FAIL": "plans diverge entirely from the work done, or track "
                    "little of it (ladder levels 0-1)",
        },
    },
    "regression_risk": {
        "type": "choice",
        "instructions": (
            "Did the shipped result regress behavior? outcome_regressions in "
            "the record is the ground-truth label (rubric v1): FAIL = any "
            "observed regression, PASS = none observed."
        ),
        "criteria": {
            "PASS": "no regressions observed within the watch window",
            "FAIL": "at least one regression observed (reverted, "
                    "follow-up-fixed, or CI-red on touched files)",
        },
    },
}

CIRCULARITY_CAVEAT = (
    "caveat: build_digest still ships outcome_regressions + final_state to "
    "the judge (G1's fix is a separate task), so regression_risk metrics "
    "until G1 lands measure that leak, not judgment. The label file is the "
    "stable half that survives G1."
)


# ------------------------------------------------------------ primitives ---

def split_for(task_id):
    """Deterministic versioned split: 'dev' iff md5(salt:task_id) % 10 < 7.

    One function shared by pack/ingest/seed/kappa/report so a task lands in
    the same split everywhere. Re-splitting means bumping SPLIT_SALT — a
    deliberate, versioned act, never silent.
    """
    digest = hashlib.md5(("%s:%s" % (SPLIT_SALT, task_id)).encode("utf-8")).hexdigest()
    return "dev" if int(digest, 16) % 10 < 7 else "test"


def utcnow_iso():
    return datetime.now(timezone.utc).isoformat(timespec="seconds").replace("+00:00", "Z")


def parse_ts(value):
    """Export timestamps: nanosecond `Z` or `+00:00` ISO 8601 (3.11
    fromisoformat takes both; nanoseconds truncate to microseconds)."""
    if not isinstance(value, str) or not value:
        return None
    text = value[:-1] + "+00:00" if value.endswith("Z") else value
    try:
        parsed = datetime.fromisoformat(text)
    except ValueError:
        return None
    if parsed.tzinfo is None:
        parsed = parsed.replace(tzinfo=timezone.utc)
    return parsed


def read_jsonl_rows(path):
    """JSONL rows (dicts only); malformed lines warn + skip."""
    rows = []
    if not os.path.exists(path):
        return rows
    with open(path, "r", encoding="utf-8") as fh:
        for lineno, line in enumerate(fh, 1):
            line = line.strip()
            if not line:
                continue
            try:
                row = json.loads(line)
            except ValueError as err:
                print("warning: %s:%d: malformed JSONL line skipped (%s)"
                      % (path, lineno, err), file=sys.stderr)
                continue
            if isinstance(row, dict):
                rows.append(row)
    return rows


def write_jsonl(path, rows):
    directory = os.path.dirname(path)
    if directory:
        os.makedirs(directory, exist_ok=True)
    with open(path, "w", encoding="utf-8") as fh:
        for row in rows:
            fh.write(json.dumps(row, ensure_ascii=False) + "\n")


def sha256_file(path):
    digest = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(65536), b""):
            digest.update(chunk)
    return digest.hexdigest()


def sha256_text(text):
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def effective_labels(rows):
    """(task_id, question) -> label row. Effective = latest HUMAN row, else
    the machine row (machine seeds are provisional ground truth a human can
    override). File order breaks ties within a kind."""
    effective = {}
    for row in rows:
        try:
            key = (int(row["task_id"]), row["question"])
        except (KeyError, TypeError, ValueError):
            continue
        current = effective.get(key)
        kind = row.get("label_kind")
        if current is None:
            effective[key] = row
        elif kind == "human":
            effective[key] = row
        elif current.get("label_kind") != "human":
            effective[key] = row
    return effective


def load_registry(path=None):
    """config/repos.toml for outcome_watch_days; None + warning on any
    problem (the default watch days then apply — honest, never silent)."""
    path = path or REGISTRY_PATH
    try:
        import tomllib
    except ImportError:  # the 3.11 floor is enforced in main()
        print("warning: tomllib unavailable; watch days default to %d"
              % DEFAULT_WATCH_DAYS, file=sys.stderr)
        return None
    try:
        with open(path, "rb") as fh:
            return tomllib.load(fh)
    except (OSError, tomllib.TOMLDecodeError) as err:
        print("warning: %s unreadable (%s); watch days default to %d"
              % (path, err, DEFAULT_WATCH_DAYS), file=sys.stderr)
        return None


def outcome_watch_days(record, registry):
    """The record's repo's outcome_watch_days (12A §2), default 7."""
    if registry:
        for repo in registry.get("repos") or []:
            if isinstance(repo, dict) and repo.get("name") == record.get("repo"):
                days = repo.get("outcome_watch_days")
                if isinstance(days, int):
                    return days
    return DEFAULT_WATCH_DAYS


def merged_event_at(record):
    """Timestamp of the first `merged` event (Recorded envelope `at`)."""
    for event in record.get("events") or []:
        if not isinstance(event, dict):
            continue
        payload = event_payload(event)
        etype = str(payload.get("type") or payload.get("kind") or "").lower()
        if etype == "merged":
            at = event.get("at") or payload.get("at")
            return at if isinstance(at, str) else None
    return None


def watch_elapsed(merged_at, watch_days, now):
    """Has the post-merge outcome watch window elapsed (12A §2)? A
    non-positive watch_days opts the repo out — nothing to wait for. An
    unreadable merge stamp reads as NOT elapsed: the honest provisional."""
    if watch_days is not None and watch_days <= 0:
        return True
    merged = parse_ts(merged_at)
    if merged is None:
        return False
    return (now - merged).total_seconds() >= watch_days * 86400


# ----------------------------------------------------------------- seed ----

def seed_machine_labels(records, registry, now=None):
    """Pure: export records -> (machine label rows, finding label rows,
    stats). Machine regression seeds cover MERGED tasks only — the outcome
    sensor only covers merged tasks (12A: OutcomeRegression is the only
    legal event from a terminal state). Finding-label extraction scans
    every task: a reclassification is a human action stamped in the store,
    independent of where the task landed."""
    now = now or datetime.now(timezone.utc)
    labeled_at = now.isoformat(timespec="seconds").replace("+00:00", "Z")
    machine_rows = []
    finding_rows = []
    stats = {
        "merged": 0, "fail": 0, "pass": 0, "provisional": 0, "non_merged": 0,
        "findings": 0, "reclassified_fp": 0, "self_filed_fp": 0,
        "reclassified_other": 0,
    }
    for record in records:
        try:
            task_id = int(record.get("task_id"))
        except (TypeError, ValueError):
            print("warning: export record without a usable task_id skipped",
                  file=sys.stderr)
            continue
        state = record.get("state")
        if state == "Merged":
            stats["merged"] += 1
            regressions = record.get("outcome_regressions") or []
            merged_at = merged_event_at(record)
            watch_days = outcome_watch_days(record, registry)
            elapsed = watch_elapsed(merged_at, watch_days, now)
            provenance = {
                "merged_at": merged_at,
                "watch_days": watch_days,
                "window_elapsed": elapsed,
            }
            if regressions:
                label = "FAIL"
                first = regressions[0] if isinstance(regressions[0], dict) else {}
                provenance["observed_sha"] = first.get("observed_sha")
                stats["fail"] += 1
            else:
                label = "PASS"
                stats["pass"] += 1
                if not elapsed:
                    provenance["provisional"] = True
                    stats["provisional"] += 1
            machine_rows.append({
                "task_id": task_id,
                "question": "regression_risk",
                "label": label,
                "labeler": MACHINE_LABELER,
                "label_kind": "machine",
                "provenance": provenance,
                "split": split_for(task_id),
                "labeled_at": labeled_at,
                "rubric": RUBRIC_VERSION,
            })
        else:
            stats["non_merged"] += 1
        for finding in record.get("findings") or []:
            if not isinstance(finding, dict):
                continue
            payload = (finding.get("finding")
                       if isinstance(finding.get("finding"), dict) else finding)
            stats["findings"] += 1
            reclassified_by = finding.get("reclassified_by")
            is_fp = payload.get("class") == "false_positive"
            if reclassified_by:
                if is_fp:
                    finding_rows.append({
                        "task_id": task_id,
                        "finding_id": finding.get("id"),
                        "reviewer": payload.get("reviewer"),
                        "head_sha": finding.get("head_sha") or payload.get("head_sha"),
                        "label": "false_positive",
                        "labeler": "human:%s" % reclassified_by,
                        "label_kind": "human",
                        "split": split_for(task_id),
                        "labeled_at": labeled_at,
                        "rubric": RUBRIC_VERSION,
                    })
                    stats["reclassified_fp"] += 1
                else:
                    # A reclassification to a non-FP class is not an FP
                    # label; counted so nothing vanishes silently.
                    stats["reclassified_other"] += 1
            elif is_fp:
                # Reviewer-self-filed FP: no human acted, so it is NOT a
                # label (that would be silent self-labeling) — excluded
                # from the accuracy set, counted in the report.
                stats["self_filed_fp"] += 1
    return machine_rows, finding_rows, stats


def _carry_stable_labeled_at(new_rows, existing_rows, key_fields, kind=None):
    """Byte-stable re-seed: a regenerated row that is identical to an
    existing row except for `labeled_at` keeps the existing timestamp, so
    re-running `seed` on an unchanged export never dirties the tracked label
    files (labels.jsonl is tracked — timestamp-only churn would trip the
    self-driver dirty-check). A row whose content actually changed (export
    refresh altered the seed) gets a fresh timestamp."""
    if not existing_rows:
        return

    def strip(row):
        return {k: v for k, v in row.items() if k != "labeled_at"}

    by_key = {}
    for row in existing_rows:
        if kind is not None and row.get("label_kind") != kind:
            continue
        by_key[tuple(row.get(field) for field in key_fields)] = row
    for row in new_rows:
        old = by_key.get(tuple(row.get(field) for field in key_fields))
        if old is not None and strip(old) == strip(row):
            row["labeled_at"] = old.get("labeled_at", row["labeled_at"])


def cmd_seed(args):
    records = read_records(args.export)
    registry = load_registry()
    machine_rows, finding_rows, stats = seed_machine_labels(records, registry)
    existing = read_jsonl_rows(LABELS_PATH)
    human_rows = [row for row in existing if row.get("label_kind") == "human"]
    # Machine rows regenerate wholesale (derived data); human rows persist
    # untouched — the code-level guarantee that machine passes never rewrite
    # a human judgment. Unchanged machine rows keep their original
    # labeled_at so re-seeding an unchanged export is byte-stable.
    machine_existing = [row for row in existing
                        if row.get("label_kind") == "machine"]
    _carry_stable_labeled_at(machine_rows, machine_existing,
                             ("task_id", "question"), kind="machine")
    write_jsonl(LABELS_PATH, human_rows + machine_rows)
    # finding-labels.jsonl derives wholesale from the export (the human
    # action lives in the store's reclassified_by stamp; this file only
    # surfaces it). Written when the export carries reclassified findings;
    # otherwise left as-is (absent for the committed export). Same
    # timestamp carryover for byte-stability.
    if finding_rows:
        _carry_stable_labeled_at(
            finding_rows, read_jsonl_rows(FINDING_LABELS_PATH),
            ("task_id", "finding_id"))
        write_jsonl(FINDING_LABELS_PATH, finding_rows)
    print("seed: %d task(s) read from %s" % (len(records), args.export))
    print("seed: %d machine regression_risk row(s) — %d FAIL (observed "
          "regression), %d PASS clean, %d provisional (window not elapsed)"
          % (len(machine_rows), stats["fail"], stats["pass"], stats["provisional"]))
    print("seed: %d non-Merged task(s) — no regression seed (the outcome "
          "sensor only covers merged tasks, 12A)" % stats["non_merged"])
    print("seed: %d finding(s): %d human reclassified FP label(s); %d "
          "reviewer-self-filed FP excluded (counted, never labeled); %d "
          "non-FP reclassification(s)"
          % (stats["findings"], stats["reclassified_fp"], stats["self_filed_fp"],
             stats["reclassified_other"]))
    print("seed: %d human row(s) preserved in labels.jsonl (never machine-touched)"
          % len(human_rows))
    print("seed: labels -> %s" % LABELS_PATH)
    return 0


# --------------------------------------------------------------- ingest ----

def cmd_ingest(args):
    """Append human label rows from a pack inbox TSV. Blank label = skip;
    label must be PASS/FAIL; unknown question/task = error; duplicate
    (task, question, labeler) refused unless --force (the newer row then
    wins — effective label is the latest human row)."""
    try:
        with open(args.inbox, "r", encoding="utf-8", newline="") as fh:
            table = list(csv.reader(fh, delimiter="\t"))
    except OSError as err:
        print("error: cannot read inbox %s: %s" % (args.inbox, err), file=sys.stderr)
        return 1
    if not table:
        print("error: inbox %s is empty" % args.inbox, file=sys.stderr)
        return 1
    header = [cell.strip().lower() for cell in table[0]]
    if header[:3] != ["task_id", "question", "label"]:
        print("error: inbox header must be task_id<TAB>question<TAB>label, "
              "got %r" % (table[0],), file=sys.stderr)
        return 1

    existing = read_jsonl_rows(LABELS_PATH)
    seen = set()
    for row in existing:
        if row.get("label_kind") == "human":
            try:
                seen.add((int(row["task_id"]), row["question"], row.get("labeler")))
            except (KeyError, TypeError, ValueError):
                continue

    new_rows = []
    skipped = 0
    for lineno, cells in enumerate(table[1:], 2):
        if not cells or all(not cell.strip() for cell in cells):
            continue
        task_raw = cells[0].strip()
        question = cells[1].strip() if len(cells) > 1 else ""
        label = cells[2].strip() if len(cells) > 2 else ""
        if not label:
            skipped += 1
            continue
        if label not in ("PASS", "FAIL"):
            print("error: %s:%d: label %r is not PASS/FAIL" % (args.inbox, lineno, label),
                  file=sys.stderr)
            return 1
        if question not in QUESTION_NAMES:
            print("error: %s:%d: unknown question %r (expected one of %s)"
                  % (args.inbox, lineno, question, ", ".join(QUESTION_NAMES)),
                  file=sys.stderr)
            return 1
        try:
            task_id = int(task_raw)
            if task_id <= 0:
                raise ValueError
        except ValueError:
            print("error: %s:%d: unknown task %r (task_id must be a positive "
                  "integer; the inbox comes from `pack` over an export)"
                  % (args.inbox, lineno, task_raw), file=sys.stderr)
            return 1
        key = (task_id, question, args.labeler)
        if key in seen:
            if not args.force:
                print("error: %s:%d: duplicate (task %d, question %s, labeler "
                      "%s) — refuse without --force" % (args.inbox, lineno, task_id,
                                                        question, args.labeler),
                      file=sys.stderr)
                return 1
            seen.discard(key)  # --force: the newer row wins (latest human row)
        seen.add(key)
        new_rows.append({
            "task_id": task_id,
            "question": question,
            "label": label,
            "labeler": args.labeler,
            "label_kind": "human",
            "provenance": {"source": "ingest", "inbox": os.path.basename(args.inbox)},
            "split": split_for(task_id),
            "labeled_at": utcnow_iso(),
            "rubric": RUBRIC_VERSION,
        })

    if new_rows:
        write_jsonl(LABELS_PATH, existing + new_rows)
    print("ingest: %d human row(s) appended to %s (labeler %s); %d blank "
          "row(s) skipped" % (len(new_rows), LABELS_PATH, args.labeler, skipped))
    return 0


# ---------------------------------------------------------------- kappa ----

def cohens_kappa(pairs):
    """Cohen's kappa over [(label_a, label_b)] of the same items.
    Returns (kappa, po, pe, n); kappa None when degenerate (pe == 1 —
    both labelers constant on one category: perfect agreement reads 1.0,
    disagreement 0.0, the 0/0 case is flagged n/a by the caller)."""
    n = len(pairs)
    if n == 0:
        return None, None, None, 0
    po = sum(1 for a, b in pairs if a == b) / n
    categories = sorted({c for pair in pairs for c in pair})
    pe = 0.0
    for category in categories:
        pa = sum(1 for a, _ in pairs if a == category) / n
        pb = sum(1 for _, b in pairs if b == category) / n
        pe += pa * pb
    if pe >= 1.0 - 1e-12:
        return (1.0 if po >= 1.0 - 1e-12 else 0.0), po, pe, n
    return (po - pe) / (1.0 - pe), po, pe, n


def kappa_interpretation(kappa):
    if kappa is None:
        return "n/a (degenerate: single-category marginals)"
    if kappa > 0.8:
        return "strong (>0.8)"
    if kappa > 0.6:
        return "acceptable (>0.6)"
    return "insufficient (<=0.6)"


def cmd_kappa(args):
    """Cohen's kappa per question over the double-labeled subset (>=2
    distinct HUMAN labelers — machine rows never enter agreement math).
    No double labels: print the second-labeler backlog, not an error."""
    rows = read_jsonl_rows(LABELS_PATH)
    human = []
    for row in rows:
        if row.get("label_kind") != "human":
            continue
        try:
            task_id = int(row["task_id"])
            question = row["question"]
            labeler = row["labeler"]
            label = row["label"]
        except (KeyError, TypeError, ValueError):
            continue
        if question in QUESTION_NAMES and label in ("PASS", "FAIL") and labeler:
            human.append((task_id, question, labeler, label))
    if not human:
        print("kappa: no human label rows in %s — nothing to measure." % LABELS_PATH)
        print("kappa: backlog: label the pack worksheet / inbox TSV, then `ingest`; "
              "a second labeler on ~20 tasks x 3 questions is the minimal kappa set.")
        return 0

    by_question = {}
    for task_id, question, labeler, label in human:
        by_question.setdefault(question, {}).setdefault(task_id, {})[labeler] = label

    print("kappa: %d human row(s); questions: %s" % (len(human), ", ".join(QUESTION_NAMES)))
    any_double = False
    for question in QUESTION_NAMES:
        tasks = by_question.get(question, {})
        labelers = sorted({labeler for labels in tasks.values() for labeler in labels})
        double_tasks = sorted(tid for tid, labels in tasks.items() if len(labels) >= 2)
        if not double_tasks:
            single = sorted(tid for tid, labels in tasks.items() if len(labels) == 1)
            print("kappa: %s — no double-labeled item(s). Second-labeler backlog "
                  "(single labeler): %s"
                  % (question, ", ".join(str(t) for t in single) or "(none labeled yet)"))
            continue
        any_double = True
        print("kappa: %s — %d double-labeled item(s); labelers: %s"
              % (question, len(double_tasks), ", ".join(labelers)))
        for left, right in itertools.combinations(labelers, 2):
            pairs = [(labels[left], labels[right])
                     for tid in double_tasks
                     for labels in (tasks[tid],)
                     if left in labels and right in labels]
            kappa, po, pe, n = cohens_kappa(pairs)
            print("kappa:   %s vs %s — n=%d kappa=%s po=%s pe=%s — %s"
                  % (left, right, n,
                     "n/a" if kappa is None else "%.4f" % kappa,
                     "n/a" if po is None else "%.4f" % po,
                     "n/a" if pe is None else "%.4f" % pe,
                     kappa_interpretation(kappa)))
    if not any_double:
        print("kappa: no question has a double-labeled subset yet — the course "
              "anchor is ~20 tasks double-labeled (kappa >0.6 acceptable, >0.8 strong).")
    return 0


# -------------------------------------------------------------- findings ---

def cmd_findings(args):
    """Per-reviewer FP rate: the reviewer-role alignment tranche (precision
    side). The recall side — defects reviewers MISSED — is not labelable
    from records and needs N-1 replay (G3/G11); stated, never faked."""
    records = read_records(args.export)
    per_reviewer = {}
    total_findings = 0
    for record in records:
        for finding in record.get("findings") or []:
            if not isinstance(finding, dict):
                continue
            payload = (finding.get("finding")
                       if isinstance(finding.get("finding"), dict) else finding)
            reviewer = str(payload.get("reviewer") or "unknown")
            reclassified_by = finding.get("reclassified_by")
            is_fp = payload.get("class") == "false_positive"
            entry = per_reviewer.setdefault(reviewer, {
                "total": 0, "human_fp": 0, "self_filed_fp": 0})
            entry["total"] += 1
            total_findings += 1
            if reclassified_by and is_fp:
                entry["human_fp"] += 1
            elif is_fp:
                entry["self_filed_fp"] += 1
    print("findings: %s — %d task(s), %d finding(s)" % (args.export, len(records), total_findings))
    if not per_reviewer:
        print("findings: no findings in the export — nothing to report.")
        return 0
    for reviewer in sorted(per_reviewer):
        entry = per_reviewer[reviewer]
        rate = (entry["human_fp"] / entry["total"]) if entry["total"] else None
        print("findings: reviewer %-16s findings=%d human-FP=%d "
              "fp-rate=%s self-filed-FP(excluded)=%d no-human-judgment=%d"
              % (reviewer, entry["total"], entry["human_fp"],
                 "n/a" if rate is None else "%.4f" % rate,
                 entry["self_filed_fp"],
                 entry["total"] - entry["human_fp"]))
    print("findings: fp-rate = human-confirmed FPs / all findings by the "
          "reviewer — a LOWER BOUND (unlabeled findings are not confirmed "
          "valid). Recall side (missed defects) needs N-1 replay, G3/G11.")
    return 0


# ------------------------------------------------------------------ pack ---

def _excerpt(text, limit):
    text = str(text or "").replace("\r", "")
    if len(text) <= limit:
        return text
    return text[:limit] + " …[truncated]"


def _worksheet_task(record, labels_by_task):
    """One worksheet section: every evidence field a human needs to label
    the task's three failure modes from the record alone."""
    task_id = record.get("task_id")
    out = []
    out.append("## Task %s — %s — %s — %s — split: %s" % (
        task_id, record.get("state"), record.get("repo"),
        record.get("tier") or "?", split_for(task_id)))
    out.append("")
    out.append("**Prompt**")
    out.append("")
    out.append("> %s" % _excerpt(record.get("prompt"), 1000).replace("\n", "\n> "))
    out.append("")
    plan_versions = record.get("plan_versions") or []
    out.append("**Plan versions** (%d)" % len(plan_versions))
    out.append("")
    if not plan_versions:
        out.append("- (none recorded)")
    for version in plan_versions:
        if not isinstance(version, dict):
            continue
        out.append("- v%s (hash %s…, tier %s):" % (
            version.get("id"), str(version.get("hash") or "")[:12],
            version.get("tier") or "?"))
        out.append("  > %s" % _excerpt(version.get("body"), 800).replace("\n", "\n  > "))
    out.append("")
    runs = record.get("runs") or []
    out.append("**Runs** (%d)" % len(runs))
    out.append("")
    if runs:
        out.append("| attempt | role | status | started | finished | tokens | trace |")
        out.append("|---|---|---|---|---|---|---|")
        for run in runs:
            if not isinstance(run, dict):
                continue
            trace = run.get("trace_path") or "(none)"
            out.append("| %s | %s | %s | %s | %s | %s | %s |" % (
                run.get("attempt"), run.get("role"), run.get("status"),
                run.get("started_at") or "?", run.get("finished_at") or "?",
                run.get("tokens") if run.get("tokens") is not None else "—",
                tsv_cell(trace)))
    else:
        out.append("- (none)")
    out.append("")
    out.append("> `trace_path` references the run's trace file; trace bodies "
               "do NOT ship in exports — the pack shows the reference only "
               "(scoped trace evidence is G8's work).")
    out.append("")
    findings = record.get("findings") or []
    out.append("**Findings** (%d)" % len(findings))
    out.append("")
    if not findings:
        out.append("- (none)")
    for finding in findings:
        if not isinstance(finding, dict):
            continue
        payload = (finding.get("finding")
                   if isinstance(finding.get("finding"), dict) else finding)
        out.append("- #%s %s@%s %s:%s — severity=%s class=%s reclassified_by=%s" % (
            finding.get("id"), payload.get("reviewer"),
            str(finding.get("head_sha") or payload.get("head_sha") or "")[:12],
            payload.get("file"), payload.get("line"),
            payload.get("severity"), payload.get("class"),
            finding.get("reclassified_by") or "—"))
        rationale = _excerpt(payload.get("rationale"), 240)
        if rationale:
            out.append("  > %s" % rationale.replace("\n", "\n  > "))
    out.append("")
    verdicts = record.get("verdicts") or []
    out.append("**Verdicts** (%d): %s" % (
        len(verdicts),
        "; ".join("%s %s (%s…)" % (
            v.get("reviewer"), "approved" if v.get("approved") else "rejected",
            str(v.get("head_sha") or "")[:12])
            for v in verdicts if isinstance(v, dict)) or "—"))
    out.append("")
    escalations = record.get("escalations") or []
    out.append("**Escalations** (%d)" % len(escalations))
    out.append("")
    if not escalations:
        out.append("- (none)")
    for escalation in escalations:
        if isinstance(escalation, dict):
            out.append("- %s: %s" % (
                escalation.get("reason"),
                _excerpt(escalation.get("summary"), 300).replace("\n", "\n  ")))
    out.append("")
    regressions = record.get("outcome_regressions") or []
    out.append("**Outcome regressions** (%d)" % len(regressions))
    out.append("")
    if not regressions:
        out.append("- (none)")
    for regression in regressions:
        if isinstance(regression, dict):
            out.append("- observed %s: %s" % (
                regression.get("observed_sha"),
                _excerpt(regression.get("summary"), 300)))
    out.append("")
    on_file = labels_by_task.get(task_id) or {}
    if on_file:
        out.append("**Labels on file**: " + "; ".join(
            "%s=%s [%s]" % (question, on_file[question]["label"], on_file[question]["labeler"])
            for question in sorted(on_file)))
    else:
        out.append("**Labels on file**: (none)")
    out.append("**Label here** (or in the inbox TSV): quality=___  plan_accuracy=___  regression_risk=___")
    out.append("")
    return out


def cmd_pack(args):
    """Write the labeling worksheet + inbox TSV for an export; print progress
    against the target. Generated files are artifacts (gitignored)."""
    records = read_records(args.export)
    records = [r for r in records if isinstance(r, dict) and r.get("task_id") is not None]
    records.sort(key=lambda r: int(r.get("task_id") or 0))
    export_sha12 = sha256_file(args.export)[:12]
    os.makedirs(PACKETS_DIR, exist_ok=True)
    worksheet_path = os.path.join(PACKETS_DIR, "pack-%s.md" % export_sha12)
    inbox_path = os.path.join(PACKETS_DIR, "inbox-%s.tsv" % export_sha12)

    # Labels currently on file for these tasks (effective), for context.
    labels_by_task = {}
    for (task_id, question), row in effective_labels(read_jsonl_rows(LABELS_PATH)).items():
        labels_by_task.setdefault(task_id, {})[question] = row

    lines = [
        "# Alignment labeling pack — %s" % os.path.basename(args.export),
        "",
        "Export sha256: %s… (first 12) — regenerate with the SAME export to "
        "keep the pack/inbox pair stable." % export_sha12,
        "Rubric: %s (eval/alignment/RUBRIC.md). Split salt: %s (70/30 dev/test, "
        "deterministic by task_id)." % (RUBRIC_VERSION, SPLIT_SALT),
        "Tasks in export: %d — target: %d. Label every task×question you can "
        "from the record; when unsure, leave the inbox cell blank (blank = "
        "skip, never a guess)." % (len(records), args.target),
        "Trace bodies do not ship in exports: judge the record, and open a "
        "trace via `trace_path` only if you have store access.",
        "",
    ]
    for record in records:
        lines.extend(_worksheet_task(record, labels_by_task))

    with open(worksheet_path, "w", encoding="utf-8") as fh:
        fh.write("\n".join(lines) + "\n")

    with open(inbox_path, "w", encoding="utf-8", newline="") as fh:
        writer = csv.writer(fh, delimiter="\t", lineterminator="\n")
        writer.writerow(["task_id", "question", "label"])
        for record in records:
            task_id = record.get("task_id")
            for question in QUESTION_NAMES:
                writer.writerow([task_id, question, ""])

    # Progress against target — honest, never fabricated.
    effective = effective_labels(read_jsonl_rows(LABELS_PATH))
    export_task_ids = {int(r["task_id"]) for r in records}
    per_question = {q: 0 for q in QUESTION_NAMES}
    for (task_id, question) in effective:
        if task_id in export_task_ids and question in per_question:
            per_question[question] += 1
    labeled_items = sum(per_question.values())
    slots = len(records) * len(QUESTION_NAMES)
    print("pack: %s — %d task(s); export sha256 %s…" % (args.export, len(records), export_sha12))
    print("pack: target %d task(s): %d/%d (%.0f%%) in this export — operator "
          "refresh grows the corpus (`make cli ARGS='export laya --out …'`), "
          "then re-run seed + pack" % (args.target, len(records), args.target,
                                       100.0 * len(records) / max(args.target, 1)))
    print("pack: labels on file for these tasks: %d item(s) — quality %d, "
          "plan_accuracy %d, regression_risk %d; missing %d of %d slots"
          % (labeled_items, per_question["quality"], per_question["plan_accuracy"],
             per_question["regression_risk"], slots - labeled_items, slots))
    print("pack: worksheet -> %s" % worksheet_path)
    print("pack: inbox -> %s (label column blank; fill PASS/FAIL, blank = skip)"
          % inbox_path)
    return 0


# ---------------------------------------------------------------- report ---

def parse_binary_answer(answer):
    """systemone answer -> 'PASS'/'FAIL' or None.

    Primary contract: a choice over the binary criteria. Documented
    fallback (plan assumption 4 — the single implementation risk, detected
    on the first live run): if the endpoint rejects a two-criteria choice
    and answers noul instead, PASS = noul >= 0.5."""
    if not isinstance(answer, dict):
        return None
    choice = answer.get("choice")
    if choice in ("PASS", "FAIL"):
        return choice
    noul = answer.get("noul")
    if isinstance(noul, (int, float)) and not isinstance(noul, bool):
        return "PASS" if noul >= 0.5 else "FAIL"
    return None


def evaluate_alignment_record(base_url, model, api_key, digest):
    """ONE /systemone call per task: the three binary questions under the
    UNCHANGED judge framing (RUBRIC_INSTRUCTIONS imported, not modified)."""
    payload = {
        "model": model,
        "state": {
            "message": json.dumps(digest, ensure_ascii=False, indent=1),
            "recent_context": [],
            "server_instructions": RUBRIC_INSTRUCTIONS,
        },
        "questions": BINARY_QUESTIONS,
    }
    url = base_url.rstrip("/") + "/systemone"
    reply_json, raw_text = http_post_json(url, payload, EVALUATE_TIMEOUT, api_key)
    if not isinstance(reply_json, dict) or not isinstance(reply_json.get("answers"), dict):
        raise ValueError("malformed systemone reply: %s" % raw_text[:200])
    answers = reply_json["answers"]
    return {name: parse_binary_answer(answers.get(name)) for name in QUESTION_NAMES}


def confusion_matrix(pairs):
    """pairs: [(label, pred)] with both in PASS/FAIL. Positive class = FAIL
    (the failure mode is what detection means here)."""
    tp = fp = tn = fn = 0
    for label, pred in pairs:
        if label == "FAIL":
            if pred == "FAIL":
                tp += 1
            else:
                fn += 1
        else:  # PASS
            if pred == "FAIL":
                fp += 1
            else:
                tn += 1
    return tp, fp, tn, fn


def metrics_from_counts(tp, fp, tn, fn):
    """Binary metrics; undefined rates are None (printed `n/a`, never 0/0).
    Positive class = FAIL: TPR = recall = P(pred FAIL | label FAIL);
    TNR = P(pred PASS | label PASS); precision = P(label FAIL | pred FAIL)."""
    tpr = tp / (tp + fn) if (tp + fn) else None
    tnr = tn / (tn + fp) if (tn + fp) else None
    precision = tp / (tp + fp) if (tp + fp) else None
    recall = tpr
    f1 = None
    if precision is not None and recall is not None and (precision + recall) > 0:
        f1 = 2.0 * precision * recall / (precision + recall)
    return {
        "n": tp + fp + tn + fn,
        "tp": tp, "fp": fp, "tn": tn, "fn": fn,
        "tpr": tpr, "tnr": tnr, "precision": precision,
        "recall": recall, "f1": f1,
    }


def wilson95(successes, n):
    """Wilson score interval, 95% (z = 1.96), stdlib only. None when n = 0.
    Keeps small-n numbers honest where a normal-approximation interval on
    p-hat would go negative or overstate."""
    if n <= 0:
        return None
    p = successes / n
    z2 = Z95 * Z95
    denom = 1.0 + z2 / n
    center = (p + z2 / (2.0 * n)) / denom
    margin = (Z95 / denom) * math.sqrt(p * (1.0 - p) / n + z2 / (4.0 * n * n))
    return (max(0.0, center - margin), min(1.0, center + margin))


def _rate(value):
    return "n/a" if value is None else "%.4f" % value


def _ci(ci):
    return "n/a" if ci is None else "[%.4f,%.4f]" % ci


def cmd_report(args):
    """The deliverable metric script: judge TPR/TNR/precision/recall per
    question against human+machine labels on the held-out split.

    NEVER writes labels.jsonl — judge output rides the metrics TSVs only
    (the no-self-labeling boundary is also structural: nothing here calls
    the judge for anything but metrics)."""
    rows = read_jsonl_rows(LABELS_PATH)
    effective = effective_labels(rows)
    records = read_records(args.export)
    by_task = {}
    for record in records:
        try:
            by_task[int(record.get("task_id"))] = record
        except (TypeError, ValueError):
            continue

    wanted = ("dev", "test") if args.split == "all" else (args.split,)
    items = []
    stale = 0
    for (task_id, question), row in sorted(effective.items()):
        if question not in QUESTION_NAMES:
            continue
        if task_id not in by_task:
            stale += 1
            continue
        task_split = split_for(task_id)
        if task_split not in wanted:
            continue
        if args.human_only and row.get("label_kind") != "human":
            continue
        items.append({
            "task_id": task_id,
            "question": question,
            "split": task_split,
            "label": row.get("label"),
            "labeler": row.get("labeler"),
            "kind": row.get("label_kind", "?"),
        })
    if stale:
        print("report: warning: %d labeled item(s) reference task(s) absent "
              "from the export (stale) — skipped" % stale, file=sys.stderr)
    malformed = [item for item in items if item["label"] not in ("PASS", "FAIL")]
    if malformed:
        print("report: warning: %d labeled item(s) carry a label outside "
              "PASS/FAIL (hand-edited label file?) — excluded from metrics"
              % len(malformed), file=sys.stderr)
    items = [item for item in items if item["label"] in ("PASS", "FAIL")]
    if not items:
        print("report: no labeled item(s) in split(s) %s — nothing to judge. "
              "Backlog: fill the pack inbox (eval/alignment/packets/), then "
              "`ingest`; machine seeds come from `seed`." % ",".join(wanted))
        return 0

    # Pre-flight reachability gate — fail-soft ladder identical to
    # judge_openjev.py: exit 2 BEFORE any /systemone request.
    model = os.environ.get("OPENJEV_MODEL", DEFAULT_MODEL)
    api_key = resolve_api_key()
    try:
        listing = http_get_json(args.base_url.rstrip("/") + "/models",
                                MODELS_TIMEOUT, api_key)
        served = [m.get("id") for m in listing.get("data", []) if isinstance(m, dict)]
        if model not in served:
            raise ValueError("model %r is not served (available: %s)"
                             % (model, ", ".join(sorted(i for i in served if i)) or "?"))
        print("report: decision model %s up at %s" % (model, args.base_url),
              file=sys.stderr)
    except (urllib.error.URLError, OSError, ValueError) as err:
        print("error: OpenJev endpoint unreachable at %s/models: %s\n"
              "       check the omlx server (192.168.0.126:8088) and "
              "OPENJEV_API_KEY, or pass --base-url" % (args.base_url, err),
              file=sys.stderr)
        return 2

    # ONE call per labeled task, three binary questions each.
    predictions = {}
    failed_tasks = 0
    for task_id in sorted({item["task_id"] for item in items}):
        try:
            predictions[task_id] = evaluate_alignment_record(
                args.base_url, model, api_key, build_digest(by_task[task_id]))
        except (urllib.error.URLError, OSError, ValueError) as err:
            print("report: warning: task %s: /systemone failed (%s) — excluded "
                  "from metrics" % (task_id, err), file=sys.stderr)
            predictions[task_id] = {name: None for name in QUESTION_NAMES}
            failed_tasks += 1

    # Header pins (G6-style): model id, questions+instructions sha256,
    # labels file sha256, rubric version.
    labels_sha = sha256_file(LABELS_PATH) if os.path.exists(LABELS_PATH) else "absent"
    questions_sha = sha256_text(json.dumps(BINARY_QUESTIONS, sort_keys=True,
                                           ensure_ascii=False))
    instructions_sha = sha256_text(RUBRIC_INSTRUCTIONS)
    print("alignment report — model=%s rubric=%s split=%s%s"
          % (model, RUBRIC_VERSION, args.split,
             " human-only" if args.human_only else ""))
    print("  questions_sha256=%s" % questions_sha)
    print("  instructions_sha256=%s" % instructions_sha)
    print("  labels_sha256=%s" % labels_sha)
    print("  %s" % CIRCULARITY_CAVEAT)
    if failed_tasks:
        print("  %d task(s) failed /systemone and are excluded from every metric"
              % failed_tasks)

    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    report_path = os.path.join(ALIGN_DIR, "alignment-report-%s.tsv" % stamp)
    summary_path = os.path.join(ALIGN_DIR, "alignment-summary-%s.tsv" % stamp)
    os.makedirs(ALIGN_DIR, exist_ok=True)

    # Per-task TSV.
    report_columns = ["task_id", "split", "state", "repo"]
    for question in QUESTION_NAMES:
        report_columns += ["%s_label" % question, "%s_pred" % question,
                           "%s_provenance" % question]
    report_rows = ["\t".join(report_columns)]
    for task_id in sorted({item["task_id"] for item in items}):
        record = by_task[task_id]
        row = {
            "task_id": task_id,
            "split": split_for(task_id),
            "state": record.get("state", ""),
            "repo": record.get("repo", ""),
        }
        for question in QUESTION_NAMES:
            labeled = next((item for item in items
                            if item["task_id"] == task_id and item["question"] == question),
                           None)
            pred = predictions.get(task_id, {}).get(question)
            row["%s_label" % question] = labeled["label"] if labeled else ""
            row["%s_pred" % question] = pred or ""
            row["%s_provenance" % question] = labeled["kind"] if labeled else ""
        report_rows.append("\t".join(tsv_cell(row[c]) for c in report_columns))
    with open(report_path, "w", encoding="utf-8") as fh:
        fh.write("\n".join(report_rows) + "\n")

    # Per-question summary TSV + stdout metrics.
    summary_columns = [
        "split", "question", "n", "tp", "fp", "tn", "fn",
        "tpr", "tpr_wilson_lo", "tpr_wilson_hi",
        "tnr", "tnr_wilson_lo", "tnr_wilson_hi",
        "precision", "precision_wilson_lo", "precision_wilson_hi",
        "recall", "f1", "human_labels", "machine_labels",
    ]
    summary_rows = ["\t".join(summary_columns)]
    for split_name in wanted:
        for question in QUESTION_NAMES:
            question_items = [item for item in items
                              if item["split"] == split_name
                              and item["question"] == question]
            pairs = []
            excluded = 0
            for item in question_items:
                pred = predictions.get(item["task_id"], {}).get(question)
                if pred is None:
                    excluded += 1
                    continue
                pairs.append((item["label"], pred))
            tp, fp, tn, fn = confusion_matrix(pairs)
            metrics = metrics_from_counts(tp, fp, tn, fn)
            human_count = sum(1 for item in question_items
                              if item["kind"] == "human")
            machine_count = sum(1 for item in question_items
                                if item["kind"] == "machine")
            tpr_ci = wilson95(tp, tp + fn) if (tp + fn) else None
            tnr_ci = wilson95(tn, tn + fp) if (tn + fp) else None
            precision_ci = wilson95(tp, tp + fp) if (tp + fp) else None
            summary_rows.append("\t".join(tsv_cell(value) for value in [
                split_name, question, metrics["n"], tp, fp, tn, fn,
                _rate(metrics["tpr"]),
                _ci(tpr_ci[0]) if tpr_ci else "n/a",
                _ci(tpr_ci[1]) if tpr_ci else "n/a",
                _rate(metrics["tnr"]),
                _ci(tnr_ci[0]) if tnr_ci else "n/a",
                _ci(tnr_ci[1]) if tnr_ci else "n/a",
                _rate(metrics["precision"]),
                _ci(precision_ci[0]) if precision_ci else "n/a",
                _ci(precision_ci[1]) if precision_ci else "n/a",
                _rate(metrics["recall"]), _rate(metrics["f1"]),
                human_count, machine_count,
            ]))
            if not question_items:
                print("report: [%s] %s — no labeled item(s) in this split"
                      % (split_name, question))
                continue
            print("report: [%s] %s — n=%d (human %d, machine %d)%s  "
                  "TP=%d FP=%d TN=%d FN=%d"
                  % (split_name, question, metrics["n"], human_count,
                     machine_count,
                     "" if not excluded else " (%d excluded: judge answer unusable)" % excluded,
                     tp, fp, tn, fn))
            print("report: [%s] %s   TPR=%s %s  TNR=%s %s  precision=%s %s  "
                  "recall=%s  F1=%s"
                  % (split_name, question,
                     _rate(metrics["tpr"]), _ci(tpr_ci),
                     _rate(metrics["tnr"]), _ci(tnr_ci),
                     _rate(metrics["precision"]), _ci(precision_ci),
                     _rate(metrics["recall"]), _rate(metrics["f1"])))
            if metrics["n"] < SMALL_N:
                print("report: WARNING [%s] %s — n=%d < %d: small-sample "
                      "statistics, Wilson intervals wide; the machinery is "
                      "what ships, numbers stabilize at the 100-task target"
                      % (split_name, question, metrics["n"], SMALL_N))
    with open(summary_path, "w", encoding="utf-8") as fh:
        fh.write("\n".join(summary_rows) + "\n")

    print("report: per-task -> %s" % report_path)
    print("report: per-question summary -> %s" % summary_path)
    print("report: NOTE recall ≡ TPR for a binary readout (same 2x2 cell); "
          "both columns ride the summary for the course's both-rates report.")
    return 0


# ------------------------------------------------------------------ main ---

SUBCOMMANDS = ("pack", "ingest", "seed", "kappa", "findings", "report")


def normalize_argv(argv):
    """Accept both the subcommand-first shape (`seed <export>`) and the
    export-first shape `make alignment ARGS='<export> <subcommand>'`
    documents: swap the leading pair when the first word is not a
    subcommand but the second is."""
    argv = list(argv)
    if (len(argv) > 1 and argv[0] not in SUBCOMMANDS
            and argv[1] in SUBCOMMANDS):
        return [argv[1], argv[0]] + argv[2:]
    return argv


def build_parser():
    ap = argparse.ArgumentParser(
        prog="judge_alignment.py",
        description="Human-alignment labeling pack + judge TPR/TNR report "
                    "for the OpenJev decision model (gap G2).")
    sub = ap.add_subparsers(dest="command", required=True)

    p = sub.add_parser("pack", help="labeling worksheet + inbox TSV for an export")
    p.add_argument("export", help="path to a `factory export laya` .jsonl file")
    p.add_argument("--target", type=int, default=DEFAULT_TARGET,
                   help="corpus target in tasks (default %(default)s)")

    p = sub.add_parser("ingest", help="append human labels from an inbox TSV")
    p.add_argument("inbox", help="pack's inbox TSV (task_id, question, label)")
    p.add_argument("--labeler", required=True,
                   help="the human labeler's name (no silent identity)")
    p.add_argument("--force", action="store_true",
                   help="allow re-labeling a (task, question, labeler) already on file")

    p = sub.add_parser("seed", help="regenerate machine labels from an export")
    p.add_argument("export", help="path to a `factory export laya` .jsonl file")

    sub.add_parser("kappa", help="Cohen's kappa on the double-labeled subset")

    p = sub.add_parser("findings", help="per-reviewer FP rate (precision tranche)")
    p.add_argument("export", help="path to a `factory export laya` .jsonl file")

    p = sub.add_parser("report", help="judge TPR/TNR/precision/recall per question")
    p.add_argument("export", help="path to a `factory export laya` .jsonl file")
    p.add_argument("--split", choices=["dev", "test", "all"], default="test",
                   help="which split to score (default %(default)s; `all` prints "
                        "a per-split breakdown)")
    p.add_argument("--human-only", action="store_true",
                   help="score only items whose effective label is human "
                        "(machine seeds excluded)")
    p.add_argument("--base-url", default=os.environ.get("OPENJEV_BASE_URL") or DEFAULT_BASE_URL,
                   help="omlx /v1 base URL (default %(default)s)")
    return ap


def main(argv=None):
    if sys.version_info < (3, 11):
        print("error: judge_alignment.py needs python >= 3.11 "
              "(tomllib, fromisoformat with Z/nanoseconds)", file=sys.stderr)
        return 2
    parser = build_parser()
    args = parser.parse_args(normalize_argv(argv if argv is not None else sys.argv[1:]))
    handlers = {
        "pack": cmd_pack,
        "ingest": cmd_ingest,
        "seed": cmd_seed,
        "kappa": cmd_kappa,
        "findings": cmd_findings,
        "report": cmd_report,
    }
    return handlers[args.command](args)


if __name__ == "__main__":
    sys.exit(main())