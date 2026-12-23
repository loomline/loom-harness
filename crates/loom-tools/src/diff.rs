use serde::{Deserialize, Serialize};

/// One unified-diff hunk emitted in structured edit output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffHunk {
    pub old_start: usize,
    pub old_lines: usize,
    pub new_start: usize,
    pub new_lines: usize,
    pub lines: Vec<String>,
}

/// Machine-readable edit summary attached to `ToolResult.structured_output`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEditDiff {
    pub kind: String,
    pub path: String,
    pub replacements: usize,
    pub match_modes: Vec<String>,
    pub hunks: Vec<DiffHunk>,
    pub unified_diff: String,
}

fn parse_range(token: &str) -> (usize, usize) {
    let stripped = token.trim_start_matches(['-', '+']).trim();
    match stripped.split_once(',') {
        Some((start, count)) => (
            start.parse::<usize>().unwrap_or(0),
            count.parse::<usize>().unwrap_or(0),
        ),
        None => (stripped.parse::<usize>().unwrap_or(0), 1),
    }
}

fn parse_hunk_header(line: &str) -> Option<(usize, usize, usize, usize)> {
    let inner = line.strip_prefix("@@ ")?;
    let (ranges, _) = inner.split_once(" @@")?;
    let mut parts = ranges.split_whitespace();
    let old = parts.next()?;
    let new = parts.next()?;
    let (old_start, old_lines) = parse_range(old);
    let (new_start, new_lines) = parse_range(new);
    Some((old_start, old_lines, new_start, new_lines))
}

/// Compute a structured unified diff between LF-normalized `original` and
/// `updated` file contents using `diffy`.
pub fn build_edit_diff(
    display_path: &str,
    original: &str,
    updated: &str,
    replacements: usize,
    match_modes: Vec<String>,
) -> FileEditDiff {
    let raw_patch = diffy::create_patch(original, updated).to_string();
    let mut out_lines: Vec<String> = Vec::new();
    let mut hunks: Vec<DiffHunk> = Vec::new();
    let mut current: Option<DiffHunk> = None;

    for (index, line) in raw_patch.lines().enumerate() {
        if index == 0 && line.starts_with("--- ") {
            out_lines.push(format!("--- a/{display_path}"));
            continue;
        }
        if index == 1 && line.starts_with("+++ ") {
            out_lines.push(format!("+++ b/{display_path}"));
            continue;
        }
        out_lines.push(line.to_string());
        if let Some((old_start, old_lines, new_start, new_lines)) = parse_hunk_header(line) {
            if let Some(hunk) = current.take() {
                hunks.push(hunk);
            }
            current = Some(DiffHunk {
                old_start,
                old_lines,
                new_start,
                new_lines,
                lines: Vec::new(),
            });
        } else if let Some(hunk) = current.as_mut() {
            hunk.lines.push(line.to_string());
        }
    }
    if let Some(hunk) = current {
        hunks.push(hunk);
    }

    let unified_diff = if out_lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", out_lines.join("\n"))
    };

    FileEditDiff {
        kind: "file_edit".to_string(),
        path: display_path.to_string(),
        replacements,
        match_modes,
        hunks,
        unified_diff,
    }
}
