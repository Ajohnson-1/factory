#!/usr/bin/env python3
"""C-M11 reviewer replay scorer: the pre-merge keep gate for prompt changes.

Prompt/model changes (`prompts/*.md` edits, endpoint flips) land blind unless
scored against frozen past incidents. This instrument ports the legacy
board-era design (docs/factory.md §"Reviewer replay scoring (C-M11)") to the
Rust factory: for ONE reviewer role, run the OLD prompt file and the NEW
prompt file over the same frozen cases — inline diff + plan, no live repo —
and score both sides against the historically recorded reviewer outcome.
Keeping a prompt change is a gate, not a vibe:

    KEEP  iff  new_overall >= floor  AND  new_capability_passes >= old_capability_passes

The capability non-regression rule is hard: an aggregate can mask a lost
detection by gaining a known-good point, and losing detection is exactly
what the gate exists to prevent. `--min-score baseline` (default) is the
legacy `eval-run` semantics — score dropped = don't keep; `--min-score
FLOAT` is an absolute bar, set before looking (course M7: the bar is the
operator's).

Exit codes (run_eval convention — 2 outranks 1):
    0  gate KEEP
    1  gate REJECT (the TSV report is written either way)
    2  infrastructure: endpoint/model unreachable, no case file, zero
       scoreable cases, identical old/new prompts, non-reviewer role,
       bad args

Modes:
    replay_reviewers.py [--role R|auto] [--cases F] [--old-ref REF]
                        [--old-prompt F] [--base-url U] [--model ID]
                        [--timeout S] [--min-score FLOAT|baseline]
    replay_reviewers.py harvest --export F [--checkout name=path]...
                        [--cases-out F] [--dry]

Role resolution (`--role`, default `auto`): diff `--old-ref` vs the working
tree across `prompts/*.md`. Exactly one changed REVIEWER prompt -> that
role; planner/implementer/qa changed, nothing changed, or several reviewer
prompts changed -> exit 2 with a message. This mechanically enforces
reviewer-roles-only: the gate scores the role whose prompt changed.

Bounded fidelity (accepted by design): replay calls the role's chat
completions endpoint with the role prompt file — it does NOT relaunch omp
in a container (`spot_audit_pass`, review.rs, remains the high-fidelity
in-pipeline path). The replayed reviewer has NO tools: no worktree reads,
no Trilium, no shell. The prompt's permissive tool language degrades
gracefully; the handicap is identical for old and new, so the DELTA is
fair — absolute capability claims are bounded by this. The whole
review-guide tree is inlined into the user block (fixed, identical for
both sides), so the path-map/ground-truth step of the reviewer procedure
is not lost.

Endpoint facts (compose.yaml): the reviewer-class model is the omlx server
(`FACTORY_LLM_API_BASE` / `FACTORY_LLM_MODEL` env, defaults
http://192.168.0.7:8088/v1 + Qwen4-35B-A3B-8bit), an OpenAI
chat-completions endpoint. The OpenJev decision model is NOT used — it is
the judge's instrument (gap G1/G2), not the reviewer role. The bearer key
rides FACTORY_LLM_API_KEY, else judge_openjev.resolve_api_key() (the
/opt/discordmod/.env fallback keeps working under `make replay`).

Case file: eval/replay-cases.jsonl (COMMITTED, curated sign-off — only
`curated: true` cases are ever scored; harvested candidates land
`curated: false`). Case shape mirrors eval/cases.jsonl conventions:
stable id, `group` (capability | known-good), `expected` block, `added`,
provenance fields. `diff` is the INLINE frozen diff — the scorer needs no
checkout (hermetic, reproducible); `harvest` is the documented path to
extend the set from full store history (`factory export laya` + checkouts).

No CI job runs this gate: spawns cost money; it is a pre-merge operator
act (legacy rule). The weekly `factory-eval` scan stays the judge-drift
canary; this gate watches the PROMPT.
"""

import argparse
import hashlib
import json
import os
import re
import subprocess
import sys
import urllib.error
import urllib.request
from datetime import datetime, timezone

_HERE = os.path.dirname(os.path.abspath(__file__))
if _HERE not in sys.path:
    sys.path.insert(0, _HERE)

# run_eval.py imports the same helper the same way (script-dir sibling).
from judge_openjev import resolve_api_key  # noqa: E402

REPO_ROOT = os.path.dirname(_HERE)
PROMPTS_DIR = os.path.join(REPO_ROOT, "prompts")
REVIEW_GUIDE_DIR = os.path.join(REPO_ROOT, "review-guide")
CASES_PATH = os.path.join(REPO_ROOT, "eval", "replay-cases.jsonl")
REGISTRY_PATH = os.path.join(REPO_ROOT, "config", "repos.toml")
REPORT_DIR = os.path.join(REPO_ROOT, "eval")

DEFAULT_BASE_URL = os.environ.get("FACTORY_LLM_API_BASE") or "http://192.168.0.7:8088/v1"
DEFAULT_MODEL = os.environ.get("FACTORY_LLM_MODEL") or "Qwen4-35B-A3B-8bit"
MODELS_TIMEOUT = 10.0
DEFAULT_TIMEOUT = 300.0
# Documented, fixed: repeats / pass^k / McNemar are gap G7, not this task.
MAX_TOKENS = 4096
TEMPERATURE = 0

# The replayable reviewer roles (config/repos.toml `reviewers`); planner /
# implementer are NOT replayable (the task is reviewer-only) and qa.md is
# legacy-unused. Everything else in prompts/ is rejected mechanically.
REVIEWER_ROLES = ("correctness", "security", "maintainability")
PROMPT_ROLES = {
    "planner.md": "planner",
    "implementer.md": "implementer",
    "qa.md": "qa",
    "correctness.md": "correctness",
    "security.md": "security",
    "maintainability.md": "maintainability",
}
REVIEWER_PROMPT_FILES = {r: r + ".md" for r in REVIEWER_ROLES}

# Wire vocabularies — the Python mirror of parse_severity /
# parse_finding_class (crates/factory-agent/src/lib.rs). Drift surfaces as
# FAIL, never a silent skip: the prompts state the role-side copy of the
# schema, so a vocabulary change breaks here loudly until re-mirrored.
SEVERITIES = ("info", "minor", "major", "blocking", "security")
FINDING_CLASSES = (
    "blocking_defect",
    "non_blocking_suggestion",
    "human_question",
    "false_positive",
    "maintainability",
)
# Finding::blocks() (crates/factory-core/src/finding.rs): class
# blocking_defect OR severity blocking/security.
BLOCKING_SEVERITIES = ("blocking", "security")
DEFAULT_SEVERITY_ANY = ("blocking", "security")
GROUPS = ("capability", "known-good")

SIDES = ("old", "new")

# Harvest: per-file content cap for the optional `files` field (plan).
HARVEST_FILE_CAP = 64 * 1024


