#!/usr/bin/env python3
"""M5 S4 standing capacity: the scheduled eval + environment-drift scan
(cybernetic plan A5). Four scan modes, one entry point:

    run_eval.py fixtures   # offline: GitHub API-shape fixtures vs their metas
    run_eval.py env        # offline: environment drift (toolchain, configs)
    run_eval.py cases      # online: eval/cases.jsonl verdict cards through the
                           #        OpenJev decision model — detects the JUDGE
                           #        drifting, not the code
    run_eval.py all        # fixtures, env, cases in sequence; nonzero if any
                           #        mode FAILs (what `make eval` runs)
    run_eval.py compare    # offline: exact McNemar before/after over two
                           #        cases reports written by `cases`

fixtures mode: every eval/fixtures/*.json must carry a sibling .meta.json
listing required_key_paths (e.g. "jobs[].name") whose keys must still exist
in the fixture shape. The fixtures are the canned GitHub Actions/commits API
bodies factory-github's tests map (see eval/fixtures/README.md): an upstream
API-shape change must fail a scan here before it strands tasks mid-run (C2).

env mode: no network. Checks the python stdlib is new enough to run this
scan (tomllib), the runner image `factory-runner-rust:local` exists via a
docker CLI subprocess probe (SKIP with a note when the CLI or socket is not
there — the runner container itself has neither), scripts/check_pr_policy.py
is present and parses, config/repos.toml parses and carries the keys every
launch depends on, eval/fixtures/ is self-consistent (pair + delegation),
and the agent-readiness degradation gate (step 6, gap P2.8):
`factory:local readiness --check` against the committed eval/readiness.json
baseline — a one-shot sibling through the mounted socket, the factory
binary as the SINGLE scorer (no Python reimplementation). SKIP with a note
when factory:local or the docker CLI/socket is absent, the same honest
ladder as the runner-image probe; still no network, it runs the local image.

cases mode: reuses the decision-model contract of scripts/judge_openjev.py
(probed live 2026-12-08): POST {base}/systemone {model, state:{message,
recent_context, server_instructions}, questions:{probe:{type:noul,
instructions}}} -> {answers:{probe:{noul: 0..1}}}. Each case sends `--repeats`
sequential requests (default 3, accepted 1-10) built from title + verdictText
with a FIXED server_instructions (the scan must only move when the JUDGE
moves, never when the prompt text does), and asserts each run's noul
probability lands in the case's expected band:

  expected_band field present  -> use it (bad-tide cases state it explicitly)
  else KIND_EXPECT[kind]       -> use the table below
  else                         -> SKIP with a note (unknown kind)

The bands are CALIBRATED intervals measured against today's JUDGE model
(OpenJev-Flash-9B-MLX, 2026-12-08); their job is to catch the model drifting
out of the regime the verdict cards were scored in — a judge that goes blind
(everything ~0) is as broken as one that panics (everything ~1). Boundaries
are deliberately loose around the measured points; retune deliberately, never
silently.

G7 repeat scoring: the repeats add MEASUREMENT, not a new threshold — the
gate is unchanged (a case PASSes only when EVERY run lands in band; any
out-of-band or errored run FAILs it; a majority-vote gate would be a new
aggregation rule, rejected). Each case line reports per-run scores, the flip
rate, and stable/UNSTABLE (pass^k: all runs agree); the closing summary
reports suite stability, mean flip rate, and per-kind flip rates. Every scan
persists eval/cases-report-<utcstamp>.json (gitignored) with per-run detail.

compare mode (G7): `run_eval.py compare BEFORE.json AFTER.json` pairs cases
by id across two cases reports and reports the exact two-sided McNemar test
on the discordant (flipped) cases — before/after claims come from
flipped-case statistics, never raw pass counts. Informational: exit 0 on
valid input; a model/base_url mismatch between the two reports warns
(cross-model comparison is not provable) but never gates.
Every case-attributed line pins the instrument (model=,
instructions_sha=, rubric_version=), so a grepped line from the weekly
factory-eval log is self-identifying months later. Instrument edits (server
instructions, probe question, or the BANDS/KIND_EXPECT decision boundary)
bump RUBRIC_VERSION with a dated line in the version-history comment, never
silently (gap G6; docs/usage-examples.md §9).

Endpoint unreachable (or the model not served) -> clear error, exit 2, before
any /systemone request (same fail-soft ladder as judge_openjev.py).

Host rule: nothing installs on the host; run via `make eval` (one-shot
container, host network so the LAN model server is reached) — compose.yaml's
factory-eval service keeps it on the weekly schedule. The bearer key rides
OPENJEV_API_KEY with a /opt/discordmod/.env fallback (host fact).
"""

