//! Slash-command registry, palette filtering, and invocation parsing.
//!
//! Local commands are terminal UI controls only (display, keymap, vim, help,
//! quit). Every domain command comes from the server's `command/list`. Server
//! descriptors declare whether they add, replace, hide, or override local
//! entries, and may carry a generic UI action implemented by the frontend.
//! The palette only opens while the composer text is a bare `/name` prefix
//! without whitespace.

use loom_app_client::{
    CommandAction, CommandInfo, CommandKind, CommandOutputAction, KeybindingHint,
};

/// One slash command shown in the palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashCommand {
    /// Command name without the leading slash.
    pub name: String,
    /// Short English description.
    pub description: String,
    /// Optional origin hint; behavior is driven by `output_action` and
    /// `action`, never by this classification.
    pub kind: CommandKind,
    /// Optional origin label reported by the server.
    pub source: Option<String>,
    /// Optional argument hint shown in help.
    pub argument_hint: Option<String>,
    /// Explicit action for `command/run` output.
    pub output_action: CommandOutputAction,
    /// Optional generic terminal UI action.
    pub action: Option<CommandAction>,
    /// Hidden descriptors are kept for dispatch but excluded from palettes.
    pub hidden: bool,
    /// Whether a server descriptor may replace a client-local command.
    pub overrides_local: bool,
    /// Optional non-canonical aliases that resolve to this command.
    pub aliases: Vec<String>,
    /// True when the command supports dynamic argument completion via
    /// `command/complete`.
    pub has_completions: bool,
    /// Optional advisory keybinding hint advertised by the command descriptor.
    pub keybinding_hint: Option<KeybindingHint>,
    /// True for client-local UI controls.
    pub local: bool,
}

impl SlashCommand {
    /// Create a command with an explicit origin kind.
    pub fn new(name: impl Into<String>, description: impl Into<String>, kind: CommandKind) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            kind,
            source: None,
            argument_hint: None,
            output_action: CommandOutputAction::Display,
            action: None,
            hidden: false,
            overrides_local: false,
            aliases: Vec::new(),
            has_completions: false,
            keybinding_hint: None,
            local: false,
        }
    }

    /// Create a client-local UI command.
    pub fn builtin(name: impl Into<String>, description: impl Into<String>) -> Self {
        let mut command = Self::new(name, description, CommandKind::Builtin);
        command.local = true;
        command
    }

    /// Create a command supplied by the app server.
    pub fn server(
        name: impl Into<String>,
        description: impl Into<String>,
        kind: CommandKind,
    ) -> Self {
        Self::new(name, description, kind)
    }

    /// Build a palette entry from a protocol `CommandInfo`.
    pub fn from_info(info: &CommandInfo) -> Self {
        let mut command = Self::new(info.name.clone(), info.description.clone(), info.kind);
        command.source = info.source.clone();
        command.argument_hint = info.argument_hint.clone();
        command.output_action = info.output_action;
        command.action = info.action.clone();
        command.hidden = info.hidden;
        command.overrides_local = info.overrides_local;
        command.aliases = info.aliases.clone();
        command.has_completions = info.has_completions;
        command.keybinding_hint = info.keybinding_hint.clone();
        command
    }
}

/// Identifier for a client-local terminal UI slash command.
///
/// Pairing this enum with [`LOCAL_COMMANDS`] keeps palette descriptors,
/// override protection, and local dispatch handlers in lockstep at compile time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LocalCommandId {
    Display,
    Transcript,
    Keymap,
    Vim,
    Verbose,
    Reveal,
    Diff,
    Theme,
    Dequeue,
    Tasks,
    Diagnostics,
    Settings,
    Help,
    Quit,
}

/// Static descriptor entry for a client-local terminal UI slash command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalCommandDef {
    /// Dispatch identifier matched exhaustively by `AppState`.
    pub id: LocalCommandId,
    /// Canonical command name without leading `/`.
    pub name: &'static str,
    /// Short English description shown in the palette.
    pub description: &'static str,
    /// Non-canonical aliases resolving to this command.
    pub aliases: &'static [&'static str],
}