class ReplayInfraError(Exception):
    """Infrastructure failure -> exit 2 (never a vacuous KEEP/REJECT)."""


# ------------------------------------------------------------- utilities ----

def _lines(text):
    """Rust str::lines() semantics: split on \\n, no trailing empty line."""
    parts = text.split("\n")
    if parts and parts[-1] == "":
        parts.pop()
    return parts


def git_blob_sha(content):
    """Git blob SHA-1 of text content — deterministic, no git subprocess."""
    data = content.encode("utf-8")
    return hashlib.sha1(b"blob %d\0" % len(data) + data).hexdigest()


def git_cmd(args, **kw):
    """subprocess.run(git ...) with safe.directory=*: inside the runner
    container the repo files are owned by the host uid, and git refuses
    to operate on a repo it does not own without this."""
    return subprocess.run(["git", "-c", "safe.directory=*"] + list(args),
                          capture_output=True, text=True, **kw)


def slugify(text, limit=40):
    slug = re.sub(r"[^a-z0-9]+", "-", text.lower()).strip("-")
    return slug[:limit].strip("-") or "case"


def tsv_cell(value):
    return str(value).replace("\t", " ").replace("\r", " ").replace("\n", " ")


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


def probe_models(base_url, api_key=None):
    """GET /models -> served model ids. Raises on unreachable endpoint."""
    listing = http_get_json(base_url.rstrip("/") + "/models", MODELS_TIMEOUT, api_key)
    return [m.get("id") for m in listing.get("data", []) if isinstance(m, dict)]


def chat(base_url, model, api_key, messages, timeout):
    """POST {base}/chat/completions -> assistant message content (str).

    Module-level transport seam: the test suite monkeypatches THIS name, so
    every test runs with zero network. temperature 0 / max_tokens 4096 are
    fixed (gap G7 out of scope)."""
    url = base_url.rstrip("/") + "/chat/completions"
    payload = {
        "model": model,
        "messages": messages,
        "temperature": TEMPERATURE,
        "max_tokens": MAX_TOKENS,
    }
    body = json.dumps(payload).encode("utf-8")
    headers = {"Content-Type": "application/json"}
    if api_key:
        headers["Authorization"] = "Bearer %s" % api_key
    req = urllib.request.Request(url, data=body, headers=headers, method="POST")
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        raw = resp.read().decode("utf-8")
    reply = json.loads(raw)
    return reply["choices"][0]["message"]["content"]


# ---------------------------------------------------- verdict parsing mirror ----
# Python mirror of extract_verdict_json + parse_reviewer
# (crates/factory-agent/src/lib.rs). The mirror is the ONLY Rust<->Python
# seam in this instrument; test_replay_reviewers.py pins it against
# fixtures of the documented shape. Schema drift surfaces as FAIL.

class VerdictParseError(Exception):
    """A verdict that cannot be machine-read — counts FAIL for that side:
    a reviewer that cannot produce a verdict is worse than one that misses."""


def last_json_fence(text):
    """CommonMark-style fence scan mirroring last_json_fence (lib.rs):
    a fence line is >=3 backticks at its first non-space; only a
    backtick-only line at least as long as the opener closes it, so
    shorter fences inside a longer block are content and backticks inside
    string lines never fence. Returns the body of the LAST block whose info
    string starts with `json`; an unterminated trailing block counts (the
    message ends anyway)."""
    open_fence = None  # (ticks, is_json, body_lines)
    last_json = None
    for line in _lines(text):
        t = line.lstrip()
        ticks = 0
        while ticks < len(t) and t[ticks] == "`":
            ticks += 1
        if ticks < 3:
            if open_fence is not None:
                open_fence[2].append(line)
            continue
        info = t[ticks:].strip()
        if open_fence is not None:
            ticks0, is_json, body = open_fence
            if info == "" and ticks >= ticks0:
                if is_json:
                    last_json = "\n".join(body)
                open_fence = None
            else:
                body.append(line)
        else:
            open_fence = (ticks, info.lower().startswith("json"), [])
    if open_fence is not None:
        ticks0, is_json, body = open_fence
        if is_json:
            last_json = "\n".join(body)
    return last_json


def trailing_bare_json(text):
    """The JSON object ending the message (only trailing whitespace after
    it), located by backward brace matching from the last `}`. Braces
    inside string values are the known blind spot of this heuristic
    fallback; the prompts mandate fenced verdicts."""
    end = text.rfind("}")
    if end < 0:
        return None
    if text[end + 1:].strip():
        return None
    depth = 0
    for i in range(end, -1, -1):
        c = text[i]
        if c == "}":
            depth += 1
        elif c == "{":
            depth -= 1
            if depth == 0:
                return text[i:end + 1]
    return None


def extract_verdict_json(text):
    """Mirror of extract_verdict_json: the LAST fenced ```json block wins
    (earlier fences are examples inside prose); a bare JSON object ending
    the message is the fallback. Fenced blocks parse strictly — a malformed
    last json fence is a parse error, not a hint to keep hunting backwards."""
    body = last_json_fence(text)
    if body is not None:
        try:
            return json.loads(body)
        except ValueError as err:
            raise VerdictParseError("last json fence unparseable: %s" % err)
    obj = trailing_bare_json(text)
    if obj is not None:
        try:
            return json.loads(obj)
        except ValueError:
            pass
    raise VerdictParseError(
        "no verdict json: no ```json fence and no trailing bare object")


def _require_str(value, field):
    if not isinstance(value, str):
        raise VerdictParseError("verdict field %r is not a string" % field)
    return value


