//! The detail pane: the six-tab bar, the active tab's content (scrolled
//! by `detail_scroll`), the action bar (every offered action DISABLED —
//! execution lands in Task 2), and the help overlay. Tab geometry comes
//! from `layout::TAB_WIDTH` so hit-testing and drawing agree; the Events
//! tab renders event fields generically from the stored serde shape
//! (internally tagged `"type"`), never an exhaustive variant match.

use ratatui::{
    layout::{Constraint, Layout, Rect},
    text::{Line, Span, Text},
    widgets::{Block, Cell, Clear, Paragraph, Row, Table, TableState},
    Frame,
};

use factory_core::event::TaskEvent;
use factory_core::finding::{FindingClass, Severity};
use factory_core::state::TaskState;
use factory_store::CiRollup;

use crate::actions;
use crate::app::App;
use crate::detail::DetailData;
use crate::layout::TAB_WIDTH;
use crate::md;
use crate::theme;

/// The six tabs, in order; the labels double as the tab-bar cells.
pub const TAB_LABELS: [&str; 6] = [
    "[1 Overview]",
    "[2 Events]",
    "[3 Escalation]",
    "[4 Findings]",
    "[5 Runs]",
    "[6 Plan]",
];

/// Draw the detail pane: bordered block, tab bar on the first inner line,
/// the active tab's content below.
pub fn draw(f: &mut Frame, area: Rect, app: &App) {
    let block = Block::bordered().title(detail_title(app));
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [bar, content] = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(inner);
    draw_tab_bar(f, bar, app.tab);
    match app.detail.as_ref() {
        Some(d) => match app.tab.min(5) {
            0 => overview(f, content, app, d),
            1 => events(f, content, app, d),
            2 => escalation(f, content, app, d),
            3 => findings(f, content, app, d),
            4 => runs(f, content, app, d),
            _ => plan(f, content, app, d),
        },
        None => {
            let text = match app.selected_task_id() {
                Some(id) => format!("task {id}: loading…"),
                None => "no task selected".to_string(),
            };
            f.render_widget(Paragraph::new(text), content);
        }
    }
}

fn detail_title(app: &App) -> String {
    match app.selected_row() {
        Some(r) => format!("task {} — {}", r.id, theme::state_name(r.state)),
        None => "detail".to_string(),
    }
}

/// The tab bar: one cell per tab at `x + i * TAB_WIDTH`, active styled.
fn draw_tab_bar(f: &mut Frame, bar: Rect, active: usize) {
    for (i, label) in TAB_LABELS.iter().enumerate() {
        let x = bar.x + (i as u16) * TAB_WIDTH;
        let w = bar.right().saturating_sub(x).min(TAB_WIDTH);
        if w == 0 {
            break;
        }
        let cell = Rect::new(x, bar.y, w, bar.height);
        let style = if i == active {
            theme::tab_active()
        } else {
            theme::tab_inactive()
        };
        f.render_widget(Paragraph::new(*label).style(style), cell);
    }
}

// ---- Tab 1: Overview ----------------------------------------------------

/// Key:value lines over the projection, the board row (tier/pr/lease),
/// usage, head + CI, and the plan hashes.
fn overview(f: &mut Frame, content: Rect, app: &App, d: &DetailData) {
    let row = app.selected_row();
    let proj = d.projection.as_ref();
    let mut lines: Vec<String> = Vec::new();
    let state = proj
        .map(|p| theme::state_name(p.state))
        .or_else(|| row.map(|r| theme::state_name(r.state)))
        .unwrap_or("-");
    lines.push(format!("state: {state}"));
    lines.push(format!(
        "pre_escalation: {}",
        opt_state(proj.and_then(|p| p.pre_escalation))
    ));
    lines.push(format!(
        "pre_takeover: {}",
        opt_state(proj.and_then(|p| p.pre_takeover))
    ));
    lines.push(format!(
        "review_round: {}",
        proj.map(|p| p.review_round.to_string())
            .unwrap_or_else(|| "-".to_string())
    ));
    lines.push(format!(
        "tier: {}",
        row.and_then(|r| r.tier.as_deref()).unwrap_or("-")
    ));
    lines.push(format!(
        "pr: {}",
        row.and_then(|r| r.pr_url.as_deref()).unwrap_or("-")
    ));
    lines.push(format!(
        "plan approved: {}",
        d.approved_plan
            .as_ref()
            .map(|p| p.hash.clone())
            .unwrap_or_else(|| "-".to_string())
    ));
    lines.push(format!(
        "plan pending: {}",
        d.latest_plan
            .as_ref()
            .map(|p| p.hash.clone())
            .unwrap_or_else(|| "-".to_string())
    ));
    lines.push(format!("head: {}", head_text(d)));
    lines.push(format!("ci: {}", ci_text(d.ci.as_ref())));
    let u = d.usage.as_ref();
    lines.push(format!(
        "tokens: {}",
        u.map(|u| u.tokens.to_string())
            .unwrap_or_else(|| "-".to_string())
    ));
    lines.push(format!(
        "wall_clock: {}s",
        u.map(|u| u.wall_clock_secs.to_string())
            .unwrap_or_else(|| "-".to_string())
    ));
    lines.push(format!(
        "agent invocations: {}",
        u.map(|u| u.agent_invocations.to_string())
            .unwrap_or_else(|| "-".to_string())
    ));
    lines.push(format!(
        "tool calls: {}",
        u.map(|u| u.tool_calls.to_string())
            .unwrap_or_else(|| "-".to_string())
    ));
    lines.push(format!(
        "ci reruns: {}",
        u.map(|u| u.ci_reruns.to_string())
            .unwrap_or_else(|| "-".to_string())
    ));
    lines.push(format!(
        "pr updates: {}",
        u.map(|u| u.pr_updates.to_string())
            .unwrap_or_else(|| "-".to_string())
    ));
    lines.push(format!("lease: {}", lease_text(row)));
    let scroll = paragraph_scroll(app.detail_scroll, lines.len(), content.height);
    f.render_widget(
        Paragraph::new(lines.join("\n")).scroll((scroll, 0)),
        content,
    );
}

