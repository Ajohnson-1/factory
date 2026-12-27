#!/usr/bin/env python3
"""P4 modulation A/B arm: profiled-vs-vanilla through the C-M11 gate.

`scripts/replay_reviewers.py` scores OLD-vs-NEW prompt files for one
reviewer role. P4 of the modulation plan
(`plans/pi-modulator-modulation-plan-2026-12-23.md` §3 P4) changes the arm
dimension: **profiled vs vanilla** — the full behavioral modulation (the P1
prompt sections + the P2 evidence-gate contract) toggled as a unit, scored
over the SAME frozen cases, with the SAME scoring code (imported from
replay_reviewers.py, never reimplemented) and the SAME KEEP-gate semantics:

    KEEP  iff  profiled_overall >= floor
           AND  profiled_capability_passes >= vanilla_capability_passes

The capability non-regression rule is hard, and it is not boilerplate:
guidance carries a measured 2.8% pass->fail reversal risk (§9.4: 14/503
paired Workhorses runs passed unguided and failed under guidance). A
profile that trades reversals for gains must FAIL the gate — the aggregate
floor alone cannot catch a lost detection masked by a gained known-good.

What the two arms toggle (the concrete config+prompt state, traced through
the crates):

- **vanilla** — the dark state the factory ships in: no `[repos.modulation]`
  table in `config/repos.toml` (or `enabled = false`). `GatePolicy::dark()`
  (`crates/factory-orchestrator/src/gates.rs`): the P2 gates never
  evaluate, no `ModulationResolved` is recorded, and the reviewer prompt is
  the bare `prompts/<role>.md` — `review.rs` appends the gate contract ONLY
  when the gates are enabled, so a dark repo's prompt stays byte-identical
  to the pre-modulation shape. The vanilla arm here is exactly that prompt.
- **profiled** — the `[repos.modulation] enabled = true` state: the
  orchestrator resolves the profile matched to `(role, effective primary)`
  from the SHA-256-pinned `modulation/` tree (`factory-modulation::loader`:
  the pin is verified BEFORE the file is parsed; an unpinned or mismatched
  profile is a hard failure), renders the role-matched sections under the
  350-token cap (`factory-modulation::render`: sections are atomic —
  dropped whole, never truncated), and the orchestrator-owned
  round-constraint/user message carries `gates::REVIEWER_GATE_RULES` — the
  prompt-visible half of the P2 reviewer
  verdict gates (R1 runtime-claim-unverified, R2 test-only-findings, R3
  blocking-consistency), which the orchestrator then enforces mechanically
  on live runs (`gates::reviewer_evidence_gate`). Live P1 injection of the
  rendered sections is still inert (`ModulationResolved { injected: false }`
  — `flow.rs::resolve_modulation`; live injection is a P4-evidence-gated
  behavior, not a knob); this harness scores the FULL package — sections +
  gate contract — as the unit the owner would be deciding on.

The P2 enforcement half (trace cross-checks) cannot fire in a replay —
replay is inline-diff-only, there is no run trace — so what the A/B
measures is the reviewer's behavior under the contract the gates teach,
over the same frozen incidents. The implementer gates are NOT replayable at
all (they need a live run trace); per the plan they are a one-off proof run
owned by the operator, not this harness.

Instrument pinning (plan G6): the scoring rubric is replay_reviewers.py's
(`score_case` + `gate_decision`, imported unmodified); this script's own
sha, replay_reviewers.py's sha, the gate-contract text sha, the case-file
sha, and every profile pin ride the TSV report meta, so a report always
states the exact instrument that produced it. Judge-drift canaries stay
where they are (the weekly factory-eval scan); this gate watches the
POLICY.

Read-only with respect to the registry: this script NEVER reads or writes
`config/repos.toml`. The live `[repos.modulation]` table (enabled/shadow)
is the owner's deliberate decision (plan §9.9.1), gated on this evidence;
the harness scores both arms in memory and can turn modulation on nowhere.
The profile's `calibration` record is likewise never injected (P1 doctrine:
calibration is data a gate or a human reads, not prompt text).

Modes:
    ab_modulation.py --role R [--cases F] [--profile-dir DIR]
                     [--base-url U] [--model ID] [--timeout S]
                     [--min-score FLOAT|baseline]

`--role` is REQUIRED and reviewer-roles-only (correctness|security|
maintainability): replay is inline-diff-only, planner/implementer are not
replayable (the planner matches no seed profile; the implementer gates need
a live trace). `--profile-dir` defaults to the repo's `modulation/` tree;
`--model` is the scored (reviewer-class) model id — resolution matches a
profile's `match.models` globs against it, and `models = []` (the shipped
structural seed) matches any model.

Exit codes (run_eval convention — 2 outranks 1):
    0  gate KEEP
    1  gate REJECT (the TSV report is written either way)
    2  infrastructure: endpoint/model unreachable, no case file, zero
       scoreable cases, missing/invalid role, unreadable or UNPINNED
       profile tree (pin discipline is mechanical, never best-effort),
       bad args

No CI job runs this: spawns cost money; it is a pre-merge operator act,
same standing as `make replay`.
"""