def parse_reviewer(text, reviewer, head_sha):
    """Mirror of parse_reviewer (lib.rs): verdict extraction + status /
    severity / class vocabulary validation + the head_sha echo rule (8A
    §1.4 — a verdict citing anything else than the frozen SHA is a parse
    error). Unknown fields are allowed, as in serde."""
    value = extract_verdict_json(text)
    if not isinstance(value, dict):
        raise VerdictParseError("verdict is not a JSON object")
    status = value.get("status")
    if status is None:
        raise VerdictParseError("%s verdict: missing status" % reviewer)
    _require_str(status, "status")
    if status not in ("approve", "changes", "escalate"):
        raise VerdictParseError(
            "%s status %r is not approve|changes|escalate" % (reviewer, status))
    findings_raw = value.get("findings", [])
    if not isinstance(findings_raw, list):
        raise VerdictParseError("%s verdict: findings is not a list" % reviewer)
    findings = []
    for f in findings_raw:
        if not isinstance(f, dict):
            raise VerdictParseError("%s finding is not an object" % reviewer)
        # serde-required fields on FactoryFinding (no defaults):
        for key in ("file", "line", "severity", "class", "rationale"):
            if key not in f:
                raise VerdictParseError(
                    "%s finding: missing required field %r" % (reviewer, key))
        _require_str(f["file"], "finding.file")
        line = f["line"]
        if isinstance(line, bool) or not isinstance(line, int) or line < 0:
            raise VerdictParseError(
                "%s finding: line is not a non-negative integer" % reviewer)
        if f["severity"] not in SEVERITIES:
            raise VerdictParseError(
                "%s finding severity %r is not info|minor|major|blocking|security"
                % (reviewer, f["severity"]))
        if f["class"] not in FINDING_CLASSES:
            raise VerdictParseError(
                "%s finding class %r is not blocking_defect|"
                "non_blocking_suggestion|human_question|false_positive|"
                "maintainability" % (reviewer, f["class"]))
        _require_str(f["rationale"], "finding.rationale")
        fix = f.get("suggested_fix")
        if fix is not None:
            _require_str(fix, "finding.suggested_fix")
        findings.append({
            "file": f["file"],
            "line": line,
            "severity": f["severity"],
            "class": f["class"],
            "rationale": f["rationale"],
            "suggested_fix": fix,
        })
    for opt in ("summary", "head_sha", "tier_raise"):
        if value.get(opt) is not None:
            _require_str(value[opt], opt)
    cited = value.get("head_sha")
    if cited is not None and cited != head_sha:
        raise VerdictParseError(
            "%s verdict cites %s but the round is frozen at %s (8A §1.4)"
            % (reviewer, cited, head_sha))
    return {"status": status, "findings": findings}


def finding_blocks(finding):
    """Mirror of Finding::blocks() (factory-core/src/finding.rs): class
    blocking_defect OR severity blocking/security."""
    return (finding["class"] == "blocking_defect"
            or finding["severity"] in BLOCKING_SEVERITIES)


# ------------------------------------------------------------- plan text ----

def parse_acceptance_criteria(body):
    """Mirror of parse_acceptance_criteria (flow.rs): `- ` items under a
    `## Acceptance criteria` heading until the next `## ` heading."""
    out = []
    inside = False
    for line in _lines(body):
        if line.strip() == "## Acceptance criteria":
            inside = True
        elif line.lstrip().startswith("## "):
            inside = False
        elif inside:
            item = line.strip()
            if item.startswith("- "):
                out.append(item[2:])
    return out


# ----------------------------------------------------------- case loading ----

def read_jsonl(path):
    """(lineno, row-or-ValueError) pairs; blank lines skipped
    (run_eval convention)."""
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


def load_scoreable_cases(path, role):
    """Read the case file and split it into what this run can score.

    Returns (scoreable, skips, broken):
      scoreable: [(lineno, case)] — curated, known-group, role-matching
      skips:     [(case_id, reason)] — uncurated / unknown group /
                 capability role mismatch (loud, never silent)
      broken:    [(case_id_or_<file>:<lineno>, reason)] — malformed JSONL
                 line or a curated case missing required fields; counts
                 FAIL for BOTH sides (equal handicap, run_eval FAIL
                 convention)
    """
    if not os.path.exists(path):
        raise ReplayInfraError("case file not found: %s" % path)
    scoreable, skips, broken = [], [], []
    for lineno, row in read_jsonl(path):
        if isinstance(row, ValueError):
            broken.append(("%s:%d" % (path, lineno),
                           "malformed JSONL line (%s)" % row))
            continue
        if not isinstance(row, dict):
            broken.append(("%s:%d" % (path, lineno),
                           "case is not a JSON object"))
            continue
        cid = row.get("id") or "<no id at %s:%d>" % (path, lineno)
        if not row.get("curated"):
            skips.append((cid, "not curated (harvest candidate — "
                               "flip curated:true to score)"))
            continue
        group = row.get("group")
        if group not in GROUPS:
            skips.append((cid, "unknown group %r" % (group,)))
            continue
        if group == "capability":
            case_role = row.get("role")
            if case_role not in REVIEWER_ROLES:
                skips.append((cid, "capability case has no replayable role "
                                   "(got %r)" % (case_role,)))
                continue
            if case_role != role:
                skips.append((cid, "capability case is role %r, scoring %r"
                                   % (case_role, role)))
                continue
        # Required fields of a scoreable case.
        missing = [k for k in ("head_sha", "base_branch", "diff", "plan_body")
                   if not row.get(k)]
        if group == "capability":
            exp = row.get("expected")
            if not isinstance(exp, dict) or not exp.get("findings_must_include"):
                missing.append("expected.findings_must_include (a capability "
                               "case with no expected findings is degenerate)")
        if missing:
            broken.append((cid, "curated case missing required field(s): "
                                + ", ".join(missing)))
            continue
        scoreable.append((lineno, row))
    return scoreable, skips, broken


# ------------------------------------------------------- replay messages ----

def load_review_guide(guide_dir=None):
    """The whole review-guide tree (README + area docs, ~14 KiB total),
    inlined into the user block so the path-map/ground-truth step of the
    reviewer procedure is not lost in replay. Fixed and identical for old
    and new sides."""
    guide_dir = guide_dir or REVIEW_GUIDE_DIR
    docs = []
    if not os.path.isdir(guide_dir):
        return docs
    for name in sorted(os.listdir(guide_dir)):
        if not name.endswith(".md"):
            continue
        path = os.path.join(guide_dir, name)
        if not os.path.isfile(path):
            continue
        with open(path, "r", encoding="utf-8") as fh:
            docs.append((name, fh.read()))
    # README first (the path map), then area docs.
    docs.sort(key=lambda d: (d[0] != "README.md", d[0]))
    return docs


