//! The judge/eval block (spec §1): the newest committed
//! `eval/judge-report-*.tsv` under the read-only checkout mount — mean
//! quality / plan_accuracy / regression_risk, verdict mix, row count, the
//! timestamp from the filename, the model from the rationale (`openjev` when
//! present, else `unknown`).
//!
//! Absence renders "no data" — never invented numbers. The factory-eval
//! scan results are log-only (no file the service has), so they render
//! `null` too (spec-sanctioned).

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{json, Value};

/// The judge summary for one checkout root (its `eval/` directory).
pub fn summary(checkout: &Path) -> Value {
    let eval_dir = checkout.join("eval");
    let Ok(rd) = std::fs::read_dir(&eval_dir) else {
        return json!({
            "available": false,
            "message": "no data — no eval/ directory under the checkout mount",
            "eval_scan": null,
        });
    };
    // The UTC stamp in the filename sorts lexicographically = chronologically.
    let mut newest: Option<std::path::PathBuf> = None;
    let mut newest_name = String::new();
    for entry in rd.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !(name.starts_with("judge-report-") && name.ends_with(".tsv")) {
            continue;
        }
        if name > newest_name.as_str() {
            newest_name = name.to_string();
            newest = Some(path);
        }
    }
    let Some(path) = newest else {
        return json!({
            "available": false,
            "message": "no data — no eval/judge-report-*.tsv under the checkout mount",
            "eval_scan": null,
        });
    };
    parse_report(&path)
}

fn parse_report(path: &Path) -> Value {
    let Ok(text) = std::fs::read_to_string(path) else {
        return json!({
            "available": false,
            "message": "no data — the newest judge report is unreadable",
            "eval_scan": null,
        });
    };
    let mut lines = text.lines();
    let Some(header) = lines.next() else {
        return json!({
            "available": false,
            "message": "no data — the newest judge report is empty",
            "eval_scan": null,
        });
    };
    let cols: Vec<&str> = header.split('\t').collect();
    let col = |name: &str| cols.iter().position(|c| *c == name);
    let (quality_i, plan_i, risk_i, verdict_i, rationale_i) = (
        col("quality"),
        col("plan_accuracy"),
        col("regression_risk"),
        col("verdict"),
        col("rationale"),
    );
    let mut rows = 0usize;
    let (mut q_sum, mut q_n) = (0.0f64, 0usize);
    let (mut p_sum, mut p_n) = (0.0f64, 0usize);
    let (mut r_sum, mut r_n) = (0.0f64, 0usize);
    let mut verdicts: BTreeMap<String, usize> = BTreeMap::new();
    let mut model = "unknown".to_string();
    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        rows += 1;
        let cells: Vec<&str> = line.split('\t').collect();
        if let Some(i) = quality_i {
            if let Some(v) = cells.get(i).and_then(|c| c.trim().parse::<f64>().ok()) {
                q_sum += v;
                q_n += 1;
            }
        }
        if let Some(i) = plan_i {
            if let Some(v) = cells.get(i).and_then(|c| c.trim().parse::<f64>().ok()) {
                p_sum += v;
                p_n += 1;
            }
        }
        if let Some(i) = risk_i {
            if let Some(v) = cells.get(i).and_then(|c| c.trim().parse::<f64>().ok()) {
                r_sum += v;
                r_n += 1;
            }
        }
        if let Some(i) = verdict_i {
            if let Some(v) = cells.get(i) {
                *verdicts.entry(v.trim().to_string()).or_default() += 1;
            }
        }
        if let Some(i) = rationale_i {
            if let Some(v) = cells.get(i) {
                if v.to_lowercase().contains("openjev") {
                    model = "openjev".to_string();
                }
            }
        }
    }
    let mean = |sum: f64, n: usize| -> Value {
        if n == 0 {
            Value::Null
        } else {
            json!((sum / n as f64 * 1000.0).round() / 1000.0)
        }
    };
    // The stamp: judge-report-<YYYYMMDDTHHMMSSZ>.tsv (scripts/judge_openjev.py).
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .trim_start_matches("judge-report-")
        .to_string();
    let timestamp = chrono::NaiveDateTime::parse_from_str(&stem, "%Y%m%dT%H%M%SZ")
        .map(|dt| dt.and_utc().to_rfc3339())
        .unwrap_or(stem);
    json!({
        "available": true,
        "file": path.file_name().and_then(|n| n.to_str()).unwrap_or_default(),
        "timestamp": timestamp,
        "rows": rows,
        "mean_quality": mean(q_sum, q_n),
        "mean_plan_accuracy": mean(p_sum, p_n),
        "mean_regression_risk": mean(r_sum, r_n),
        "verdicts": verdicts,
        "model": model,
        // factory-eval scan results are log-only (no file the service has)
        // — "no data", never invented numbers (spec §1).
        "eval_scan": null,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_checkout_renders_no_data() {
        let v = summary(Path::new("/nonexistent-checkout"));
        assert_eq!(v["available"], false);
        assert_eq!(v["eval_scan"], Value::Null);
    }

    #[test]
    fn report_parses_means_verdicts_and_model() {
        let dir = std::env::temp_dir().join(format!(
            "factory-web-judge-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("eval")).unwrap();
        let report = dir.join("eval").join("judge-report-20261216T052901Z.tsv");
        std::fs::write(
            &report,
            "task_id\trepo\ttier\tstate\tquality\tplan_accuracy\tregression_risk\tverdict\trationale\n\
             1\tdiscordmod\tTier2\tMerged\t4\t3\t1\tship\topenjev scored this row\n\
             2\tdiscordmod\tTier1\tMerged\t2\t3\t2\tship\tno model note\n",
        )
        .unwrap();
        let v = summary(&dir);
        assert_eq!(v["available"], true);
        assert_eq!(v["rows"], 2);
        assert_eq!(v["mean_quality"], 3.0);
        assert_eq!(v["mean_plan_accuracy"], 3.0);
        assert_eq!(v["mean_regression_risk"], 1.5);
        assert_eq!(v["verdicts"]["ship"], 2);
        assert_eq!(v["model"], "openjev");
        assert_eq!(v["timestamp"], "2026-12-16T05:29:01+00:00");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
