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
use rusqlite::{params, params_from_iter};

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
///    a NAME followed by optional spaces, `:` or `=`, optional spaces, an
///    optional quote, and a token run (the maximal run of non-whitespace)
///    has the TOKEN RUN replaced with `[redacted:<name>]` — the NAME
///    survives (it is the config surface, not the secret), an empty value
///    is skipped. Catches values written inline that are absent from, or
///    too short for, pass 1.
/// 3. the four 8A §5 secret patterns (adapted from factory-verify's
///    matchers: `gh[pousr]_<20+ alnum>`, `AKIA<16 upper/digit>`,
///    `-----BEGIN [A-Z ]*PRIVATE KEY-----`, `(api[_-]?key|secret|token|
///    password)` + `:`/`=` + quoted 8+ run, case-insensitive key): every
///    match span is replaced with `[redacted:pattern]` — a pattern hit has
///    no inventory name to credit.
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
        if j < h.len() && (h[j] == b':' || h[j] == b'=') {
            let j = skip_gaps(h, j + 1);
            // optional quote: consumed, not honored as a closer
            let j = if j < h.len() && (h[j] == b'\'' || h[j] == b'"') {
                j + 1
            } else {
                j
            };
            let start = j;
            let mut j = j;
            while j < h.len() && !h[j].is_ascii_whitespace() {
                j += 1;
            }
            if j > start {
                out.push_str(&line[done..start]);
                out.push_str(&format!("[redacted:{name}]"));
                done = j;
            }
            at = j; // progress: j >= after_name > hit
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

/// Pass 3, whole text: the 8A §5 pattern matchers are line-local (same
/// per-line semantics as factory-verify's `secret_on_added_line`), so scan
/// line by line.
fn pattern_secrets(text: &str) -> String {
    text.split_inclusive('\n').map(pattern_line).collect()
}

/// Every pattern hit on one line replaced with `[redacted:pattern]`.
/// Matcher spans are collected from all four matchers, sorted, and applied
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
/// factory-verify's `match_private_key` (8A §5). The base64 body lines a
/// PEM export continues with carry no pattern and are corpus prose; the
/// header is what identifies the material (8A §5 escalation trigger).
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

/// `(?i)(api[_-]?key|secret|token|password)` alternatives, longest-optional
/// form first — verbatim from factory-verify (8A §5).
const SECRET_KV_KEYS: [&str; 6] = [
    "api_key", "api-key", "apikey", "secret", "token", "password",
];

/// `(api[_-]?key|secret|token|password)\s*[:=]\s*['"][^'"]{8,}`, all hits:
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

/// `\s*[:=]\s*['"][^'"]{8,}` after a keyword; returns the index just past
/// the quoted run, or None if the tail does not match. Verbatim from
/// factory-verify's `quoted_secret_tail` (8A §5).
fn quoted_secret_tail(b: &[u8], mut j: usize) -> Option<usize> {
    while j < b.len() && b[j].is_ascii_whitespace() {
        j += 1;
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
        let sql = format!(
            "SELECT r.run_id, r.trace_path FROM agent_runs r \
             JOIN tasks t ON t.id = r.task_id \
             WHERE r.trace_path IS NOT NULL AND ({}) \
               AND (t.state = ?1 OR (r.status = '{}' AND t.state NOT IN (?2, ?3, ?4))) \
             ORDER BY r.finished_at, r.run_id",
            purge_selection(now),
            RunStatusName::Interrupted.as_str(),
        );
        let conn = self.conn()?;
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params![cancelled, exempt[0], exempt[1], exempt[2]], |row| {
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
        let out = super::redact("provider_openai_api_key : 'sk-abcdef123456'\n", &values);
        assert!(!out.contains("sk-abcdef123456"), "{out}");
        assert!(out.contains("[redacted"), "{out}");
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
    fn pattern_aws_key_exact_shape() {
        assert_eq!(
            super::redact("key: AKIAABCDEFGHIJKLMNOP\n", &[]),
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
            super::redact("-----BEGIN RSA PRIVATE KEY-----\n", &[]),
            "[redacted:pattern]\n"
        );
        assert_eq!(
            super::redact("-----BEGIN rsa PRIVATE KEY-----\n", &[]),
            "-----BEGIN rsa PRIVATE KEY-----\n"
        );
    }

    #[test]
    fn pattern_secret_kv_quoted_min_length_case_insensitive() {
        assert_eq!(
            super::redact("api_key = \"abcdefgh12345678\"\n", &[]),
            "[redacted:pattern]\"\n",
            "span is verify's (closing quote survives, value gone)"
        );
        assert_eq!(
            super::redact("TOKEN: 'AbCdEfGh123456'\n", &[]),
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
        let text = "token = \"ghp_aaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\n";
        assert_eq!(super::redact(text, &[]), "[redacted:pattern]\"\n");
        // disjoint hits on one line: both replaced
        let two = "AKIAABCDEFGHIJKLMNOP -----BEGIN OPENSSH PRIVATE KEY-----\n";
        assert_eq!(
            super::redact(two, &[]),
            "[redacted:pattern] [redacted:pattern]\n"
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