def build_user_block(case, review_guide_docs, constraint_suffix=""):
    """The constraint block: mirrors review.rs reviewer_prompt (frozen SHA,
    base branch, diff instruction, head_sha echo rule, plan body + hash,
    acceptance criteria) adapted for replay — the worktree is NOT mounted,
    the frozen diff is provided verbatim, and the review guide is inlined.

    `constraint_suffix` is inserted at the structural live-constraint
    boundary, after acceptance criteria and BEFORE replay-only frozen-diff,
    full-file, and review-guide sections. It is empty on the vanilla path.
    """
    head_sha = case["head_sha"]
    s = "\n\n## Round constraints (orchestrator-owned)\n"
    s += ("- frozen head SHA: `%s` — this is the ONLY commit under review; "
          "a finding against any other commit is a construction error.\n" % head_sha)
    s += "- base branch: `%s`.\n" % case.get("base_branch", "master")
    s += ("- REPLAY MODE: the worktree is NOT mounted and you have no tools "
          "(no shell, no file reads, no Trilium) — the frozen diff is "
          "provided verbatim below and full-file contents are provided where "
          "listed. Judge `git diff <base>...<head>` plus the provided "
          "full-file contents; do not claim to have run commands you cannot "
          "run.\n")
    s += ("- the verdict MUST echo `head_sha` = `%s`; a verdict citing "
          "anything else is discarded (8A §1.4).\n" % head_sha)
    tier = case.get("tier")
    if tier:
        s += "- tier: `%s`.\n" % tier
    plan_hash = case.get("plan_hash")
    s += "\n## Approved plan (hash `%s`)\n\n%s\n" % (
        plan_hash or "not recorded for this frozen case",
        case.get("plan_body", ""))
    criteria = parse_acceptance_criteria(case.get("plan_body", ""))
    if criteria:
        s += "\n## Acceptance criteria\n\n"
        for c in criteria:
            s += "- %s\n" % c
    if constraint_suffix:
        s += constraint_suffix
    s += "\n## Frozen diff (`git diff %s...%s`)\n\n" % (
        case.get("base_branch", "master"), head_sha)
    s += "```diff\n%s\n```\n" % case["diff"].rstrip("\n")
    files = case.get("files") or {}
    if files:
        s += "\n## Full-file contents (head SHA)\n"
        for path, content in sorted(files.items()):
            s += "\n### %s\n\n```\n%s\n```\n" % (path, content.rstrip("\n"))
    if review_guide_docs:
        s += ("\n## Review guide (mounted read-only at `/review-guide` in a "
              "live round — inlined here verbatim; apply the README path map "
              "and name the docs applied in your summary, or write `no area "
              "doc matched`)\n")
        for name, content in review_guide_docs:
            s += "\n#### review-guide/%s\n\n%s\n" % (name, content.rstrip("\n"))
    return s


def build_messages(case, role_prompt, review_guide_docs,
                   constraint_suffix=""):
    return [
        {"role": "system", "content": role_prompt},
        {"role": "user", "content": build_user_block(
            case, review_guide_docs, constraint_suffix=constraint_suffix)},
    ]


# ------------------------------------------------------------- scoring ----

def expected_finding_matches(expected_f, findings):
    """One expected finding vs the verdict's findings: same file, same
    class, severity in severity_any (default blocking/security), and >=1
    `contains` substring (case-insensitive) in rationale + suggested_fix.
    The legacy findingsMustInclude substring convention."""
    sev_any = expected_f.get("severity_any") or list(DEFAULT_SEVERITY_ANY)
    contains = expected_f.get("contains") or []
    for f in findings:
        if f["file"] != expected_f.get("file"):
            continue
        if f["class"] != expected_f.get("class"):
            continue
        if f["severity"] not in sev_any:
            continue
        hay = (f["rationale"] + "\n" + (f.get("suggested_fix") or "")).lower()
        if any(str(c).lower() in hay for c in contains):
            return True
    return False


def score_case(case, verdict):
    """verdict: parse_reviewer output, or None on a parse error.
    Returns (passed, note). Capability: status changes|escalate AND every
    expected finding matched. Known-good: NO blocking finding filed (the
    mirror of Finding::blocks()); any valid status passes when nothing
    blocks — over-flagging a clean merge is the failure this group
    catches."""
    if verdict is None:
        return False, "verdict parse error (counted FAIL: a reviewer that " \
                      "cannot produce a verdict is worse than one that misses)"
    group = case.get("group")
    findings = verdict["findings"]
    n_blocking = sum(1 for f in findings if finding_blocks(f))
    if group == "capability":
        if verdict["status"] not in ("changes", "escalate"):
            return False, ("status %r — capability requires changes|escalate"
                           % verdict["status"])
        unmatched = [e for e in case["expected"]["findings_must_include"]
                     if not expected_finding_matches(e, findings)]
        if unmatched:
            return False, "%d/%d expected finding(s) unmatched: %s" % (
                len(unmatched), len(case["expected"]["findings_must_include"]),
                "; ".join(e.get("file", "?") for e in unmatched))
        return True, ("status %s, %d finding(s) (%d blocking), all expected "
                      "matched" % (verdict["status"], len(findings), n_blocking))
    # known-good
    if n_blocking:
        return False, ("blocking finding filed on a clean merged round: %s"
                       % "; ".join("%s/%s" % (f["file"], f["class"])
                                   for f in findings if finding_blocks(f)))
    return True, ("no blocking finding (status %s, %d finding(s))"
                  % (verdict["status"], len(findings)))


def gate_decision(new_overall, old_overall, new_cap_passes, old_cap_passes,
                  floor):
    """(keep, reasons). KEEP iff new_overall >= floor AND capability passes
    did not drop (the anti-mask hard rule)."""
    reasons = []
    keep = True
    if new_overall < floor:
        keep = False
        reasons.append("new overall %.4f < floor %.4f"
                       % (new_overall, floor))
    if new_cap_passes < old_cap_passes:
        keep = False
        reasons.append("capability passes dropped %d -> %d (aggregate gain "
                       "cannot mask a lost detection)"
                       % (old_cap_passes, new_cap_passes))
    return keep, reasons


# ------------------------------------------------------------- role/pair ----

def changed_prompt_files(old_ref, repo_root=None):
    """Prompt basenames changed between old_ref and the working tree
    (tracked files, staged + unstaged)."""
    repo_root = repo_root or REPO_ROOT
    proc = git_cmd(["-C", repo_root, "diff", old_ref, "--name-only", "--",
                    "prompts/"])
    if proc.returncode != 0:
        raise ReplayInfraError(
            "git diff %s -- prompts/ failed: %s"
            % (old_ref, proc.stderr.strip() or "exit %d" % proc.returncode))
    return {os.path.basename(p) for p in proc.stdout.split() if p.strip()}


def resolve_role(explicit, old_ref, repo_root=None):
    """(role, None) or (None, message). `auto` diffs old_ref vs the working
    tree: exactly one changed reviewer prompt -> that role; anything else
    -> exit-2 message (reviewer-roles-only, enforced mechanically)."""
    repo_root = repo_root or REPO_ROOT
    if explicit and explicit != "auto":
        if explicit in REVIEWER_ROLES:
            return explicit, None
        return None, ("replay is reviewer-roles-only (%s); %r is not a "
                      "replayable reviewer role"
                      % ("/".join(REVIEWER_ROLES), explicit))
    try:
        changed = changed_prompt_files(old_ref, repo_root)
    except ReplayInfraError as err:
        return None, str(err)
    if not changed:
        return None, ("no prompt change to score: the working tree matches "
                      "%s across prompts/*.md — post-merge runs must pass "
                      "--old-ref <pre-merge-ref>" % old_ref)
    roles = set()
    non_reviewer = set()
    for name in sorted(changed):
        role = PROMPT_ROLES.get(name)
        if role is None:
            # Not a role prompt file (e.g. README.md, the index): its change
            # alters no role's behavior, so it is not a scoring candidate.
            continue
        if role in REVIEWER_ROLES:
            roles.add(role)
        else:
            non_reviewer.add(role)
    if non_reviewer:
        return None, ("replay is reviewer-roles-only (%s); changed prompts "
                      "include non-reviewer role(s): %s"
                      % ("/".join(REVIEWER_ROLES),
                         ", ".join(sorted(non_reviewer))))
    if len(roles) == 1:
        return roles.pop(), None
    if not roles:
        return None, ("no prompt change to score: no reviewer prompt differs "
                      "from %s across prompts/*.md — post-merge runs must "
                      "pass --old-ref <pre-merge-ref>" % old_ref)
    return None, ("multiple reviewer prompts changed (%s); score one role at "
                  "a time with --role" % ", ".join(sorted(roles)))