fn opt_state(s: Option<TaskState>) -> String {
    s.map(|s| theme::state_name(s).to_string())
        .unwrap_or_else(|| "-".to_string())
}

fn head_text(d: &DetailData) -> String {
    match &d.head {
        Some((pr, sha)) => format!("pr #{pr} @ {}", short_sha(sha)),
        None => "-".to_string(),
    }
}

fn ci_text(ci: Option<&CiRollup>) -> String {
    match ci {
        None => "-".to_string(),
        Some(c) if c.green => "green".to_string(),
        Some(c) => {
            let mut parts: Vec<String> = Vec::new();
            if !c.failed.is_empty() {
                let failed = c
                    .failed
                    .iter()
                    .map(|f| format!("{}({})", f.name, f.conclusion.as_deref().unwrap_or("?")))
                    .collect::<Vec<_>>()
                    .join(", ");
                parts.push(format!("failed: {failed}"));
            }
            if c.pending {
                if c.missing.is_empty() {
                    parts.push("pending".to_string());
                } else {
                    parts.push(format!("pending (missing: {})", c.missing.join(", ")));
                }
            }
            if parts.is_empty() {
                "unknown".to_string()
            } else {
                parts.join("; ")
            }
        }
    }
}

fn lease_text(row: Option<&factory_store::TaskRow>) -> String {
    match row {
        Some(r) if r.lease_owner.is_some() || r.lease_expires_at.is_some() => format!(
            "{} until {}",
            r.lease_owner.as_deref().unwrap_or("-"),
            r.lease_expires_at.as_deref().unwrap_or("-")
        ),
        _ => "-".to_string(),
    }
}

fn short_sha(sha: &str) -> String {
    sha[..sha.len().min(12)].to_string()
}

/// The Paragraph scroll offset for a `detail_scroll` value: G parks the
/// sentinel at u16::MAX (the pure handler cannot know the content height),
/// and past-the-end offsets render blank — clip to the last line. The extra
/// bound keeps ratatui's `pane_height + offset` u16 sum from overflowing.
fn paragraph_scroll(scroll: u16, line_count: usize, pane_height: u16) -> u16 {
    let last_line = u16::try_from(line_count.saturating_sub(1)).unwrap_or(u16::MAX);
    scroll.min(last_line).min(u16::MAX - pane_height)
}

// ---- Tab 2: Events ------------------------------------------------------

/// The replay timeline: seq | at | name | fields. The name and fields come
/// from the stored serde shape (`serde_json::to_value`): the internally
/// tagged `"type"` is the name, every remaining key renders generically —
/// no exhaustive match over `TaskEvent` variants.
fn events(f: &mut Frame, content: Rect, app: &App, d: &DetailData) {
    let widths = [
        Constraint::Length(6),  // seq
        Constraint::Length(20), // at
        Constraint::Length(28), // name
        Constraint::Fill(1),    // fields
    ];
    let rows: Vec<Row> = d
        .events
        .iter()
        .map(|rec| {
            let (name, fields) = event_name_fields(&rec.event);
            Row::new([
                Cell::from(rec.seq.to_string()),
                Cell::from(rec.at.format("%Y-%m-%dT%H:%M:%SZ").to_string()),
                Cell::from(name),
                Cell::from(fields),
            ])
        })
        .collect();
    // The offset only reaches a Table through the stateful render path
    // (the board.rs pattern); Frame::render_widget takes no state and
    // would silently drop it.
    let mut state = TableState::default();
    *state.offset_mut() = app.detail_scroll as usize;
    let table = Table::new(rows, widths).header(Row::new(["seq", "at", "name", "fields"]));
    f.render_stateful_widget(table, content, &mut state);
}

