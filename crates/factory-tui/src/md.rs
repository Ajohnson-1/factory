//! Minimal Markdown -> ratatui `Line` rendering for the Plan tab: the
//! structures plan bodies actually carry — headings, bullets, code fences,
//! `**bold**`/`` `code` `` inline — styled for reading. Deliberately NOT a
//! CommonMark parser: tables, quotes, and rules render as stored text
//! (dim where they are decoration). A plan tab is for READING what the
//! agent is implementing, not editing. Pure: no width, no IO — the
//! Paragraph wraps at the pane edge like every other tab.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::theme;

/// A markdown plan body -> styled Lines, in order. Blank source lines are
/// empty Lines, so the spacing reads as stored.
pub fn render(body: &str) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut in_fence = false;
    for raw_line in body.lines() {
        // Agent-authored text never reaches the terminal raw: strip
        // ESC/OSC control sequences at the source (2026-12-11 audit).
        let cleaned = strip_controls(raw_line);
        let raw: &str = &cleaned;
        let trimmed = raw.trim_start();
        // Code fences toggle; markers and content render dim, indentation
        // verbatim.
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            out.push(Line::from(Span::styled(raw.to_string(), theme::md_dim())));
            continue;
        }
        if in_fence {
            out.push(Line::from(Span::styled(raw.to_string(), theme::md_dim())));
            continue;
        }
        if trimmed.is_empty() {
            out.push(Line::from(""));
            continue;
        }
        if let Some((level, text)) = heading(raw) {
            out.push(Line::from(Span::styled(
                text.to_string(),
                theme::md_heading(level),
            )));
            continue;
        }
        if trimmed.starts_with('>') {
            out.push(Line::from(Span::styled(raw.to_string(), theme::md_dim())));
            continue;
        }
        if trimmed.starts_with('|') {
            let style = if is_table_sep(trimmed) {
                theme::md_dim()
            } else {
                Style::default()
            };
            out.push(Line::from(Span::styled(raw.to_string(), style)));
            continue;
        }
        if is_rule(trimmed) {
            out.push(Line::from(Span::styled(raw.to_string(), theme::md_dim())));
            continue;
        }
        if let Some((indent, marker, rest)) = bullet(raw) {
            let mut spans = vec![Span::raw(format!("{indent}{marker} "))];
            spans.extend(inline(rest));
            out.push(Line::from(spans));
            continue;
        }
        out.push(Line::from(inline(raw)));
    }
    out
}

/// Drop C0/C1 control characters (tabs survive: they are indentation
/// in fences and bullets). Applied to every source line before any
/// span is built, so no rendering path in this module can smuggle a
/// terminal escape into the operator's terminal.
fn strip_controls(s: &str) -> String {
    s.chars()
        .filter(|c| *c == '\t' || !c.is_control())
        .collect()
}

/// `#`..`######` at column 0 followed by a space or EOL -> (level, text).
/// An indented `#` is not a heading (it renders literally — a fence that
/// leaked its marker must not become a title).
fn heading(raw: &str) -> Option<(usize, &str)> {
    let level = raw.chars().take_while(|&c| c == '#').count();
    if level == 0 || level > 6 {
        return None;
    }
    let rest = &raw[level..];
    if rest.is_empty() || rest.starts_with(' ') {
        Some((level, rest.trim()))
    } else {
        None
    }
}

/// `---` / `***` / `___` (three or more of one character).
fn is_rule(t: &str) -> bool {
    let Some(c) = t.chars().next() else {
        return false;
    };
    t.len() >= 3 && t.chars().all(|x| x == c)
}

/// A table separator row: only `|`, `-`, `:`, and spaces.
fn is_table_sep(t: &str) -> bool {
    !t.is_empty() && t.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
}

/// A list item -> (indent, marker, rest): `-`/`*`/`+` become `•`;
/// `1.`/`1)` keep their number. Leading whitespace (nesting) is kept.
fn bullet(raw: &str) -> Option<(&str, String, &str)> {
    let indent_len = raw.len() - raw.trim_start().len();
    let indent = &raw[..indent_len];
    let t = raw.trim_start();
    let b = t.as_bytes();
    if b.len() >= 2 && matches!(b[0], b'-' | b'*' | b'+') && b[1] == b' ' {
        return Some((indent, "•".to_string(), &t[2..]));
    }
    let digits = t.len() - t.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    if digits > 0
        && t.len() > digits + 1
        && matches!(b[digits], b'.' | b')')
        && b[digits + 1] == b' '
    {
        return Some((indent, t[..digits + 1].to_string(), &t[digits + 2..]));
    }
    None
}

/// Inline emphasis: `**bold**` and `` `code` `` — the two the plan bodies
/// actually use. An unterminated marker is not a hit and renders literally;
/// a hit's `after` is always past the closing marker, so the loop cannot
/// spin.
fn inline(text: &str) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut plain = String::new();
    let mut rest = text;
    while !rest.is_empty() {
        let Some((before, content, after, style)) = next_markup(rest) else {
            plain.push_str(rest);
            break;
        };
        plain.push_str(before);
        if !plain.is_empty() {
            spans.push(Span::raw(std::mem::take(&mut plain)));
        }
        spans.push(Span::styled(content.to_string(), style));
        rest = after;
    }
    if !plain.is_empty() {
        spans.push(Span::raw(plain));
    }
    spans
}

