//! Packet diagrams (14A §3): pure SVG rendering — bar charts for counts,
//! flow boxes for decisions. Discord embeds cannot render mermaid, so the
//! bridge attaches these to the packet post as a file and references it
//! from the embed image field (`attachment://diagram.svg`). No IO: data
//! in, SVG text out.

/// Discord-dark canvas colors (Discord renders the image on its own
/// embed background regardless of the viewer's app theme).
const BG: &str = "#2b2d31";
const FG: &str = "#dbdee1";
const MUTED: &str = "#949ba4";
const BOX: &str = "#313338";
const EDGE: &str = "#4e5058";

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn open_svg(w: usize, h: usize) -> String {
    format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='{w}' height='{h}' viewBox='0 0 {w} {h}'><rect width='100%' height='100%' fill='{BG}'/>"
    )
}

fn text(x: usize, y: usize, size: usize, fill: &str, anchor: &str, content: &str) -> String {
    format!(
        "<text x='{x}' y='{y}' font-family='sans-serif' font-size='{size}' fill='{fill}' text-anchor='{anchor}'>{content}</text>"
    )
}

/// Horizontal bar chart: one row per (label, count), zeros dropped.
/// Bars scale to the largest count; the count prints after its bar.
pub fn bar_chart(title: &str, subtitle: &str, rows: &[(&str, usize)], color: u32) -> String {
    let rows: Vec<(&str, usize)> = rows.iter().copied().filter(|(_, n)| *n > 0).collect();
    let w = 640usize;
    let header = 76usize;
    let row_h = 34usize;
    let h = header + rows.len() * row_h + 14;
    let max_count = rows.iter().map(|(_, n)| *n).max().unwrap_or(1).max(1);
    let hex = format!("#{color:06x}");
    let mut out = open_svg(w, h);
    out.push_str(&text(24, 34, 20, FG, "start", &esc(title)));
    out.push_str(&text(24, 56, 13, MUTED, "start", &esc(subtitle)));
    if rows.is_empty() {
        out.push_str(&text(
            24,
            header + 24,
            14,
            MUTED,
            "start",
            "nothing to chart",
        ));
    }
    for (i, (label, n)) in rows.iter().enumerate() {
        let y = header + i * row_h;
        let bar_w = (n * 340) / max_count;
        out.push_str(&text(24, y + 22, 14, FG, "start", &esc(label)));
        out.push_str(&format!(
            "<rect x='216' y='{y}' width='{bar_w}' height='18' rx='4' fill='{hex}'/>"
        ));
        out.push_str(&text(
            216 + bar_w + 10,
            y + 33,
            14,
            FG,
            "start",
            &n.to_string(),
        ));
    }
    out.push_str("</svg>");
    out
}

/// Vertical flow: boxes joined by down-arrows, first box highlighted in
/// the packet color.
pub fn flow_diagram(title: &str, subtitle: &str, steps: &[(&str, &str)], color: u32) -> String {
    let w = 640usize;
    let box_w = 400usize;
    let box_x = (w - box_w) / 2;
    let box_h = 52usize;
    let gap = 30usize;
    let top = 72usize;
    let h = top + steps.len() * (box_h + gap) - gap + 16;
    let hex = format!("#{color:06x}");
    let mut out = open_svg(w, h);
    out.push_str(&text(24, 34, 20, FG, "start", &esc(title)));
    out.push_str(&text(24, 56, 13, MUTED, "start", &esc(subtitle)));
    for (i, (label, sub)) in steps.iter().enumerate() {
        let y = top + i * (box_h + gap);
        let fill = if i == 0 { hex.as_str() } else { BOX };
        out.push_str(&format!(
            "<rect x='{box_x}' y='{y}' width='{box_w}' height='{box_h}' rx='8' fill='{fill}' stroke='{EDGE}'/>"
        ));
        out.push_str(&text(w / 2, y + 24, 16, FG, "middle", &esc(label)));
        out.push_str(&text(w / 2, y + 43, 12, MUTED, "middle", &esc(sub)));
        if steps.get(i + 1).is_some() {
            let cx = w / 2;
            let ay = y + box_h;
            let by = ay + gap;
            out.push_str(&format!(
                "<line x1='{cx}' y1='{ay}' x2='{cx}' y2='{}' stroke='{EDGE}' stroke-width='2'/>",
                by - 8
            ));
            out.push_str(&format!(
                "<polygon points='{cx},{by} {},{} {},{}' fill='{EDGE}'/>",
                cx - 7,
                by - 10,
                cx + 7,
                by - 10
            ));
        }
    }
    out.push_str("</svg>");
    out
}

/// One parked state fanning out to parallel options (the escalated
/// packet: Resume / Abandon / Takeover). Exactly three options render.
pub fn options_diagram(
    title: &str,
    top_label: &str,
    top_sub: &str,
    options: &[(&str, &str)],
    color: u32,
) -> String {
    let w = 640usize;
    let h = 252usize;
    let hex = format!("#{color:06x}");
    let mut out = open_svg(w, h);
    out.push_str(&text(24, 34, 20, FG, "start", &esc(title)));
    out.push_str(&text(24, 56, 13, MUTED, "start", &esc(top_sub)));
    out.push_str(&format!(
        "<rect x='170' y='72' width='300' height='52' rx='8' fill='{hex}' stroke='{EDGE}'/>"
    ));
    out.push_str(&text(320, 96, 16, FG, "middle", &esc(top_label)));
    out.push_str(&text(320, 115, 12, MUTED, "middle", &esc(top_sub)));
    out.push_str(&format!(
        "<line x1='320' y1='124' x2='320' y2='146' stroke='{EDGE}' stroke-width='2'/>"
    ));
    out.push_str(&format!(
        "<line x1='113' y1='146' x2='527' y2='146' stroke='{EDGE}' stroke-width='2'/>"
    ));
    for (i, (label, sub)) in options.iter().take(3).enumerate() {
        let cx = match i {
            0 => 113usize,
            1 => 320usize,
            _ => 527usize,
        };
        out.push_str(&format!(
            "<line x1='{cx}' y1='146' x2='{cx}' y2='162' stroke='{EDGE}' stroke-width='2'/>"
        ));
        out.push_str(&format!(
            "<rect x='{}' y='162' width='180' height='64' rx='8' fill='{BOX}' stroke='{EDGE}'/>",
            cx - 90
        ));
        out.push_str(&text(cx, 190, 15, FG, "middle", &esc(label)));
        out.push_str(&text(cx, 210, 11, MUTED, "middle", &esc(sub)));
    }
    out.push_str("</svg>");
    out
}