/// Single source of truth for all client-local terminal UI slash commands.
pub const LOCAL_COMMANDS: &[LocalCommandDef] = &[
    LocalCommandDef {
        id: LocalCommandId::Display,
        name: "display",
        description: "Show or switch the terminal display mode or inline reflow",
        aliases: &[],
    },
    LocalCommandDef {
        id: LocalCommandId::Transcript,
        name: "transcript",
        description: "Open the expanded full transcript viewer",
        aliases: &[],
    },
    LocalCommandDef {
        id: LocalCommandId::Keymap,
        name: "keymap",
        description: "Show effective keybindings",
        aliases: &[],
    },
    LocalCommandDef {
        id: LocalCommandId::Vim,
        name: "vim",
        description: "Toggle Vim modal editing or set on/off",
        aliases: &[],
    },
    LocalCommandDef {
        id: LocalCommandId::Verbose,
        name: "verbose",
        description: "Toggle compact/verbose view (thinking & tools)",
        aliases: &[],
    },
    LocalCommandDef {
        id: LocalCommandId::Reveal,
        name: "reveal",
        description: "Set streaming reveal mode (smooth|instant)",
        aliases: &[],
    },
    LocalCommandDef {
        id: LocalCommandId::Diff,
        name: "diff",
        description: "Set diff layout mode (auto|unified|split)",
        aliases: &[],
    },
    LocalCommandDef {
        id: LocalCommandId::Theme,
        name: "theme",
        description: "Preview and switch the UI theme",
        aliases: &[],
    },
    LocalCommandDef {
        id: LocalCommandId::Dequeue,
        name: "dequeue",
        description: "Restore the last queued prompt into the composer",
        aliases: &[],
    },
    LocalCommandDef {
        id: LocalCommandId::Tasks,
        name: "tasks",
        description: "Inspect background tasks",
        aliases: &[],
    },
    LocalCommandDef {
        id: LocalCommandId::Diagnostics,
        name: "diagnostics",
        description: "Inspect MCP, extension, resource, and runtime diagnostics",
        aliases: &["warnings"],
    },
    LocalCommandDef {
        id: LocalCommandId::Settings,
        name: "settings",
        description: "Open interactive UI settings and preferences",
        aliases: &["config"],
    },
    LocalCommandDef {
        id: LocalCommandId::Help,
        name: "help",
        description: "Show keybindings and help",
        aliases: &[],
    },
    LocalCommandDef {
        id: LocalCommandId::Quit,
        name: "quit",
        description: "Exit the application",
        aliases: &[],
    },
];

/// Look up a client-local slash command by canonical name or alias
/// (ASCII case-insensitive).
pub fn lookup_local_command(name: &str) -> Option<&'static LocalCommandDef> {
    LOCAL_COMMANDS.iter().find(|def| {
        def.name.eq_ignore_ascii_case(name)
            || def
                .aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(name))
    })
}

/// Local terminal UI slash commands in display order.
///
/// Domain commands are supplied by the server through `command/list` and
/// merged by [`merge_commands`].
pub fn builtin_commands() -> Vec<SlashCommand> {
    LOCAL_COMMANDS
        .iter()
        .map(|def| {
            let mut cmd = SlashCommand::builtin(def.name, def.description);
            if !def.aliases.is_empty() {
                cmd.aliases = def
                    .aliases
                    .iter()
                    .map(|alias| (*alias).to_string())
                    .collect();
            }
            cmd
        })
        .collect()
}

/// Merge server commands into the local UI commands.
///
/// A hidden server descriptor removes any visible entry with the same name
/// (remaining dispatchable when typed). A visible descriptor appends when no
/// entry exists, replaces an existing server entry in place, and replaces a
/// local entry only when `overrides_local` is set.
pub fn merge_commands(
    builtins: Vec<SlashCommand>,
    server: impl IntoIterator<Item = SlashCommand>,
) -> Vec<SlashCommand> {
    let local_names: Vec<String> = builtins
        .iter()
        .filter(|command| command.local)
        .flat_map(|command| {
            std::iter::once(command.name.to_ascii_lowercase()).chain(
                command
                    .aliases
                    .iter()
                    .map(|alias| alias.to_ascii_lowercase()),
            )
        })
        .collect();
    let mut merged = builtins;
    for mut command in server {
        let collides_local_name = local_names
            .iter()
            .any(|local| local.eq_ignore_ascii_case(&command.name));
        if !command.overrides_local && !command.aliases.is_empty() {
            command.aliases.retain(|alias| {
                !local_names
                    .iter()
                    .any(|local| local.eq_ignore_ascii_case(alias))
            });
        }
        if command.hidden {
            merged.retain(|existing| {
                !existing.name.eq_ignore_ascii_case(&command.name)
                    || (existing.local && !command.overrides_local)
            });
            continue;
        }
        if collides_local_name && !command.overrides_local {
            continue;
        }
        match merged
            .iter_mut()
            .find(|existing| existing.name.eq_ignore_ascii_case(&command.name))
        {
            Some(existing) => {
                if !existing.local || command.overrides_local {
                    *existing = command;
                }
            }
            None => merged.push(command),
        }
    }
    let resume_taken = merged.iter().any(|cmd| {
        cmd.name.eq_ignore_ascii_case("resume")
            || cmd
                .aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case("resume"))
    });
    if !resume_taken
        && let Some(pick_session) = merged.iter_mut().find(|cmd| {
            !cmd.hidden
                && cmd
                    .action
                    .as_ref()
                    .is_some_and(|a| a.kind == loom_app_client::CommandActionKind::PickSession)
        })
    {
        pick_session.aliases.push("resume".to_string());
    }
    merged
}