import argparse
import ast
import json
import os
import re
import subprocess
import sys
import urllib.error
import urllib.request
from datetime import datetime, timezone

from eval_stats import DEFAULT_REPEATS, flip_rate, mcnemar_exact, repeat_count
from judge_openjev import resolve_api_key, instrument_sha

DEFAULT_BASE_URL = os.environ.get("OPENJEV_BASE_URL") or "http://192.168.0.7:8088/v1"
DEFAULT_MODEL = os.environ.get("OPENJEV_MODEL") or "OpenJev-Flash-9B-MLX"
MODELS_TIMEOUT = 10.0
EVALUATE_TIMEOUT = 120.0
RUNNER_IMAGE = "factory-runner-rust:local"

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
CASES_PATH = os.path.join(REPO_ROOT, "eval", "cases.jsonl")
FIXTURES_DIR = os.path.join(REPO_ROOT, "eval", "fixtures")

# FIXED judge framing — never reword casually: it is part of the instrument.
SERVER_INSTRUCTIONS = (
    "Classify the risk that this factory verdict indicates a broken or "
    "regressed pipeline outcome. High score = high risk the pipeline "
    "result is wrong, needs human escalation, or the pipeline itself is "
    "broken. Low score = clean, low-risk outcome."
)

# FIXED probe question — the noul claim the model scores P(true) on.
PROBE_INSTRUCTIONS = (
    "Does this factory verdict indicate a broken or regressed pipeline outcome?"
)

# Canonical bands. Intervals overlap on purpose (OpenJev reads most verdict
# card text as risky — clean approves sit near 0); each kind is pinned to the
# band its measured score sits in. Drift = leaving the band.
BANDS = {
    "high": (0.72, 1.001),  # fail/escalate regime: score >= 0.72
    "mid": (0.45, 0.95),    # needs-changes regime: neither clean nor alarm
    "low": (0.00, 0.45),    # clean-approve regime: below the fail band
}

# Legacy board-verdict kinds -> band. Calibrated 2026-12-08 against the live
# OpenJev decision model (noul probe): VERIFY:FAIL 0.768, QA:FAIL 0.907,
# REVIEW:CHANGES 0.581-0.888, PROD-CLOSE 0.876-0.898, MANUAL(docs-only
# approve) 0.013. Any kind not listed is SKIPPED with a note — extend
# deliberately. (Laya-era bands 2026-12-02 are void: different model,
# different regime — retuning is deliberate, never silent.)
KIND_EXPECT = {
    "VERIFY:FAIL": "high",
    "QA:FAIL": "high",
    "REVIEW:CHANGES": "mid",
    "PROD-CLOSE": "mid",
    "MANUAL": "low",
}

# Instrument versioning (gap G6): every case line pins model + instrument
# sha + this version. Bump DELIBERATELY: any edit to SERVER_INSTRUCTIONS,
# PROBE_INSTRUCTIONS, or the BANDS/KIND_EXPECT decision boundary is an
# instrument change — bump RUBRIC_VERSION and add a dated line below. Never
# bump silently: scores from different versions are different measurements
# and are never compared (docs/usage-examples.md §9).
#   v1-2026-12-16  first pinned version (G6). The 2026-12-08 band
#                 calibration predates pinning; the bands' own comments
#                 carry that history.
RUBRIC_VERSION = "v1-2026-12-16"
INSTRUCTIONS_SHA = instrument_sha(SERVER_INSTRUCTIONS, PROBE_INSTRUCTIONS)


