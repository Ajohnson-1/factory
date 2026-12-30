//! Packet → Discord embed + buttons (14A §3), and button `custom_id`
//! round-trip. Pure rendering: no IO, so the truncation/field rules are
//! pinned by unit tests. Discord caps: embed title 256, description
//! 4096, custom_id 100 chars — the store already truncates packets, and
//! rendering truncates again (defence in depth: a hand-written packet
//! row must never produce an API-rejected payload).

use factory_store::{
    NotificationRow, NOTIFY_ESCALATED, NOTIFY_FOREMAN_CLUSTER, NOTIFY_FOREMAN_PR_CONFIRM,
    NOTIFY_MERGE_CONFIRM, NOTIFY_PLAN, NOTIFY_SECURITY,
};
use serde_json::{json, Value};

/// Button verbs carried in `custom_id`s. One verb per discrete human
/// decision; free-text answers ride thread replies, never buttons.
pub const VERB_APPROVE: &str = "approve";
pub const VERB_REJECT: &str = "reject";
pub const VERB_RESUME: &str = "resume";
pub const VERB_ABANDON: &str = "abandon";
pub const VERB_ACK: &str = "ack";
/// 15A §5.2: the human "open the missing PR" confirm on a
/// `foreman_pr_confirm` packet.
pub const VERB_OPEN_PR: &str = "open_pr";
/// Human confirms an already-merged factory PR on a merge-guard packet.
pub const VERB_MERGE_CONFIRM: &str = "merge_confirm";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedButton {
    pub verb: String,
    pub task_id: u64,
    pub notification_id: u64,
    pub plan_version_id: u64,
}

pub fn custom_id(verb: &str, row: &NotificationRow) -> String {
    format!(
        "fct:{verb}:{}:{}:{}",
        row.task_id,
        row.id,
        row.plan_version_id.unwrap_or(0)
    )
}

pub fn parse_custom_id(raw: &str) -> Option<ParsedButton> {
    let mut parts = raw.split(':');
    if parts.next()? != "fct" {
        return None;
    }
    let verb = parts.next()?.to_string();
    if !matches!(
        verb.as_str(),
        VERB_APPROVE
            | VERB_REJECT
            | VERB_RESUME
            | VERB_ABANDON
            | VERB_ACK
            | VERB_OPEN_PR
            | VERB_MERGE_CONFIRM
    ) {
        return None;
    }
    let task_id: u64 = parts.next()?.parse().ok()?;
    let notification_id: u64 = parts.next()?.parse().ok()?;
    let plan_version_id: u64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(ParsedButton {
        verb,
        task_id,
        notification_id,
        plan_version_id,
    })
}

fn trunc(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let head: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{head}…")
    }
}

pub(crate) fn color_for(kind: &str) -> u32 {
    match kind {
        NOTIFY_PLAN => 0x5865F2,     // blurple: a decision is offered
        NOTIFY_SECURITY => 0xED4245, // red: merge blocked until ack
        NOTIFY_ESCALATED | NOTIFY_MERGE_CONFIRM => 0xFEE75C, // yellow: human decision needed
        _ => 0x57F287,               // green: question awaiting answer
    }
}

/// Buttons offered per park kind. `AwaitingAnswer` offers none: its verb
/// is free text in the thread (a button cannot carry the answer).
pub fn buttons_for(row: &NotificationRow) -> Vec<Value> {
    let btn = |verb: &str, label: &str, style: u32| {
        json!({
            "type": 2,
            "style": style,
            "label": label,
            "custom_id": custom_id(verb, row),
        })
    };
    match row.kind.as_str() {
        NOTIFY_PLAN => vec![
            btn(VERB_APPROVE, "Approve plan", 3),
            btn(VERB_REJECT, "Reject plan", 4),
        ],
        NOTIFY_ESCALATED => vec![
            btn(VERB_RESUME, "Resume task", 3),
            btn(VERB_ABANDON, "Abandon task", 4),
        ],
        NOTIFY_SECURITY => vec![btn(VERB_ACK, "Ack security escalation", 3)],
        NOTIFY_FOREMAN_PR_CONFIRM => vec![btn(VERB_OPEN_PR, "Open PR", 3)],
        NOTIFY_MERGE_CONFIRM => vec![
            btn(VERB_MERGE_CONFIRM, "Confirm merge", 3),
            btn(VERB_RESUME, "Resume task", 3),
            btn(VERB_ABANDON, "Abandon task", 4),
        ],
        _ => Vec::new(),
    }
}

