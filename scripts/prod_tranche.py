#!/usr/bin/env python3
"""G9: sampled production-traffic judging tranche — the judge on a schedule
over a fraction of the live laya corpus.

The weekly `factory-eval` compose loop runs the drift scan (run_eval.py)
and then this tranche: `factory export laya` the live corpus, sample a
fraction of the exported tasks (k = max(1, ceil(fraction * N)), seeded by
day + fraction so same-day re-runs reproduce the sample), run the FIXED
judge (scripts/judge_openjev.py) over the sample AS A SUBPROCESS — the
judge is run, never reimplemented, so manual and scheduled judging share
one code path — and write:

  eval/prod-report-<stamp>.tsv    the judge's per-task rows for this tranche
  eval/prod-tranche-summary.tsv   append-only, one row per tranche:
      stamp fraction population sampled scored good borderline bad
      quality_mean plan_accuracy_mean regression_risk_mean report

The summary is the diff-over-time surface (one awk gives the failure-mode
trend); the dated report diffs with the same tooling as judge reports.
Course anchor M6: sample 1-10% of traffic for judges, humans read flagged
+ random. Default fraction 0.05 — the midpoint of the course's band;
values outside [0.01, 0.10] warn on stderr but are respected
(configurable means configurable); <=0 or >1 is a preflight error
(exit 2).

Population = every task in the export (no state filter, no time window):
the judge grades any state (the report's state column lets operators
slice), and the corpus is monotonic, so older tasks re-enter samples over
time — that doubles as run-to-run stability data.

Fail-soft ladder (same discipline as the scan): the judge is run, not
reimplemented; judge failure propagates its exit code (the loop marks
FACTORY-PROD-TRANCHE FAIL and keeps looping); empty population -> a fresh
deploy is not a failure (and the judge's reachability gate would turn an
endpoint outage into a false FAIL with nothing to judge): no judge call,
a zero summary row, a 'nothing to judge' line, exit 0. Missing/
unreadable export or invalid fraction -> exit 2 before any judge call.

Exit codes: 0 ok (including empty); 2 preflight (export missing/
unreadable, invalid fraction) or the judge's code propagated; 1 unexpected
(summary write, judge-success-but-unreadable-report).

Host rule: nothing installs/runs on the host; run via `make
prod-tranche` (one-shot container, host network) or the compose
`factory-eval` loop. The bearer key rides OPENJEV_API_KEY (compose
interpolates it from the host .env); --base-url is forwarded to the judge
ONLY when given, otherwise the judge reads the env itself.
"""

import argparse
import csv
import decimal
import json
import math
import os
import random
import subprocess
import sys
from datetime import datetime, timezone

from judge_openjev import read_records

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
JUDGE_PATH = os.path.join(os.path.dirname(os.path.abspath(__file__)),
                          "judge_openjev.py")

DEFAULT_FRACTION = 0.05
# Course M6 guidance band: sample 1-10% of traffic. Outside it is a
# warning, never a clamp (configurable means configurable).
BAND = (0.01, 0.10)

SUMMARY_COLUMNS = [
    "stamp", "fraction", "population", "sampled", "scored",
    "good", "borderline", "bad",
    "quality_mean", "plan_accuracy_mean", "regression_risk_mean",
    "report",
]
SCORE_COLUMNS = ("quality", "plan_accuracy", "regression_risk")
VERDICTS = ("good", "borderline", "bad")


def _task_sort_key(record):
    """Sort key for the sample population.

    The export's task_id is the store's integer row id: sort NUMERICALLY
    (1, 2, 10), not lexicographically (1, 10, 2). Anything else (a
    hand-written dataset) falls back to its string form, after the ints.
    """
    task_id = record.get("task_id", "")
    if isinstance(task_id, int) and not isinstance(task_id, bool):
        return (0, task_id, "")
    return (1, 0, str(task_id))


def sample_size(n, fraction):
    """k = max(1, ceil(fraction * N)); 0 for an empty population.

    Decimal(str(fraction)) keeps the ceil exact: binary floats round
    0.07 * 100 up to 7.000000000000001 and would sample 8 of 100.
    """
    if n <= 0:
        return 0
    exact = decimal.Decimal(str(fraction)) * n
    return max(1, math.ceil(exact))


def band_warning(fraction):
    """True when the fraction is outside the course's 1-10% guidance band."""
    lo, hi = BAND
    return not (lo <= fraction <= hi)