/// Interactive slash-command palette state.
#[derive(Debug, Clone, Default)]
pub struct SlashPalette {
    commands: Vec<SlashCommand>,
    matches: Vec<SlashCommand>,
    query: String,
    selected: usize,
    active: bool,
}

impl SlashPalette {
    /// Create an empty, inactive palette.
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the command registry. Re-filters the active query and resets
    /// selection to the first match.
    pub fn set_commands(&mut self, commands: Vec<SlashCommand>) {
        self.commands = commands
            .into_iter()
            .filter(|command| !command.hidden)
            .collect();
        if self.active {
            let query = self.query.clone();
            self.query.clear();
            self.apply_query(&query);
            self.selected = 0;
        } else {
            self.matches.clear();
            self.query.clear();
            self.selected = 0;
        }
    }

    /// Commands available to the palette.
    pub fn commands(&self) -> &[SlashCommand] {
        &self.commands
    }

    /// Whether the palette is currently open.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Current query after the leading slash.
    pub fn query(&self) -> &str {
        &self.query
    }

    /// Commands matching the current query ranked by match tier
    /// (exact > prefix > word-boundary/acronym > substring > fuzzy), with
    /// deterministic tie-breaking preserving registry order within exact,
    /// prefix, and substring tiers.
    pub fn matches(&self) -> &[SlashCommand] {
        &self.matches
    }

    /// Filter the command registry using multi-token fuzzy matching with anchor
    /// bonuses, returning matches in deterministic rank order.
    pub fn filter(&self, query: &str) -> Vec<SlashCommand> {
        let tokens: Vec<String> = query
            .split_whitespace()
            .map(str::to_lowercase)
            .filter(|token| !token.is_empty())
            .collect();
        if tokens.is_empty() {
            return self.commands.clone();
        }
        type RankedCommand<'a> = ((u8, bool, i32, usize), &'a SlashCommand);
        let mut ranked: Vec<RankedCommand<'_>> = Vec::new();
        for (idx, command) in self.commands.iter().enumerate() {
            if let Some((tier, canonical, score)) = score_command(command, &tokens) {
                ranked.push(((tier, canonical, score, idx), command));
            }
        }
        ranked.sort_by(|a, b| {
            b.0.0
                .cmp(&a.0.0)
                .then_with(|| b.0.1.cmp(&a.0.1))
                .then_with(|| b.0.2.cmp(&a.0.2))
                .then_with(|| a.0.3.cmp(&b.0.3))
        });
        ranked.into_iter().map(|(_, cmd)| cmd.clone()).collect()
    }

    /// Selected match index (0 when there are no matches).
    pub fn selected_index(&self) -> usize {
        self.selected
    }

    /// Currently selected command, when active with at least one match.
    pub fn selected(&self) -> Option<&SlashCommand> {
        if self.active {
            self.matches.get(self.selected)
        } else {
            None
        }
    }

    /// Update palette state from the composer display text.
    ///
    /// The palette is active only when `text` starts with `/` with no leading
    /// whitespace and contains no whitespace after the slash. Any other input
    /// closes the palette and clears the query and matches.
    pub fn update_from_input(&mut self, text: &str) {
        let query = text
            .strip_prefix('/')
            .filter(|rest| !rest.chars().any(char::is_whitespace));
        let Some(query) = query else {
            self.active = false;
            self.query.clear();
            self.matches.clear();
            self.selected = 0;
            return;
        };
        let changed = self.query != query || !self.active;
        self.active = true;
        if changed {
            let query = query.to_string();
            self.apply_query(&query);
            self.selected = 0;
        } else if self.matches.is_empty() || self.selected >= self.matches.len() {
            self.selected = 0;
        }
    }

    fn apply_query(&mut self, query: &str) {
        self.query = query.to_string();
        self.matches = self.filter(query);
    }

    /// Move the selection by `delta` entries, wrapping around the match list.
    pub fn move_selection(&mut self, delta: isize) {
        if self.matches.is_empty() {
            self.selected = 0;
            return;
        }
        let len = self.matches.len() as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(len) as usize;
    }

    /// Close the palette and clear query, matches, and selection, keeping the
    /// command registry.
    pub fn reset(&mut self) {
        self.active = false;
        self.query.clear();
        self.matches.clear();
        self.selected = 0;
    }

    /// Replacement composer text for the selected command, `/{name} ` with a
    /// trailing space so arguments can be typed immediately. Returns `None`
    /// when the palette is inactive or has no selected match.
    pub fn complete(&self) -> Option<String> {
        let command = self.selected()?;
        Some(format!("/{} ", command.name))
    }
}