fn event_name_fields(event: &TaskEvent) -> (String, String) {
    match serde_json::to_value(event) {
        Ok(serde_json::Value::Object(map)) => {
            let name = map
                .get("type")
                .and_then(|t| t.as_str())
                .unwrap_or("?")
                .to_string();
            let fields = map
                .iter()
                .filter(|(k, _)| *k != "type")
                .map(|(k, v)| format!("{k}={}", json_text(v)))
                .collect::<Vec<_>>()
                .join(" ");
            (name, fields)
        }
        _ => ("?".to_string(), String::new()),
    }
}

fn json_text(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Null => String::new(),
        // Objects/arrays: compact JSON, whatever shape they carry.
        other => other.to_string(),
    }
}

// ---- Tab 3: Escalation ---------------------------------------------------

/// The stored packet VERBATIM — every line as stored, clipped at the edge,
/// no reflow (byte identity with `latest_escalation` and the `factory
/// status` print beats wrapping) — plus the `escalations_for` history as
/// `reason: first summary line`.
fn escalation(f: &mut Frame, content: Rect, app: &App, d: &DetailData) {
    let mut lines: Vec<String> = Vec::new();
    match d.escalation.as_ref() {
        Some(packet) => lines.extend(packet.split('\n').map(str::to_string)),
        None => lines.push("(no escalation packet)".to_string()),
    }
    if !d.escalation_history.is_empty() {
        lines.push(String::new());
        lines.push("-- history --".to_string());
        for (reason, summary) in &d.escalation_history {
            let first = summary.lines().next().unwrap_or("");
            lines.push(format!("{reason}: {first}"));
        }
    }
    // No `.wrap()`: the Paragraph renders each line verbatim, clipped.
    let scroll = paragraph_scroll(app.detail_scroll, lines.len(), content.height);
    f.render_widget(
        Paragraph::new(lines.join("\n")).scroll((scroll, 0)),
        content,
    );
}

// ---- Tab 4: Findings -----------------------------------------------------

/// Findings rows (id | class | severity | blocking | file:line | rationale
/// head) with the reviewer verdicts underneath.
fn findings(f: &mut Frame, content: Rect, app: &App, d: &DetailData) {
    let widths = [
        Constraint::Length(5),  // id
        Constraint::Length(24), // class
        Constraint::Length(10), // severity
        Constraint::Length(9),  // blocking
        Constraint::Fill(1),    // file:line
        Constraint::Fill(1),    // rationale head
    ];
    let rows: Vec<Row> = d
        .findings
        .iter()
        .map(|(id, _sha, finding)| {
            Row::new([
                Cell::from(id.to_string()),
                Cell::from(class_name(finding.class)),
                Cell::from(severity_name(finding.severity)),
                Cell::from(if finding.blocks() { "yes" } else { "no" }),
                Cell::from(format!("{}:{}", finding.file, finding.line)),
                Cell::from(finding.rationale.lines().next().unwrap_or("")),
            ])
        })
        .collect();
    let mut state = TableState::default();
    *state.offset_mut() = app.detail_scroll as usize;
    let table = Table::new(rows, widths).header(Row::new([
        "id",
        "class",
        "severity",
        "blocking",
        "file:line",
        "rationale",
    ]));
    if d.verdicts.is_empty() {
        f.render_stateful_widget(table, content, &mut state);
        return;
    }
    let verdict_h = d.verdicts.len().min(u16::MAX as usize) as u16;
    let [table_area, verdict_area] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(verdict_h)]).areas(content);
    f.render_stateful_widget(table, table_area, &mut state);
    let verdicts: Vec<String> = d
        .verdicts
        .iter()
        .map(|(reviewer, sha, approved)| {
            format!(
                "verdict: {reviewer} @ {} {}",
                short_sha(sha),
                if *approved { "approved" } else { "rejected" }
            )
        })
        .collect();
    f.render_widget(Paragraph::new(verdicts.join("\n")), verdict_area);
}

/// snake_case names resolved through the SAME serde vocabulary factory-core
/// serializes with (`#[serde(rename_all = "snake_case")]` on both enums —
/// the strings the status JSON emits), via serde_json exactly like the
/// Events tab resolves event names: the tab cannot drift from the store's
/// serialized shape.
fn class_name(c: FindingClass) -> String {
    serde_json::to_value(c)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "?".to_string())
}

fn severity_name(s: Severity) -> String {
    serde_json::to_value(s)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "?".to_string())
}