/// The earliest well-formed `**…**` or `` `…` `` in `text`: (plain before,
/// content, text after, style). Empty content (`****`) is not a hit.
fn next_markup(text: &str) -> Option<(&str, &str, &str, Style)> {
    let bold = text.find("**").and_then(|b| {
        text[b + 2..]
            .find("**")
            .map(|e| (b, b + 2, b + 2 + e, 2usize))
    });
    let code = text.find('`').and_then(|b| {
        text[b + 1..]
            .find('`')
            .map(|e| (b, b + 1, b + 1 + e, 1usize))
    });
    let (b, cs, ce, marker_len, style) = match (bold, code) {
        (Some(x), Some(y)) if x.0 <= y.0 => (
            x.0,
            x.1,
            x.2,
            x.3,
            Style::default().add_modifier(Modifier::BOLD),
        ),
        (Some(_x), Some(y)) => (
            y.0,
            y.1,
            y.2,
            y.3,
            Style::default().add_modifier(Modifier::DIM),
        ),
        (Some(x), None) => (
            x.0,
            x.1,
            x.2,
            x.3,
            Style::default().add_modifier(Modifier::BOLD),
        ),
        (None, Some(y)) => (
            y.0,
            y.1,
            y.2,
            y.3,
            Style::default().add_modifier(Modifier::DIM),
        ),
        (None, None) => return None,
    };
    if ce <= cs {
        return None;
    }
    Some((&text[..b], &text[cs..ce], &text[ce + marker_len..], style))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Color;

    fn text(lines: &[Line]) -> String {
        lines
            .iter()
            .map(|l| l.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn headings_become_styled_title_lines() {
        let lines = render("# Short title\n\n## Scope\n\n### Deep\nbody text");
        let t = text(&lines);
        assert!(t.contains("Short title"), "{t:?}");
        assert!(t.contains("Scope"), "{t:?}");
        assert!(t.contains("Deep"), "{t:?}");
        assert!(t.contains("body text"), "{t:?}");
        // the H1 carries the title accent: bold + cyan
        let h1 = &lines[0];
        assert_eq!(h1.spans[0].content, "Short title");
        assert!(h1.spans[0].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(h1.spans[0].style.fg, Some(Color::Cyan));
    }

    #[test]
    fn bullets_and_numbers_keep_their_shape() {
        let t = text(&render("- one\n  - nested\n1. first\n* star"));
        assert!(t.contains("• one"), "{t:?}");
        assert!(t.contains("  • nested"), "{t:?}");
        assert!(t.contains("1. first"), "{t:?}");
        assert!(t.contains("• star"), "{t:?}");
        // a line STARTING with *emphasis* is not a bullet
        let t2 = text(&render("*emphasis at start*"));
        assert!(t2.contains("*emphasis at start*"), "{t2:?}");
    }

    #[test]
    fn fences_render_dim_verbatim() {
        let lines = render("```rust\nfn main() {}\n```");
        assert_eq!(lines.len(), 3);
        for l in &lines {
            assert!(
                l.spans[0].style.add_modifier.contains(Modifier::DIM),
                "fence line not dim: {l:?}"
            );
        }
        assert_eq!(text(&lines).lines().nth(1).unwrap(), "fn main() {}");
    }

    #[test]
    fn inline_bold_and_code_split_into_spans() {
        let lines = render("the **big** `code` word");
        let spans = &lines[0].spans;
        assert_eq!(spans.len(), 5, "spans: {spans:?}");
        assert_eq!(spans[0].content, "the ");
        assert_eq!(spans[1].content, "big");
        assert!(spans[1].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(spans[2].content, " ");
        assert_eq!(spans[3].content, "code");
        assert!(spans[3].style.add_modifier.contains(Modifier::DIM));
        assert_eq!(spans[4].content, " word");
    }

    #[test]
    fn unterminated_markers_render_literally() {
        let t = text(&render("**oops and `tick"));
        assert!(t.contains("**oops and `tick"), "{t:?}");
    }

    #[test]
    fn tables_rules_quotes_stay_stored_and_dim() {
        let lines = render("| a | b |\n|---|---|\n> quote\n---");
        let t = text(&lines);
        assert!(t.contains("| a | b |"), "{t:?}");
        assert!(t.contains("> quote"), "{t:?}");
        for i in [1usize, 2, 3] {
            assert!(
                lines[i].spans[0].style.add_modifier.contains(Modifier::DIM),
                "line {i} not dim: {:?}",
                lines[i]
            );
        }
    }

    #[test]
    fn control_sequences_never_reach_spans() {
        // 2026-12-11 audit: agent text carrying ESC/OSC must render as
        // inert text — no escape byte survives into a span.
        let t = text(&render(
            "look \u{1b}[31mRED\u{1b}]8;;https://evil.example\u{07}link",
        ));
        assert!(!t.contains('\u{1b}'), "{t:?}");
        assert!(!t.contains("evil.example\u{07}"), "{t:?}");
        assert!(t.contains("RED"), "{t:?}");
    }
}
