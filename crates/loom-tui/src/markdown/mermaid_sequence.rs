//! Sequence diagram parser and Unicode lifeline renderer for Mermaid blocks.

use std::collections::HashMap;

use crate::width::display_width;

use super::{MAX_NODES, MermaidRender, chars_to_string, set_char, write_str};

const MAX_SEQUENCE_MESSAGES: usize = 128;

#[derive(Debug, Clone)]
struct SeqParticipant {
    #[allow(dead_code)]
    id: String,
    label: String,
}

#[derive(Debug, Clone)]
struct SeqMessage {
    from: usize,
    to: usize,
    dashed: bool,
    text: String,
}

fn upsert_participant(
    participants: &mut Vec<SeqParticipant>,
    index: &mut HashMap<String, usize>,
    id: &str,
    label: Option<&str>,
) -> Option<usize> {
    if let Some(&idx) = index.get(id) {
        if let Some(lbl) = label {
            participants[idx].label = lbl.to_string();
        }
        return Some(idx);
    }
    if participants.len() >= MAX_NODES {
        return None;
    }
    let idx = participants.len();
    participants.push(SeqParticipant {
        id: id.to_string(),
        label: label.unwrap_or(id).to_string(),
    });
    index.insert(id.to_string(), idx);
    Some(idx)
}

fn parse_seq_message(line: &str) -> Option<(&str, &str, bool, &str)> {
    let ops = [
        ("-->>", true),
        ("->>", false),
        ("-->", true),
        ("--x", true),
        ("-x", false),
        ("->", false),
    ];
    for (op, dashed) in ops {
        if let Some((lhs, rhs)) = line.split_once(op) {
            let from = lhs.trim();
            let (to, msg) = match rhs.split_once(':') {
                Some((t, m)) => (t.trim(), m.trim()),
                None => (rhs.trim(), ""),
            };
            if !from.is_empty() && !to.is_empty() {
                return Some((from, to, dashed, msg));
            }
        }
    }
    None
}

pub(super) fn render_sequence_diagram(source: &str, max_width: usize) -> MermaidRender {
    let mut participants: Vec<SeqParticipant> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut messages: Vec<SeqMessage> = Vec::new();
    let mut skipped_header = false;

    for raw in source.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("%%") {
            continue;
        }
        if !skipped_header {
            skipped_header = true;
            continue;
        }
        if let Some(rest) = line
            .strip_prefix("participant ")
            .or_else(|| line.strip_prefix("actor "))
        {
            if let Some((id, alias)) = rest.split_once(" as ") {
                upsert_participant(&mut participants, &mut index, id.trim(), Some(alias.trim()));
            } else {
                let id = rest.trim();
                if !id.is_empty() {
                    upsert_participant(&mut participants, &mut index, id, None);
                }
            }
            continue;
        }
        let first = line.split_whitespace().next().unwrap_or("");
        if matches!(
            first,
            "autonumber"
                | "activate"
                | "deactivate"
                | "Note"
                | "note"
                | "loop"
                | "alt"
                | "else"
                | "opt"
                | "par"
                | "end"
                | "rect"
        ) {
            continue;
        }
        if let Some((from_id, to_id, dashed, text)) = parse_seq_message(line) {
            if messages.len() >= MAX_SEQUENCE_MESSAGES {
                return MermaidRender::Fallback("too many messages");
            }
            let Some(from) = upsert_participant(&mut participants, &mut index, from_id, None)
            else {
                return MermaidRender::Fallback("too wide");
            };
            let Some(to) = upsert_participant(&mut participants, &mut index, to_id, None) else {
                return MermaidRender::Fallback("too wide");
            };
            messages.push(SeqMessage {
                from,
                to,
                dashed,
                text: text.to_string(),
            });
        }
    }

    if participants.is_empty() || messages.is_empty() {
        return MermaidRender::Fallback("malformed diagram");
    }

    let box_widths: Vec<usize> = participants
        .iter()
        .map(|p| display_width(&p.label) + 4)
        .collect();
    let mut gaps = vec![4usize; participants.len().saturating_sub(1)];
    for msg in &messages {
        if msg.from == msg.to {
            continue;
        }
        let (lo, hi) = if msg.from < msg.to {
            (msg.from, msg.to)
        } else {
            (msg.to, msg.from)
        };
        if hi == lo + 1 {
            let needed = display_width(&msg.text) + 4;
            if needed > gaps[lo] {
                gaps[lo] = needed;
            }
        }
    }

    let mut xs = Vec::with_capacity(participants.len());
    let mut left_x = 0usize;
    for (i, bw) in box_widths.iter().enumerate() {
        xs.push(left_x + bw / 2);
        left_x += bw + gaps.get(i).copied().unwrap_or(0);
    }
    let total_width = left_x;
    if total_width > max_width {
        return MermaidRender::Fallback("too wide");
    }

    let mut out = Vec::new();
    let mut top = String::new();
    let mut mid = String::new();
    let mut bot = String::new();
    for (i, p) in participants.iter().enumerate() {
        if i > 0 {
            let g = " ".repeat(gaps[i - 1]);
            top.push_str(&g);
            mid.push_str(&g);
            bot.push_str(&g);
        }
        let bar = "─".repeat(display_width(&p.label) + 2);
        top.push_str(&format!("┌{bar}┐"));
        mid.push_str(&format!("│ {} │", p.label));
        bot.push_str(&format!("└{bar}┘"));
    }
    out.push(top);
    out.push(mid);
    out.push(bot);

    let lifeline_row = |width: usize, xs: &[usize]| -> Vec<char> {
        let mut row = vec![' '; width];
        for &x in xs {
            set_char(&mut row, x, '│');
        }
        row
    };

    for msg in &messages {
        if msg.from == msg.to {
            let x = xs[msg.from];
            let mut row = lifeline_row(total_width, &xs);
            let label = format!("↻ {}", msg.text);
            if x + 2 + display_width(&label) <= max_width {
                row.resize((x + 2 + display_width(&label)).max(row.len()), ' ');
                write_str(&mut row, x + 2, &label);
            }
            out.push(chars_to_string(&row));
            continue;
        }
        let right = msg.from < msg.to;
        let (x1, x2) = if right {
            (xs[msg.from], xs[msg.to])
        } else {
            (xs[msg.to], xs[msg.from])
        };

        if !msg.text.is_empty() {
            let mut lbl_row = lifeline_row(total_width, &xs);
            let lw = display_width(&msg.text);
            let span = x2.saturating_sub(x1);
            let start = if lw < span {
                x1 + (span - lw) / 2
            } else {
                x1 + 1
            };
            write_str(&mut lbl_row, start, &msg.text);
            out.push(chars_to_string(&lbl_row));
        }

        let mut arrow_row = lifeline_row(total_width, &xs);
        let fill = if msg.dashed { '┄' } else { '─' };
        for x in (x1 + 1)..x2 {
            set_char(&mut arrow_row, x, fill);
        }
        if right && x2 > x1 {
            set_char(&mut arrow_row, x2 - 1, '▶');
        } else if !right && x2 > x1 {
            set_char(&mut arrow_row, x1 + 1, '◀');
        }
        out.push(chars_to_string(&arrow_row));
    }
    out.push(chars_to_string(&lifeline_row(total_width, &xs)));
    MermaidRender::Diagram(out)
}