/// Parsed slash invocation from submitted composer text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashInvocation {
    /// Command name exactly as typed (callers lowercase for lookup).
    pub name: String,
    /// Arguments with surrounding whitespace trimmed.
    pub arguments: String,
}

/// Parse submitted slash-command text.
///
/// Requires a leading `/` followed immediately by a non-empty name token. The
/// name is the first whitespace-delimited token (case preserved); arguments
/// are the remainder with `trim()` applied. Returns `None` for non-slash text,
/// a lone `/`, or whitespace directly after the slash.
pub fn parse_slash(text: &str) -> Option<SlashInvocation> {
    let rest = text.strip_prefix('/')?;
    let split = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let name = &rest[..split];
    if name.is_empty() {
        return None;
    }
    Some(SlashInvocation {
        name: name.to_string(),
        arguments: rest[split..].trim().to_string(),
    })
}

const TIER_EXACT: u8 = 5;
const TIER_PREFIX: u8 = 4;
const TIER_WORD_BOUNDARY: u8 = 3;
const TIER_SUBSTRING: u8 = 2;
const TIER_FUZZY: u8 = 1;

fn is_word_separator(ch: char) -> bool {
    matches!(ch, '-' | '_' | ':' | '/' | '.') || ch.is_whitespace()
}

fn word_boundary_match(candidate: &str, needle: &str) -> bool {
    let mut search_from = 0;
    while let Some(offset) = candidate[search_from..].find(needle) {
        let pos = search_from + offset;
        if pos == 0 {
            return true;
        }
        if candidate[..pos]
            .chars()
            .next_back()
            .is_some_and(is_word_separator)
        {
            return true;
        }
        let step = candidate[pos..].chars().next().map_or(1, char::len_utf8);
        search_from = pos + step;
    }
    false
}

fn acronym_match(candidate: &str, needle: &str) -> bool {
    let initials: String = candidate
        .split(is_word_separator)
        .filter_map(|part| part.chars().next())
        .collect();
    !initials.is_empty() && initials.starts_with(needle)
}

fn fuzzy_subsequence_score(candidate: &str, needle: &str) -> Option<i32> {
    let cand_chars: Vec<char> = candidate.chars().collect();
    let needle_chars: Vec<char> = needle.chars().collect();
    if needle_chars.is_empty() {
        return Some(0);
    }
    let mut score = 0i32;
    let mut c_idx = 0usize;
    let mut prev_match: Option<usize> = None;
    for &n_ch in &needle_chars {
        let mut found = None;
        for (idx, &c_ch) in cand_chars.iter().enumerate().skip(c_idx) {
            if c_ch == n_ch {
                found = Some(idx);
                break;
            }
        }
        let matched = found?;
        let at_boundary = matched == 0 || is_word_separator(cand_chars[matched - 1]);
        score += 10;
        if at_boundary {
            score += 12;
        }
        if let Some(prev) = prev_match {
            if matched == prev + 1 {
                score += 15;
            } else {
                let gap = (matched - prev - 1) as i32;
                score -= gap.min(10);
            }
        } else if matched == 0 {
            score += 8;
        } else {
            score -= (matched as i32).min(8);
        }
        prev_match = Some(matched);
        c_idx = matched + 1;
    }
    // Slight preference for tighter candidate names on equal anchor scores.
    score -= (cand_chars.len().saturating_sub(needle_chars.len()) as i32).min(20);
    Some(score)
}

fn score_field(candidate: &str, needle: &str) -> Option<(u8, i32)> {
    if candidate == needle {
        return Some((TIER_EXACT, 0));
    }
    if candidate.starts_with(needle) {
        return Some((TIER_PREFIX, 0));
    }
    if word_boundary_match(candidate, needle) {
        return Some((TIER_WORD_BOUNDARY, 100 - (candidate.len() as i32).min(50)));
    }
    if acronym_match(candidate, needle) {
        return Some((TIER_WORD_BOUNDARY, 50 - (candidate.len() as i32).min(50)));
    }
    if candidate.contains(needle) {
        return Some((TIER_SUBSTRING, 0));
    }
    fuzzy_subsequence_score(candidate, needle).map(|score| (TIER_FUZZY, score))
}