import argparse
import hashlib
import json
import math
import os
import sys
import tomllib
import urllib.error
from collections import namedtuple
from datetime import datetime, timezone

_HERE = os.path.dirname(os.path.abspath(__file__))
if _HERE not in sys.path:
    sys.path.insert(0, _HERE)

# The scoring instrument is imported, never reimplemented: same rubric,
# same KEEP-gate arithmetic, same verdict-parsing mirror as the C-M11 gate.
from judge_openjev import resolve_api_key  # noqa: E402
from replay_reviewers import (  # noqa: E402
    DEFAULT_BASE_URL,
    DEFAULT_MODEL,
    DEFAULT_TIMEOUT,
    REVIEWER_ROLES,
    REVIEWER_PROMPT_FILES,
    ReplayInfraError,
    VerdictParseError,
    build_messages,
    chat,
    expected_summary,
    finding_blocks,
    gate_decision,
    load_review_guide,
    load_scoreable_cases,
    parse_reviewer,
    probe_models,
    score_case,
    write_report,
)

REPO_ROOT = os.path.dirname(_HERE)
PROMPTS_DIR = os.path.join(REPO_ROOT, "prompts")
REVIEW_GUIDE_DIR = os.path.join(REPO_ROOT, "review-guide")
MODULATION_DIR = os.path.join(REPO_ROOT, "modulation")
CASES_PATH = os.path.join(REPO_ROOT, "eval", "replay-cases.jsonl")
REPORT_DIR = os.path.join(REPO_ROOT, "eval")

# The arm dimension (P4): the dark state vs the enabled state. "vanilla"
# maps to the gate's old side, "profiled" to the new side — the KEEP-gate
# arithmetic (gate_decision) is replay_reviewers.py's, unchanged.
ARMS = ("vanilla", "profiled")

# The wire schema id (factory-modulation::PROFILE_SCHEMA) and the render
# ceiling (factory-modulation::DEFAULT_SECTION_TOKEN_CAP — the plan's
# `composition.max_turn0_tokens` ≈ 350). Mirrors; the Rust constants are
# the authority and test_ab_modulation.py pins both against the crates.
PROFILE_SCHEMA_V1 = "factory-modulation-profile/v1"
DEFAULT_SECTION_TOKEN_CAP = 350

# Python mirror of `gates::REVIEWER_GATE_RULES`
# (crates/factory-orchestrator/src/gates.rs) — the prompt-visible half of
# the P2 reviewer verdict gates, appended to the orchestrator-owned
# round-constraint/user block exactly as review.rs does when the gates are
# enabled. The mirror is the only
# Rust<->Python seam in this instrument; test_ab_modulation.py parses the
# Rust literal out of gates.rs and pins equality, so drift surfaces as a
# test FAIL, never a silently divergent arm. (The implementer counterpart,
# IMPLEMENTER_GATE_RULES, has no replayable arm and is not mirrored here.)
REVIEWER_GATE_RULES = (
    '\n'
    '## Verdict evidence gates (orchestrator-enforced)\n'
    '\n'
    '- A `changes` verdict asserting a `blocking_defect` is cross-checked against your run trace: a runtime/semantic defect claim with no executed VERIFICATION command (no build/test/repro/check run) is refused once and the round re-runs. Static reads (`git diff`, `git log`, file reads) do not verify runtime behavior — run something.\n'
    '- Findings citing only test/evidence files while the diff touches production code are refused: trace the production path from the test flaw, or cite the production defect site.\n'
    '- Severity and class must agree on blocking-ness: `blocking`/`security` severity requires class `blocking_defect`; a `changes` verdict must carry at least one finding that blocks the round; an `approve` verdict carries none. A blocking→limitation demotion is refused once — it is exactly how `blocking == 0` gets faked past the state machine.\n'
    '- A refusal cites the specific missing locus; the re-run sees the refusal message. Fix exactly what it names.\n'
)

# The profile wire shape this mirror consumes. The Rust loader enforces the
# full strict schema (`deny_unknown_fields`); the Python mirror enforces the
# same strictness over the keys it reads, so an invented key fails HERE too
# rather than being silently carried. A profile carrying a key outside these
# sets is a FAIL, never a dropped pin — re-mirror deliberately.
_KNOWN_PROFILE_KEYS = {"schema", "profile_id", "version", "match",
                       "calibration", "sections", "gates", "provenance"}
_KNOWN_MATCH_KEYS = {"roles", "models"}
_KNOWN_SECTION_KEYS = {"id", "roles", "max_tokens", "text"}
_KNOWN_CALIBRATION_KEYS = {"review_tendency", "review_dev_record"}
_KNOWN_PROVENANCE_KEYS = {"source", "authored", "references"}
_KNOWN_GATE_KEYS = {"id", "kind", "params"}
_U32_MAX = (1 << 32) - 1


