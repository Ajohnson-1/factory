//! Trace redaction + retention (docs/specs/11A §6): secrets are scrubbed
//! from a trace body BEFORE it reaches disk/insert, and traces of
//! `Interrupted` runs and `Cancelled` tasks purge after 30 days (the
//! Merged/Rejected/Escalated corpus is kept). Pure and deterministic —
//! the same text plus the same secret inventory redacts byte-for-byte, so
//! the redactor is unit-testable with zero IO. factory-store deliberately
//! does NOT depend on factory-verify, and no regex crate is added anywhere:
//! the pattern matchers are adapted from factory-verify's hand-rolled
//! 8A §5 matchers (same recognition semantics, applied exhaustively over a
//! whole body instead of first-hit per added diff line).

use chrono::{DateTime, TimeDelta, Utc};
use rusqlite::params_from_iter;

use factory_core::state::TaskState;

use crate::{RunStatusName, Store, StoreError};

/// Exact-value replacement floor: shorter strings are too common in prose
/// and identifiers to black out (a 4-char "secret" would shred every trace
/// that mentions the word).
const MIN_SECRET_LEN: usize = 8;

/// Retention window for purgeable traces (11A §6): `Interrupted` runs and
/// runs of `Cancelled` tasks, 30 days after the run finished.
pub const TRACE_RETENTION_DAYS: i64 = 30;

/// Redact a trace body against the secret inventory `values` of
/// (name, value) pairs (11A §6; values are the registry secret names —
/// `RepoConfig::secrets` — resolved against daemon env, plus minted token
/// contents). Three deterministic passes, in this order:
///
/// 1. exact-value replacement: every occurrence of every value of length
///    ≥ 8 (case-SENSITIVE) becomes `[redacted:<name>]`. Longer values are
///    replaced first, so a secret containing another is never split by the
///    shorter replacement.
/// 2. inventory-name key/value lines: every case-insensitive occurrence of
///    a NAME followed by optional spaces, an optional quote (the JSONL
///    trace shape `"NAME":"value"`; finding 8), optional spaces, `:` or
///    `=`, optional spaces, an optional quote, and a value run — the
///    maximal non-whitespace run, STOPPED at the matching quote when an
///    opening quote started the value (round-2 item 6: compact JSONL lines
///    must keep every field after the secret) — has the VALUE RUN replaced
///    with `[redacted:<name>]` — the NAME survives (it is the config
///    surface, not the secret), the surrounding quotes survive, an empty
///    value is skipped. Catches values written inline that are absent
///    from, or too short for, pass 1.
/// 3. the four 8A §5 secret patterns (adapted from factory-verify's
///    matchers: `gh[pousr]_<20+ alnum>`, `AKIA<16 upper/digit>`,
///    `-----BEGIN [A-Z ]*PRIVATE KEY-----`, `(api[_-]?key|secret|token|
///    password)` + `:`/`=` + quoted 8+ run, case-insensitive key): every
///    match span is replaced with `[redacted:pattern]` — a pattern hit has
///    no inventory name to credit. The PEM matcher runs TEXT-level:
///    complete `-----BEGIN … PRIVATE KEY-----`…`-----END … PRIVATE
///    KEY-----` blocks collapse BEGIN..END inclusive (the body is the key
///    material; header-only redaction left every body byte in the corpus,
///    finding 9); a block truncated before its END line redacts the header
///    only, per the line-local matcher — the extent of a truncated key is
///    unknowable.
pub fn redact(text: &str, values: &[(&str, &str)]) -> String {
    let out = exact_values(text, values);
    let out = named_kv(&out, values);
    pattern_secrets(&out)
}

/// Pass 1: exact value substitution, longest value first (stable within a
/// length, so equal-length inventories redact in listed order).
fn exact_values(text: &str, values: &[(&str, &str)]) -> String {
    let mut ordered: Vec<(&str, &str)> = values
        .iter()
        .copied()
        .filter(|(_, value)| value.len() >= MIN_SECRET_LEN)
        .collect();
    ordered.sort_by_key(|pair| std::cmp::Reverse(pair.1.len()));
    let mut out = text.to_string();
    for (name, value) in ordered {
        out = out.replace(value, &format!("[redacted:{name}]"));
    }
    out
}

/// Pass 2, whole text: names are env-style identifiers, so every match is
/// line-local; process the text line by line, names in inventory order.
fn named_kv(text: &str, values: &[(&str, &str)]) -> String {
    let mut out = text.to_string();
    for (name, _) in values {
        if name.is_empty() {
            continue;
        }
        out = out
            .split_inclusive('\n')
            .map(|chunk| named_line(chunk, name))
            .collect();
    }
    out
}

/// One line, one inventory name: case-insensitive NAME occurrences with an
/// assignment tail; the token run becomes `[redacted:<name>]`, the NAME and
/// everything else stay byte-identical. Gaps around `:`/`=` are spaces and
/// tabs only (never newlines — a value never redacts "downward").
fn named_line(line: &str, name: &str) -> String {
    let hay = line.to_ascii_lowercase();
    let needle = name.to_ascii_lowercase();
    let (h, n) = (hay.as_bytes(), needle.as_bytes());
    let mut out = String::new();
    let mut done = 0usize;
    let mut at = 0usize;
    while let Some(hit) = find_from(h, n, at) {
        let after_name = hit + n.len();
        let j = skip_gaps(h, after_name);
        // One optional quote may sit between the NAME and the delimiter
        // (M4-review finding 8): the trace JSONL writes
        // `"NAME":"value"` and `"NAME" : "value"`, where the name's
        // closing quote used to fail the delimiter test outright — a
        // quoted JSONL key escaped pass 2 entirely whenever its value was
        // absent from the inventory (pass 1's exact replace). Gaps stay
        // spaces/tabs only; a SECOND quote is a different token and still
        // fails the delimiter test.
        let j = if j < h.len() && (h[j] == b'\'' || h[j] == b'"') {
            skip_gaps(h, j + 1)
        } else {
            j
        };
        if j < h.len() && (h[j] == b':' || h[j] == b'=') {
            let j = skip_gaps(h, j + 1);
            // An opening quote is HONORED as a closer (round-2 item 6): the
            // trace corpus is JSONL, and the old maximal non-whitespace run
            // past `"NAME":"` swallowed the closing quote and every field
            // after it on a compact line — `"NAME":"abc","model":"opus"`
            // lost `,"model":"opus"}` to the redaction tag. A quoted value
            // ends at its matching quote; an unquoted value still ends
            // only at whitespace (prose `NAME=value tail` is unchanged).
            let quote = if j < h.len() && (h[j] == b'\'' || h[j] == b'"') {
                Some(h[j])
            } else {
                None
            };
            let start = j + usize::from(quote.is_some());
            let mut j = start;
            while j < h.len() && !h[j].is_ascii_whitespace() && Some(h[j]) != quote {
                j += 1;
            }
            if j > start {
                out.push_str(&line[done..start]);
                out.push_str(&format!("[redacted:{name}]"));
                done = j;
            }
            at = j; // progress: j >= start > after_name > hit
        } else {
            at = hit + 1;
        }
    }
    out.push_str(&line[done..]);
    out
}