def load_prompt_pair(role, old_ref, old_prompt_path, repo_root=None):
    """(new_text, old_text, new_sha, old_sha, old_label). Raises
    ReplayInfraError on missing files or identical old/new (a vacuous KEEP
    is never allowed — the operator must point --old-ref/--old-prompt at
    the pre-change text)."""
    repo_root = repo_root or REPO_ROOT
    new_path = os.path.join(repo_root, "prompts", REVIEWER_PROMPT_FILES[role])
    if not os.path.exists(new_path):
        raise ReplayInfraError("prompt file not found: %s" % new_path)
    with open(new_path, "r", encoding="utf-8") as fh:
        new_text = fh.read()
    if old_prompt_path:
        if not os.path.exists(old_prompt_path):
            raise ReplayInfraError("--old-prompt file not found: %s"
                                   % old_prompt_path)
        with open(old_prompt_path, "r", encoding="utf-8") as fh:
            old_text = fh.read()
        old_label = "--old-prompt %s" % old_prompt_path
    else:
        proc = git_cmd(["-C", repo_root, "show",
                        "%s:prompts/%s" % (old_ref,
                                           REVIEWER_PROMPT_FILES[role])])
        if proc.returncode != 0:
            raise ReplayInfraError(
                "git show %s:prompts/%s failed: %s"
                % (old_ref, REVIEWER_PROMPT_FILES[role],
                   proc.stderr.strip() or "exit %d" % proc.returncode))
        old_text = proc.stdout
        old_label = "prompts/%s @ %s" % (REVIEWER_PROMPT_FILES[role], old_ref)
    new_sha = git_blob_sha(new_text)
    old_sha = git_blob_sha(old_text)
    if new_sha == old_sha:
        raise ReplayInfraError(
            "no prompt change to score: prompts/%s is identical to %s "
            "(blob %s) — post-merge runs must pass --old-ref <pre-merge-ref>, "
            "or --old-prompt FILE" % (REVIEWER_PROMPT_FILES[role], old_label,
                                      new_sha))
    return new_text, old_text, new_sha, old_sha, old_label


# ------------------------------------------------------------- report ----

REPORT_COLUMNS = ["case_id", "group", "role", "side", "status", "n_findings",
                  "n_blocking", "pass", "expected", "note"]


def expected_summary(case):
    if case.get("group") != "capability":
        return "approve; no findings_must_include"
    exp = (case.get("expected") or {}).get("findings_must_include") or []
    parts = []
    for e in exp:
        parts.append("%s/%s/%s/%s" % (
            e.get("file", "?"), e.get("class", "?"),
            "|".join(e.get("severity_any") or DEFAULT_SEVERITY_ANY),
            "|".join(e.get("contains") or [])))
    return "changes|escalate; " + "; ".join(parts)


def write_report(path, meta, rows):
    with open(path, "w", encoding="utf-8") as fh:
        for key, value in meta:
            fh.write("# %s\t%s\n" % (key, tsv_cell(value)))
        fh.write("\t".join(REPORT_COLUMNS) + "\n")
        for row in rows:
            fh.write("\t".join(tsv_cell(row.get(col, ""))
                               for col in REPORT_COLUMNS) + "\n")


# ------------------------------------------------------------ score mode ----

def build_score_parser():
    ap = argparse.ArgumentParser(
        prog="replay_reviewers.py",
        description="C-M11 reviewer replay scorer: old vs new role prompt "
                    "over frozen cases, with a --min-score keep gate.")
    ap.add_argument("--role", default=None,
                    help="reviewer role to score (correctness|security|"
                         "maintainability); default auto — the single "
                         "reviewer prompt changed vs --old-ref")
    ap.add_argument("--cases", default=CASES_PATH,
                    help="case file (default eval/replay-cases.jsonl)")
    ap.add_argument("--old-ref", default="master",
                    help="git ref the old prompt comes from (default master)")
    ap.add_argument("--old-prompt", default=None,
                    help="file holding the old prompt text (overrides --old-ref)")
    ap.add_argument("--base-url", default=DEFAULT_BASE_URL)
    ap.add_argument("--model", default=DEFAULT_MODEL)
    ap.add_argument("--timeout", type=float, default=DEFAULT_TIMEOUT)
    ap.add_argument("--min-score", default="baseline",
                    help="FLOAT absolute bar, or 'baseline' (default: keep "
                         "iff the score did not drop)")
    return ap