class ModulationLoadError(Exception):
    """A profile-tree failure — pin, schema, or shape. ALWAYS fatal for the
    run (exit 2): the harness scores the PINNED policy or nothing; there is
    no best-effort fallback (the loader's trust model, applied)."""


RenderResult = namedtuple(
    "RenderResult", "text included dropped estimated_tokens cap")


# ------------------------------------------------------- profile loading ----

def sha256_hex(data):
    """SHA-256 lowercase hex — the same discipline as the Rust loader's
    `sha256_hex` and factory_core::plan::hash_body (stability vectors in
    the test suite)."""
    return hashlib.sha256(data).hexdigest()


def read_lock(path):
    """`lock.toml` -> {file name: sha256 hex}. Missing or malformed lock is
    a hard failure: with no lock, no profile can be proven, so nothing
    loads (the Rust loader's Lock::read doctrine). Unknown top-level tables
    are a parse failure, never a silently empty pin set."""
    try:
        with open(path, "rb") as fh:
            data = tomllib.load(fh)
    except OSError as err:
        raise ModulationLoadError("lock %s: %s" % (path, err))
    except tomllib.TOMLDecodeError as err:
        raise ModulationLoadError("lock %s is not valid TOML: %s"
                                  % (path, err))
    unknown = set(data) - {"profiles"}
    if unknown:
        raise ModulationLoadError(
            "lock %s: unknown top-level key(s) %s — a typo'd lock is a "
            "parse failure, never an empty pin set"
            % (path, ", ".join(sorted(unknown))))
    pins = data.get("profiles", {})
    if not isinstance(pins, dict):
        raise ModulationLoadError(
            "lock %s: [profiles] must be a string-to-string table" % path)
    for key, value in pins.items():
        if not isinstance(key, str) or not isinstance(value, str):
            raise ModulationLoadError(
                "lock %s: [profiles] pins must be string = string" % path)
    return pins


def _validate_str_list(value, what):
    if not isinstance(value, list) or any(not isinstance(v, str)
                                           for v in value):
        raise ModulationLoadError("%s must be a list of strings" % what)
    return value


def _reject_unknown_keys(value, known, what, file_name):
    unknown = set(value) - known
    if unknown:
        raise ModulationLoadError(
            "profile %s: unknown %s key(s) %s"
            % (file_name, what, ", ".join(sorted(unknown))))


def _validate_object(value, what, file_name):
    if not isinstance(value, dict):
        raise ModulationLoadError(
            "profile %s: %s is not an object" % (file_name, what))
    return value


def _validate_optional_string(value, what, file_name):
    # serde Option<String>: missing and null are valid; every other type is
    # not. In particular, do not coerce falsy values to a default.
    if value is not None and not isinstance(value, str):
        raise ModulationLoadError(
            "profile %s: %s must be a string or null" % (file_name, what))


def _validate_u32(value, what, file_name):
    # serde u32: booleans, floats, negatives, and values above u32::MAX are
    # load failures, not values to truncate or reinterpret.
    if (isinstance(value, bool) or not isinstance(value, int)
            or not 0 <= value <= _U32_MAX):
        raise ModulationLoadError(
            "profile %s: %s must be a u32 integer (0..%d)"
            % (file_name, what, _U32_MAX))


def _validate_section(section, file_name):
    if not isinstance(section, dict):
        raise ModulationLoadError(
            "profile %s: a section is not an object" % file_name)
    _reject_unknown_keys(section, _KNOWN_SECTION_KEYS, "section", file_name)
    for key in ("id", "text"):
        if key not in section or not isinstance(section[key], str):
            raise ModulationLoadError(
                "profile %s: section missing string field %r"
                % (file_name, key))
    if "roles" in section:
        _validate_str_list(section["roles"],
                           "profile %s: section %s roles"
                           % (file_name, section["id"]))
    if "max_tokens" in section and section["max_tokens"] is not None:
        _validate_u32(section["max_tokens"],
                      "section %s max_tokens" % section["id"], file_name)


def _validate_gate(gate, file_name):
    if not isinstance(gate, dict):
        raise ModulationLoadError(
            "profile %s: a gate is not an object" % file_name)
    _reject_unknown_keys(gate, _KNOWN_GATE_KEYS, "gate", file_name)
    for key in ("id", "kind"):
        if key not in gate or not isinstance(gate[key], str):
            raise ModulationLoadError(
                "profile %s: gate missing string field %r"
                % (file_name, key))
    if "params" in gate:
        params = gate["params"]
        if not isinstance(params, dict):
            raise ModulationLoadError(
                "profile %s: gate params must be an object" % file_name)
        if any(not isinstance(key, str) for key in params):
            raise ModulationLoadError(
                "profile %s: gate params keys must be strings" % file_name)
        # Values are serde_json::Value by design: any JSON value is valid.