def parse_fraction(raw):
    """--fraction / FACTORY_EVAL_SAMPLE_FRACTION -> (fraction, error).

    error None -> valid; the caller prints the error and exits 2
    (unparsable, or <=0 / >1). Out-of-band values are NOT rejected here:
    band_warning covers them, respected with a stderr note.
    """
    try:
        fraction = float(raw)
    except (TypeError, ValueError):
        return None, "fraction must be a number (got %r)" % (raw,)
    if not (0.0 < fraction <= 1.0):
        return None, ("fraction must be in (0, 1] (got %r) — a tranche "
                      "samples a fraction of the export, not none/all-plus-more"
                      % (raw,))
    return fraction, None


def select_sample(records, k, stamp, fraction):
    """Seeded sample of the export, sorted by task_id.

    Seed = 'prod-tranche:<YYYYMMDD>:<fraction>': same-day re-runs
    reproduce the sample (audit/debug); different days differ. The
    population is sorted by task_id first, so the seed lands on a stable
    ordering regardless of export order.
    """
    ordered = sorted(records, key=_task_sort_key)
    if k <= 0:
        return []
    if k >= len(ordered):
        return ordered
    rng = random.Random("prod-tranche:%s:%s" % (stamp[:8], fraction))
    sampled = rng.sample(ordered, k)
    sampled.sort(key=_task_sort_key)
    return sampled


def sampled_path_for(export_path):
    """<export-stem>.sampled.jsonl, next to the export.

    Deliberately NOT laya-*: tranche artifacts never match the Makefile
    `judge` target's newest-eval/laya-*.jsonl glob, so bare `make judge`
    keeps its manual-dataset meaning.
    """
    directory = os.path.dirname(os.path.abspath(export_path))
    stem = os.path.basename(export_path)
    if stem.endswith(".jsonl"):
        stem = stem[: -len(".jsonl")]
    return os.path.join(directory, stem + ".sampled.jsonl")


def write_sampled(path, records):
    with open(path, "w", encoding="utf-8") as fh:
        for record in records:
            fh.write(json.dumps(record, ensure_ascii=False) + "\n")


def run_judge(dataset_path, report_path, base_url):
    """Run the FIXED judge over the sample as a SUBPROCESS.

    --report redirects the judge's dated report (output path only — the
    instrument itself is pinned by scripts/test_prod_tranche.py).
    Returns the judge's exit code (2 = endpoint down, per the judge).
    """
    cmd = [sys.executable, JUDGE_PATH, dataset_path, "--report", report_path]
    if base_url:
        # forwarded ONLY when given: otherwise the judge reads the env
        # itself (keeps offline tests deterministic).
        cmd += ["--base-url", base_url]
    return subprocess.call(cmd)


def summarize_report(report_path):
    """Judge TSV -> verdict counts + score means (the summary row).

    scored = rows whose verdict is good/borderline/bad; each mean is
    over the non-blank score cells of that column, '%.4g', blank when
    none. Malformed (short) rows are skipped — the same fail-soft ladder
    as the judge.
    """
    summary = {
        "scored": 0, "good": 0, "borderline": 0, "bad": 0,
        "quality_mean": "", "plan_accuracy_mean": "", "regression_risk_mean": "",
    }
    cells = {col: [] for col in SCORE_COLUMNS}
    with open(report_path, "r", encoding="utf-8", newline="") as fh:
        rows = [row for row in csv.reader(fh, delimiter="\t") if row]
    if not rows:
        return summary
    header = rows[0]
    index = {name: i for i, name in enumerate(header)}
    for row in rows[1:]:
        if len(row) < len(header):
            continue
        verdict = row[index["verdict"]].strip()
        if verdict in VERDICTS:
            summary["scored"] += 1
            summary[verdict] += 1
        for col in SCORE_COLUMNS:
            cell = row[index[col]].strip()
            if cell:
                try:
                    cells[col].append(float(cell))
                except ValueError:
                    pass
    for col in SCORE_COLUMNS:
        values = cells[col]
        if values:
            summary[col + "_mean"] = "%.4g" % (sum(values) / len(values))
    return summary


def append_summary_row(summary_path, values):
    """Append one row; header on creation. OSError propagates (exit 1)."""
    create = not os.path.exists(summary_path)
    with open(summary_path, "a", encoding="utf-8") as fh:
        if create:
            fh.write("\t".join(SUMMARY_COLUMNS) + "\n")
        fh.write("\t".join(str(v) for v in values) + "\n")


