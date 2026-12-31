//! Transcript item renderers for subagent and background task notifications.

use loom_app_client::Message;
use loom_tui::{TranscriptItem, TranscriptItemRenderer};

const NOTIFICATION_PREFIX: &str = "[subagent notification: ";
const CHILD_PREFIX: &str = "child: ";
const DEFINITION_PREFIX: &str = "definition: ";
const TASK_NOTIFICATION_PREFIX: &str = "[task notification: ";
const TASK_PREFIX: &str = "task: ";

/// Classifies coding-agent subagent notification frames as generic custom
/// transcript items so `loom-tui` never parses domain message text.
#[derive(Debug, Clone, Copy, Default)]
pub struct SubagentNotificationRenderer;

impl TranscriptItemRenderer for SubagentNotificationRenderer {
    fn classify(&self, message: &Message) -> Option<TranscriptItem> {
        if message.role != loom_app_client::Role::User {
            return None;
        }
        let joined = joined_user_text(message);
        parse_notification(&joined)
    }
}

/// Classifies coding-agent background task notification frames as generic
/// custom transcript items so they render as compact task cards instead of
/// raw user prompt bubbles and are excluded from `/fork` pickers.
#[derive(Debug, Clone, Copy, Default)]
pub struct TaskNotificationRenderer;

impl TranscriptItemRenderer for TaskNotificationRenderer {
    fn classify(&self, message: &Message) -> Option<TranscriptItem> {
        if message.role != loom_app_client::Role::User {
            return None;
        }
        let joined = joined_user_text(message);
        parse_task_notification(&joined)
    }
}

fn joined_user_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            loom_app_client::ContentBlock::Text { text } if !text.is_empty() => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_notification(text: &str) -> Option<TranscriptItem> {
    let rest = text.strip_prefix(NOTIFICATION_PREFIX)?;
    let (header, after_header) = match rest.split_once('\n') {
        Some((header, after)) => (header, Some(after)),
        None => (rest, None),
    };
    let kind = header
        .strip_suffix(']')
        .unwrap_or(header)
        .trim()
        .to_string();
    let after = after_header.unwrap_or("");
    let (child_session_id, definition, body) =
        parse_canonical_headers(after).unwrap_or_else(|| parse_legacy_headers(after));
    let mut meta = Vec::new();
    if let Some(child) = &child_session_id {
        meta.push(format!("child: {child}"));
    }
    if let Some(definition) = &definition {
        meta.push(format!("definition: {definition}"));
    }
    Some(TranscriptItem {
        custom_type: "notification".to_string(),
        header: format!("subagent notification: {kind}"),
        meta,
        text: body.to_string(),
        child_session_id,
    })
}

fn parse_canonical_headers(after: &str) -> Option<(Option<String>, Option<String>, &str)> {
    let mut cursor = HeaderCursor::new(after);
    let mut child_session_id = None;
    let mut definition = None;
    if let Some(line) = cursor.peek_line()
        && let Some(value) = header_value(line, CHILD_PREFIX)
    {
        cursor.take_line();
        child_session_id = Some(value);
    }
    if let Some(line) = cursor.peek_line()
        && let Some(value) = header_value(line, DEFINITION_PREFIX)
    {
        cursor.take_line();
        definition = Some(value);
    }
    let blank = cursor.peek_line()?;
    if !blank.trim().is_empty() {
        return None;
    }
    cursor.take_line();
    Some((child_session_id, definition, cursor.remainder()))
}

fn parse_legacy_headers(after: &str) -> (Option<String>, Option<String>, &str) {
    let (first, rest) = split_line(after);
    let Some(child) =
        header_value(first, CHILD_PREFIX).filter(|value| !value.chars().any(char::is_whitespace))
    else {
        return (None, None, after);
    };
    let Some(rest) = rest.filter(|rest| !rest.is_empty()) else {
        return (None, None, after);
    };
    let (second, body) = split_line(rest);
    if let Some(definition) = header_value(second, DEFINITION_PREFIX)
        && body.is_some_and(|body| !body.is_empty())
    {
        return (Some(child), Some(definition), body.unwrap_or(""));
    }
    (Some(child), None, rest)
}

fn parse_task_notification(text: &str) -> Option<TranscriptItem> {
    let rest = text.strip_prefix(TASK_NOTIFICATION_PREFIX)?;
    let (header, after_header) = match rest.split_once('\n') {
        Some((header, after)) => (header, Some(after)),
        None => (rest, None),
    };
    let kind = header
        .strip_suffix(']')
        .unwrap_or(header)
        .trim()
        .to_string();
    let after = after_header.unwrap_or("");
    let mut cursor = HeaderCursor::new(after);
    let task_id = cursor
        .peek_line()
        .and_then(|line| header_value(line, TASK_PREFIX))
        .inspect(|_| {
            cursor.take_line();
        });
    let body = if task_id.is_some()
        && cursor
            .peek_line()
            .is_some_and(|line| line.trim().is_empty())
    {
        cursor.take_line();
        cursor.remainder()
    } else if task_id.is_some() {
        cursor.remainder()
    } else {
        after
    };
    let mut meta = Vec::new();
    if let Some(id) = task_id {
        meta.push(format!("task: {id}"));
    }
    Some(TranscriptItem {
        custom_type: "notification".to_string(),
        header: format!("task notification: {kind}"),
        meta,
        text: body.to_string(),
        child_session_id: None,
    })
}

fn split_line(text: &str) -> (&str, Option<&str>) {
    match text.split_once('\n') {
        Some((line, rest)) => (line, Some(rest)),
        None => (text, None),
    }
}

fn header_value(line: &str, prefix: &str) -> Option<String> {
    let value = line.strip_prefix(prefix)?.trim();
    if value.is_empty() {
        return None;
    }
    Some(value.to_string())
}

struct HeaderCursor<'a> {
    rest: Option<&'a str>,
}

impl<'a> HeaderCursor<'a> {
    fn new(text: &'a str) -> Self {
        Self { rest: Some(text) }
    }

    fn peek_line(&self) -> Option<&'a str> {
        self.rest.map(|text| split_line(text).0)
    }

    fn take_line(&mut self) -> Option<&'a str> {
        let text = self.rest?;
        let (line, rest) = split_line(text);
        self.rest = rest;
        Some(line)
    }

    fn remainder(&self) -> &'a str {
        self.rest.unwrap_or("")
    }
}