def cmd_score(argv):
    args = build_score_parser().parse_args(argv)

    floor = None
    if args.min_score != "baseline":
        try:
            floor = float(args.min_score)
        except ValueError:
            print("replay: ERROR --min-score must be a float or 'baseline', "
                  "got %r" % args.min_score, file=sys.stderr)
            return 2

    role, err = resolve_role(args.role, args.old_ref)
    if err:
        print("replay: ERROR %s" % err, file=sys.stderr)
        return 2

    try:
        new_text, old_text, new_sha, old_sha, old_label = load_prompt_pair(
            role, args.old_ref, args.old_prompt)
    except ReplayInfraError as err:
        print("replay: ERROR %s" % err, file=sys.stderr)
        return 2

    try:
        scoreable, skips, broken = load_scoreable_cases(args.cases, role)
    except ReplayInfraError as err:
        print("replay: ERROR %s" % err, file=sys.stderr)
        return 2
    for cid, reason in skips:
        print("replay: SKIP %s — %s" % (cid, reason))
    for cid, reason in broken:
        print("replay: FAIL %s — %s" % (cid, reason))
    if not scoreable:
        print("replay: ERROR zero scoreable cases in %s for role %r "
              "(curated:true, group matches, role matches)"
              % (args.cases, role), file=sys.stderr)
        return 2

    api_key = os.environ.get("FACTORY_LLM_API_KEY", "").strip() or resolve_api_key()
    try:
        served = probe_models(args.base_url, api_key)
    except (urllib.error.URLError, OSError, ValueError) as err:
        print("replay: ERROR — model endpoint unreachable at %s/models: %s"
              % (args.base_url, err), file=sys.stderr)
        return 2
    if args.model not in served:
        print("replay: ERROR — model %r is not served at %s (available: %s)"
              % (args.model, args.base_url,
                 ", ".join(sorted(i for i in served if i)) or "?"),
              file=sys.stderr)
        return 2
    print("replay: reviewer-class model %s up at %s (role %s)"
          % (args.model, args.base_url, role))

    review_guide = load_review_guide()
    prompts = {"old": old_text, "new": new_text}
    results = {side: [] for side in SIDES}
    # Malformed/broken case-file entries count FAIL for BOTH sides (equal
    # handicap; run_eval FAIL convention).
    for cid, reason in broken:
        for side in SIDES:
            results[side].append({
                "case_id": cid, "group": None, "role": role, "side": side,
                "status": "", "n_findings": "", "n_blocking": "",
                "pass": False, "expected": "", "note": reason,
            })

    for lineno, case in scoreable:
        for side in SIDES:
            messages = build_messages(case, prompts[side], review_guide)
            note, passed, verdict = "", False, None
            try:
                content = chat(args.base_url, args.model, api_key, messages,
                               args.timeout)
            except (urllib.error.URLError, OSError, ValueError, KeyError,
                    TypeError) as err:
                note = "chat call failed: %s" % err
            else:
                try:
                    verdict = parse_reviewer(content, role, case["head_sha"])
                except VerdictParseError as err:
                    note = str(err)
            if verdict is not None:
                passed, verdict_note = score_case(case, verdict)
                note = verdict_note
            results[side].append({
                "case_id": case.get("id", "<no id>"),
                "group": case.get("group"),
                "role": role,
                "side": side,
                "status": verdict["status"] if verdict else "PARSE-ERROR",
                "n_findings": len(verdict["findings"]) if verdict else "",
                "n_blocking": (sum(1 for f in verdict["findings"]
                                   if finding_blocks(f)) if verdict else ""),
                "pass": passed,
                "expected": expected_summary(case),
                "note": note,
            })
            print("replay: %s %s %s — %s"
                  % ("PASS" if passed else "FAIL", side,
                     case.get("id", "<no id>"), note))

    def tally(side):
        rows = results[side]
        total = len(rows)
        passes = sum(1 for r in rows if r["pass"])
        cap = [r for r in rows if r["group"] == "capability"]
        kg = [r for r in rows if r["group"] == "known-good"]
        return {
            "total": total, "passes": passes,
            "overall": (passes / total) if total else 0.0,
            "cap_total": len(cap),
            "cap_passes": sum(1 for r in cap if r["pass"]),
            "kg_total": len(kg),
            "kg_passes": sum(1 for r in kg if r["pass"]),
        }

    old_t, new_t = tally("old"), tally("new")
    eff_floor = old_t["overall"] if floor is None else floor
    keep, reasons = gate_decision(new_t["overall"], old_t["overall"],
                                  new_t["cap_passes"], old_t["cap_passes"],
                                  eff_floor)

    with open(args.cases, "rb") as fh:
        cases_sha = hashlib.sha256(fh.read()).hexdigest()
    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    report_path = os.path.join(REPORT_DIR, "replay-report-%s.tsv" % stamp)
    meta = [
        ("generated", datetime.now(timezone.utc).isoformat()),
        ("instrument", "scripts/replay_reviewers.py (C-M11 replay scorer)"),
        ("base_url", args.base_url),
        ("model", args.model),
        ("role", role),
        ("old_prompt", "%s (blob %s)" % (old_label, old_sha)),
        ("new_prompt", "prompts/%s working tree (blob %s)"
         % (REVIEWER_PROMPT_FILES[role], new_sha)),
        ("cases_file", args.cases),
        ("cases_sha256", cases_sha),
        ("min_score", args.min_score),
        ("floor", "baseline=old overall %.4f" % old_t["overall"]
         if floor is None else "%.4f" % floor),
        ("old", "overall %d/%d, capability %d/%d, known-good %d/%d"
         % (old_t["passes"], old_t["total"], old_t["cap_passes"],
            old_t["cap_total"], old_t["kg_passes"], old_t["kg_total"])),
        ("new", "overall %d/%d, capability %d/%d, known-good %d/%d"
         % (new_t["passes"], new_t["total"], new_t["cap_passes"],
            new_t["cap_total"], new_t["kg_passes"], new_t["kg_total"])),
        ("gate", "KEEP" if keep else "REJECT"),
    ]
    rows = [r for side in SIDES for r in results[side]]
    try:
        write_report(report_path, meta, rows)
    except OSError as err:
        print("replay: WARNING — report not written (%s)" % err,
              file=sys.stderr)

    print("replay: old overall %d/%d (capability %d/%d, known-good %d/%d) — "
          "new overall %d/%d (capability %d/%d, known-good %d/%d)"
          % (old_t["passes"], old_t["total"], old_t["cap_passes"],
             old_t["cap_total"], old_t["kg_passes"], old_t["kg_total"],
             new_t["passes"], new_t["total"], new_t["cap_passes"],
             new_t["cap_total"], new_t["kg_passes"], new_t["kg_total"]))
    if keep:
        print("gate: KEEP — new overall %.4f >= floor %.4f (%s); capability "
              "%d >= %d" % (new_t["overall"], eff_floor, args.min_score,
                            new_t["cap_passes"], old_t["cap_passes"]))
        print("replay: report %s" % report_path)
        return 0
    print("gate: REJECT — %s" % "; ".join(reasons))
    print("replay: report %s" % report_path)
    return 1


# ----------------------------------------------------------- harvest mode ----

def load_registry_checkouts(path=None):
    """name -> {checkout, base_branch} from config/repos.toml (tomllib —
    the runner image carries it; run_eval's env mode pins the same fact)."""
    path = path or REGISTRY_PATH
    import tomllib
    with open(path, "rb") as fh:
        data = tomllib.load(fh)
    out = {}
    for repo in data.get("repos") or []:
        name = repo.get("name")
        if not name:
            continue
        out[name] = {
            "checkout": repo.get("checkout"),
            "base_branch": repo.get("base_branch") or "master",
        }
    return out


def finding_payload(entry):
    """Export findings wrap the finding: {"id","head_sha","finding":{...}}
    (judge_openjev.summarize_findings convention)."""
    if isinstance(entry, dict):
        f = entry.get("finding")
        if isinstance(f, dict):
            return f, entry.get("head_sha")
        return entry, entry.get("head_sha")
    return {}, None


def finding_is_blocking(payload):
    return (payload.get("class") == "blocking_defect"
            or payload.get("severity") in BLOCKING_SEVERITIES)


def _recorded_payload(event):
    """Unwrap the export's Recorded envelope ({seq,dedup_key,at,event:{...}})
    — the same convention judge_openjev.event_payload uses (M5 round-1
    finding 1: reading fields off the envelope reads fields that never
    exist)."""
    if isinstance(event, dict):
        payload = event.get("event")
        return payload if isinstance(payload, dict) else event
    return {}


