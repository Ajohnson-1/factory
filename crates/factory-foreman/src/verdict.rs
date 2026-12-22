//! The diagnosis verdict (15A §3.3): the structured result of one bounded
//! foreman investigation, in the exact schema `prompts/foreman.md` pins.
//!
//! Parse discipline is the factory-agent verdict-parse discipline reused
//! through its public seam ([`factory_agent::extract_verdict_json`]): the
//! LAST fenced ```json block wins (earlier fences are examples inside
//! prose), a bare JSON object ending the message is the fallback, fenced
//! blocks parse strictly, and a malformed verdict is a `Diagnosis` error —
//! never a panic, never a hint to keep hunting backwards.
//!
//! ## The stored-verdict envelope (P2/P3 contract)
//!
//! `foreman_diagnoses.verdict` never stores the bare verdict: it stores a
//! small envelope so a failed diagnosis and an over-cap run are
//! distinguishable from a clean one without re-running anything (the table
//! has no row reader — only the count/token accessors — so the envelope
//! carries everything the watcher needs at packet time):
//!
//! - success: `{"ok":true,"over_cap":false,"verdict":{…ForemanVerdict…}}`
//! - over-cap success (usage.tokens > 2M, 15A §10): `{"ok":true,
//!   "over_cap":true,"verdict":{…}}` — recorded, never packeted from.
//! - failure (run or parse): `{"ok":false,"over_cap":false,"error":"…"}`
//!   with the diagnosis's usage recorded as zeros (the pinned failed-
//!   diagnosis shape: error marker in the verdict JSON, usage zeros,
//!   counted against the daily budget).

use factory_core::budget::Usage;
use serde::{Deserialize, Serialize};

use crate::watcher::ForemanError;

/// One option the verdict offers (15A §5 verb vocabulary + the packet
/// fields): the watcher maps the verb to an act in P3; P1 renders it into
/// the cluster packet only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForemanOption {
    pub verb: ForemanVerb,
    pub label: String,
    pub detail: String,
    pub cost: String,
    pub risk: String,
    pub recommended: bool,
}

/// The act vocabulary (15A §5, `prompts/foreman.md` verb table). Wire
/// names are the snake_case variants below (`open_pr`, `heal_env`); an
/// unknown wire name is a parse error, so the P3 act engine can never see
/// a verb it does not know.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForemanVerb {
    Resume,
    Split,
    Cancel,
    OpenPr,
    HealEnv,
    Human,
}

impl ForemanVerb {
    /// The wire name, for packet rendering and log lines.
    pub fn as_str(self) -> &'static str {
        match self {
            ForemanVerb::Resume => "resume",
            ForemanVerb::Split => "split",
            ForemanVerb::Cancel => "cancel",
            ForemanVerb::OpenPr => "open_pr",
            ForemanVerb::HealEnv => "heal_env",
            ForemanVerb::Human => "human",
        }
    }
}

/// Verdict confidence (15A §3.3): `"low"` | `"medium"` | `"high"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForemanConfidence {
    Low,
    Medium,
    High,
}

impl ForemanConfidence {
    pub fn as_str(self) -> &'static str {
        match self {
            ForemanConfidence::Low => "low",
            ForemanConfidence::Medium => "medium",
            ForemanConfidence::High => "high",
        }
    }
}

/// The parsed diagnosis verdict (`prompts/foreman.md` output contract).
/// Unknown fields are allowed (the model may add context); the pinned
/// fields are required, so a half-formed verdict is a parse error.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForemanVerdict {
    /// Short stable kebab-case root-cause name — FINALIZES the episode's
    /// provisional `obs:<signature>` cluster key (15A §6 clustering).
    pub cluster_key: String,
    pub root_cause: String,
    pub confidence: ForemanConfidence,
    pub evidence: Vec<String>,
    pub options: Vec<ForemanOption>,
    /// A signal, not an authorization (15A §5): the watcher re-checks
    /// codified preconditions before any act.
    pub autonomous_ok: bool,
}

/// Parse the diagnosis verdict out of the final assistant text. Errors
/// are [`ForemanError::Diagnosis`]: no verdict block, malformed JSON, an
/// unknown verb, or a bad confidence/field shape.
pub fn parse_foreman(text: &str) -> Result<ForemanVerdict, ForemanError> {
    let value = factory_agent::extract_verdict_json(text)
        .map_err(|e| ForemanError::Diagnosis(format!("verdict json: {e}")))?;
    let verdict: ForemanVerdict = serde_json::from_value(value)
        .map_err(|e| ForemanError::Diagnosis(format!("foreman verdict: {e}")))?;
    if verdict.cluster_key.trim().is_empty() {
        return Err(ForemanError::Diagnosis(
            "foreman verdict: cluster_key is empty".into(),
        ));
    }
    Ok(verdict)
}