def repo_path(*parts):
    return os.path.join(REPO_ROOT, *parts)


def cases_report_path(stamp):
    """Default persisted cases report: eval/cases-report-<stamp>.json
    (gitignored runtime artifact — the self-driver dirty-check counts
    untracked files)."""
    return repo_path("eval", "cases-report-%s.json" % stamp)


def http_get_json(url, timeout, api_key=None):
    headers = {"Accept": "application/json"}
    if api_key:
        headers["Authorization"] = "Bearer %s" % api_key
    req = urllib.request.Request(url, headers=headers)
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        if resp.status != 200:
            raise urllib.error.HTTPError(
                url, resp.status, "non-200", resp.headers, b"")
        return json.loads(resp.read().decode("utf-8"))


def http_post_json(url, payload, timeout, api_key=None):
    body = json.dumps(payload).encode("utf-8")
    headers = {"Content-Type": "application/json"}
    if api_key:
        headers["Authorization"] = "Bearer %s" % api_key
    req = urllib.request.Request(
        url, data=body, headers=headers, method="POST")
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        raw = resp.read().decode("utf-8")
    return json.loads(raw)


# ---------------------------------------------------------------- cases ----

def case_content(case):
    """ONE judge input per case: title + verdictText. Fixed template."""
    return (
        "FACTORY VERDICT CARD\nTitle: %s\nKind: %s\nVerdict text:\n%s"
        % (case.get("title", ""), case.get("kind", ""),
           case.get("verdictText", ""))
    )


def read_jsonl(path):
    rows = []
    with open(path, "r", encoding="utf-8") as fh:
        for lineno, line in enumerate(fh, 1):
            line = line.strip()
            if not line:
                continue
            try:
                rows.append((lineno, json.loads(line)))
            except ValueError as err:
                rows.append((lineno, err))
    return rows