pub fn embed_for(row: &NotificationRow) -> Value {
    let mut fields = vec![
        json!({ "name": "Task", "value": format!("#{}", row.task_id), "inline": true }),
        json!({ "name": "Repo", "value": row.repo, "inline": true }),
        json!({ "name": "State", "value": row.kind, "inline": true }),
    ];
    if let Some(url) = &row.pr_url {
        fields.push(json!({ "name": "PR", "value": url, "inline": false }));
    }
    json!({
        "title": trunc(&row.title, 256),
        "description": trunc(&row.body, 4096),
        "color": color_for(&row.kind),
        "fields": fields,
        "footer": { "text": format!("factory task {} · notification {}", row.task_id, row.id) },
    })
}

/// Full `POST /channels/{id}/messages` payload for a packet. All kinds
/// share one shape (title, markdown body as description, Task/Repo/State
/// fields, footer; per-kind color via `color_for`, buttons via
/// `buttons_for`). The foreman cluster kind (15A P1) rides this shared
/// arm: no buttons — its options are read in-thread. The PR-confirm kind
/// (15A §5.2) rides it with its single Open PR button (`buttons_for`).
/// Posts are SILENT embeds: no operator mention/ping — owner directive
/// 2026-12-16 turned the same-day ping off; packets are found by
/// checking the channel, not by notification. `with_image` attaches the
/// packet diagram referenced from the embed.
pub fn post_payload(row: &NotificationRow, with_image: bool) -> Value {
    let buttons = buttons_for(row);
    let mut payload = json!({ "embeds": [embed_for(row)] });
    if with_image {
        payload["embeds"][0]["image"] = json!({ "url": "attachment://diagram.svg" });
    }
    if !buttons.is_empty() {
        payload["components"] = json!([{ "type": 1, "components": buttons }]);
    }
    payload
}

/// Thread name for a packet: `task-<id> <kind>`, Discord thread names
/// cap at 100 chars (ours are far below). Cluster packets (15A §6) name
/// the thread after the cluster instead: the packet body opens with
/// `## Foreman — <cluster title>`; a body without that heading falls
/// back to the row's synthesized title.
pub fn thread_name(row: &NotificationRow) -> String {
    if row.kind == NOTIFY_FOREMAN_CLUSTER {
        let head = row
            .body
            .lines()
            .next()
            .unwrap_or("")
            .trim_start_matches(['#', ' ']);
        let name = head
            .split_once('—')
            .map(|(_, title)| title.trim())
            .filter(|t| !t.is_empty())
            .unwrap_or(if head.is_empty() {
                row.title.as_str()
            } else {
                head
            });
        return trunc(&format!("Foreman: {name}"), 100);
    }
    trunc(&format!("task-{} {}", row.task_id, row.kind), 100)
}

#[cfg(test)]
mod tests {
    use super::*;
    use factory_store::{NOTIFY_ANSWER, NOTIFY_PENDING};

    fn row(kind: &str) -> NotificationRow {
        NotificationRow {
            id: 7,
            task_id: 42,
            repo: "discordmod".into(),
            kind: kind.into(),
            dedup_key: format!("notify:42:{kind}:1"),
            title: "Task 42 needs your answer".into(),
            body: "Which cache?".into(),
            pr_url: Some("https://github.com/x/y/pull/3".into()),
            plan_version_id: Some(3),
            status: NOTIFY_PENDING.into(),
            attempts: 0,
            discord_message_id: None,
            discord_thread_id: None,
        }
    }