// ---- Tab 5: Runs ---------------------------------------------------------

/// Agent runs: run_id | role | status | tokens | started | finished. A run
/// still open in the store (`unfinished_runs`) is marked LIVE.
fn runs(f: &mut Frame, content: Rect, app: &App, d: &DetailData) {
    let live: std::collections::HashSet<&str> =
        d.live_runs.iter().map(|r| r.run_id.as_str()).collect();
    let widths = [
        Constraint::Length(20), // run_id
        Constraint::Length(14), // role
        Constraint::Length(12), // status
        Constraint::Length(10), // tokens
        Constraint::Length(20), // started
        Constraint::Fill(1),    // finished
    ];
    let rows: Vec<Row> = d
        .runs
        .iter()
        .map(|run| {
            let status = if live.contains(run.run_id.as_str()) {
                "LIVE".to_string()
            } else {
                run.status.clone()
            };
            Row::new([
                Cell::from(run.run_id.clone()),
                Cell::from(run.role.clone()),
                Cell::from(status),
                Cell::from(
                    run.tokens
                        .map(|t| t.to_string())
                        .unwrap_or_else(|| "-".to_string()),
                ),
                Cell::from(run.started_at.clone()),
                Cell::from(run.finished_at.as_deref().unwrap_or("-")),
            ])
        })
        .collect();
    let mut state = TableState::default();
    *state.offset_mut() = app.detail_scroll as usize;
    let table = Table::new(rows, widths).header(Row::new([
        "run_id", "role", "status", "tokens", "started", "finished",
    ]));
    f.render_stateful_widget(table, content, &mut state);
}

// ---- Tab 6: Plan ---------------------------------------------------------

/// The approved plan — the binding the running implementer is under (the
/// `approvals` join, 11A §3) — rendered as markdown: the version/hash/tier
/// header, then the body with headings styled, bullets, and dim code. When
/// nothing is approved, the pending newest renders instead, marked, so the
/// operator sees what a `factory approve` would bind. Reads only
/// `DetailData` (the store calls live in detail.rs's zero-write load).
fn plan(f: &mut Frame, content: Rect, app: &App, d: &DetailData) {
    let (plan, pending) = match (&d.approved_plan, &d.latest_plan) {
        (Some(p), _) => (Some(p), false),
        (None, Some(p)) => (Some(p), true),
        (None, None) => (None, false),
    };
    let mut lines: Vec<Line<'static>> = Vec::new();
    match plan {
        None => lines.push(Line::from(Span::styled(
            "(no plan version for this task)",
            theme::md_dim(),
        ))),
        Some(p) => {
            let marker = if pending { " · PENDING APPROVAL" } else { "" };
            lines.push(Line::from(Span::styled(
                format!(
                    "plan v{} · {} · {} · scope {} paths{} · {} protected decls",
                    p.id,
                    short_sha(&p.hash),
                    p.tier,
                    p.scope_paths.len(),
                    marker,
                    p.protected_path_decls.len()
                ),
                theme::tab_inactive(),
            )));
            lines.push(Line::from(""));
            lines.extend(md::render(&p.body));
        }
    }
    let scroll = paragraph_scroll(app.detail_scroll, lines.len(), content.height);
    f.render_widget(
        Paragraph::new(Text::from(lines)).scroll((scroll, 0)),
        content,
    );
}

// ---- Action bar ----------------------------------------------------------

/// The action bar: the actions legal for the selected task's state, ALL
/// rendered disabled (dim — execution lands in Task 2), plus the reason and
/// any store error verbatim.
pub fn draw_action_bar(f: &mut Frame, area: Rect, app: &App) {
    let ctx = actions::Ctx::default();
    let offered = app
        .selected_row()
        .map(|r| actions::allowed(r.state, &ctx))
        .unwrap_or_default();
    let mut spans = vec![Span::raw("actions: ")];
    if offered.is_empty() {
        spans.push(Span::raw("(none for this state)"));
    } else {
        for a in &offered {
            spans.push(Span::raw(" "));
            spans.push(Span::styled(
                format!("[{}]", a.label()),
                theme::action_disabled(),
            ));
        }
    }
    let reason = "actions land in Task 2";
    let line2 = match app.error.as_deref() {
        Some(e) => format!("{reason} — {e}"),
        None => reason.to_string(),
    };
    let [l1, l2] = Layout::vertical([Constraint::Min(1), Constraint::Min(1)]).areas(area);
    f.render_widget(Paragraph::new(Line::from(spans)), l1);
    f.render_widget(Paragraph::new(line2), l2);
}

// ---- Help overlay --------------------------------------------------------