fn find_from(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    hay.get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| from + p)
}

fn skip_gaps(b: &[u8], mut j: usize) -> usize {
    while j < b.len() && (b[j] == b' ' || b[j] == b'\t') {
        j += 1;
    }
    j
}

/// Pass 3, whole text: the gh/AWS/kv matchers are line-local (same
/// per-line semantics as factory-verify's `secret_on_added_line`), so scan
/// line by line — EXCEPT PEM, which is text-level (finding 9): a private
/// key's base64 body spans lines, and line-local redaction replaced only
/// the `-----BEGIN … PRIVATE KEY-----` header while `redact()` promises
/// the KEY MATERIAL is gone. Complete BEGIN..END blocks are collapsed
/// first (BEGIN..END INCLUSIVE → one `[redacted:pattern]`; the newline
/// after the END marker survives); the line-local header matcher then
/// still runs over what is left, which is exactly what covers a stream
/// truncated before its END line — the header redacts, and the remaining
/// body lines stay, because the extent of a truncated key is unknowable
/// and inventing one would eat corpus prose.
fn pattern_secrets(text: &str) -> String {
    let collapsed = collapse_pem_blocks(text);
    collapsed.split_inclusive('\n').map(pattern_line).collect()
}

/// Complete (or truncated) PEM private-key blocks in `text`, as
/// `(start, end)` byte spans covering `-----BEGIN [A-Z ]*PRIVATE
/// KEY-----` through the matching `-----END [A-Z ]*PRIVATE KEY-----`
/// inclusive. The label guards (uppercase/space only) are the
/// line-local header matcher's, applied to both markers. Round-2
/// item 7, two hardenings:
///
/// - the END label must EQUAL the BEGIN label (key material is
///   label-specific — an RSA body cannot end with an EC marker), and a
///   non-matching `-----END …-----` is SCANNED PAST, not treated as the
///   block's end: the old single-shot look took the first structurally
///   valid END, so an interleaved foreign END marker inside the body made
///   the pair "mismatched", the block was abandoned, and the key body
///   leaked redaction-free;
/// - a BEGIN whose matching END sits more than [`PEM_MAX_BLOCK_LINES`]
///   lines away is welded into a block only when every intervening
///   line is base64-shaped (key material, however long) — unbounded
///   forward scanning could otherwise weld a BEGIN in prose to an END
///   kilobytes later and redact everything between, eating the corpus
///   around the key.
///
/// Truncated blocks (PR #34 review, fail-open fix): a BEGIN with no
/// matching END still redacts the header AND every following
/// base64-shaped body line — a stream cut mid-key must not leave the
/// partial key material in the corpus. The run stops at the first
/// non-base64 line (prose survives untouched).
fn pem_block_spans(text: &str) -> Vec<(usize, usize)> {
    const BEGIN: &str = "-----BEGIN ";
    const END: &str = "-----END ";
    const KEY_TAIL: &str = "PRIVATE KEY-----";
    let label_ok = |s: &str| s.bytes().all(|c| c.is_ascii_uppercase() || c == b' ');
    let mut spans = Vec::new();
    let mut at = 0;
    while let Some(hit) = text[at..].find(BEGIN) {
        let i = at + hit;
        let rest = &text[i + BEGIN.len()..];
        let header_end = match rest.find(KEY_TAIL) {
            Some(j) if label_ok(&rest[..j]) => {
                let header_end = i + BEGIN.len() + j + KEY_TAIL.len();
                (header_end, &text[i + BEGIN.len()..i + BEGIN.len() + j])
            }
            _ => {
                at = i + 1;
                continue;
            }
        };
        let (header_end, begin_label) = header_end;
        // Forward scan for the END whose label equals the BEGIN's; stray
        // or foreign END markers are skipped, not fatal.
        let mut found: Option<(usize, usize)> = None;
        let mut search = header_end;
        while let Some(k) = text[search..].find(END) {
            let e = search + k;
            let tail = &text[e + END.len()..];
            if let Some(m) = tail.find(KEY_TAIL) {
                let label = &tail[..m];
                if label_ok(label) && label == begin_label {
                    found = Some((e, e + END.len() + m + KEY_TAIL.len()));
                    break;
                }
            }
            search = e + END.len();
        }
        fn is_b64_line(line: &str) -> bool {
            let t = line.trim();
            t.len() >= 4
                && t.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'+' || c == b'/' || c == b'=')
        }
        match found {
            Some((end_start, end))
                if text[i..end].lines().count() <= PEM_MAX_BLOCK_LINES
                    || text[header_end..end_start]
                        .lines()
                        .filter(|l| !l.trim().is_empty())
                        .all(is_b64_line) =>
            {
                spans.push((i, end));
                at = end;
            }
            // No usable END (truncated stream, or a far END across
            // prose): redact the header plus the base64-shaped body
            // run that follows it — never the header alone.
            _ => {
                let mut span_end = header_end;
                let mut pos = match text[header_end..].find('\n') {
                    Some(k) => header_end + k + 1,
                    None => {
                        spans.push((i, span_end));
                        at = header_end;
                        continue;
                    }
                };
                let mut lines = 0usize;
                while lines < 512 && pos < text.len() {
                    let line_end = text[pos..]
                        .find('\n')
                        .map(|k| pos + k)
                        .unwrap_or(text.len());
                    if !is_b64_line(&text[pos..line_end]) {
                        break;
                    }
                    span_end = line_end;
                    lines += 1;
                    pos = line_end + 1;
                }
                spans.push((i, span_end));
                at = span_end.max(header_end);
            }
        }
    }
    spans
}