def _validate_profile(value, file_name):
    """Validate the complete factory-modulation-profile/v1 wire shape.

    This mirrors every serde field, including fields the harness does not
    consume (gates, calibration, provenance). Missing fields with
    `serde(default)` remain optional; present values are validated without
    `or []`, so a falsy wrong type can never become an empty default.
    """
    if not isinstance(value, dict):
        raise ModulationLoadError(
            "profile %s: not a JSON object" % file_name)
    _reject_unknown_keys(value, _KNOWN_PROFILE_KEYS, "profile", file_name)
    for key in ("schema", "profile_id", "version", "match", "provenance"):
        if key not in value:
            raise ModulationLoadError(
                "profile %s: missing required field %r" % (file_name, key))
    if (not isinstance(value["schema"], str)
            or value["schema"] != PROFILE_SCHEMA_V1):
        raise ModulationLoadError(
            "profile %s: schema %r is not %r"
            % (file_name, value["schema"], PROFILE_SCHEMA_V1))
    profile_id = value["profile_id"]
    if not isinstance(profile_id, str) or not profile_id.strip():
        raise ModulationLoadError("profile %s: empty profile_id" % file_name)
    _validate_u32(value["version"], "version", file_name)

    match = _validate_object(value["match"], "match", file_name)
    _reject_unknown_keys(match, _KNOWN_MATCH_KEYS, "match", file_name)
    for key in ("roles", "models"):
        if key in match:
            _validate_str_list(match[key],
                               "profile %s: match.%s" % (file_name, key))

    if "calibration" in value and value["calibration"] is not None:
        calibration = _validate_object(value["calibration"], "calibration",
                                       file_name)
        _reject_unknown_keys(calibration, _KNOWN_CALIBRATION_KEYS,
                             "calibration", file_name)
        for key in ("review_tendency", "review_dev_record"):
            if key in calibration:
                _validate_optional_string(calibration[key],
                                          "calibration.%s" % key, file_name)

    sections = value.get("sections", [])
    if not isinstance(sections, list):
        raise ModulationLoadError(
            "profile %s: sections must be a list" % file_name)
    for section in sections:
        _validate_section(section, file_name)

    gates = value.get("gates", [])
    if not isinstance(gates, list):
        raise ModulationLoadError(
            "profile %s: gates must be a list" % file_name)
    for gate in gates:
        _validate_gate(gate, file_name)

    provenance = _validate_object(value["provenance"], "provenance",
                                  file_name)
    _reject_unknown_keys(provenance, _KNOWN_PROVENANCE_KEYS,
                         "provenance", file_name)
    if "source" not in provenance or not isinstance(provenance["source"], str):
        raise ModulationLoadError(
            "profile %s: provenance.source must be a string" % file_name)
    if "authored" in provenance:
        _validate_optional_string(provenance["authored"],
                                  "provenance.authored", file_name)
    if "references" in provenance:
        _validate_str_list(provenance["references"],
                           "profile %s: provenance.references" % file_name)


def load_profiles(profile_dir):
    """Every profile under `profile_dir/profiles/*.json`, pin-verified
    BEFORE parse, in deterministic (file-name) order — the Python mirror of
    `factory_modulation::loader::load`. Every failure mode is fatal:
    missing lock, unpinned file, pin mismatch, schema violation, duplicate
    profile_id, empty profiles dir. Returns the profile dicts with two
    harness-side annotations attached (`_source_file`, `_source_sha256` —
    never wire fields; the Rust loader's return has no such keys)."""
    pins = read_lock(os.path.join(profile_dir, "lock.toml"))
    profiles_dir = os.path.join(profile_dir, "profiles")
    try:
        names = sorted(name for name in os.listdir(profiles_dir)
                       if name.endswith(".json")
                       and os.path.isfile(os.path.join(profiles_dir, name)))
    except OSError as err:
        raise ModulationLoadError(
            "modulation dir %s: %s" % (profiles_dir, err))
    if not names:
        raise ModulationLoadError(
            "no *.json profiles found in %s — an empty registry is a "
            "failure, not a dark launch" % profiles_dir)
    profiles, seen = [], {}
    for name in names:
        path = os.path.join(profiles_dir, name)
        try:
            with open(path, "rb") as fh:
                data = fh.read()
        except OSError as err:
            raise ModulationLoadError("profile %s: %s" % (path, err))
        actual = sha256_hex(data)
        pin = pins.get(name)
        if pin is None:
            raise ModulationLoadError(
                "profile file %s has no SHA-256 pin in the lock — refusing "
                "to trust an unpinned profile" % path)
        if pin != actual:
            raise ModulationLoadError(
                "profile %s does not match its pin: lock says %s, file "
                "hashes to %s" % (path, pin, actual))
        # Pin confirmed: the bytes are the pinned bytes — now parse.
        try:
            value = json.loads(data.decode("utf-8"))
        except (ValueError, UnicodeDecodeError) as err:
            raise ModulationLoadError(
                "profile %s is not valid UTF-8/JSON for the v1 schema: %s"
                % (path, err))
        _validate_profile(value, name)
        profile_id = value["profile_id"]
        if profile_id in seen:
            raise ModulationLoadError(
                "duplicate profile_id %r: %s and %s"
                % (profile_id, seen[profile_id], path))
        seen[profile_id] = path
        value["_source_file"] = name
        value["_source_sha256"] = actual
        profiles.append(value)
    return profiles