/// Area label for a scope pattern: first two path segments (the tree a
/// reviewer scans), after dropping a trailing recursive wildcard.
fn area_of(pattern: &str) -> String {
    let base = pattern.strip_suffix("/**").unwrap_or(pattern);
    let mut segs = base.split('/');
    let first = segs.next().unwrap_or("");
    match segs.next() {
        Some(second) if !second.is_empty() => format!("{first}/{second}"),
        _ => base.to_string(),
    }
}

/// Plan packet chart: scope patterns grouped by area, top 6 by count.
pub fn plan_diagram(
    subject: &str,
    tier: &str,
    scope: &[String],
    decl_count: usize,
    color: u32,
) -> String {
    let mut groups = std::collections::BTreeMap::new();
    for p in scope {
        *groups.entry(area_of(p)).or_insert(0usize) += 1;
    }
    let mut rows: Vec<(String, usize)> = groups.into_iter().collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    rows.truncate(6);
    let refs: Vec<(&str, usize)> = rows.iter().map(|(k, n)| (k.as_str(), *n)).collect();
    let subtitle = format!("{tier} · {decl_count} protected decl(s) · {subject}");
    bar_chart("Plan scope by area", &subtitle, &refs, color)
}

/// Security packet chart: unacked triggers counted by class.
pub fn security_diagram(triggers: &[String], color: u32) -> String {
    let (mut secret, mut path, mut auth, mut finding, mut escalate, mut other) =
        (0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
    for t in triggers {
        if t.starts_with("secret_in_diff:") {
            secret += 1;
        } else if t.starts_with("protected_path:") {
            path += 1;
        } else if t.starts_with("auth_crypto_path:") {
            auth += 1;
        } else if t.starts_with("finding:") {
            finding += 1;
        } else if t.starts_with("escalate:") {
            escalate += 1;
        } else {
            other += 1;
        }
    }
    let rows = [
        ("Secret-shaped lines", secret),
        ("Protected-path touches", path),
        ("Auth/crypto touches", auth),
        ("Reviewer findings", finding),
        ("Reviewer escalations", escalate),
        ("Other", other),
    ];
    bar_chart(
        "Security triggers by class",
        "merge blocked until acked",
        &rows,
        color,
    )
}

/// Answer packet flow: planner blocked, your reply unblocks, daemon
/// re-plans with the answers.
pub fn answer_diagram(n_questions: usize, color: u32) -> String {
    let subtitle = format!("{n_questions} question(s) waiting");
    flow_diagram(
        "Planner questions",
        &subtitle,
        &[
            ("Daemon asks", "planner is blocked"),
            ("You reply", "answers in this thread"),
            ("Daemon re-plans", "with your answers"),
        ],
        color,
    )
}

/// Escalated packet: parked state fanning out to the three exits.
pub fn escalated_diagram(short_reason: &str, color: u32) -> String {
    options_diagram(
        "Task escalated",
        &format!("Parked: {short_reason}"),
        "nothing proceeds until you choose",
        &[
            ("Resume", "retry from parked state"),
            ("Abandon", "end the task"),
            ("Takeover", "drive by hand"),
        ],
        color,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bar_chart_scales_and_labels() {
        let s = bar_chart(
            "T",
            "sub",
            &[("alpha", 3), ("beta", 1), ("zero", 0)],
            0xED4245,
        );
        assert!(s.starts_with("<svg"), "{s}");
        assert!(s.contains("alpha"), "{s}");
        assert!(s.contains("beta"), "{s}");
        assert!(!s.contains("zero"), "{s}");
        assert!(s.contains("#ed4245"), "{s}");
    }

    #[test]
    fn labels_are_xml_escaped() {
        let s = bar_chart("a<b &", "x", &[("<tag>", 1)], 0);
        assert!(s.contains("&lt;"), "{s}");
        assert!(s.contains("&amp;"), "{s}");
    }

    #[test]
    fn flow_and_options_render_steps() {
        let f = flow_diagram("T", "s", &[("One", "first"), ("Two", "second")], 0x5865F2);
        assert!(f.contains("One") && f.contains("Two"), "{f}");
        let o = options_diagram(
            "T",
            "Parked: loop cap",
            "waiting",
            &[
                ("Resume", "retry"),
                ("Abandon", "end"),
                ("Takeover", "manual"),
            ],
            0xFEE75C,
        );
        assert!(o.contains("Resume") && o.contains("Takeover"), "{o}");
    }

    #[test]
    fn security_diagram_counts_classes() {
        let trigs: Vec<String> = [
            "secret_in_diff:a".to_string(),
            "protected_path:x/y".to_string(),
            "protected_path:x/z".to_string(),
            "finding:f:1".to_string(),
        ]
        .to_vec();
        let s = security_diagram(&trigs, 0xED4245);
        assert!(s.contains("Secret-shaped lines"), "{s}");
        assert!(s.contains("Protected-path touches"), "{s}");
    }
}