/// Distance bound for a PEM block, in lines (round-2 item 7): the largest
/// real private key body (RSA-8192) is ~50 lines; 128 keeps a comfortable
/// margin while refusing the pathological BEGIN…far-END weld.
const PEM_MAX_BLOCK_LINES: usize = 128;

fn collapse_pem_blocks(text: &str) -> String {
    let spans = pem_block_spans(text);
    if spans.is_empty() {
        return text.to_string();
    }
    let mut out = String::new();
    let mut last = 0usize;
    for (start, end) in spans {
        if start < last {
            continue; // overlapped (nested BEGIN before any END)
        }
        out.push_str(&text[last..start]);
        out.push_str("[redacted:pattern]");
        last = end;
    }
    out.push_str(&text[last..]);
    out
}

/// Every pattern hit on one line replaced with `[redacted:pattern]`.
/// Matcher spans are collected from all six matchers, sorted, and applied
/// right-anchored; a span overlapping an earlier accepted one is dropped
/// (e.g. a gh token inside a quoted `token = "..."` is covered by the
/// wider kv span). Line content matches verify's per-line input exactly
/// once the trailing newline is withheld, so recognition is identical.
fn pattern_line(line: &str) -> String {
    let (body, nl) = match line.strip_suffix('\n') {
        Some(b) => (b, "\n"),
        None => (line, ""),
    };
    let mut spans = gh_token_spans(body);
    spans.extend(github_pat_spans(body));
    spans.extend(sk_token_spans(body));
    spans.extend(aws_key_spans(body));
    spans.extend(private_key_spans(body));
    spans.extend(secret_kv_spans(body));
    spans.sort();
    let mut out = String::new();
    let mut last = 0usize;
    for (start, end) in spans {
        if start < last {
            continue; // overlapped by the previously accepted span
        }
        out.push_str(&body[last..start]);
        out.push_str("[redacted:pattern]");
        last = end;
    }
    out.push_str(&body[last..]);
    out.push_str(nl);
    out
}

/// `gh[pousr]_[A-Za-z0-9]{20,}`, all hits: adapted from factory-verify's
/// `match_gh_token` (8A §5).
fn gh_token_spans(line: &str) -> Vec<(usize, usize)> {
    let b = line.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;
    while i + 4 <= b.len() {
        if b[i] == b'g'
            && b[i + 1] == b'h'
            && b[i + 3] == b'_'
            && matches!(b[i + 2], b'p' | b'o' | b'u' | b's' | b'r')
        {
            let mut j = i + 4;
            while j < b.len() && b[j].is_ascii_alphanumeric() {
                j += 1;
            }
            if j - (i + 4) >= 20 {
                spans.push((i, j));
                i = j;
                continue;
            }
        }
        i += 1;
    }
    spans
}

/// `github_pat_[A-Za-z0-9_]{20,}`, all hits: adapted from
/// factory-verify's `match_github_pat` (2026-12-11 audit — the
/// fine-grained shape previously matched nothing in either crate).
fn github_pat_spans(line: &str) -> Vec<(usize, usize)> {
    const PREFIX: &[u8] = b"github_pat_";
    let b = line.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;
    while i + PREFIX.len() <= b.len() {
        if &b[i..i + PREFIX.len()] == PREFIX {
            let mut j = i + PREFIX.len();
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                j += 1;
            }
            if j - (i + PREFIX.len()) >= 20 {
                spans.push((i, j));
                i = j;
                continue;
            }
        }
        i += 1;
    }
    spans
}

/// `sk-[A-Za-z0-9_-]{16,}`, all hits: adapted from factory-verify's
/// `match_sk_token`.
fn sk_token_spans(line: &str) -> Vec<(usize, usize)> {
    let b = line.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;
    while i + 3 <= b.len() {
        if b[i] == b's'
            && b[i + 1] == b'k'
            && b[i + 2] == b'-'
            && (i == 0 || !b[i - 1].is_ascii_alphanumeric())
        {
            let mut j = i + 3;
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_' || b[j] == b'-') {
                j += 1;
            }
            if j - (i + 3) >= 16 {
                spans.push((i, j));
                i = j;
                continue;
            }
        }
        i += 1;
    }
    spans
}

/// `AKIA[0-9A-Z]{16}`, all hits: adapted from factory-verify's
/// `match_aws_key` (8A §5).
fn aws_key_spans(line: &str) -> Vec<(usize, usize)> {
    let b = line.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;
    while i + 20 <= b.len() {
        if &b[i..i + 4] == b"AKIA"
            && b[i + 4..i + 20]
                .iter()
                .all(|c| c.is_ascii_digit() || c.is_ascii_uppercase())
        {
            spans.push((i, i + 20));
            i += 20;
        } else {
            i += 1;
        }
    }
    spans
}

