//! Deterministic, budget-bounded S0 skill metadata index rendering with fair
//! two-phase degradation (`full -> name-only -> omitted`).

use crate::model::{SKILL_PATH_GUIDANCE, Skill};
use crate::options::SkillsMetadataRender;
use crate::validate::normalize_skill_description;

/// Strategy trait for rendering the S0 skill metadata index.
///
/// Secondary hosts may supply a custom implementation to override formatting,
/// filtering, or degradation policy without modifying the runtime loop.
pub trait SkillIndexRenderer: Send + Sync {
    fn render(&self, skills: &[Skill], max_bytes: Option<usize>) -> SkillsMetadataRender;
}

/// Default deterministic S0 skill metadata index renderer delegating to
/// two-phase fair degradation (`full -> name-only -> omitted`).
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultSkillIndexRenderer;

impl DefaultSkillIndexRenderer {
    pub fn new() -> Self {
        Self
    }
}

impl SkillIndexRenderer for DefaultSkillIndexRenderer {
    fn render(&self, skills: &[Skill], max_bytes: Option<usize>) -> SkillsMetadataRender {
        render_skills_metadata(skills, max_bytes)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryState {
    Full,
    NameOnly,
    Omitted,
}

struct IndexEntry {
    full_line: String,
    name_only_line: String,
    has_directory: bool,
    state: EntryState,
}

impl IndexEntry {
    fn from_skill(skill: &Skill) -> Self {
        let normalized_description = normalize_skill_description(&skill.description);
        let (full_line, has_directory) = match skill.filesystem_directory() {
            Some(dir) => (
                format!(
                    "- {}: {} (directory: {})",
                    skill.name,
                    normalized_description,
                    dir.display()
                ),
                true,
            ),
            None => (
                format!("- {}: {}", skill.name, normalized_description),
                false,
            ),
        };
        Self {
            full_line,
            name_only_line: format!("- {}", skill.name),
            has_directory,
            state: EntryState::Full,
        }
    }

    fn current_line(&self) -> Option<&str> {
        match self.state {
            EntryState::Full => Some(&self.full_line),
            EntryState::NameOnly => Some(&self.name_only_line),
            EntryState::Omitted => None,
        }
    }

    fn current_len(&self) -> usize {
        self.current_line().map_or(0, str::len)
    }

    fn degradation_savings(&self) -> usize {
        self.full_line
            .len()
            .saturating_sub(self.name_only_line.len())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LayoutMetrics {
    total_bytes: usize,
    included_count: usize,
    degraded_count: usize,
    omitted_count: usize,
    include_guidance: bool,
}

fn footer_text(degraded_count: usize, omitted_count: usize) -> Option<String> {
    match (degraded_count, omitted_count) {
        (0, 0) => None,
        (degraded, 0) => Some(format!(
            "... ({degraded} skill{} shown as name-only due to metadata budget; use /skill:<name> to invoke)",
            if degraded == 1 { "" } else { "s" }
        )),
        (0, omitted) => Some(format!(
            "... (+{omitted} more skill{} omitted due to metadata budget; use /skill:<name> to invoke)",
            if omitted == 1 { "" } else { "s" }
        )),
        (degraded, omitted) => Some(format!(
            "... ({degraded} skill{} shown as name-only, +{omitted} omitted due to metadata budget; use /skill:<name> to invoke)",
            if degraded == 1 { "" } else { "s" }
        )),
    }
}

/// Recompute the exact rendered byte length from scratch so non-monotonic
/// footer transitions (`0->1`, `1->2`, `9->10`) and guidance omission never
/// drift from the materialized output.
fn compute_layout(entries: &[IndexEntry]) -> LayoutMetrics {
    let mut included_count = 0usize;
    let mut degraded_count = 0usize;
    let mut omitted_count = 0usize;
    let mut include_guidance = false;
    let mut entries_bytes = 0usize;

    for entry in entries {
        match entry.state {
            EntryState::Full => {
                included_count += 1;
                entries_bytes += entry.full_line.len();
                if entry.has_directory {
                    include_guidance = true;
                }
            }
            EntryState::NameOnly => {
                included_count += 1;
                degraded_count += 1;
                entries_bytes += entry.name_only_line.len();
            }
            EntryState::Omitted => {
                omitted_count += 1;
            }
        }
    }

    let footer_bytes = footer_text(degraded_count, omitted_count).map_or(0, |text| text.len());
    let total_bytes = if included_count == 0 {
        footer_bytes
    } else {
        let prefix_bytes = if include_guidance {
            SKILL_PATH_GUIDANCE.len() + 2
        } else {
            0
        };
        let entry_newlines = included_count - 1;
        let footer_newline = usize::from(footer_bytes > 0);
        prefix_bytes + entries_bytes + entry_newlines + footer_newline + footer_bytes
    };

    LayoutMetrics {
        total_bytes,
        included_count,
        degraded_count,
        omitted_count,
        include_guidance,
    }
}

fn materialize(entries: &[IndexEntry], layout: LayoutMetrics) -> String {
    let footer = footer_text(layout.degraded_count, layout.omitted_count);
    let mut out = String::with_capacity(layout.total_bytes);
    if layout.included_count > 0 {
        if layout.include_guidance {
            out.push_str(SKILL_PATH_GUIDANCE);
            out.push_str("\n\n");
        }
        let mut first = true;
        for entry in entries {
            if let Some(line) = entry.current_line() {
                if !first {
                    out.push('\n');
                }
                first = false;
                out.push_str(line);
            }
        }
        if let Some(footer) = footer {
            out.push('\n');
            out.push_str(&footer);
        }
    } else if let Some(footer) = footer {
        out.push_str(&footer);
    }
    debug_assert_eq!(out.len(), layout.total_bytes);
    out
}

/// Render model-invocable skill metadata entries within an optional hard byte
/// budget.
///
/// Entries are sorted deterministically by ascending `name`. When a finite
/// budget is exceeded, entries degrade fairly in two phases:
/// 1. `full -> name-only`: degrade the `full` entry with maximum byte savings
///    (tie-break: ascending `name`).
/// 2. `name-only -> omitted`: omit the longest remaining entry (tie-break:
///    ascending `name`).
///
/// The hard budget invariant `render.total_bytes <= budget` always holds; if
/// even 0 entries plus footer exceed `budget` (including `Some(0)`), an empty
/// render (`body: None`, `total_bytes: 0`) is returned.
pub(crate) fn render_skills_metadata(
    skills: &[Skill],
    max_bytes: Option<usize>,
) -> SkillsMetadataRender {
    let mut visible: Vec<&Skill> = skills
        .iter()
        .filter(|skill| !skill.disable_model_invocation)
        .collect();
    if visible.is_empty() {
        return SkillsMetadataRender {
            body: None,
            included_count: 0,
            degraded_count: 0,
            omitted_count: 0,
            total_bytes: 0,
        };
    }
    visible.sort_by(|left, right| left.name.cmp(&right.name));
    let total = visible.len();

    if max_bytes == Some(0) {
        return SkillsMetadataRender {
            body: None,
            included_count: 0,
            degraded_count: 0,
            omitted_count: total,
            total_bytes: 0,
        };
    }

    let mut entries: Vec<IndexEntry> = visible.into_iter().map(IndexEntry::from_skill).collect();
    let mut layout = compute_layout(&entries);

    if let Some(budget) = max_bytes {
        // First pass: degrade `full -> name-only` picking maximum true byte
        // savings (including dropping `SKILL_PATH_GUIDANCE` when degrading the
        // sole remaining full directory-backed entry), tie-breaking by
        // ascending name (earlier index in sorted `entries`).
        let guidance_bonus = SKILL_PATH_GUIDANCE.len() + 2;
        while layout.total_bytes > budget {
            let full_dir_count = entries
                .iter()
                .filter(|entry| entry.state == EntryState::Full && entry.has_directory)
                .count();
            let candidate_savings = |entry: &IndexEntry| {
                entry.degradation_savings()
                    + usize::from(entry.has_directory && full_dir_count == 1) * guidance_bonus
            };
            let next = entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| entry.state == EntryState::Full)
                .max_by(|(idx_a, a), (idx_b, b)| {
                    candidate_savings(a)
                        .cmp(&candidate_savings(b))
                        .then_with(|| idx_b.cmp(idx_a))
                })
                .map(|(idx, _)| idx);
            let Some(idx) = next else {
                break;
            };
            entries[idx].state = EntryState::NameOnly;
            layout = compute_layout(&entries);
        }

        // Phase 2: omit remaining entries picking maximum rendered length,
        // tie-breaking by ascending name.
        while layout.total_bytes > budget {
            let next = entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| entry.state != EntryState::Omitted)
                .max_by(|(idx_a, a), (idx_b, b)| {
                    a.current_len()
                        .cmp(&b.current_len())
                        .then_with(|| idx_b.cmp(idx_a))
                })
                .map(|(idx, _)| idx);
            let Some(idx) = next else {
                break;
            };
            entries[idx].state = EntryState::Omitted;
            layout = compute_layout(&entries);
        }

        if layout.total_bytes > budget {
            return SkillsMetadataRender {
                body: None,
                included_count: 0,
                degraded_count: 0,
                omitted_count: total,
                total_bytes: 0,
            };
        }
    }

    let body = materialize(&entries, layout);
    let total_bytes = body.len();
    SkillsMetadataRender {
        body: Some(body),
        included_count: layout.included_count,
        degraded_count: layout.degraded_count,
        omitted_count: layout.omitted_count,
        total_bytes,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use super::*;
    use crate::model::{SkillBodySource, SkillOrigin, SkillOriginScope};

    fn disk_skill(name: &str, description: &str) -> Skill {
        let dir = PathBuf::from(format!("/skills/{name}"));
        let skill_md = dir.join("SKILL.md");
        Skill {
            name: name.to_string(),
            description: description.to_string(),
            license: None,
            compatibility: None,
            metadata: BTreeMap::new(),
            allowed_tools: None,
            extra: BTreeMap::new(),
            disable_model_invocation: false,
            disable_slash_command: false,
            origin: SkillOrigin::file(SkillOriginScope::User, &skill_md),
            body_source: SkillBodySource::File {
                skill_md,
                bundle_root: Some(dir),
                frontmatter_digest: String::new(),
                integrity: None,
            },
        }
    }

    fn inline_skill(name: &str, description: &str) -> Skill {
        Skill::inline(
            name,
            description,
            "body",
            SkillOrigin::inline(SkillOriginScope::Extension, "test-ext"),
        )
    }

    #[test]
    fn hard_cap_holds_for_every_budget_across_footer_transitions() {
        // 12 skills exercise footer transitions 0->1, 1->2, and 9->10 across
        // both degradation and omission steps.
        let skills: Vec<Skill> = (0..12)
            .map(|i| {
                disk_skill(
                    &format!("skill-{i:02}"),
                    &format!("Description {i} {}", "a".repeat(15 + i * 3)),
                )
            })
            .collect();
        let full = render_skills_metadata(&skills, None);
        assert_eq!(full.included_count, 12);
        assert_eq!(full.degraded_count, 0);
        assert_eq!(full.omitted_count, 0);

        for budget in 0..=full.total_bytes + 5 {
            let rendered = render_skills_metadata(&skills, Some(budget));
            assert!(
                rendered.total_bytes <= budget,
                "budget {budget} exceeded: {} bytes\n{:?}",
                rendered.total_bytes,
                rendered.body
            );
            assert_eq!(
                rendered.included_count + rendered.omitted_count,
                skills.len(),
                "budget {budget}: {rendered:?}"
            );
            assert!(rendered.degraded_count <= rendered.included_count);
            if let Some(body) = &rendered.body {
                assert_eq!(body.len(), rendered.total_bytes);
                for line in body.lines() {
                    assert!(!line.contains('\r'));
                }
            } else {
                assert_eq!(rendered.total_bytes, 0);
                assert_eq!(rendered.included_count, 0);
                assert_eq!(rendered.degraded_count, 0);
                assert_eq!(rendered.omitted_count, skills.len());
            }
        }
    }

    #[test]
    fn degrades_highest_savings_first_and_tiebreaks_by_ascending_name() {
        let shared_desc = "s".repeat(50);
        let long_desc = "l".repeat(150);
        let skills = vec![
            inline_skill("beta", &shared_desc),
            inline_skill("alpha", &shared_desc),
            inline_skill("gamma", &long_desc),
        ];
        // Unbounded: 3 full lines sorted alpha, beta, gamma.
        let full = render_skills_metadata(&skills, None);
        let full_body = full.body.unwrap();
        let full_lines: Vec<&str> = full_body.lines().collect();
        assert_eq!(
            full_lines,
            vec![
                format!("- alpha: {shared_desc}"),
                format!("- beta: {shared_desc}"),
                format!("- gamma: {long_desc}"),
            ]
        );

        // Budget below full (~275 bytes) but large enough after degrading
        // `gamma` (~215 bytes): `gamma` saves the most bytes so it degrades
        // first while `alpha` and `beta` stay full.
        let after_one = render_skills_metadata(&skills, Some(225));
        assert_eq!(after_one.included_count, 3);
        assert_eq!(after_one.degraded_count, 1);
        assert_eq!(after_one.omitted_count, 0);
        let body_one = after_one.body.unwrap();
        assert!(
            body_one.contains(&format!("- alpha: {shared_desc}")),
            "{body_one}"
        );
        assert!(
            body_one.contains(&format!("- beta: {shared_desc}")),
            "{body_one}"
        );
        assert!(body_one.lines().any(|l| l == "- gamma"), "{body_one}");

        // Tighter budget (~175 bytes) forces a second degradation: `alpha` and
        // `beta` have identical savings, so tie-breaking picks ascending name
        // (`alpha`), leaving `beta` full.
        let after_two = render_skills_metadata(&skills, Some(175));
        assert_eq!(after_two.included_count, 3);
        assert_eq!(after_two.degraded_count, 2);
        assert_eq!(after_two.omitted_count, 0);
        let body_two = after_two.body.unwrap();
        assert!(body_two.lines().any(|l| l == "- alpha"), "{body_two}");
        assert!(
            body_two.contains(&format!("- beta: {shared_desc}")),
            "{body_two}"
        );
        assert!(body_two.lines().any(|l| l == "- gamma"), "{body_two}");
    }

    #[test]
    fn omits_longest_name_only_first_and_tiebreaks_by_ascending_name() {
        let desc = "d".repeat(40);
        let long_name = "very-long-skill-name-for-omission-test";
        let skills = vec![
            inline_skill("bbbb", &desc),
            inline_skill("aaaa", &desc),
            inline_skill(long_name, &desc),
        ];
        // All 3 as name-only need 142 bytes; omitting `long_name` drops total
        // to 112 bytes while keeping `aaaa` and `bbbb`.
        let omit_one = render_skills_metadata(&skills, Some(130));
        assert_eq!(omit_one.included_count, 2);
        assert_eq!(omit_one.degraded_count, 2);
        assert_eq!(omit_one.omitted_count, 1);
        let body_one = omit_one.body.unwrap();
        assert!(body_one.lines().any(|l| l == "- aaaa"), "{body_one}");
        assert!(body_one.lines().any(|l| l == "- bbbb"), "{body_one}");
        assert!(!body_one.contains(long_name), "{body_one}");

        // Tighter budget (108 bytes) forces another omission: `aaaa` and `bbbb`
        // tie in rendered length, so ascending name omits `aaaa` and keeps
        // `bbbb` (104 bytes).
        let omit_two = render_skills_metadata(&skills, Some(108));
        assert_eq!(omit_two.included_count, 1);
        assert_eq!(omit_two.degraded_count, 1);
        assert_eq!(omit_two.omitted_count, 2);
        let body_two = omit_two.body.unwrap();
        assert!(!body_two.contains("- aaaa"), "{body_two}");
        assert!(body_two.lines().any(|l| l == "- bbbb"), "{body_two}");
    }

    #[test]
    fn default_skill_index_renderer_matches_render_skills_metadata() {
        let skills = vec![
            disk_skill("alpha", "First skill"),
            inline_skill("beta", "Second skill"),
        ];
        let renderer: &dyn SkillIndexRenderer = &DefaultSkillIndexRenderer;
        assert_eq!(
            renderer.render(&skills, None),
            render_skills_metadata(&skills, None)
        );
        assert_eq!(
            renderer.render(&skills, Some(80)),
            render_skills_metadata(&skills, Some(80))
        );
        assert_eq!(
            renderer.render(&skills, Some(0)),
            render_skills_metadata(&skills, Some(0))
        );
    }

    #[test]
    fn degrades_last_directory_skill_first_when_dropping_guidance_saves_more_bytes() {
        // `disk-short` saves only 36 bytes on its own line, but because it is
        // the sole Full directory-backed entry, degrading it also drops
        // `SKILL_PATH_GUIDANCE` (+127 bytes), saving 163 bytes total vs 47
        // bytes for `inline-med`. Under a 160-byte budget, degrading
        // `disk-short` alone fits (155 bytes) while keeping `inline-med` full.
        let skills = vec![
            disk_skill("disk-short", "hi"),
            inline_skill("inline-med", &"m".repeat(45)),
        ];
        let rendered = render_skills_metadata(&skills, Some(160));
        assert_eq!(rendered.included_count, 2);
        assert_eq!(rendered.degraded_count, 1);
        assert_eq!(rendered.omitted_count, 0);
        assert!(rendered.total_bytes <= 160, "{}", rendered.total_bytes);
        let body = rendered.body.expect("rendered body");
        assert!(!body.contains(SKILL_PATH_GUIDANCE), "{body}");
        assert!(body.lines().any(|l| l == "- disk-short"), "{body}");
        assert!(
            body.contains(&format!("- inline-med: {}", "m".repeat(45))),
            "{body}"
        );
    }
}