# ------------------------------------------------- resolve + render mirrors ----

def wildcard_match(pattern, text):
    """`*`-wildcard match over code points (factory-modulation::resolve's
    `wildcard_match`, ported): `*` = any run of characters including empty,
    backtracking on the most recent star; no other metacharacters (a
    profile glob is not a regex — the plan's no-user-regexes rule)."""
    p = t = 0
    star_p = None
    star_t = 0
    n_pat, n_txt = len(pattern), len(text)
    while t < n_txt:
        if p < n_pat and pattern[p] == text[t]:
            p += 1
            t += 1
        elif p < n_pat and pattern[p] == "*":
            star_p, star_t = p, t
            p += 1
        elif star_p is not None:
            p = star_p + 1
            star_t += 1
            t = star_t
        else:
            return False
    return all(c == "*" for c in pattern[p:])


def resolve(profiles, role, model):
    """The first profile (file-name order) whose `match` selects
    `(role, model)` — the `factory_modulation::resolve` mirror. `roles`
    empty = any; `models` empty = any (including an unpinned host-default
    role); a non-empty `models` list requires the model to match one of the
    `*`-globs. In replay the scored model id is the honest analogue of the
    live effective primary."""
    for profile in profiles:
        match = profile.get("match", {})
        roles = match.get("roles", [])
        models = match.get("models", [])
        if roles and role not in roles:
            continue
        if not models:
            return profile
        if model is not None and any(wildcard_match(g, model)
                                      for g in models):
            return profile
    return None


def estimate_tokens(text):
    """`chars / 4` ceiling, min 1 for non-empty, 0 for empty —
    `factory_modulation::render::estimate_tokens` (an approximation; the
    cap is a context-budget guardrail, not a billing figure)."""
    n = len(text)
    if n == 0:
        return 0
    return (n + 3) // 4


def render(profile, role, cap=None):
    """Role-matched sections joined by a blank line under the render cap —
    the `factory_modulation::render` mirror. Sections are atomic: one that
    does not fit (its own `max_tokens` or the remaining budget) is DROPPED
    whole, never truncated; declaration order is preserved (greedy skip —
    a later smaller section still fits after a drop). Role-mismatched
    sections are skipped silently: they were never this role's to inject."""
    cap = DEFAULT_SECTION_TOKEN_CAP if cap is None else cap
    parts, included, dropped = [], [], []
    used = 0
    for section in profile.get("sections", []):
        roles = section.get("roles", [])
        if roles and role not in roles:
            continue
        est = estimate_tokens(section["text"])
        section_cap = section.get("max_tokens")
        if section_cap is not None and est > section_cap:
            dropped.append((section["id"], "over_section_cap"))
            continue
        if used + est > cap:
            dropped.append((section["id"], "over_remaining_budget"))
            continue
        used += est
        parts.append(section["text"])
        included.append(section["id"])
    return RenderResult("\n\n".join(parts), included, dropped, used, cap)


# ------------------------------------------------------------- arm build ----

def build_arm_prompts(role, base_prompt, profiles, model):
    """(system-prompts, meta) — arm -> role-prompt text, plus report meta.

    vanilla: `base_prompt` byte-identical (the dark state — review.rs
    appends nothing when the gates are dark).

    profiled: `base_prompt` + the rendered P1 sections of the profile
    resolved for `(role, model)` (when one resolves and something fits the
    cap). The P2 gate contract is NOT appended here: review.rs appends
    `REVIEWER_GATE_RULES` to the orchestrator-owned round-constraint string,
    which replay sends as the USER message. `build_arm_message` below puts
    it there, after the replay constraint block, rather than moving it into
    the system prompt ahead of replay's no-tools instruction. The enabled
    state carries the gate contract even when no profile resolves (the gates
    are policy-gated on `enabled`, not on a match).

    The calibration record is never injected (P1 doctrine)."""
    matched = resolve(profiles, role, model)
    profiled = base_prompt
    if matched is None:
        meta = {
            "resolved_profile": None,
            "resolved_source": "none — no profile matches (role=%r, "
                               "model=%r); the enabled state still carries "
                               "the gate contract" % (role, model),
            "included": [], "dropped": [], "estimated_tokens": 0,
            "cap": DEFAULT_SECTION_TOKEN_CAP,
        }
    else:
        render_result = render(matched, role, None)
        if render_result.text:
            profiled += ("\n\n## Behavioral modulation (profile `%s`)\n\n"
                         "%s\n" % (matched["profile_id"], render_result.text))
        meta = {
            "resolved_profile": matched["profile_id"],
            "resolved_source": "%s (file %s, sha256 %s)" % (
                matched["profile_id"], matched["_source_file"],
                matched["_source_sha256"]),
            "included": render_result.included,
            "dropped": render_result.dropped,
            "estimated_tokens": render_result.estimated_tokens,
            "cap": render_result.cap,
        }
    prompts = {"vanilla": base_prompt, "profiled": profiled}
    return prompts, meta