    #[test]
    fn buttons_per_kind() {
        let ids = |r: &NotificationRow| {
            buttons_for(r)
                .iter()
                .map(|b| b["custom_id"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(&row(NOTIFY_PLAN)),
            vec!["fct:approve:42:7:3", "fct:reject:42:7:3"]
        );
        assert_eq!(
            ids(&row(NOTIFY_ESCALATED)),
            vec!["fct:resume:42:7:3", "fct:abandon:42:7:3"]
        );
        assert_eq!(ids(&row(NOTIFY_SECURITY)), vec!["fct:ack:42:7:3"]);
        assert!(
            ids(&row(NOTIFY_ANSWER)).is_empty(),
            "answer rides thread text"
        );
        // 15A §5.2: the PR-confirm packet's single button; the pr-confirm
        // rows carry no plan version (the 0 sentinel keeps the
        // `fct:open_pr:<task>:<row>:0` shape under Discord's 100-char cap).
        assert_eq!(
            ids(&row(NOTIFY_FOREMAN_PR_CONFIRM)),
            vec!["fct:open_pr:42:7:3"]
        );
        let mut merge = row(NOTIFY_MERGE_CONFIRM);
        merge.plan_version_id = None;
        assert_eq!(
            ids(&merge),
            vec![
                "fct:merge_confirm:42:7:0",
                "fct:resume:42:7:0",
                "fct:abandon:42:7:0"
            ]
        );
        let mut confirm = row(NOTIFY_FOREMAN_PR_CONFIRM);
        confirm.plan_version_id = None;
        assert_eq!(custom_id(VERB_OPEN_PR, &confirm), "fct:open_pr:42:7:0");
        assert!(custom_id(VERB_OPEN_PR, &confirm).chars().count() <= 100);
        // The cluster packet keeps its buttons-off contract.
        assert!(ids(&row(NOTIFY_FOREMAN_CLUSTER)).is_empty());
    }

    #[test]
    fn custom_id_roundtrip() {
        let r = row(NOTIFY_PLAN);
        let id = custom_id(VERB_APPROVE, &r);
        let p = parse_custom_id(&id).unwrap();
        assert_eq!(p.verb, VERB_APPROVE);
        assert_eq!(p.task_id, 42);
        assert_eq!(p.notification_id, 7);
        assert_eq!(p.plan_version_id, 3);
        assert!(parse_custom_id("fct:approve:42:7").is_none());
        assert!(parse_custom_id("fct:explode:42:7:3").is_none());
        assert!(parse_custom_id("other:approve:42:7:3").is_none());
        assert!(parse_custom_id("fct:approve:42:7:3:extra").is_none());
        // The 15A §5.2 verb round-trips.
        let open = custom_id(VERB_OPEN_PR, &r);
        let p = parse_custom_id(&open).expect("open_pr parses");
        assert_eq!(p.verb, VERB_OPEN_PR);
        assert_eq!(p.task_id, 42);
        assert_eq!(p.notification_id, 7);
        assert_eq!(p.plan_version_id, 3);
        let merged = custom_id(VERB_MERGE_CONFIRM, &r);
        let p = parse_custom_id(&merged).expect("merge_confirm parses");
        assert_eq!(p.verb, VERB_MERGE_CONFIRM);
        assert_eq!(p.task_id, 42);
        assert_eq!(p.notification_id, 7);
    }

    #[test]
    fn embed_carries_pr_link_and_truncates() {
        let mut r = row(NOTIFY_ANSWER);
        r.body = "x".repeat(9000);
        let e = embed_for(&r);
        assert_eq!(e["title"], "Task 42 needs your answer");
        assert!(e["description"].as_str().unwrap().chars().count() <= 4096);
        let desc = e["description"].as_str().unwrap().to_string();
        assert!(desc.ends_with('…'));
        let fields = e["fields"].as_array().unwrap();
        assert!(fields
            .iter()
            .any(|f| f["value"] == "https://github.com/x/y/pull/3"));
    }

    #[test]
    fn post_payload_omits_components_without_buttons() {
        assert!(post_payload(&row(NOTIFY_ANSWER), false)
            .get("components")
            .is_none());
        let p = post_payload(&row(NOTIFY_PLAN), false);
        assert_eq!(
            p["components"][0]["components"].as_array().unwrap().len(),
            2
        );
        // Silent embed: no content key, image only when attached.
        assert!(p.get("content").is_none());
        assert!(p["embeds"][0].get("image").is_none());
    }

    #[test]
    fn post_payload_never_mentions_operators() {
        // Owner directive 2026-12-16: packet posts stay silent — no
        // operator ping, with or without the diagram attachment. The
        // ping shipped the same morning and was turned off the same
        // day; this pins the off state.
        let p = post_payload(&row(NOTIFY_PLAN), true);
        assert!(p.get("content").is_none(), "no ping content: {p}");
        assert!(
            p.get("allowed_mentions").is_none(),
            "no mention parsing: {p}"
        );
        assert_eq!(p["embeds"][0]["image"]["url"], "attachment://diagram.svg");
    }

    #[test]
    fn cluster_thread_name_uses_packet_heading() {
        let mut r = row(NOTIFY_FOREMAN_CLUSTER);
        r.title = "Foreman cluster packet".into();
        r.body = "## Foreman — cache layer cluster\n### Root cause\nstale cache".into();
        assert_eq!(thread_name(&r), "Foreman: cache layer cluster");
        // No heading in the body: the first line itself names the thread.
        r.body = "loose first line".into();
        assert_eq!(thread_name(&r), "Foreman: loose first line");
        // Empty body: fall back to the row's synthesized title.
        r.body = String::new();
        assert_eq!(thread_name(&r), "Foreman: Foreman cluster packet");
        // Non-cluster kinds keep the `task-<id> <kind>` discipline.
        assert_eq!(thread_name(&row(NOTIFY_ANSWER)), "task-42 awaiting_answer");
    }
}