/// The `foreman_diagnoses.verdict` envelope (see the module docs for the
/// three shapes). Serialized verbatim into the store row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiagnosisRecord {
    pub ok: bool,
    /// Failure reason (`ok: false` only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// 15A §10: the run parsed but burned more than the per-run token cap
    /// — recorded, never packeted from.
    pub over_cap: bool,
    /// The parsed verdict (`ok: true` only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<ForemanVerdict>,
}

impl DiagnosisRecord {
    /// A clean, within-cap diagnosis.
    pub fn ok(verdict: ForemanVerdict) -> Self {
        Self {
            ok: true,
            error: None,
            over_cap: false,
            verdict: Some(verdict),
        }
    }

    /// A parsed diagnosis over the per-run token cap (15A §10).
    pub fn over_cap(verdict: ForemanVerdict) -> Self {
        Self {
            ok: true,
            error: None,
            over_cap: true,
            verdict: Some(verdict),
        }
    }

    /// A failed diagnosis (run or parse failure): error marker, no verdict.
    pub fn failed(error: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(error.into()),
            over_cap: false,
            verdict: None,
        }
    }

    /// The store-serialized form (compact JSON).
    pub fn to_row_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{\"ok\":false}".to_string())
    }
}

/// The `foreman_diagnoses.usage` form: the full [`Usage`] shape the store's
/// token accessor sums. A failed diagnosis records ZEROS (the pinned
/// failed-diagnosis shape) — the real stream usage of a failed run is not
/// booked; the failed run still counts against the daily run budget via
/// the recorded row.
pub fn usage_row_json(usage: &Usage) -> String {
    serde_json::to_string(usage).unwrap_or_else(|_| {
        "{\"tokens\":0,\"wall_clock_secs\":0,\"run_wall_clock_secs\":0,\"agent_invocations\":0,\"tool_calls\":0,\"ci_reruns\":0,\"pr_updates\":0,\"review_rounds\":0,\"dollars_cents\":0}".to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const VERDICT_JSON: &str = r#"{
  "cluster_key": "container-git-provisioning",
  "root_cause": "Task containers cannot create git objects: the worktree gitdir link resolves to a path the container cannot write (event #1234).",
  "confidence": "high",
  "evidence": [
    "event #1234: commit blocked",
    "run factory-task47-implementer-1: exit 128"
  ],
  "options": [
    {
      "verb": "heal_env",
      "label": "re-provision container git config",
      "detail": "repair the worktree gitdir wiring in the runner image",
      "cost": "one env repair, no task spend",
      "risk": "may not cover every blocked task",
      "recommended": true
    },
    {
      "verb": "human",
      "label": "review the provisioning design",
      "detail": "the repair is structural",
      "cost": "human time",
      "risk": "none",
      "recommended": false
    }
  ],
  "autonomous_ok": false
}"#;

    #[test]
    fn parse_foreman_accepts_a_valid_verdict() {
        let text = format!("here is my verdict:\n```json\n{VERDICT_JSON}\n```\n");
        let v = parse_foreman(&text).expect("verdict");
        assert_eq!(v.cluster_key, "container-git-provisioning");
        assert_eq!(v.confidence, ForemanConfidence::High);
        assert_eq!(v.evidence.len(), 2);
        assert_eq!(v.options.len(), 2);
        assert_eq!(v.options[0].verb, ForemanVerb::HealEnv);
        assert!(v.options[0].recommended);
        assert!(!v.options[1].recommended);
        assert!(!v.autonomous_ok);
    }

    #[test]
    fn parse_foreman_wire_names_cover_the_verb_and_confidence_vocabularies() {
        // open_pr / heal_env spellings + every confidence name parse.
        for (confidence, want) in [
            ("low", ForemanConfidence::Low),
            ("medium", ForemanConfidence::Medium),
            ("high", ForemanConfidence::High),
        ] {
            let text = format!(
                r#"```json
{{"cluster_key":"k","root_cause":"r","confidence":"{confidence}","evidence":[],"options":[],"autonomous_ok":false}}
```"#
            );
            let v = parse_foreman(&text).expect("verdict");
            assert_eq!(v.confidence, want, "{confidence}");
        }
        for (verb, want) in [
            ("resume", ForemanVerb::Resume),
            ("split", ForemanVerb::Split),
            ("cancel", ForemanVerb::Cancel),
            ("open_pr", ForemanVerb::OpenPr),
            ("heal_env", ForemanVerb::HealEnv),
            ("human", ForemanVerb::Human),
        ] {
            let text = format!(
                r#"```json
{{"cluster_key":"k","root_cause":"r","confidence":"low","evidence":[],"options":[{{"verb":"{verb}","label":"l","detail":"d","cost":"c","risk":"r","recommended":false}}],"autonomous_ok":false}}
```"#
            );
            let v = parse_foreman(&text).expect("verdict");
            assert_eq!(v.options[0].verb, want, "{verb}");
            assert_eq!(v.options[0].verb.as_str(), verb);
        }
        assert_eq!(ForemanConfidence::Medium.as_str(), "medium");
    }

    #[test]
    fn parse_foreman_rejects_a_missing_verdict() {
        // No fence and no trailing bare object: nothing to parse.
        let err = parse_foreman("I looked at the logs and have thoughts.").unwrap_err();
        assert!(
            matches!(err, ForemanError::Diagnosis(_)),
            "expected a Diagnosis error, got {err:?}"
        );
    }

    #[test]
    fn parse_foreman_accepts_a_trailing_bare_object() {
        // The factory-agent fallback: a bare JSON object ending the
        // message parses when no fence exists.
        let text = format!("conclusion:\n{VERDICT_JSON}\n");
        let v = parse_foreman(&text).expect("bare verdict");
        assert_eq!(v.cluster_key, "container-git-provisioning");
    }

    #[test]
    fn parse_foreman_rejects_malformed_json() {
        let err = parse_foreman("```json\n{\"cluster_key\": ,,,}\n```").unwrap_err();
        assert!(matches!(err, ForemanError::Diagnosis(_)), "{err:?}");
    }

    #[test]
    fn parse_foreman_rejects_an_unknown_verb() {
        let text = r#"```json
{"cluster_key":"k","root_cause":"r","confidence":"low","evidence":[],"options":[{"verb":"explode","label":"l","detail":"d","cost":"c","risk":"r","recommended":false}],"autonomous_ok":false}
```"#;
        let err = parse_foreman(text).unwrap_err();
        assert!(matches!(err, ForemanError::Diagnosis(_)), "{err:?}");
    }

    #[test]
    fn parse_foreman_rejects_an_unknown_confidence_and_an_empty_cluster_key() {
        let bad_confidence = r#"```json
{"cluster_key":"k","root_cause":"r","confidence":"confident","evidence":[],"options":[],"autonomous_ok":false}
```"#;
        assert!(matches!(
            parse_foreman(bad_confidence),
            Err(ForemanError::Diagnosis(_))
        ));
        let empty_key = r#"```json
{"cluster_key":"  ","root_cause":"r","confidence":"low","evidence":[],"options":[],"autonomous_ok":false}
```"#;
        assert!(matches!(
            parse_foreman(empty_key),
            Err(ForemanError::Diagnosis(_))
        ));
    }

    #[test]
    fn parse_foreman_last_fence_wins() {
        // Two fences: the first is a draft/example inside prose, the last
        // is the verdict (the factory-agent fence discipline).
        let stale = r#"{"cluster_key":"stale","root_cause":"old","confidence":"low","evidence":[],"options":[],"autonomous_ok":false}"#;
        let text =
            format!("draft:\n```json\n{stale}\n```\n\nfinal:\n```json\n{VERDICT_JSON}\n```\n");
        let v = parse_foreman(&text).expect("verdict");
        assert_eq!(v.cluster_key, "container-git-provisioning");
    }

    #[test]
    fn diagnosis_record_envelope_shapes_round_trip() {
        let v: ForemanVerdict = serde_json::from_str(VERDICT_JSON).expect("verdict");
        let ok = DiagnosisRecord::ok(v.clone());
        assert_eq!(ok.to_row_json(), serde_json::to_string(&ok).expect("json"));
        let parsed: DiagnosisRecord = serde_json::from_str(&ok.to_row_json()).expect("parse");
        assert_eq!(parsed, ok);
        assert!(!parsed.over_cap);

        let over = DiagnosisRecord::over_cap(v.clone());
        let parsed: DiagnosisRecord =
            serde_json::from_str(&over.to_row_json()).expect("over parse");
        assert!(parsed.over_cap && parsed.ok);
        assert_eq!(parsed.verdict, Some(v.clone()));

        let failed = DiagnosisRecord::failed("omp stopReason=aborted");
        let parsed: DiagnosisRecord =
            serde_json::from_str(&failed.to_row_json()).expect("failed parse");
        assert!(!parsed.ok);
        assert_eq!(parsed.error.as_deref(), Some("omp stopReason=aborted"));
        assert!(parsed.verdict.is_none());

        // The usage row is the full budget::Usage shape the store sums.
        let usage = Usage {
            tokens: 42,
            wall_clock_secs: 7,
            run_wall_clock_secs: 7,
            agent_invocations: 1,
            tool_calls: 3,
            ci_reruns: 0,
            pr_updates: 0,
            review_rounds: 0,
            dollars_cents: 0,
        };
        let json = usage_row_json(&usage);
        assert_eq!(serde_json::from_str::<Usage>(&json).expect("usage"), usage);
    }
}