def build_arm_message(case, arm, prompts, review_guide):
    """Build one arm's messages with the live P2 placement preserved.

    The structural `constraint_suffix` boundary in replay's user-block
    builder is the insertion point: after acceptance criteria and before
    replay-only frozen-diff/full-file/review-guide sections. No user text
    (including a plan-body heading) is searched or interpreted. Vanilla
    uses the default empty suffix and is exactly replay's messages.
    """
    suffix = REVIEWER_GATE_RULES if arm == "profiled" else ""
    return build_messages(case, prompts[arm], review_guide,
                          constraint_suffix=suffix)


def hash_review_guide(docs):
    """SHA-256 of a deterministic, sorted (name, content) guide payload."""
    payload = json.dumps(sorted(docs), ensure_ascii=False,
                         separators=(",", ":")).encode("utf-8")
    return sha256_hex(payload)


def _file_sha(path):
    try:
        with open(path, "rb") as fh:
            return sha256_hex(fh.read())
    except OSError:
        return "unreadable"


# ------------------------------------------------------------ score mode ----

def build_parser():
    ap = argparse.ArgumentParser(
        prog="ab_modulation.py",
        description="P4 modulation A/B: profiled (P1 sections + P2 "
                    "reviewer-gate contract) vs vanilla (dark prompt state) "
                    "over the C-M11 frozen cases, same scoring, same KEEP "
                    "gate.")
    ap.add_argument("--role", default=None,
                    help="REQUIRED reviewer role to score "
                         "(correctness|security|maintainability)")
    ap.add_argument("--cases", default=CASES_PATH,
                    help="case file (default eval/replay-cases.jsonl)")
    ap.add_argument("--profile-dir", default=MODULATION_DIR,
                    help="modulation tree (lock.toml + profiles/; default "
                         "the repo's modulation/) — read-only, pinned")
    ap.add_argument("--base-url", default=DEFAULT_BASE_URL)
    ap.add_argument("--model", default=DEFAULT_MODEL)
    ap.add_argument("--timeout", type=float, default=DEFAULT_TIMEOUT)
    ap.add_argument("--min-score", default="baseline",
                    help="FLOAT absolute bar, or 'baseline' (default: keep "
                         "iff the profiled score did not drop vs vanilla)")
    return ap