fn score_token(
    command: &SlashCommand,
    token: &str,
    allow_description: bool,
) -> Option<(u8, bool, i32)> {
    let name_lower = command.name.to_lowercase();
    let mut best: Option<(u8, bool, i32)> =
        score_field(&name_lower, token).map(|(tier, score)| (tier, true, score));
    for alias in &command.aliases {
        let alias_lower = alias.to_lowercase();
        if let Some((tier, score)) = score_field(&alias_lower, token) {
            let candidate = (tier, false, score);
            if best.is_none_or(|prev| candidate > prev) {
                best = Some(candidate);
            }
        }
    }
    if allow_description && best.is_none() {
        let desc_lower = command.description.to_lowercase();
        if desc_lower.contains(token) {
            best = Some((TIER_FUZZY, false, -50));
        }
    }
    best
}

fn score_command(command: &SlashCommand, tokens: &[String]) -> Option<(u8, bool, i32)> {
    let multi = tokens.len() > 1;
    let mut min_tier = u8::MAX;
    let mut all_canonical = true;
    let mut total_score = 0i32;
    for token in tokens {
        let (tier, canonical, score) = score_token(command, token, multi)?;
        min_tier = min_tier.min(tier);
        all_canonical &= canonical;
        total_score += score;
    }
    Some((min_tier, all_canonical, total_score))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn local_command_table_and_builtin_descriptors_stay_in_lockstep() {
        let builtins = builtin_commands();
        assert_eq!(builtins.len(), LOCAL_COMMANDS.len());
        let mut seen_names = HashSet::new();
        let mut seen_ids = HashSet::new();
        for (def, cmd) in LOCAL_COMMANDS.iter().zip(builtins.iter()) {
            assert!(
                seen_ids.insert(def.id),
                "duplicate LocalCommandId: {:?}",
                def.id
            );
            assert!(
                seen_names.insert(def.name.to_ascii_lowercase()),
                "duplicate local command name: {}",
                def.name
            );
            assert!(cmd.local, "command {} must be marked local", def.name);
            assert_eq!(cmd.name, def.name);
            assert_eq!(cmd.description, def.description);
            let expected_aliases: Vec<String> =
                def.aliases.iter().map(|s| (*s).to_string()).collect();
            assert_eq!(cmd.aliases, expected_aliases);
            assert_eq!(
                lookup_local_command(def.name).map(|found| found.id),
                Some(def.id)
            );
            assert_eq!(
                lookup_local_command(&def.name.to_ascii_uppercase()).map(|found| found.id),
                Some(def.id)
            );
            for alias in def.aliases {
                assert!(
                    seen_names.insert(alias.to_ascii_lowercase()),
                    "duplicate local command alias: {alias}"
                );
                assert_eq!(
                    lookup_local_command(alias).map(|found| found.id),
                    Some(def.id)
                );
                assert_eq!(
                    lookup_local_command(&alias.to_ascii_uppercase()).map(|found| found.id),
                    Some(def.id)
                );
            }
        }
        assert!(lookup_local_command("nonexistent-command").is_none());
    }

    #[test]
    fn palette_fuzzy_matches_exact_prefix_boundary_acronym_substring_and_subsequence() {
        let mut palette = SlashPalette::new();
        palette.set_commands(vec![
            SlashCommand::builtin("xdim", "Unrelated fuzzy"),
            SlashCommand::builtin("display-mode", "Switch display mode"),
            SlashCommand::builtin("dm-extra", "Prefix match"),
            SlashCommand::builtin("dm", "Exact match"),
            SlashCommand::builtin("subdm", "Substring match"),
            SlashCommand::builtin("ns:review", "Review changes"),
        ]);

        let names: Vec<String> = palette.filter("dm").into_iter().map(|c| c.name).collect();
        assert_eq!(names, ["dm", "dm-extra", "display-mode", "subdm", "xdim"]);

        // Word-boundary match after ':' ranks ahead of substring/fuzzy.
        let rev_names: Vec<String> = palette.filter("rev").into_iter().map(|c| c.name).collect();
        assert_eq!(rev_names, ["ns:review"]);

        // Multi-token query matches across name and description deterministically.
        let multi: Vec<String> = palette
            .filter("disp mode")
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(multi, ["display-mode"]);

        // Subsequence fuzzy match finds non-contiguous letters.
        let fuzzy: Vec<String> = palette.filter("dsmd").into_iter().map(|c| c.name).collect();
        assert_eq!(fuzzy, ["display-mode"]);
    }
}