def harvest_head(record):
    """The frozen head SHA for a known-good (merged) task. A clean merge
    records NO findings and NO verdicts, so the head lives in the event
    log: the `merged` event's `sha` is authoritative (the final reviewed
    head); else the last `head_sha` recorded in any event; else the
    findings/verdicts heads. Returns None when the export carries none."""
    merged_sha = None
    heads = []
    for event in record.get("events") or []:
        payload = _recorded_payload(event)
        etype = str(payload.get("type") or payload.get("kind") or "")
        if etype == "merged" and payload.get("sha"):
            merged_sha = str(payload["sha"])
        head = payload.get("head_sha")
        if head:
            heads.append(str(head))
    if merged_sha:
        return merged_sha
    if heads:
        return heads[-1]
    for entry in record.get("findings") or []:
        _, head = finding_payload(entry)
        if head:
            return str(head)
    for verdict in record.get("verdicts") or []:
        if isinstance(verdict, dict) and verdict.get("head_sha"):
            return str(verdict["head_sha"])
    return None


def rationale_tokens(rationale, limit=3):
    """Distinctive substrings for the expected `contains` list: words of
    length >=5 from the recorded rationale, first few. A PROPOSAL — the
    harvested case lands curated:false and the expert curator signs off
    (edits included) before it is ever scored."""
    seen, out = set(), []
    for word in re.findall(r"[A-Za-z][A-Za-z0-9_/.-]{4,}", rationale or ""):
        low = word.lower()
        if low in seen:
            continue
        seen.add(low)
        out.append(word)
        if len(out) >= limit:
            break
    return out


def freeze_diff(checkout, base, head):
    """(diff_text, touched, files, note). Missing objects (gc'd/reaped
    worktree objects) -> (None, ..., note): loud SKIP, never fabricated.

    The frozen round diff is `git diff base...head` (three-dot: the
    merge-base diff the reviewer actually saw). If head is already an
    ancestor of base (a merged/ff'd task), the three-dot diff is empty;
    fall back to the head commit's OWN diff (`head^..head`) so a merged
    known-good case still freezes something. An empty result after both
    (a root commit, or a genuinely empty round) is a loud SKIP, not a
    fabricated empty diff."""
    def git(*args):
        return git_cmd(["-C", checkout] + list(args))

    def try_diff(spec):
        proc = git("diff", spec)
        if proc.returncode != 0:
            return None, (proc.stderr.strip() or "exit %d" % proc.returncode)
        return proc.stdout, ""

    diff, err = try_diff("%s...%s" % (base, head))
    spec = "%s...%s" % (base, head)
    if diff is None:
        return None, [], {}, ("git diff %s failed: %s" % (spec, err))
    if not diff.strip():
        # head is on/behind base — freeze the head commit's own diff.
        own, err2 = try_diff("%s^..%s" % (head, head))
        if own is None:
            return None, [], {}, (
                "head %s is an ancestor of %s and has no own diff to freeze "
                "(root commit or reaped objects): %s" % (head, base, err2))
        diff, spec = own, "%s^..%s" % (head, head)
    names_proc = git("diff", "--name-only", spec)
    touched = [p for p in names_proc.stdout.splitlines() if p.strip()]
    files = {}
    for path in touched:
        show = git("show", "%s:%s" % (head, path))
        if show.returncode != 0:
            continue
        data = show.stdout
        if len(data.encode("utf-8")) <= HARVEST_FILE_CAP:
            files[path] = data
    return diff, touched, files, ""


def harvest_candidates(record, checkouts, today):
    """Candidate case rows for one export task record + the SKIP notes for
    the ones that cannot be frozen. Returns (candidates, skips)."""
    candidates, skips = [], []
    repo = record.get("repo") or "?"
    task_id = record.get("task_id")
    state = record.get("state")
    plans = record.get("plan_versions") or []
    plan = plans[-1] if plans else {}
    findings = record.get("findings") or []

    blocking = []
    for entry in findings:
        payload, entry_head = finding_payload(entry)
        if finding_is_blocking(payload):
            blocking.append((payload, entry_head or record.get("head_sha")))

    prompt_slug = slugify(str(record.get("prompt") or "")[:48]) or ("t%s" % task_id)

    if blocking:
        # One case per (task, head_sha, role) — expected from the recorded
        # blocking findings of that group.
        groups = {}
        for payload, head in blocking:
            role = payload.get("reviewer")
            if role not in REVIEWER_ROLES:
                skips.append(("task %s: blocking finding with non-reviewer "
                              "role %r — not harvestable"
                              % (task_id, role)))
                continue
            groups.setdefault((head, role), []).append(payload)
        for (head, role), payloads in sorted(groups.items()):
            if not head:
                skips.append("task %s (%s): blocking finding without a "
                             "head_sha — not harvestable" % (task_id, role))
                continue
            if not plan.get("body"):
                skips.append("task %s (%s): no plan version — not "
                             "harvestable" % (task_id, role))
                continue
            loc = checkouts.get(repo)
            if not loc or not loc.get("checkout"):
                skips.append("task %s (%s): no checkout for repo %r — "
                             "pass --checkout %s=<path>"
                             % (task_id, role, repo, repo))
                continue
            base = loc.get("base_branch") or "master"
            diff, touched, files, note = freeze_diff(
                loc["checkout"], base, head)
            if diff is None:
                skips.append("task %s (%s): %s" % (task_id, role, note))
                continue
            sha7 = str(head)[:7]
            expected = [{
                "file": p.get("file", ""),
                "class": p.get("class", ""),
                "severity_any": [p.get("severity")] if p.get("severity")
                else list(DEFAULT_SEVERITY_ANY),
                "contains": rationale_tokens(p.get("rationale", "")),
            } for p in payloads]
            case = {
                "id": "replay-%s-%s-%s" % (repo, sha7, prompt_slug),
                "source": "laya-export",
                "task_id": task_id,
                "repo": repo,
                "tier": record.get("tier"),
                "role": role,
                "group": "capability",
                "head_sha": head,
                "base_branch": base,
                "plan_body": plan["body"],
                "plan_hash": plan.get("hash"),
                "diff": diff,
                "expected": {"status": "changes",
                             "findings_must_include": expected},
                "evidence_note": ("harvested from `factory export laya` task "
                                  "%s (state %s); blocking findings at %s: %s"
                                  % (task_id, state, sha7,
                                     ", ".join(
                                         "%s:%s" % (p.get("file"),
                                                    p.get("class"))
                                         for p in payloads))),
                "added": today,
                "curated": False,
            }
            if files:
                case["files"] = files
            candidates.append(case)
    else:
        regressions = record.get("outcome_regressions") or []
        if (state == "Merged" and not regressions and plan.get("body")):
            loc = checkouts.get(repo)
            if not loc or not loc.get("checkout"):
                skips.append("task %s: no checkout for repo %r — pass "
                             "--checkout %s=<path>" % (task_id, repo, repo))
                return candidates, skips
            base = loc.get("base_branch") or "master"
            # A clean merge records no findings/verdicts, so the frozen head
            # comes from the event log (the `merged` event's sha) — see
            # harvest_head.
            head = harvest_head(record)
            if not head:
                skips.append("task %s: no head_sha recorded — not "
                             "harvestable" % task_id)
                return candidates, skips
            diff, touched, files, note = freeze_diff(
                loc["checkout"], base, head)
            if diff is None:
                skips.append("task %s: %s" % (task_id, note))
                return candidates, skips
            sha7 = str(head)[:7]
            case = {
                "id": "replay-%s-%s-%s" % (repo, sha7, prompt_slug),
                "source": "laya-export",
                "task_id": task_id,
                "repo": repo,
                "tier": record.get("tier"),
                "role": None,
                "group": "known-good",
                "head_sha": head,
                "base_branch": base,
                "plan_body": plan["body"],
                "plan_hash": plan.get("hash"),
                "diff": diff,
                "expected": {"status": "approve",
                             "findings_must_include": []},
                "evidence_note": ("harvested from `factory export laya` task "
                                  "%s: Merged with 0 blocking findings and 0 "
                                  "outcome regressions at %s" % (task_id, sha7)),
                "added": today,
                "curated": False,
            }
            if files:
                case["files"] = files
            candidates.append(case)
    return candidates, skips