/// `-----BEGIN [A-Z ]*PRIVATE KEY-----`, all hits: adapted from
/// factory-verify's `match_private_key` (8A §5). Since finding 9 complete
/// blocks are collapsed TEXT-level by [`collapse_pem_blocks`] before this
/// line-local pass ever sees them; what survives to here is a header whose
/// END line never arrived (a truncated trace stream), and the header is
/// the only provably-key byte range of that remnant (8A §5 escalation
/// trigger).
fn private_key_spans(line: &str) -> Vec<(usize, usize)> {
    const HEAD: &str = "-----BEGIN ";
    const TAIL: &str = "PRIVATE KEY-----";
    let mut spans = Vec::new();
    let mut at = 0;
    while let Some(hit) = line[at..].find(HEAD) {
        let i = at + hit;
        let rest = &line[i + HEAD.len()..];
        if let Some(j) = rest.find(TAIL) {
            if rest[..j]
                .bytes()
                .all(|c| c.is_ascii_uppercase() || c == b' ')
            {
                let end = i + HEAD.len() + j + TAIL.len();
                spans.push((i, end));
                at = end;
                continue;
            }
        }
        at = i + 1;
    }
    spans
}

/// `(?i)(api[_-]?key|secret|token|password|passwd)` alternatives, longest-optional
/// form first — verbatim from factory-verify (8A §5).
const SECRET_KV_KEYS: [&str; 7] = [
    "api_key", "api-key", "apikey", "secret", "token", "password", "passwd",
];

/// `(api[_-]?key|secret|token|password|passwd)\s*[:=]\s*['"][^'"]{8,}`, all hits:
/// adapted from factory-verify's `match_secret_kv` (8A §5). The returned
/// span covers key through the last value byte, NOT the closing quote —
/// verify's matcher returned `line[i..end]` with `end` on the closing
/// quote, and redaction replaces exactly that span (recognition unchanged).
fn secret_kv_spans(line: &str) -> Vec<(usize, usize)> {
    let b = line.as_bytes();
    let low: Vec<u8> = b.iter().map(|c| c.to_ascii_lowercase()).collect();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < low.len() {
        let mut end = None;
        for key in SECRET_KV_KEYS {
            if low[i..].starts_with(key.as_bytes()) {
                end = quoted_secret_tail(b, i + key.len());
                if end.is_some() {
                    break;
                }
            }
        }
        match end {
            Some(e) => {
                spans.push((i, e));
                i = e;
            }
            None => i += 1,
        }
    }
    spans
}

/// `\s*["']?\s*[:=]\s*['"][^'"]{8,}` after a keyword; returns the index
/// just past the quoted run, or None if the tail does not match. Adapted
/// from factory-verify's `quoted_secret_tail` (8A §5) with ONE intentional
/// deviation (M4-review finding 8): an optional quote may sit between the
/// keyword and the delimiter, because the JSONL trace shape writes
/// `"token":"value"` — the verify twin judges single diff LINES from
/// unquoted configs; this one judges trace JSONL, where requiring the
/// delimiter immediately after the key leaks `"token":"gh…"` bodies past
/// pass 3 as well as pass 2. The CI judge keeps the twin's stricter shape
/// on purpose (a PR body is human prose, not a JSON stream).
fn quoted_secret_tail(b: &[u8], mut j: usize) -> Option<usize> {
    while j < b.len() && b[j].is_ascii_whitespace() {
        j += 1;
    }
    // Optional key-side quote (JSONL `"KEY":"value"`), then gaps again.
    if j < b.len() && (b[j] == b'\'' || b[j] == b'"') {
        j += 1;
        while j < b.len() && b[j].is_ascii_whitespace() {
            j += 1;
        }
    }
    if j >= b.len() || (b[j] != b':' && b[j] != b'=') {
        return None;
    }
    j += 1;
    while j < b.len() && b[j].is_ascii_whitespace() {
        j += 1;
    }
    if j >= b.len() || (b[j] != b'\'' && b[j] != b'"') {
        return None;
    }
    let start = j + 1;
    let mut k = start;
    while k < b.len() && b[k] != b'\'' && b[k] != b'"' {
        k += 1;
    }
    if k - start >= 8 {
        Some(k)
    } else {
        None
    }
}

/// Serde name of a unit enum variant (same codec as the store's `enc`:
/// stored state columns carry the bare variant name).
fn serde_name<T: serde::Serialize>(v: &T) -> Result<String, StoreError> {
    let s = serde_json::to_string(v)?;
    Ok(s.trim_matches('"').to_string())
}

/// The retained corpus (11A §6): runs of tasks in these states are NEVER
/// purged — they are the training corpus, interrupted runs included.
const PURGE_EXEMPT_STATES: [TaskState; 3] =
    [TaskState::Merged, TaskState::Rejected, TaskState::Escalated];

/// The retention cutoff predicate (11A §6) as a SQL fragment over
/// `agent_runs`: a run finished ≥ `TRACE_RETENTION_DAYS` before `now`.
/// The timestamp is chrono-rendered RFC3339 (no quotes to escape); the
/// fragment is inlined into the purge query rather than bound so the
/// selection SQL is one reviewable statement.
pub fn purge_selection(now: DateTime<Utc>) -> String {
    let cutoff = now - TimeDelta::try_days(TRACE_RETENTION_DAYS).unwrap_or_default();
    format!("finished_at <= '{}'", cutoff.to_rfc3339())
}