def main(argv=None):
    ap = argparse.ArgumentParser(
        description="Sampled production-traffic judging tranche (gap G9): "
                    "export -> seeded sample -> FIXED judge -> dated report "
                    "+ append-only summary row.")
    ap.add_argument("--export", required=True,
                    help="path to a `factory export laya` .jsonl file")
    ap.add_argument("--stamp", default=None,
                    help="UTC stamp for the report name + sample seed "
                         "(default: now, %%Y%%m%%dT%%H%%M%%SZ)")
    ap.add_argument("--fraction", default=None,
                    help="sample fraction (default: env "
                         "FACTORY_EVAL_SAMPLE_FRACTION else %.2f); "
                         "out-of-band [0.01,0.10] warns but is respected"
                         % DEFAULT_FRACTION)
    ap.add_argument("--report", default=None,
                    help="judge report path (default "
                         "<repo>/eval/prod-report-<stamp>.tsv)")
    ap.add_argument("--summary", default=None,
                    help="append-only summary path (default "
                         "<repo>/eval/prod-tranche-summary.tsv)")
    ap.add_argument("--base-url", default=None,
                    help="forwarded to the judge ONLY when given (otherwise "
                         "the judge reads OPENJEV_BASE_URL itself)")
    args = ap.parse_args(argv)

    stamp = args.stamp or datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")

    raw_fraction = args.fraction
    if raw_fraction is None:
        raw_fraction = (os.environ.get("FACTORY_EVAL_SAMPLE_FRACTION")
                        or str(DEFAULT_FRACTION))
    fraction, error = parse_fraction(raw_fraction)
    if error:
        print("error: %s" % error, file=sys.stderr)
        return 2
    if band_warning(fraction):
        print("warning: fraction %g is outside the course's 1-10%% guidance "
              "band — respected, but check that is what you meant"
              % fraction, file=sys.stderr)

    report_path = args.report or os.path.join(
        REPO_ROOT, "eval", "prod-report-%s.tsv" % stamp)
    summary_path = args.summary or os.path.join(
        REPO_ROOT, "eval", "prod-tranche-summary.tsv")

    # Preflight: the export must exist and parse before anything else.
    if not os.path.isfile(args.export):
        print("error: export not found: %s" % args.export, file=sys.stderr)
        return 2
    try:
        records = read_records(args.export)
    except OSError as err:
        print("error: cannot read export %s: %s" % (args.export, err),
              file=sys.stderr)
        return 2

    population = len(records)

    # Empty population: a fresh deploy is not a failure, and the judge's
    # reachability gate would turn an endpoint outage into a false FAIL
    # with nothing to judge. Zero summary row, exit 0, no judge call.
    if population == 0:
        print("prod-tranche: stamp=%s nothing to judge (population=0, "
              "fraction=%g)" % (stamp, fraction))
        try:
            append_summary_row(summary_path, [
                stamp, "%g" % fraction, 0, 0, 0, 0, 0, 0, "", "", "", ""])
        except OSError as err:
            print("error: cannot write summary %s: %s" % (summary_path, err),
                  file=sys.stderr)
            return 1
        return 0

    sampled = select_sample(records, sample_size(population, fraction),
                            stamp, fraction)
    sampled_file = sampled_path_for(args.export)
    write_sampled(sampled_file, sampled)

    rc = run_judge(sampled_file, report_path, args.base_url)
    if rc != 0:
        print("prod-tranche: judge exited %d — no summary row written; "
              "see the judge output above" % rc, file=sys.stderr)
        return rc

    try:
        summary = summarize_report(report_path)
    except OSError as err:
        print("error: judge exited 0 but the report is unreadable at %s: %s"
              % (report_path, err), file=sys.stderr)
        return 1

    try:
        append_summary_row(summary_path, [
            stamp, "%g" % fraction, population, len(sampled),
            summary["scored"], summary["good"], summary["borderline"],
            summary["bad"],
            summary["quality_mean"], summary["plan_accuracy_mean"],
            summary["regression_risk_mean"], report_path])
    except OSError as err:
        print("error: cannot write summary %s: %s" % (summary_path, err),
              file=sys.stderr)
        return 1

    print("prod-tranche: stamp=%s population=%d fraction=%g sampled=%d "
          "scored=%d verdicts good=%d borderline=%d bad=%d "
          "quality_mean=%s plan_accuracy_mean=%s regression_risk_mean=%s "
          "report=%s" % (
              stamp, population, fraction, len(sampled), summary["scored"],
              summary["good"], summary["borderline"], summary["bad"],
              summary["quality_mean"] or "-",
              summary["plan_accuracy_mean"] or "-",
              summary["regression_risk_mean"] or "-", report_path))
    return 0


if __name__ == "__main__":
    sys.exit(main())