const HELP_TEXT: &str = "\
factory tui — help (press ? to close)

  j/k or arrows    move / scroll the focused pane
  g / G            top / bottom
  PgUp / PgDn      page up / down
  Enter / Tab      toggle board <-> detail focus
  1-6              jump to detail tab (focus detail)
  Esc              close help / clear search / detail -> board
  /                text search (id repo state tier pr lease)
  f                cycle state filter
  r                cycle repo filter
  q / Ctrl-C       quit (q never while typing in search)

  mouse: click row/tab · double-click row opens detail · wheel scrolls

actions land in Task 2 — the bar shows the offered verbs, disabled.";

/// The help overlay: a centered bordered block, drawn LAST (over every
/// pane). `Clear` erases what is underneath so the overlay reads clean.
pub fn draw_help(f: &mut Frame, area: Rect) {
    let w = area.width.saturating_sub(8).min(78);
    let h = area.height.saturating_sub(4).min(24);
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    let rect = Rect::new(x, y, w, h);
    f.render_widget(Clear, rect);
    let block = Block::bordered().title(" help ");
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    f.render_widget(Paragraph::new(HELP_TEXT), inner);
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use factory_core::budget::Usage;
    use factory_core::event::{EscalationReason, Recorded, TaskEvent};
    use factory_core::finding::{Finding, FindingClass, Severity};
    use factory_core::state::{Task, TaskState};
    use factory_store::{CiRollup, PlanRow, RunRow, TaskRow};
    use ratatui::{backend::TestBackend, style::Modifier, Terminal};

    use super::*;
    use crate::app::{App, Focus};
    use crate::theme;

    fn task_row(id: u64, state: TaskState) -> TaskRow {
        TaskRow {
            id,
            repo: "discordmod".to_string(),
            state,
            pr_url: Some("https://x.dev/pr/7".to_string()),
            tier: Some("Tier2".to_string()),
            lease_owner: Some("worker-1".to_string()),
            lease_expires_at: Some("2026-12-08T00:00:00Z".to_string()),
        }
    }

    /// A fully populated synthetic bundle — the render tests need no store.
    fn synthetic() -> DetailData {
        let run = RunRow {
            run_id: "run-1".to_string(),
            task_id: 41,
            attempt: 1,
            role: "implementer".to_string(),
            status: "running".to_string(),
            detail: None,
            trace_path: None,
            tokens: Some(4242),
            tool_calls: Some(10),
            started_at: "2026-12-08T00:00:00Z".to_string(),
            finished_at: None,
            duration_secs: None,
        };
        DetailData {
            task_id: 41,
            projection: Some(Task {
                state: TaskState::Escalated,
                asked_from: None,
                pre_escalation: Some(TaskState::Implementing),
                pre_takeover: None,
                review_round: 2,
            }),
            events: vec![
                Recorded {
                    seq: 1,
                    task_id: 41,
                    dedup_key: "task:41:created".to_string(),
                    at: Utc::now(),
                    event: TaskEvent::TaskCreated {
                        prompt: "p".to_string(),
                        repo: "discordmod".to_string(),
                    },
                },
                Recorded {
                    seq: 2,
                    task_id: 41,
                    dedup_key: "tui-test:escalated".to_string(),
                    at: Utc::now(),
                    event: TaskEvent::Escalated {
                        reason: EscalationReason::LoopCap,
                    },
                },
            ],
            escalation: Some("## Escalation: pr_closed_unmerged\n\nline two".to_string()),
            escalation_history: vec![(
                "pr_closed_unmerged".to_string(),
                "## Escalation: pr_closed_unmerged\nmore".to_string(),
            )],
            findings: vec![(
                7,
                "deadbeef".to_string(),
                Finding {
                    reviewer: "correctness".to_string(),
                    head_sha: "deadbeef".to_string(),
                    file: "src/main.rs".to_string(),
                    line: 42,
                    severity: Severity::Major,
                    class: FindingClass::BlockingDefect,
                    rationale: "first rationale line\nsecond line".to_string(),
                    suggested_fix: None,
                },
            )],
            verdicts: vec![(
                "correctness".to_string(),
                "deadbeefcafe123".to_string(),
                true,
            )],
            runs: vec![run.clone()],
            live_runs: vec![run],
            usage: Some(Usage {
                tokens: 999,
                wall_clock_secs: 60,
                run_wall_clock_secs: 50,
                agent_invocations: 2,
                tool_calls: 10,
                ci_reruns: 0,
                pr_updates: 1,
                review_rounds: 2,
                dollars_cents: 0,
            }),
            head: Some((7, "deadbeefcafe1234567890".to_string())),
            ci: Some(CiRollup {
                green: true,
                pending: false,
                failed: vec![],
                missing: vec![],
            }),
            approved_plan: Some(PlanRow {
                id: 1,
                hash: "approvedhash".to_string(),
                body: "# TUI 1b: detail tabs\n\n## Scope\n\n- crates/factory-tui/**\n- docs/factory-tui.md\n\n```rust\nfn main() {}\n```\n\n**Approved** under the drift gate.\n".to_string(),
                tier: "Tier2".to_string(),
                scope_paths: vec![],
                protected_path_decls: vec![],
            }),
            latest_plan: None,
        }
    }

    fn app_with(tab: usize, state: TaskState) -> App {
        let mut app = App::default();
        app.set_snapshot(vec![task_row(41, state)], Some(synthetic()));
        app.tab = tab;
        app.focus = Focus::Detail;
        app
    }

    /// Render the detail pane alone (the whole backend IS the pane) and
    /// return the buffer as text.
    fn rendered(app: &App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(160, 20)).expect("test backend");
        let frame = terminal.draw(|f| draw(f, f.area(), app)).expect("draw");
        frame.buffer.content().iter().map(|c| c.symbol()).collect()
    }

    #[test]
    fn tab_bar_renders_all_six_tabs() {
        let app = app_with(0, TaskState::Escalated);
        let text = rendered(&app);
        for label in TAB_LABELS {
            assert!(text.contains(label), "tab bar missing {label:?}:\n{text:?}");
        }
        assert!(
            text.contains("task 41 — Escalated"),
            "detail title:\n{text:?}"
        );
    }

    #[test]
    fn overview_tab_renders_key_value_lines() {
        let app = app_with(0, TaskState::Escalated);
        let text = rendered(&app);
        for expected in [
            "state: Escalated",
            "pre_escalation: Implementing",
            "pre_takeover: -",
            "review_round: 2",
            "tier: Tier2",
            "pr: https://x.dev/pr/7",
            "plan approved: approvedhash",
            "plan pending: -",
            "head: pr #7 @ deadbeefcafe",
            "ci: green",
            "tokens: 999",
            "wall_clock: 60s",
            "lease: worker-1 until 2026-12-08T00:00:00Z",
        ] {
            assert!(
                text.contains(expected),
                "overview missing {expected:?}:\n{text:?}"
            );
        }
    }

    #[test]
    fn events_tab_renders_timeline_generically() {
        let app = app_with(1, TaskState::Escalated);
        let text = rendered(&app);
        // The internally tagged serde name + generic field rendering.
        for expected in [
            "seq",
            "at",
            "name",
            "fields",
            "task_created",
            "prompt=p",
            "repo=discordmod",
            "escalated",
            "reason=loop_cap",
        ] {
            assert!(
                text.contains(expected),
                "events missing {expected:?}:\n{text:?}"
            );
        }
    }

    #[test]
    fn escalation_tab_renders_packet_and_history() {
        let app = app_with(2, TaskState::Escalated);
        let text = rendered(&app);
        for expected in [
            "## Escalation: pr_closed_unmerged",
            "line two",
            "-- history --",
            "pr_closed_unmerged: ## Escalation: pr_closed_unmerged",
        ] {
            assert!(
                text.contains(expected),
                "escalation missing {expected:?}:\n{text:?}"
            );
        }
    }

    #[test]
    fn findings_tab_renders_rows_and_verdicts() {
        let app = app_with(3, TaskState::Escalated);
        let text = rendered(&app);
        for expected in [
            "blocking_defect",
            "major",
            "yes",
            "src/main.rs:42",
            "first rationale line",
            "verdict: correctness @ deadbeefcafe approved",
        ] {
            assert!(
                text.contains(expected),
                "findings missing {expected:?}:\n{text:?}"
            );
        }
        // Only the rationale HEAD renders, not the full body.
        assert!(!text.contains("second line"), "findings:\n{text:?}");
    }

    #[test]
    fn runs_tab_marks_unfinished_live() {
        let app = app_with(4, TaskState::Escalated);
        let text = rendered(&app);
        for expected in [
            "run-1",
            "implementer",
            "LIVE",
            "4242",
            "2026-12-08T00:00:00Z",
        ] {
            assert!(
                text.contains(expected),
                "runs missing {expected:?}:\n{text:?}"
            );
        }
        // The live run's stored status is replaced by the LIVE marker.
        assert!(!text.contains("running"), "runs:\n{text:?}");
    }

    #[test]
    fn plan_tab_renders_title_body_and_metadata() {
        let app = app_with(5, TaskState::Implementing);
        let text = rendered(&app);
        for expected in [
            "plan v1 · approvedhash · Tier2",
            "TUI 1b: detail tabs",
            "Scope",
            "• crates/factory-tui/**",
            "fn main() {}",
            "Approved under the drift gate.",
        ] {
            assert!(
                text.contains(expected),
                "plan tab missing {expected:?}:\n{text:?}"
            );
        }
        assert!(
            !text.contains("PENDING"),
            "an approved plan must not read pending:\n{text:?}"
        );
    }

    #[test]
    fn plan_tab_falls_back_to_the_pending_plan_marked() {
        let mut d = synthetic();
        d.approved_plan = None;
        d.latest_plan = Some(PlanRow {
            id: 3,
            hash: "pendinghash".to_string(),
            body: "# Pending extension\n\n- more scope".to_string(),
            tier: "Tier2".to_string(),
            scope_paths: vec!["src/**".to_string()],
            protected_path_decls: vec![],
        });
        let mut app = App::default();
        app.set_snapshot(vec![task_row(41, TaskState::AwaitingPlanApproval)], Some(d));
        app.tab = 5;
        app.focus = Focus::Detail;
        let text = rendered(&app);
        assert!(text.contains("PENDING APPROVAL"), "{text:?}");
        assert!(text.contains("Pending extension"), "{text:?}");
        assert!(text.contains("plan v3 · pendinghash"), "{text:?}");
    }

    #[test]
    fn plan_tab_no_plan_renders_the_placeholder() {
        let mut d = synthetic();
        d.approved_plan = None;
        d.latest_plan = None;
        let mut app = App::default();
        app.set_snapshot(vec![task_row(41, TaskState::Received)], Some(d));
        app.tab = 5;
        app.focus = Focus::Detail;
        let text = rendered(&app);
        assert!(text.contains("(no plan version for this task)"), "{text:?}");
    }

    #[test]
    fn action_bar_offers_allowed_actions_disabled() {
        // Escalated -> resume, abandon, ack — all DIM, plus the reason.
        let app = app_with(0, TaskState::Escalated);
        let mut terminal = Terminal::new(TestBackend::new(100, 4)).expect("test backend");
        let frame = terminal
            .draw(|f| draw_action_bar(f, f.area(), &app))
            .expect("draw");
        let text: String = frame.buffer.content().iter().map(|c| c.symbol()).collect();
        for expected in [
            "actions:",
            "[resume]",
            "[abandon]",
            "[ack]",
            "actions land in Task 2",
        ] {
            assert!(
                text.contains(expected),
                "action bar missing {expected:?}:\n{text:?}"
            );
        }
        // Every chip cell renders disabled: the DIM modifier is set.
        let dim = frame
            .buffer
            .content()
            .iter()
            .filter(|c| c.modifier.contains(Modifier::DIM))
            .count();
        assert!(
            dim >= "[resume]".len(),
            "chips must render disabled (DIM): {dim}"
        );
        assert!(theme::action_disabled()
            .add_modifier
            .contains(Modifier::DIM));
    }

    #[test]
    fn action_bar_empty_state_says_so() {
        let app = app_with(0, TaskState::Received);
        let mut terminal = Terminal::new(TestBackend::new(100, 4)).expect("test backend");
        let frame = terminal
            .draw(|f| draw_action_bar(f, f.area(), &app))
            .expect("draw");
        let text: String = frame.buffer.content().iter().map(|c| c.symbol()).collect();
        assert!(
            text.contains("(none for this state)"),
            "action bar:\n{text:?}"
        );
        assert!(text.contains("actions land in Task 2"));
    }

    #[test]
    fn action_bar_shows_store_error_verbatim() {
        let mut app = app_with(0, TaskState::Escalated);
        app.set_error(Some("store busy".to_string()));
        let mut terminal = Terminal::new(TestBackend::new(100, 4)).expect("test backend");
        let frame = terminal
            .draw(|f| draw_action_bar(f, f.area(), &app))
            .expect("draw");
        let text: String = frame.buffer.content().iter().map(|c| c.symbol()).collect();
        assert!(
            text.contains("actions land in Task 2 — store busy"),
            "action bar:\n{text:?}"
        );
    }

    #[test]
    fn help_overlay_renders_centered() {
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).expect("test backend");
        let frame = terminal.draw(|f| draw_help(f, f.area())).expect("draw");
        let text: String = frame.buffer.content().iter().map(|c| c.symbol()).collect();
        assert!(text.contains("factory tui — help"));
        assert!(text.contains("actions land in Task 2"));
        // Centered: w = min(100-8, 78) = 78, h = min(24-4, 24) = 20;
        // x = (100-78)/2 = 11, y = (24-20)/2 = 2 — the top-left border
        // corner sits exactly there.
        assert_eq!(frame.buffer[(11u16, 2u16)].symbol(), "┌");
    }

    /// A detail bundle with `n` rows in each table-backed list, ordered so
    /// the first visible row is identifiable (seq/id/run-<n>).
    fn synthetic_rows(n: usize) -> DetailData {
        let events = (1..=n as i64)
            .map(|seq| Recorded {
                seq,
                task_id: 41,
                dedup_key: format!("tui-test:{seq}"),
                at: Utc::now(),
                event: TaskEvent::TaskCreated {
                    prompt: "p".to_string(),
                    repo: "discordmod".to_string(),
                },
            })
            .collect();
        let findings = (1..=n as i64)
            .map(|id| {
                (
                    id,
                    "deadbeef".to_string(),
                    Finding {
                        reviewer: "correctness".to_string(),
                        head_sha: "deadbeef".to_string(),
                        file: "src/main.rs".to_string(),
                        line: 1,
                        severity: Severity::Info,
                        class: FindingClass::Maintainability,
                        rationale: format!("finding {id}"),
                        suggested_fix: None,
                    },
                )
            })
            .collect();
        let runs = (1..=n)
            .map(|i| RunRow {
                run_id: format!("run-{i}"),
                task_id: 41,
                attempt: 1,
                role: "implementer".to_string(),
                status: "succeeded".to_string(),
                detail: None,
                trace_path: None,
                tokens: Some(i as i64),
                tool_calls: Some(1),
                started_at: "2026-12-08T00:00:00Z".to_string(),
                finished_at: Some("2026-12-08T00:01:00Z".to_string()),
                duration_secs: Some(60),
            })
            .collect();
        DetailData {
            task_id: 41,
            projection: None,
            events,
            escalation: None,
            escalation_history: vec![],
            findings,
            verdicts: vec![],
            runs,
            live_runs: vec![],
            usage: None,
            head: None,
            ci: None,
            approved_plan: None,
            latest_plan: None,
        }
    }

    fn app_with_detail(tab: usize, detail: DetailData) -> App {
        let mut app = App::default();
        app.set_snapshot(vec![task_row(41, TaskState::Escalated)], Some(detail));
        app.tab = tab;
        app.focus = Focus::Detail;
        app
    }

    /// The first `width` cells of the detail pane's first visible data row.
    /// Pane geometry: border (1) + tab bar (1) + table header (1) put the
    /// first data row at y = 3; the first column starts at x = 1.
    fn first_data_cell(app: &App, width: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(160, 20)).expect("test backend");
        let mut cell = String::new();
        terminal
            .draw(|f| {
                draw(f, f.area(), app);
                for x in 1..1 + width {
                    cell.push_str(f.buffer_mut()[(x, 3)].symbol());
                }
            })
            .expect("draw");
        cell.trim_end().to_string()
    }

    /// The three TABLE tabs (Events, Findings, Runs) must scroll with
    /// detail_scroll: the offset rides the TableState through
    /// render_stateful_widget, exactly like board.rs. A regression here
    /// silently dead-writes app.detail_scroll (the pre-fix-batch bug).
    #[test]
    fn table_tabs_scroll_with_detail_scroll() {
        // (tab, first-column width, cell at detail_scroll=5, cell at G's
        // u16::MAX sentinel — ratatui clamps a table offset to the last
        // row, so the window ends at row 29 without panicking).
        for (tab, width, at_5, at_max) in [
            (1usize, 6u16, "6", "30"),  // Events: seq
            (3, 5, "6", "30"),          // Findings: id
            (4, 20, "run-6", "run-30"), // Runs: run_id
        ] {
            let mut app = app_with_detail(tab, synthetic_rows(30));
            app.detail_scroll = 5;
            assert_eq!(
                first_data_cell(&app, width),
                at_5,
                "tab {tab} must start at row 5 with detail_scroll=5"
            );
            app.detail_scroll = u16::MAX;
            assert_eq!(
                first_data_cell(&app, width),
                at_max,
                "tab {tab} must clip to the last row at u16::MAX"
            );
        }
    }

    /// The two PARAGRAPH tabs (Overview, Escalation) must clip the u16::MAX
    /// sentinel to their last line: ratatui's Paragraph adds the scroll
    /// offset to the pane height in u16 arithmetic, so an unclamped sentinel
    /// overflows (debug panic) and past-the-end offsets render blank.
    #[test]
    fn paragraph_tabs_clip_scroll_to_last_line() {
        let mut app = app_with(0, TaskState::Escalated);
        app.detail_scroll = u16::MAX;
        let text = rendered(&app);
        assert!(
            text.contains("lease: worker-1"),
            "overview must clip to its last line:\n{text:?}"
        );
        assert!(
            !text.contains("review_round: 2"),
            "overview must not render clipped-away lines:\n{text:?}"
        );
        let mut app = app_with(2, TaskState::Escalated);
        app.detail_scroll = u16::MAX;
        let text = rendered(&app);
        assert!(
            text.contains("pr_closed_unmerged: ## Escalation: pr_closed_unmerged"),
            "escalation must clip to its last line:\n{text:?}"
        );
        assert!(
            !text.contains("line two"),
            "escalation must not render clipped-away lines:\n{text:?}"
        );
    }
}