impl Store {
    /// Trace paths eligible for retention purge (11A §6), as
    /// `(run_id, trace_path)` pairs ordered by finish time: a run must
    /// carry a `trace_path` and have finished past `purge_selection(now)`,
    /// and be either a run of a `Cancelled` task or an `interrupted` run
    /// whose task is outside the corpus — the `tasks.state` column carries
    /// the `TaskState` serde name, so corpus states (Merged/Rejected/
    /// Escalated) are exempt from both legs and are never selected. The
    /// caller deletes the files, then calls [`Store::clear_trace_paths`]
    /// with the run ids — the row survives with `trace_path = NULL`, the
    /// attempts/budget history is untouched.
    pub fn purge_expired_traces(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Vec<(String, String)>, StoreError> {
        let cancelled = serde_name(&TaskState::Cancelled)?;
        let exempt: Vec<String> = PURGE_EXEMPT_STATES
            .iter()
            .map(serde_name)
            .collect::<Result<_, _>>()?;
        // Placeholder count is DERIVED from the exemption list (M4-review
        // nit 21): a hard-coded `?2, ?3, ?4` silently re-opens a corpus
        // state's purge the moment `PURGE_EXEMPT_STATES` grows — the query
        // would bind three params where four are needed.
        let exempt_holes = exempt
            .iter()
            .enumerate()
            .map(|(i, _)| format!("?{}", i + 2))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT r.run_id, r.trace_path FROM agent_runs r \
             JOIN tasks t ON t.id = r.task_id \
             WHERE r.trace_path IS NOT NULL AND ({}) \
               AND (t.state = ?1 OR (r.status = '{}' AND t.state NOT IN ({exempt_holes}))) \
             ORDER BY r.finished_at, r.run_id",
            purge_selection(now),
            RunStatusName::Interrupted.as_str(),
        );
        let conn = self.conn()?;
        let mut stmt = conn.prepare(&sql)?;
        let binds = std::iter::once(cancelled.as_str()).chain(exempt.iter().map(String::as_str));
        let rows = stmt
            .query_map(params_from_iter(binds), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Clear the purged traces: `trace_path = NULL` for every run id passed
    /// (the deleted-file pointer, not the run row). Returns rows updated;
    /// an empty batch is a no-op. Idempotent — clearing NULL paths re-runs
    /// at zero cost.
    pub fn clear_trace_paths(&self, run_ids: &[&str]) -> Result<usize, StoreError> {
        if run_ids.is_empty() {
            return Ok(0);
        }
        let placeholders = vec!["?"; run_ids.len()].join(",");
        let conn = self.conn()?;
        let changed = conn.execute(
            &format!("UPDATE agent_runs SET trace_path = NULL WHERE run_id IN ({placeholders})"),
            params_from_iter(run_ids.iter().copied()),
        )?;
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    /// Throwaway db with a unique name; no state shared between tests.
    struct TempDb(std::path::PathBuf);

    impl TempDb {
        fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "factory-store-redact-test-{tag}-{}-{nanos}-{}.sqlite3",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_file(&path);
            TempDb(path)
        }
        fn open(&self) -> Store {
            Store::open(&self.0).expect("open store")
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
            }
        }
    }

    // ---- redact: pass 1, exact values ----

    #[test]
    fn exact_values_replaces_longest_first_never_split() {
        // "abcdefgh" is a suffix... prefix of the longer secret, and it is
        // listed FIRST: order-insensitive longest-first is the whole test.
        let values = [("BRIEF", "abcdefgh"), ("LONG", "abcdefgh12345678")];
        let text = "LONG=abcdefgh12345678 BRIEF=abcdefgh\n";
        assert_eq!(
            super::redact(text, &values),
            "LONG=[redacted:LONG] BRIEF=[redacted:BRIEF]\n"
        );
    }

    #[test]
    fn exact_values_replaces_all_occurrences_case_sensitive() {
        let values = [("SECRET_A", "abcdef123456")];
        let text = "x abcdef123456 y abcdef123456 z ABCDEF123456\n";
        assert_eq!(
            super::redact(text, &values),
            "x [redacted:SECRET_A] y [redacted:SECRET_A] z ABCDEF123456\n"
        );
    }

    #[test]
    fn exact_values_skips_short_values() {
        // 7 chars: below the floor, too common to black out.
        let values = [("TINY", "abcdefg")];
        assert_eq!(super::redact("x abcdefg y", &values), "x abcdefg y");
    }

    // ---- redact: pass 2, inventory-name kv ----

    #[test]
    fn kv_name_redacts_value_keeps_name() {
        // empty inventory VALUE: pass 1 is skipped, pass 2 must still catch
        // the inline assignment.
        let values = [("PROVIDER_OPENAI_API_KEY", "")];
        let text = "PROVIDER_OPENAI_API_KEY=sk-abcdef123456\n";
        assert_eq!(
            super::redact(text, &values),
            "PROVIDER_OPENAI_API_KEY=[redacted:PROVIDER_OPENAI_API_KEY]\n"
        );
    }

    #[test]
    fn kv_name_matches_case_insensitive_with_spacing_and_colon() {
        let values = [("PROVIDER_OPENAI_API_KEY", "")];
        let text = "provider_openai_api_key : sk-abcdef123456\n";
        assert_eq!(
            super::redact(text, &values),
            "provider_openai_api_key : [redacted:PROVIDER_OPENAI_API_KEY]\n"
        );
    }

    #[test]
    fn kv_name_quoted_assignment_never_leaks_value() {
        // Composition consequence, deterministic by pinned pass order: pass
        // 2 replaces the token run only (opening quote survives), and pass
        // 3's unanchored `(api_key|...)[ :]*[=]['"]` matcher — verify's,
        // behavior preserved — then sees the dangling quote plus the
        // redaction tag and swallows key and value into one pattern span.
        // The invariant that matters: the secret value cannot survive.
        let values = [("PROVIDER_OPENAI_API_KEY", "")];
        let value = format!("sk-{}", "abcdef123456");
        let input = format!("provider_openai_api_key : '{value}'\n");
        let out = super::redact(&input, &values);
        assert!(!out.contains(&value), "{out}");
    }

    #[test]
    fn kv_name_skips_empty_value_and_unrelated_lines() {
        let values = [("ADMIN_SEED_TOKEN", "")];
        let text = "ADMIN_SEED_TOKEN=\nADMIN_SEED_TOKEN is unset in prod\n";
        assert_eq!(super::redact(text, &values), text, "nothing to redact");
    }

    // ---- redact: pass 3, 8A §5 patterns ----

    #[test]
    fn pattern_gh_token_all_prefixes_all_hits_short_untouched() {
        let long = format!("ghp_{} and ghs_{}", "a".repeat(20), "b".repeat(21));
        assert_eq!(
            super::redact(&long, &[]),
            "[redacted:pattern] and [redacted:pattern]"
        );
        // 19 chars after `ghp_`: below the {20,} floor; `ght_` is not a
        // valid token class.
        let short = format!("ghp_{} ght_{}", "a".repeat(19), "b".repeat(20));
        assert_eq!(super::redact(&short, &[]), short);
    }

    #[test]
    fn pattern_fine_grained_pat_and_sk_shapes_redact() {
        // 2026-12-11 audit: fine-grained PAT + provider key shapes.
        let pat = format!("pat github_pat_{} end", "a".repeat(30));
        assert_eq!(super::redact(&pat, &[]), "pat [redacted:pattern] end");
        let sk = format!("key sk-{} end", "b".repeat(20));
        assert_eq!(super::redact(&sk, &[]), "key [redacted:pattern] end");
        let short = "github_pat_short sk-short";
        assert_eq!(super::redact(short, &[]), short);
    }

    #[test]
    fn pattern_aws_key_exact_shape() {
        assert_eq!(
            super::redact(&format!("key: AKIA{}\n", "ABCDEFGHIJKLMNOP"), &[]),
            "key: [redacted:pattern]\n"
        );
        // one char short, and a lowercase letter inside: never the shape.
        // (A 21-uppercase-char run WOULD match its first 20 bytes — verify's
        // unanchored matcher does the same, behavior preserved.)
        assert_eq!(
            super::redact("AKIAABCDEFGHIJKLMNO AKIAabcDEFJKLMNOPQR\n", &[]),
            "AKIAABCDEFGHIJKLMNO AKIAabcDEFJKLMNOPQR\n"
        );
    }

    #[test]
    fn pattern_private_key_header_only_when_upper() {
        assert_eq!(
            super::redact(&format!("{} RSA PRIVATE KEY-----\n", "-----BEGIN"), &[]),
            "[redacted:pattern]\n"
        );
        assert_eq!(
            super::redact("-----BEGIN rsa PRIVATE KEY-----\n", &[]),
            "-----BEGIN rsa PRIVATE KEY-----\n"
        );
    }

    #[test]
    fn pem_interleaved_foreign_end_does_not_abandon_the_block() {
        // Round-2 item 7: an `-----END EC …-----` marker sitting inside an
        // RSA body used to make the first-END pair label-mismatched, the
        // block abandoned, and the whole base64 body leaked. The scan now
        // runs past non-matching ENDs to the END that matches the BEGIN.
        let body = "QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVoxMjM0NTY3ODk=\n";
        let text = format!(
            "key dump:\n{} RSA PRIVATE KEY-----\n{body}-----END EC PRIVATE KEY-----\n{body}-----END RSA PRIVATE KEY-----\nafter\n",
            "-----BEGIN"
        );
        let out = super::redact(&text, &[]);
        assert!(
            !out.contains("QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVoxMjM0NTY3ODk="),
            "body must not leak around a stray END: {out}"
        );
        assert!(out.contains("key dump:"), "prose before stays: {out}");
        assert!(out.contains("after"), "prose after stays: {out}");
        assert_eq!(out.matches("[redacted:pattern]").count(), 1, "{out}");
    }

    #[test]
    fn pem_only_foreign_end_redacts_header_and_body() {
        // No END with the BEGIN's label ever arrives (PR #34 review,
        // fail-open fix): the truncated span covers the header AND the
        // following base64-shaped body line — a stream cut mid-key
        // must not leave partial key material in the corpus. The stray
        // foreign END line (not key material) survives.
        let text = format!(
            "{} RSA PRIVATE KEY-----\nQUJDREVGR0hJSk==\n-----END EC PRIVATE KEY-----\n",
            "-----BEGIN"
        );
        let out = super::redact(&text, &[]);
        assert!(
            !out.contains("-----BEGIN RSA"),
            "header must not survive: {out}"
        );
        assert_eq!(out, "[redacted:pattern]\n-----END EC PRIVATE KEY-----\n");
    }

    #[test]
    fn pem_far_matching_end_is_not_welded_into_a_block() {
        // Round-2 item 7 bound: BEGIN + > PEM_MAX_BLOCK_LINES lines of
        // ordinary trace prose + a matching END must NOT collapse — an
        // unbounded forward scan would eat the corpus between the markers.
        let prose = "ordinary trace corpus line\n".repeat(PEM_MAX_BLOCK_LINES + 2);
        let text = format!(
            "{} OPENSSH PRIVATE KEY-----\n{prose}-----END OPENSSH PRIVATE KEY-----\n",
            "-----BEGIN"
        );
        let out = super::redact(&text, &[]);
        assert!(
            out.contains("ordinary trace corpus line"),
            "prose beyond the bound survives"
        );
        // the BEGIN marker is still redacted line-locally (END markers are
        // not the line matcher's shape — truncation rule, finding 9):
        assert!(!out.contains("-----BEGIN OPENSSH"), "{out}");
        // and inside the bound the same shape DOES collapse (the bound is
        // a guard, not a shrink of normal coverage):
        let prose = "ordinary trace corpus line\n".repeat(4);
        let near = format!(
            "{} OPENSSH PRIVATE KEY-----\n{prose}-----END OPENSSH PRIVATE KEY-----\n",
            "-----BEGIN"
        );
        let out = super::redact(&near, &[]);
        assert_eq!(out, "[redacted:pattern]\n", "{out}");
    }

    #[test]
    fn pattern_secret_kv_quoted_min_length_case_insensitive() {
        assert_eq!(
            super::redact("api_key = \"abcdefgh12345678\"\n", &[]),
            "[redacted:pattern]\"\n",
            "span is verify's (closing quote survives, value gone)"
        );
        assert_eq!(
            super::redact(&format!("TOKEN: '{}'\n", "AbCdEfGh123456"), &[]),
            "[redacted:pattern]'\n",
            "key match is case-insensitive"
        );
        assert_eq!(
            super::redact("token = \"short\"\n", &[]),
            "token = \"short\"\n",
            "quoted run < 8 chars is not the pattern"
        );
    }

    #[test]
    fn pattern_spans_merge_without_splitting() {
        // the gh token sits INSIDE the quoted kv value: the wider kv span
        // wins, the covered inner span drops.
        let text = format!("token = \"ghp_{}\"\n", "a".repeat(28));
        assert_eq!(super::redact(&text, &[]), "[redacted:pattern]\"\n");
        // disjoint hits on one line: both replaced
        let two = format!(
            "AKIA{} {} OPENSSH PRIVATE KEY-----\n",
            "ABCDEFGHIJKLMNOP", "-----BEGIN"
        );
        assert_eq!(
            super::redact(&two, &[]),
            "[redacted:pattern] [redacted:pattern]\n"
        );
    }

    // ---- redact: JSONL quote shapes (M4-review finding 8) ----

    #[test]
    fn kv_name_matches_jsonl_quoted_key() {
        // The trace corpus is JSONL: `"NAME":"value"` — name-side quote
        // adjacent to the delimiter. Short value pins the exact bytes
        // (pass 3 cannot re-match this name); the long-value shape pins
        // the invariant through the known pass-3 swallow (as the
        // single-quote test above documents): the value CANNOT survive.
        let values = [("MY_DB_PWD", "")];
        // Round-2 item 6: the closing quote now survives — the value run
        // stops at it instead of eating the rest of the line.
        assert_eq!(
            super::redact("\"MY_DB_PWD\":\"abc\"\n", &values),
            "\"MY_DB_PWD\":\"[redacted:MY_DB_PWD]\"\n"
        );
        // gaps around the quote and delimiter stay legal:
        assert_eq!(
            super::redact("\"MY_DB_PWD\" : \"abc\"\n", &values),
            "\"MY_DB_PWD\" : \"[redacted:MY_DB_PWD]\"\n"
        );
        let values = [("API_SECRET", "")];
        let out = super::redact("\"API_SECRET\":\"supersecretvalue\"\n", &values);
        assert!(!out.contains("supersecretvalue"), "{out}");
        assert!(out.contains("[redacted"), "{out}");
        // and a second quote is still a different token, not a delimiter:
        let untouched = "\"MY_DB_PWD\"\"x\":1\n";
        assert_eq!(super::redact(untouched, &values), untouched);
    }

    #[test]
    fn kv_name_quoted_value_stops_at_its_quote_so_jsonl_fields_survive() {
        // Round-2 item 6, the compact-JSONL pin: one secret field must not
        // black out every field written behind it on the same line.
        let values = [("MY_DB_PWD", "")];
        assert_eq!(
            super::redact("{\"MY_DB_PWD\":\"abc123\",\"model\":\"opus\"}\n", &values),
            "{\"MY_DB_PWD\":\"[redacted:MY_DB_PWD]\",\"model\":\"opus\"}\n"
        );
        // single quotes close on their own kind; a double inside is prose.
        assert_eq!(
            super::redact("MY_DB_PWD='abc123' tail\n", &values),
            "MY_DB_PWD='[redacted:MY_DB_PWD]' tail\n"
        );
        // unquoted values still run to whitespace (prose form unchanged):
        assert_eq!(
            super::redact("MY_DB_PWD=abc123 tail\n", &values),
            "MY_DB_PWD=[redacted:MY_DB_PWD] tail\n"
        );
        // multiple secrets on one compact line: each stops at its own quote.
        assert_eq!(
            super::redact(
                "{\"MY_DB_PWD\":\"abc123\",\"MY_DB_PWD\":\"xyz789\"}\n",
                &values
            ),
            "{\"MY_DB_PWD\":\"[redacted:MY_DB_PWD]\",\"MY_DB_PWD\":\"[redacted:MY_DB_PWD]\"}\n"
        );
    }

    #[test]
    fn pattern_secret_kv_matches_jsonl_quoted_key() {
        // pass 3 deviation from the verify twin: `api_key":"value"` —
        // the key's closing quote sits against the delimiter.
        assert_eq!(
            super::redact("\"api_key\":\"abcdefgh12345678\"\n", &[]),
            "\"[redacted:pattern]\"\n",
            "span covers key..value (verify's shape): value gone, closing quote survives"
        );
        // 7-char run still under the {8,} floor:
        assert_eq!(
            super::redact("\"api_key\":\"abcdefg\"\n", &[]),
            "\"api_key\":\"abcdefg\"\n"
        );
    }

    // ---- redact: PEM blocks, whole key not just header (finding 9) ----

    #[test]
    fn pattern_pem_block_collapse_removes_the_body() {
        // redact() promises the key material is gone; before finding 9
        // every base64 body line of this block survived the corpus pass
        // untouched — the header was replaced, the private bytes were not.
        let key = concat!(
            "-----BEGIN ",
            "OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtz\nAAAAL3NzaC1yc2EAAAADAQABAAABgQC7bodyB7bodyB7bodyB7bodyB7bodyB7bodyB7==\n-----END OPENSSH PRIVATE KEY-----\n"
        );
        assert_eq!(
            super::redact(key, &[]),
            "[redacted:pattern]\n",
            "BEGIN..END inclusive collapses to ONE tag, newline after END kept"
        );
        // block embedded in surrounding lines: context survives, body gone
        let wrapped = format!("before\n{key}after\n");
        let out = super::redact(&wrapped, &[]);
        assert_eq!(out, "before\n[redacted:pattern]\nafter\n");
        // two blocks, one tag each; the newline after each END survives
        let two = format!("{key}{key}");
        assert_eq!(
            super::redact(&two, &[]),
            "[redacted:pattern]\n[redacted:pattern]\n"
        );
    }

    #[test]
    fn pattern_pem_truncated_block_redacts_header_and_body() {
        // No END line (stream cut mid-key): PR #34 review fail-open
        // fix — the header AND the following base64-shaped body lines
        // redact; only a non-base64 line stops the span.
        let t = concat!(
            "-----BEGIN ",
            "OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEA\n"
        );
        assert_eq!(super::redact(t, &[]), "[redacted:pattern]\n");
        let with_prose = format!("{t}ordinary trace line\n");
        assert_eq!(
            super::redact(&with_prose, &[]),
            "[redacted:pattern]\nordinary trace line\n",
            "prose after the body run survives"
        );
    }

    // ---- purge_expired_traces / clear_trace_paths ----

    /// Open then close a run `days` days ago, status/trace as given.
    fn finish_run_days_ago(
        store: &Store,
        task_id: u64,
        run_id: &str,
        status: RunStatusName,
        trace: Option<&str>,
        days: i64,
    ) {
        store.start_run(task_id, run_id, 1, "implementer").unwrap();
        store
            .finish_run(run_id, status, None, trace, None, None)
            .unwrap();
        let at = (Utc::now() - TimeDelta::try_days(days).unwrap()).to_rfc3339();
        let conn = store.conn().unwrap();
        conn.execute(
            "UPDATE agent_runs SET finished_at = ?1 WHERE run_id = ?2",
            params![at, run_id],
        )
        .unwrap();
    }

    fn set_state(store: &Store, task_id: u64, state: TaskState) {
        let conn = store.conn().unwrap();
        conn.execute(
            "UPDATE tasks SET state = ?1 WHERE id = ?2",
            params![serde_name(&state).unwrap(), task_id as i64],
        )
        .unwrap();
    }

    #[test]
    fn interrupted_run_purged_after_30_days_not_before() {
        let db = TempDb::new("purge-int");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        finish_run_days_ago(
            &store,
            id,
            "r-old",
            RunStatusName::Interrupted,
            Some("/tr/old.trace.txt"),
            31,
        );
        finish_run_days_ago(
            &store,
            id,
            "r-new",
            RunStatusName::Interrupted,
            Some("/tr/new.trace.txt"),
            29,
        );
        let picked = store.purge_expired_traces(Utc::now()).unwrap();
        assert_eq!(picked, vec![("r-old".into(), "/tr/old.trace.txt".into())]);
    }

    #[test]
    fn cancelled_and_interrupted_purged_corpus_never() {
        let db = TempDb::new("purge-states");
        let store = db.open();
        let cancelled = store.create_task("pc", "r").unwrap();
        store
            .record(
                cancelled,
                &factory_core::event::TaskEvent::CancelRequested,
                "x:cancel",
            )
            .unwrap();
        finish_run_days_ago(
            &store,
            cancelled,
            "r-cancel",
            RunStatusName::Completed,
            Some("/tr/c.trace.txt"),
            31,
        );
        // Corpus states: every 31-day-old trace survives (training corpus,
        // 11A §6), even the interrupted runs.
        for (state, name) in [
            (TaskState::Merged, "m"),
            (TaskState::Rejected, "j"),
            (TaskState::Escalated, "e"),
        ] {
            let id = store.create_task("p", "r").unwrap();
            set_state(&store, id, state);
            finish_run_days_ago(
                &store,
                id,
                &format!("r-{name}"),
                RunStatusName::Completed,
                Some("/tr/corpus.trace.txt"),
                31,
            );
            finish_run_days_ago(
                &store,
                id,
                &format!("r-{name}-int"),
                RunStatusName::Interrupted,
                Some("/tr/corpus-int.trace.txt"),
                31,
            );
        }
        // A non-corpus live task: its 31-day-old interrupted run IS
        // purged (11A §6 names Interrupted runs as purgeable); a completed
        // run of the same task is not.
        let live = store.create_task("pl", "r").unwrap();
        finish_run_days_ago(
            &store,
            live,
            "r-live-int",
            RunStatusName::Interrupted,
            Some("/tr/live.trace.txt"),
            31,
        );
        finish_run_days_ago(
            &store,
            live,
            "r-live-ok",
            RunStatusName::Completed,
            Some("/tr/live-ok.trace.txt"),
            31,
        );
        let picked = store.purge_expired_traces(Utc::now()).unwrap();
        assert_eq!(
            picked,
            vec![
                ("r-cancel".into(), "/tr/c.trace.txt".into()),
                ("r-live-int".into(), "/tr/live.trace.txt".into()),
            ],
            "cancelled runs + stray interrupted runs only, corpus intact"
        );
        // no trace_path: nothing to purge even for a purging state.
        finish_run_days_ago(
            &store,
            cancelled,
            "r-notrace",
            RunStatusName::Interrupted,
            None,
            31,
        );
        let picked = store.purge_expired_traces(Utc::now()).unwrap();
        assert_eq!(picked.len(), 2, "trace-less run never selected");
    }

    #[test]
    fn clear_trace_paths_nulls_purged_runs() {
        let db = TempDb::new("purge-clear");
        let store = db.open();
        let id = store.create_task("p", "r").unwrap();
        finish_run_days_ago(
            &store,
            id,
            "r-old",
            RunStatusName::Interrupted,
            Some("/tr/old.trace.txt"),
            31,
        );
        assert_eq!(
            store.clear_trace_paths(&[]).unwrap(),
            0,
            "empty batch no-op"
        );
        assert_eq!(store.clear_trace_paths(&["r-nope"]).unwrap(), 0);
        assert_eq!(store.clear_trace_paths(&["r-old"]).unwrap(), 1);
        assert!(
            store.purge_expired_traces(Utc::now()).unwrap().is_empty(),
            "cleared run drops out of the selection"
        );
        let path: Option<String> = {
            let conn = store.conn().unwrap();
            conn.query_row(
                "SELECT trace_path FROM agent_runs WHERE run_id = ?1",
                params!["r-old"],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(path, None, "row kept, pointer nulled");
        // run history (attempts) survived: usage still counts the run.
        assert_eq!(store.usage(id).unwrap().agent_invocations, 1);
    }
}