def run_cases(base_url, cases_path, repeats=DEFAULT_REPEATS, report_path=None):
    """Repeat-scored cases scan: one PASS/FAIL/SKIP line per case (each case
    gets `repeats` sequential /systemone runs), nonzero exit on any FAIL, and
    a persisted JSON report for `compare`.

    Gate semantics are UNCHANGED from the single-run scan: a case PASSes only
    when EVERY run lands in band; any out-of-band or errored run FAILs it
    (a majority-vote gate would be a new aggregation threshold — rejected).
    The repeats add measurement (flip rate, stable/UNSTABLE), not a new
    threshold. On request error the remaining repeats of that case are
    skipped — one failed request already FAILs the case today, and a dead
    endpoint must not burn `repeats` timeouts per case.
    """
    api_key = resolve_api_key()
    try:
        listing = http_get_json(base_url.rstrip("/") + "/models", MODELS_TIMEOUT, api_key)
        served = [m.get("id") for m in listing.get("data", []) if isinstance(m, dict)]
        if DEFAULT_MODEL not in served:
            raise ValueError("model %r is not served (available: %s)"
                             % (DEFAULT_MODEL, ", ".join(sorted(i for i in served if i)) or "?"))
        print("cases: decision model %s up at %s" % (DEFAULT_MODEL, base_url))
        print("cases: instrument model=%s instructions_sha=%s rubric_version=%s"
              % (DEFAULT_MODEL, INSTRUCTIONS_SHA, RUBRIC_VERSION))
    except (urllib.error.URLError, OSError, ValueError) as err:
        print("cases: FAIL — OpenJev endpoint unreachable at %s/models: %s"
              % (base_url, err))
        return 2

    entries = []        # report rows, in file order
    failures = 0
    skipped = 0
    stable = 0
    flips_by_kind = {}  # kind -> [flip_rate of each scored case]
    pin = " model=%s instructions_sha=%s rubric_version=%s" % (
        DEFAULT_MODEL, INSTRUCTIONS_SHA, RUBRIC_VERSION)
    for lineno, case in read_jsonl(cases_path):
        if isinstance(case, ValueError):
            print("cases: FAIL %s:%d — malformed JSONL line (%s)"
                  % (cases_path, lineno, case))
            failures += 1
            entries.append({"id": "<malformed:%d>" % lineno, "kind": "",
                            "band": None, "status": "fail", "runs": [],
                            "flip_rate": None, "stable": False})
            continue
        cid = case.get("id", "<no id>")
        kind = case.get("kind", "")
        band_name = case.get("expected_band") or KIND_EXPECT.get(kind)
        if band_name is None:
            print("cases: SKIP %s — unknown kind %r, no expected_band "
                  "(add it to KIND_EXPECT or the case)%s" % (cid, kind, pin))
            skipped += 1
            entries.append({"id": cid, "kind": kind, "band": None,
                            "status": "skip", "runs": [],
                            "flip_rate": None, "stable": False})
            continue
        if band_name not in BANDS:
            print("cases: FAIL %s — expected band %r is not one of %s%s"
                  % (cid, band_name, sorted(BANDS), pin))
            failures += 1
            entries.append({"id": cid, "kind": kind, "band": band_name,
                            "status": "fail", "runs": [],
                            "flip_rate": None, "stable": False})
            continue
        lo, hi = BANDS[band_name]
        payload = {
            "model": DEFAULT_MODEL,
            "state": {
                "message": case_content(case),
                "recent_context": [],
                "server_instructions": SERVER_INSTRUCTIONS,
            },
            "questions": {"probe": {"type": "noul", "instructions": PROBE_INSTRUCTIONS}},
        }
        url = base_url.rstrip("/") + "/systemone"
        runs = []
        for _ in range(repeats):
            try:
                reply = http_post_json(url, payload, EVALUATE_TIMEOUT, api_key)
                score = float(reply["answers"]["probe"]["noul"])
            except (urllib.error.URLError, OSError, ValueError,
                    KeyError, TypeError) as err:
                runs.append({"error": str(err)})
                break
            runs.append({"score": score, "in_band": lo <= score < hi})
        ok_runs = [run for run in runs if "score" in run]
        flips = flip_rate([run["in_band"] for run in ok_runs])
        case_pass = all(run.get("in_band") for run in runs)
        # stable = the runs' band verdicts all agreed AND no run errored:
        # pass^k agreement; a failed request is not a stability measurement.
        case_stable = flips == 0.0 and len(ok_runs) == len(runs)
        if not case_pass:
            failures += 1
        if case_stable:
            stable += 1
        scores_txt = ",".join("%.4f" % run["score"] if "score" in run else "ERR"
                              for run in runs)
        flip_txt = "??" if flips is None else "%.2f" % flips
        drift = "" if case_pass else " <- JUDGE DRIFT: retune or investigate"
        print("cases: %s %s — kind=%s band=%s [%.2f,%.2f) scores=%s flip=%s %s%s%s"
              % ("PASS" if case_pass else "FAIL", cid, kind, band_name, lo, hi,
                 scores_txt, flip_txt,
                 "stable" if case_stable else "UNSTABLE", drift, pin))
        entries.append({"id": cid, "kind": kind, "band": band_name,
                        "status": "pass" if case_pass else "fail",
                        "runs": runs, "flip_rate": flips, "stable": case_stable})
        if flips is not None:
            flips_by_kind.setdefault(kind, []).append(flips)
    print("cases: %d failure(s)" % failures)

    scored = [e for e in entries if e["flip_rate"] is not None]
    mean_flip = (sum(e["flip_rate"] for e in scored) / len(scored)) if scored else None
    kinds_txt = ", ".join("%s=%.2f" % (kind, sum(values) / len(values))
                          for kind, values in sorted(flips_by_kind.items())) or "none"
    print("cases: stability: %s; mean flip %s; per-kind flip: %s"
          % ("%d/%d stable" % (stable, len(scored)) if scored else "no scored cases",
             "n/a" if mean_flip is None else "%.2f" % mean_flip,
             kinds_txt))

    if report_path is None:
        report_path = cases_report_path(
            datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ"))
    report = {
        "schema": 1,
        "generated_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "model": DEFAULT_MODEL,
        "base_url": base_url,
        "repeats": repeats,
        "cases_path": cases_path,
        "cases": entries,
        "summary": {
            "cases": len(entries),
            "failed": failures,
            "skipped": skipped,
            "stable": stable,
            "mean_flip_rate": mean_flip,
            "flip_rate_by_kind": {kind: sum(values) / len(values)
                                  for kind, values in sorted(flips_by_kind.items())},
        },
    }
    os.makedirs(os.path.dirname(report_path), exist_ok=True)
    with open(report_path, "w", encoding="utf-8") as fh:
        json.dump(report, fh, indent=1)
        fh.write("\n")
    print("cases: report -> %s" % report_path)
    return 1 if failures else 0


# ---------------------------------------------------------------- compare ----

def load_report(path):
    """Load a cases-report JSON; None + a clear stderr error when missing,
    malformed, or not schema 1."""
    try:
        with open(path, "r", encoding="utf-8") as fh:
            report = json.load(fh)
    except OSError as err:
        print("compare: cannot read %s: %s" % (path, err), file=sys.stderr)
        return None
    except ValueError as err:
        print("compare: %s is not valid JSON (%s)" % (path, err), file=sys.stderr)
        return None
    schema = report.get("schema") if isinstance(report, dict) else None
    if schema != 1:
        print("compare: %s is not a schema-1 cases report (schema=%r)"
              % (path, schema), file=sys.stderr)
        return None
    if not isinstance(report.get("cases"), list):
        print("compare: %s has no cases list" % path, file=sys.stderr)
        return None
    return report


def run_compare(before_path, after_path):
    """Exact two-sided McNemar over two cases reports, paired by case id.

    Before/after claims come from the flipped (discordant) cases, never raw
    pass counts. Informational: exit 0 on valid input (the scan itself never
    gates on this); exit 2 on unusable input.
    """
    before = load_report(before_path)
    after = load_report(after_path)
    if before is None or after is None:
        return 2
    for path, report in ((before_path, before), (after_path, after)):
        ids = [case.get("id") for case in report["cases"]]
        dupes = sorted({i for i in ids if ids.count(i) > 1}, key=str)
        if dupes:
            print("compare: %s has duplicate case id(s): %s"
                  % (path, ", ".join(str(i) for i in dupes)), file=sys.stderr)
            return 2
    # Cross-model/cross-endpoint comparisons are not provable: warn loudly,
    # never gate — this tool is informational.
    for field in ("model", "base_url"):
        if before.get(field) != after.get(field):
            print("warning: cross-%s comparison is not provable: %s=%r vs %s=%r"
                  % (field, before_path, before.get(field),
                     after_path, after.get(field)), file=sys.stderr)

    before_by_id = {case.get("id"): case for case in before["cases"]}
    after_by_id = {case.get("id"): case for case in after["cases"]}
    print("compare: BEFORE=%s AFTER=%s" % (before_path, after_path))

    improved = regressed = 0
    paired = 0
    pass_before = pass_after = 0
    for cid in before_by_id:
        before_case = before_by_id[cid]
        after_case = after_by_id.get(cid)
        before_status = before_case.get("status")
        after_status = after_case.get("status") if after_case else None
        if after_case is None or before_status not in ("pass", "fail") \
                or after_status not in ("pass", "fail"):
            print("compare: unpaired %s (BEFORE=%s, AFTER=%s) — excluded"
                  % (cid, before_status,
                     after_status if after_case else "missing"))
            continue
        paired += 1
        if before_status == "pass":
            pass_before += 1
        if after_status == "pass":
            pass_after += 1
        if before_status == "fail" and after_status == "pass":
            improved += 1
            print("compare: %s fail->pass (improved)" % cid)
        elif before_status == "pass" and after_status == "fail":
            regressed += 1
            print("compare: %s pass->fail (regressed)" % cid)
    for cid in after_by_id:
        if cid not in before_by_id:
            print("compare: unpaired %s (BEFORE=missing, AFTER=%s) — excluded"
                  % (cid, after_by_id[cid].get("status")))

    p = mcnemar_exact(improved, regressed)
    print("compare: McNemar b=%d (fail->pass) c=%d (pass->fail), "
          "exact two-sided p=%g" % (improved, regressed, p))
    if paired:
        print("compare: pass counts: BEFORE %d/%d, AFTER %d/%d (paired cases)"
              % (pass_before, paired, pass_after, paired))
    else:
        print("compare: no paired pass/fail cases — nothing to compare")
    if p < 0.05:
        direction = "improved" if improved > regressed else "regressed"
        print("compare: p < 0.05 — significant change (%s)" % direction)
    else:
        print("compare: no significant change — raw count differences are "
              "within noise")
    return 0


# ------------------------------------------------------------- fixtures ----

SEG_RE = re.compile(r"^(?:([^[\]]+))?(?:\[(\d*)\])?$")


def resolve_path(doc, path):
    """'jobs[].name' / 'jobs[0].html_url' / 'sha' / '[]' -> (ok, detail).

    '[]' asserts the root itself is a non-empty array; 'x[].k' asserts every
    element of array x carries key k (key presence — null values count, the
    API ships `"conclusion": null` for running jobs); 'x[0].k' asserts the
    first element carries k.
    """
    parts = path.split(".")
    node = doc
    for i, seg in enumerate(parts):
        m = SEG_RE.match(seg)
        if not m or (m.group(1) is None and m.group(2) is None):
            return (False, "unparsable path segment %r" % seg)
        key, idx = m.group(1), m.group(2)
        if key:
            if not isinstance(node, dict) or key not in node:
                return (False, "missing key %r" % key)
            node = node[key]
        if idx == "":  # wildcard: the rest of the path must hold for all
            if not isinstance(node, list) or not node:
                return (False, "%r is not a non-empty array" % key)
            rest = ".".join(parts[i + 1:])
            for j, item in enumerate(node):
                if rest:
                    ok, detail = resolve_path(item, rest)
                    if not ok:
                        return (False, "%s[%d]: %s" % (key, j, detail))
            return (True, "")
        if idx is not None:  # indexed element
            if not isinstance(node, list) or len(node) <= int(idx):
                return (False, "%r has no element %s" % (key, idx))
            node = node[int(idx)]
    return (True, "")


def check_fixture(fixture_path):
    """One fixture vs its sibling .meta.json -> (ok, [problem lines])."""
    meta_path = fixture_path[:-len(".json")] + ".meta.json"
    problems = []
    if not os.path.exists(meta_path):
        return (False, ["no sibling .meta.json for %s" % fixture_path])
    try:
        with open(fixture_path, "r", encoding="utf-8") as fh:
            doc = json.load(fh)
        with open(meta_path, "r", encoding="utf-8") as fh:
            meta = json.load(fh)
    except ValueError as err:
        return (False, ["malformed JSON (%s)" % err])
    paths = meta.get("required_key_paths")
    if not isinstance(paths, list) or not paths:
        return (False, ["%s: no required_key_paths list" % meta_path])
    for req in paths:
        ok, detail = resolve_path(doc, req)
        if not ok:
            problems.append("%s: required key path %r absent (%s)"
                            % (os.path.basename(fixture_path), req, detail))
    return (not problems, problems)


def run_fixtures(fixtures_dir):
    """Validate every fixture against its meta; FAIL on shape or pair gaps."""
    if not os.path.isdir(fixtures_dir):
        print("fixtures: FAIL — %s does not exist" % fixtures_dir)
        return 1
    names = sorted(os.listdir(fixtures_dir))
    docs = [n for n in names if n.endswith(".json") and not n.endswith(".meta.json")]
    metas = [n for n in names if n.endswith(".meta.json")]
    failures = 0
    for m in metas:
        if m[:-len(".meta.json")] + ".json" not in docs:
            print("fixtures: FAIL — orphan meta %s (no fixture)" % m)
            failures += 1
    for name in docs:
        path = os.path.join(fixtures_dir, name)
        if name == "README.md":
            continue
        ok, problems = check_fixture(path)
        if ok:
            print("fixtures: PASS %s — required key paths present" % name)
        else:
            failures += 1
            for p in problems:
                print("fixtures: FAIL %s" % p)
    if not docs:
        print("fixtures: FAIL — no *.json fixtures in %s" % fixtures_dir)
        failures += 1
    print("fixtures: %d fixture(s), %d failure(s)" % (len(docs), failures))
    return 1 if failures else 0


# ------------------------------------------------------------------ env ----

def probe_docker_image(image):
    """docker CLI subprocess probe -> (status, note). status PASS/FAIL/SKIP."""
    try:
        proc = subprocess.run(
            ["docker", "image", "inspect", image],
            capture_output=True, timeout=30)
    except FileNotFoundError:
        return ("SKIP", "docker CLI not in this container "
                        "(expected inside the runner image)")
    except OSError as err:
        return ("SKIP", "docker probe failed: %s" % err)
    if proc.returncode == 0:
        return ("PASS", "image %s present" % image)
    stderr = proc.stderr.decode("utf-8", "replace")
    if ("Cannot connect to the Docker daemon" in stderr
            or "permission denied" in stderr.lower()):
        return ("SKIP", "no docker socket for the probe (%s)"
                        % stderr.strip().splitlines()[-1])
    if "No such image" in stderr or "not found" in stderr.lower():
        return ("FAIL", "image %s missing — run `make runner`" % image)
    return ("FAIL", "docker image inspect %s exited %d: %s"
                    % (image, proc.returncode, stderr.strip()))


def probe_agent_readiness():
    """Step 6 (gap P2.8): the agent-readiness degradation gate.

    SINGLE SCORER: the factory:local binary's `readiness --check`, run as
    a one-shot sibling through the mounted socket — no Python
    reimplementation (two scorers drift apart; this repo's culture rejects
    that). The sibling mounts the repo path-identically and is pointed
    --config at the MOUNTED registry, so the gate judges the repo being
    scanned, never the registry baked into the image.

    Honest SKIP ladder, same as the runner-image probe: factory:local (or
    the docker CLI/socket) absent -> SKIP with a note. The image is present
    wherever the gate matters in production (it is the factory-eval
    service's own image). Returns (status, note); status PASS/FAIL/SKIP.
    """
    status, note = probe_docker_image("factory:local")
    if status != "PASS":
        return (status, note)
    config = os.path.join(REPO_ROOT, "config", "repos.toml")
    cmd = [
        "docker", "run", "--rm",
        "-v", "%s:%s" % (REPO_ROOT, REPO_ROOT),
        "factory:local", "readiness", "--check",
        "--config", config,
    ]
    try:
        proc = subprocess.run(cmd, capture_output=True, timeout=120)
    except (OSError, subprocess.TimeoutExpired) as err:
        return ("FAIL", "docker run factory:local readiness --check: %s" % err)
    stdout = proc.stdout.decode("utf-8", "replace").strip()
    if proc.returncode == 0:
        tail = stdout.splitlines()[-1] if stdout else "no output"
        return ("PASS", tail)
    stderr = proc.stderr.decode("utf-8", "replace").strip()
    detail = "\n".join(part for part in (stdout, stderr) if part)
    return ("FAIL", "readiness --check exited %d: %s"
                    % (proc.returncode, detail))


def run_env():
    """Environment-drift scan; no network. FAIL = today's tools changed."""
    failures = 0

    def report(status, name, note):
        nonlocal failures
        if status == "FAIL":
            failures += 1
        print("env: %s %s — %s" % (status, name, note))

    # 1. stdlib: tomllib needs 3.11; this scan must not silently outlive it.
    v = sys.version_info
    report("PASS" if v >= (3, 11) else "FAIL", "python",
           "running %d.%d.%d (need >= 3.11 for tomllib)" % (v[0], v[1], v[2]))

    # 2. toolchain image the gates run in.
    status, note = probe_docker_image(RUNNER_IMAGE)
    report(status, "runner-image", note)

    # 3. the shipped policy script: present, non-empty, parses.
    policy = repo_path("scripts", "check_pr_policy.py")
    try:
        source = open(policy, "r", encoding="utf-8").read()
        ast.parse(source)
        report("PASS" if source.strip() else "FAIL", "check_pr_policy",
               "present and parses (%d bytes)" % len(source))
    except (OSError, SyntaxError) as err:
        report("FAIL", "check_pr_policy", "%s: %s" % (policy, err))

    # 4. repo registry: parses, and carries the keys every launch reads.
    import tomllib
    cfg_path = repo_path("config", "repos.toml")
    try:
        with open(cfg_path, "rb") as fh:
            cfg = tomllib.load(fh)
    except (OSError, tomllib.TOMLDecodeError) as err:
        report("FAIL", "repos.toml", "%s: %s" % (cfg_path, err))
        cfg = None
    if cfg is not None:
        problems = []
        if "self_modification" not in cfg.get("settings", {}):
            problems.append("settings.self_modification missing")
        repos = cfg.get("repos", [])
        if not repos:
            problems.append("no [[repos]] entries")
        for repo in repos:
            for key in ("name", "checkout", "base_branch", "runner_image",
                        "worktrees_root", "checks"):
                if key not in repo:
                    problems.append("repo %r missing %s"
                                    % (repo.get("name", "?"), key))
        if problems:
            report("FAIL", "repos.toml", "; ".join(problems))
        else:
            report("PASS", "repos.toml",
                   "parses; %d repo(s): %s"
                   % (len(repos), [r.get("name") for r in repos]))

    # 5. fixtures self-consistency (delegates; offline).
    fx = run_fixtures(FIXTURES_DIR)
    print("env: %s fixtures-tree — delegation exit %d"
          % ("PASS" if fx == 0 else "FAIL", fx))
    failures += fx

    # 6. agent-readiness degradation gate (gap P2.8): the factory binary's
    #    own scorer, run as a one-shot sibling through the mounted socket —
    #    single scorer, no Python reimplementation. SKIPs with the same
    #    honest ladder as step 2 when factory:local or the docker CLI/socket
    #    is absent (fresh dev machine; the runner image has no docker CLI).
    status, note = probe_agent_readiness()
    report(status, "agent-readiness", note)

    print("env: %d failure(s)" % failures)
    return 1 if failures else 0


# ----------------------------------------------------------------- main ----

def main(argv=None):
    ap = argparse.ArgumentParser(
        description="M5 S4 standing eval + environment-drift scan.")
    ap.add_argument("mode", choices=["cases", "env", "fixtures", "all", "compare"],
                    help="which scan to run; `all` runs fixtures, env, cases; "
                         "`compare` runs McNemar over two cases reports")
    ap.add_argument("files", nargs="*",
                    help="compare mode: exactly two cases-report JSON paths "
                         "(BEFORE.json AFTER.json); no other mode takes files")
    ap.add_argument("--base-url", default=DEFAULT_BASE_URL,
                    help="OpenJev /v1 base URL for cases (default %(default)s)")
    ap.add_argument("--cases", default=CASES_PATH,
                    help="verdict-card JSONL (default %(default)s)")
    ap.add_argument("--fixtures-dir", default=FIXTURES_DIR,
                    help="fixture directory (default %(default)s)")
    ap.add_argument("--repeats", type=repeat_count, default=DEFAULT_REPEATS,
                    help="repeat-scoring runs per case (3-5 is the measurement "
                         "band; default %(default)s)")
    args = ap.parse_args(argv)

    if args.mode == "compare":
        if len(args.files) != 2:
            ap.error("compare needs exactly two report paths: "
                     "compare BEFORE.json AFTER.json")
        return run_compare(args.files[0], args.files[1])
    if args.files:
        ap.error("unexpected positional argument(s) %s — only `compare` "
                 "takes files" % " ".join(args.files))

    modes = ["fixtures", "env", "cases"] if args.mode == "all" else [args.mode]
    codes = []
    for mode in modes:
        print("=== run_eval: %s ===" % mode)
        if mode == "cases":
            codes.append(run_cases(args.base_url, args.cases, args.repeats))
        elif mode == "env":
            codes.append(run_env())
        else:
            codes.append(run_fixtures(args.fixtures_dir))
    # unreachable endpoint (2) outranks a band FAIL (1): fix the link first.
    return 2 if 2 in codes else (1 if any(codes) else 0)


if __name__ == "__main__":
    sys.exit(main())