def merge_cases(existing, new_rows):
    """Dedupe by id; curated:true rows are NEVER clobbered (legacy
    eval-seed rule). Non-curated existing rows are replaced by the fresh
    harvest. Returns (merged_rows, actions) preserving existing order."""
    by_id = {}
    merged = []
    for row in existing:
        rid = row.get("id")
        if rid and rid in by_id:
            continue  # first occurrence wins within the file itself
        by_id[rid] = row
        merged.append(row)
    actions = []
    for row in new_rows:
        rid = row.get("id")
        if rid in by_id:
            if by_id[rid].get("curated"):
                actions.append(("skip-curated", rid))
                continue
            idx = merged.index(by_id[rid])
            actions.append(("replace", rid))
            merged[idx] = row
            by_id[rid] = row
        else:
            actions.append(("add", rid))
            by_id[rid] = row
            merged.append(row)
    return merged, actions


def cmd_harvest(argv):
    ap = argparse.ArgumentParser(
        prog="replay_reviewers.py harvest",
        description="Freeze past factory tasks into replay cases: a "
                    "`factory export laya` file + checkouts -> capability "
                    "(blocking-finding) and known-good (clean merge) cases, "
                    "deduped by id, curated:true rows never clobbered.")
    ap.add_argument("--export", required=True,
                    help="factory export laya JSONL file")
    ap.add_argument("--checkout", action="append", default=[],
                    metavar="NAME=PATH",
                    help="repo checkout (repeatable; default: the "
                         "checkout fields in config/repos.toml)")
    ap.add_argument("--cases-out", default=CASES_PATH)
    ap.add_argument("--dry", action="store_true",
                    help="print the merge with zero writes")
    args = ap.parse_args(argv)

    checkouts = {}
    try:
        checkouts = load_registry_checkouts()
    except (OSError, ImportError, ValueError) as err:
        print("harvest: registry unreadable (%s); pass --checkout name=path"
              % err, file=sys.stderr)
    for spec in args.checkout:
        if "=" not in spec:
            print("harvest: ERROR --checkout wants name=path, got %r" % spec,
                  file=sys.stderr)
            return 2
        name, path = spec.split("=", 1)
        checkouts[name] = {"checkout": path,
                           "base_branch": (checkouts.get(name) or {}).get(
                               "base_branch") or "master"}

    if not os.path.exists(args.export):
        print("harvest: ERROR export file not found: %s" % args.export,
              file=sys.stderr)
        return 2
    records = []
    for lineno, row in read_jsonl(args.export):
        if isinstance(row, ValueError):
            print("harvest: SKIP %s:%d — malformed JSONL line (%s)"
                  % (args.export, lineno, row))
            continue
        if isinstance(row, dict) and row.get("task_id") is not None:
            records.append(row)

    today = datetime.now(timezone.utc).strftime("%Y-%m-%d")
    new_rows, skips = [], []
    for record in records:
        candidates, row_skips = harvest_candidates(record, checkouts, today)
        new_rows.extend(candidates)
        skips.extend(row_skips)
        for s in row_skips:
            print("harvest: SKIP %s" % s)
        if candidates:
            print("harvest: task %s (%s, %s) — %d candidate(s): %s"
                  % (record.get("task_id"), record.get("repo"),
                     record.get("state"), len(candidates),
                     ", ".join("%s [%s/%s]" % (c["id"], c["group"],
                                               c["role"] or "any")
                               for c in candidates)))

    existing = []
    if os.path.exists(args.cases_out):
        for lineno, row in read_jsonl(args.cases_out):
            if isinstance(row, ValueError):
                # Never rewrite a file we cannot fully read — the merged
                # output would silently drop the malformed row.
                print("harvest: ERROR %s:%d is malformed (%s) — fix it "
                      "first; refusing to rewrite the case file"
                      % (args.cases_out, lineno, row), file=sys.stderr)
                return 2
            if isinstance(row, dict) and row.get("id"):
                existing.append(row)
    merged, actions = merge_cases(existing, new_rows)
    for action, rid in actions:
        print("harvest: %-13s %s" % (action, rid))
    print("harvest: %d candidate(s), %d skip note(s), %d merged row(s) "
          "(%d add, %d replace, %d skip-curated)"
          % (len(new_rows), len(skips), len(merged),
             sum(1 for a, _ in actions if a == "add"),
             sum(1 for a, _ in actions if a == "replace"),
             sum(1 for a, _ in actions if a == "skip-curated")))

    if args.dry:
        print("harvest: DRY — zero writes (candidate rows printed above "
              "would merge into %s)" % args.cases_out)
        return 0
    if not any(action in ("add", "replace") for action, _ in actions):
        # Nothing changed (all skip-curated or zero candidates): the file
        # is already in its final shape — never touch it.
        print("harvest: nothing to write (%s unchanged)" % args.cases_out)
        return 0
    tmp = args.cases_out + ".tmp"
    with open(tmp, "w", encoding="utf-8") as fh:
        for row in merged:
            fh.write(json.dumps(row, ensure_ascii=False, sort_keys=True)
                     + "\n")
    os.replace(tmp, args.cases_out)
    print("harvest: wrote %s" % args.cases_out)
    return 0


# ------------------------------------------------------------------ main ----

def main(argv=None):
    argv = list(sys.argv[1:] if argv is None else argv)
    if argv and argv[0] == "harvest":
        return cmd_harvest(argv[1:])
    return cmd_score(argv)


if __name__ == "__main__":
    sys.exit(main())