def cmd(argv):
    args = build_parser().parse_args(argv)

    role = args.role
    if role is None:
        print("ab: ERROR --role is required (correctness|security|"
              "maintainability) — the arm dimension is the modulation "
              "state, not a prompt diff, so there is nothing to auto-"
              "resolve", file=sys.stderr)
        return 2
    if role not in REVIEWER_ROLES:
        print("ab: ERROR replay is reviewer-roles-only (%s); %r is not a "
              "replayable reviewer role"
              % ("/".join(REVIEWER_ROLES), role), file=sys.stderr)
        return 2

    floor = None
    if args.min_score != "baseline":
        try:
            floor = float(args.min_score)
        except (ValueError, OverflowError):
            print("ab: ERROR --min-score must be a float or 'baseline', "
                  "got %r" % args.min_score, file=sys.stderr)
            return 2
        if not math.isfinite(floor):
            print("ab: ERROR --min-score must be a finite float or "
                  "'baseline', got %r" % args.min_score, file=sys.stderr)
            return 2

    prompt_file = REVIEWER_PROMPT_FILES[role]
    prompt_path = os.path.join(PROMPTS_DIR, prompt_file)
    if not os.path.exists(prompt_path):
        print("ab: ERROR prompt file not found: %s" % prompt_path,
              file=sys.stderr)
        return 2
    with open(prompt_path, "r", encoding="utf-8") as fh:
        base_prompt = fh.read()
    base_prompt_sha = _file_sha(prompt_path)

    # The pinned profile tree — a pin failure is fatal (exit 2), never a
    # fallback to "score what parsed".
    try:
        profiles = load_profiles(args.profile_dir)
    except ModulationLoadError as err:
        print("ab: ERROR modulation tree — %s" % err, file=sys.stderr)
        return 2

    prompts, arm_meta = build_arm_prompts(role, base_prompt, profiles,
                                          args.model)
    if arm_meta["resolved_profile"]:
        print("ab: profiled arm = %s + sections %s; gate contract in user "
              "constraint block (profile %s)"
              % (prompt_path,
                 ", ".join(arm_meta["included"]) or "(none included)",
                 arm_meta["resolved_source"]))
    else:
        print("ab: profiled arm = %s; gate contract in user constraint "
              "block (%s)" % (prompt_path, arm_meta["resolved_source"]))
    print("ab: vanilla arm = %s (dark state, byte-identical)" % prompt_path)

    try:
        scoreable, skips, broken = load_scoreable_cases(args.cases, role)
    except ReplayInfraError as err:
        print("ab: ERROR %s" % err, file=sys.stderr)
        return 2
    for cid, reason in skips:
        print("ab: SKIP %s — %s" % (cid, reason))
    for cid, reason in broken:
        print("ab: FAIL %s — %s" % (cid, reason))
    if not scoreable:
        print("ab: ERROR zero scoreable cases in %s for role %r "
              "(curated:true, group matches, role matches)"
              % (args.cases, role), file=sys.stderr)
        return 2

    api_key = os.environ.get("FACTORY_LLM_API_KEY", "").strip() \
        or resolve_api_key()
    try:
        served = probe_models(args.base_url, api_key)
    except (urllib.error.URLError, OSError, ValueError) as err:
        print("ab: ERROR — model endpoint unreachable at %s/models: %s"
              % (args.base_url, err), file=sys.stderr)
        return 2
    if args.model not in served:
        print("ab: ERROR — model %r is not served at %s (available: %s)"
              % (args.model, args.base_url,
                 ", ".join(sorted(i for i in served if i)) or "?"),
              file=sys.stderr)
        return 2
    print("ab: reviewer-class model %s up at %s (role %s)"
          % (args.model, args.base_url, role))

    review_guide = load_review_guide(REVIEW_GUIDE_DIR)
    review_guide_sha = hash_review_guide(review_guide)
    message_sha = {arm: hashlib.sha256() for arm in ARMS}
    results = {arm: [] for arm in ARMS}
    # Malformed/broken case-file entries count FAIL for BOTH arms (equal
    # handicap; run_eval FAIL convention, same as the replay scorer).
    for cid, reason in broken:
        for arm in ARMS:
            results[arm].append({
                "case_id": cid, "group": None, "role": role, "side": arm,
                "status": "", "n_findings": "", "n_blocking": "",
                "pass": False, "expected": "", "note": reason,
            })

    for lineno, case in scoreable:
        for arm in ARMS:
            messages = build_arm_message(case, arm, prompts, review_guide)
            message_payload = json.dumps(
                {"case_id": case.get("id", "<no id>"), "messages": messages},
                ensure_ascii=False, sort_keys=True, separators=(",", ":"))
            message_sha[arm].update(message_payload.encode("utf-8"))
            message_sha[arm].update(b"\n")
            note, passed, verdict = "", False, None
            try:
                content = chat(args.base_url, args.model, api_key, messages,
                               args.timeout)
            except (urllib.error.URLError, OSError, ValueError, KeyError,
                    TypeError) as err:
                note = "chat call failed: %s" % err
            else:
                try:
                    verdict = parse_reviewer(content, role,
                                             case["head_sha"])
                except VerdictParseError as err:
                    note = str(err)
            if verdict is not None:
                passed, verdict_note = score_case(case, verdict)
                note = verdict_note
            results[arm].append({
                "case_id": case.get("id", "<no id>"),
                "group": case.get("group"),
                "role": role,
                "side": arm,
                "status": verdict["status"] if verdict else "PARSE-ERROR",
                "n_findings": len(verdict["findings"]) if verdict else "",
                "n_blocking": (sum(1 for f in verdict["findings"]
                                   if finding_blocks(f)) if verdict else ""),
                "pass": passed,
                "expected": expected_summary(case),
                "note": note,
            })
            print("ab: %s %s %s — %s"
                  % ("PASS" if passed else "FAIL", arm,
                     case.get("id", "<no id>"), note))

    def tally(arm):
        rows = results[arm]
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

    vanilla_t, profiled_t = tally("vanilla"), tally("profiled")
    eff_floor = (vanilla_t["overall"] if floor is None else floor)
    # The KEEP gate is replay_reviewers.py's, unchanged: profiled (new)
    # over vanilla (old), floor + the capability anti-mask rule.
    keep, reasons = gate_decision(profiled_t["overall"],
                                  vanilla_t["overall"],
                                  profiled_t["cap_passes"],
                                  vanilla_t["cap_passes"], eff_floor)

    # Reversal report (not a gate change — the gate above already fails a
    # profile that loses detections): the cases that flipped per arm, so
    # the operator can see WHERE the 2.8% reversal risk landed.
    by_id = {}
    for arm in ARMS:
        for row in results[arm]:
            by_id.setdefault(row["case_id"], {})[arm] = row["pass"]
    regressions = sorted(cid for cid, p in by_id.items()
                         if p.get("vanilla") and not p.get("profiled"))
    gains = sorted(cid for cid, p in by_id.items()
                   if not p.get("vanilla") and p.get("profiled"))

    with open(args.cases, "rb") as fh:
        cases_sha = sha256_hex(fh.read())
    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    report_path = os.path.join(REPORT_DIR,
                               "ab-modulation-report-%s.tsv" % stamp)
    profile_tree = ", ".join(
        "%s:%s" % (p["_source_file"], p["_source_sha256"])
        for p in profiles)
    meta = [
        ("generated", datetime.now(timezone.utc).isoformat()),
        ("instrument",
         "scripts/ab_modulation.py (P4 modulation A/B) + "
         "scripts/replay_reviewers.py scoring (imported, unmodified)"),
        ("instrument_sha256",
         "ab=%s replay=%s" % (_file_sha(os.path.join(_HERE,
                                                      "ab_modulation.py")),
                              _file_sha(os.path.join(_HERE,
                                                     "replay_reviewers.py")))),
        ("base_url", args.base_url),
        ("model", args.model),
        ("role", role),
        ("cases_file", args.cases),
        ("cases_sha256", cases_sha),
        ("base_prompt_file", prompt_path),
        ("base_prompt_sha256", base_prompt_sha),
        ("review_guide_sha256", review_guide_sha),
        ("arm_messages_sha256",
         "vanilla=%s profiled=%s" % (message_sha["vanilla"].hexdigest(),
                                      message_sha["profiled"].hexdigest())),
        ("profile_dir", args.profile_dir),
        ("profile_tree_pinned", profile_tree),
        ("resolved_profile", arm_meta["resolved_source"]),
        ("sections_included",
         ", ".join(arm_meta["included"]) or "none"),
        ("sections_dropped",
         ", ".join("%s(%s)" % (sid, why)
                   for sid, why in arm_meta["dropped"]) or "none"),
        ("render", "estimated %d tokens <= cap %d"
         % (arm_meta["estimated_tokens"], arm_meta["cap"])),
        ("gate_rules", "sha256 %s (mirror of gates::REVIEWER_GATE_RULES)"
         % sha256_hex(REVIEWER_GATE_RULES.encode("utf-8"))),
        ("min_score", args.min_score),
        ("floor", "baseline=vanilla overall %.4f" % vanilla_t["overall"]
         if floor is None else "%.4f" % floor),
        ("vanilla", "overall %d/%d, capability %d/%d, known-good %d/%d"
         % (vanilla_t["passes"], vanilla_t["total"],
            vanilla_t["cap_passes"], vanilla_t["cap_total"],
            vanilla_t["kg_passes"], vanilla_t["kg_total"])),
        ("profiled", "overall %d/%d, capability %d/%d, known-good %d/%d"
         % (profiled_t["passes"], profiled_t["total"],
            profiled_t["cap_passes"], profiled_t["cap_total"],
            profiled_t["kg_passes"], profiled_t["kg_total"])),
        ("reversals",
         "vanilla-pass->profiled-fail: %d%s; vanilla-fail->profiled-pass: "
         "%d%s"
         % (len(regressions),
            " (%s)" % ", ".join(regressions) if regressions else "",
            len(gains),
            " (%s)" % ", ".join(gains) if gains else "")),
        ("gate", "KEEP" if keep else "REJECT"),
    ]
    rows = [r for arm in ARMS for r in results[arm]]
    try:
        write_report(report_path, meta, rows)
    except OSError as err:
        print("ab: WARNING — report not written (%s)" % err,
              file=sys.stderr)

    print("ab: vanilla overall %d/%d (capability %d/%d, known-good %d/%d) "
          "— profiled overall %d/%d (capability %d/%d, known-good %d/%d)"
          % (vanilla_t["passes"], vanilla_t["total"],
             vanilla_t["cap_passes"], vanilla_t["cap_total"],
             vanilla_t["kg_passes"], vanilla_t["kg_total"],
             profiled_t["passes"], profiled_t["total"],
             profiled_t["cap_passes"], profiled_t["cap_total"],
             profiled_t["kg_passes"], profiled_t["kg_total"]))
    print("ab: reversals — vanilla-pass->profiled-fail: %d (%s); "
          "vanilla-fail->profiled-pass: %d (%s)"
          % (len(regressions), ", ".join(regressions) or "-",
             len(gains), ", ".join(gains) or "-"))
    if keep:
        print("gate: KEEP — profiled overall %.4f >= floor %.4f (%s); "
              "capability %d >= %d"
              % (profiled_t["overall"], eff_floor, args.min_score,
                 profiled_t["cap_passes"], vanilla_t["cap_passes"]))
        print("ab: report %s" % report_path)
        return 0
    print("gate: REJECT — %s" % "; ".join(reasons))
    print("ab: report %s" % report_path)
    return 1


# ------------------------------------------------------------------ main ----

def main(argv=None):
    return cmd(list(sys.argv[1:] if argv is None else argv))


if __name__ == "__main__":
    sys.exit(main())
