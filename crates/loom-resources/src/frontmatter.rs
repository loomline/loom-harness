use serde_yaml_ng::{Mapping, Value};

/// Parsed YAML frontmatter mapping.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ParsedFrontmatter {
    fields: Mapping,
}

impl ParsedFrontmatter {
    pub(crate) fn from_mapping(fields: Mapping) -> Self {
        Self { fields }
    }

    pub(crate) fn get(&self, key: &str) -> Option<&Value> {
        self.fields.get(Value::String(key.to_string()))
    }

    pub(crate) fn mapping(&self) -> &Mapping {
        &self.fields
    }

    /// Return a string field when present. Absent or YAML `null` returns
    /// `Ok(None)`; any non-string scalar/collection returns an error.
    pub(crate) fn get_str(&self, key: &str) -> Result<Option<String>, String> {
        match self.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) => Ok(Some(value.clone())),
            Some(_) => Err(format!("frontmatter field `{key}` must be a string")),
        }
    }

    /// Return a strict YAML boolean field when present. Non-boolean values
    /// (such as `"yes"`, `"true"`, integers, or `null`) return an error.
    pub(crate) fn get_bool(&self, key: &str) -> Result<Option<bool>, String> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::Bool(value)) => Ok(Some(*value)),
            Some(_) => Err(format!("frontmatter field `{key}` must be a boolean")),
        }
    }

    /// Return a list of non-empty strings from either a YAML sequence of
    /// strings or a whitespace-delimited string. Absent or YAML `null` returns
    /// `Ok(None)`.
    pub(crate) fn get_string_list(&self, key: &str) -> Result<Option<Vec<String>>, String> {
        match self.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) => {
                let items: Vec<String> = value.split_whitespace().map(str::to_string).collect();
                Ok(if items.is_empty() { None } else { Some(items) })
            }
            Some(Value::Sequence(values)) => {
                let mut items = Vec::with_capacity(values.len());
                for item in values {
                    let Value::String(text) = item else {
                        return Err(format!(
                            "frontmatter field `{key}` must be a string or list of strings"
                        ));
                    };
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        items.push(trimmed.to_string());
                    }
                }
                Ok(if items.is_empty() { None } else { Some(items) })
            }
            Some(_) => Err(format!(
                "frontmatter field `{key}` must be a string or list of strings"
            )),
        }
    }
}

/// Result of parsing a resource markdown file.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ParsedMarkdown {
    /// `None` when the file does not start with a frontmatter delimiter.
    pub(crate) frontmatter: Option<ParsedFrontmatter>,
    pub(crate) body: String,
}

/// Parse optional YAML frontmatter delimited by `---` lines followed by a
/// markdown body. Supports `\r\n` and `\n`, multiline scalars, quoted values,
/// comments, and unknown extension fields.
pub(crate) fn parse_markdown(input: &str) -> Result<ParsedMarkdown, String> {
    let mut lines = input.split_inclusive('\n');
    let Some(first) = lines.next() else {
        return Ok(ParsedMarkdown {
            frontmatter: None,
            body: String::new(),
        });
    };
    if strip_line_ending(first) != "---" {
        return Ok(ParsedMarkdown {
            frontmatter: None,
            body: normalize_body(input),
        });
    }

    let frontmatter_start = first.len();
    let mut consumed = frontmatter_start;
    for line in lines {
        let line_start = consumed;
        consumed += line.len();
        let stripped = strip_line_ending(line);
        if stripped == "---" {
            let yaml_source = &input[frontmatter_start..line_start];
            let content_end = line_start + stripped.len();
            let frontmatter = parse_yaml_mapping(yaml_source)?;
            return Ok(ParsedMarkdown {
                frontmatter: Some(frontmatter),
                body: normalize_body(&input[content_end..]),
            });
        }
    }
    Err("frontmatter is missing a closing `---` delimiter".to_string())
}

pub(crate) fn parse_yaml_mapping(source: &str) -> Result<ParsedFrontmatter, String> {
    if source
        .lines()
        .all(|line| line.trim().is_empty() || line.trim_start().starts_with('#'))
    {
        return Ok(ParsedFrontmatter::default());
    }
    let value: Value =
        serde_yaml_ng::from_str(source).map_err(|err| format!("malformed frontmatter: {err}"))?;
    match value {
        Value::Null => Ok(ParsedFrontmatter::default()),
        Value::Mapping(mapping) => Ok(ParsedFrontmatter::from_mapping(mapping)),
        _ => Err("malformed frontmatter: expected a YAML mapping".to_string()),
    }
}

pub(crate) fn strip_line_ending(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

/// Strip one leading line break (when present) and trailing whitespace while
/// preserving internal newlines.
pub(crate) fn normalize_body(raw: &str) -> String {
    let raw = if let Some(rest) = raw.strip_prefix("\r\n") {
        rest
    } else if let Some(rest) = raw.strip_prefix('\n') {
        rest
    } else {
        raw
    };
    raw.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_quoted_values_comments_blanks_and_trims_body() {
        let input = "---\nname: \"alpha\"\ndescription: 'Quoted: value'\n# comment\n\nplain: value # inline comment\n---\nLine one\n\nLine two\n\n";
        let parsed = parse_markdown(input).unwrap();
        let fields = parsed.frontmatter.unwrap();
        assert_eq!(fields.get_str("name").unwrap().as_deref(), Some("alpha"));
        assert_eq!(
            fields.get_str("description").unwrap().as_deref(),
            Some("Quoted: value")
        );
        assert_eq!(fields.get_str("plain").unwrap().as_deref(), Some("value"));
        assert_eq!(parsed.body, "Line one\n\nLine two");
    }

    #[test]
    fn parses_multiline_scalars_unknown_fields_and_crlf() {
        let input = "---\r\nname: multi\r\ndescription: >\r\n  First line\r\n  second line\r\nallowed-tools:\r\n  - read\r\n  - grep\r\nmetadata:\r\n  owner: team\r\ndisable-model-invocation: true\r\n---\r\nBody line\r\n";
        let parsed = parse_markdown(input).unwrap();
        let fields = parsed.frontmatter.unwrap();
        assert_eq!(fields.get_str("name").unwrap().as_deref(), Some("multi"));
        assert_eq!(
            fields.get_str("description").unwrap().as_deref(),
            Some("First line second line\n")
        );
        assert_eq!(
            fields.get_bool("disable-model-invocation").unwrap(),
            Some(true)
        );
        assert_eq!(parsed.body, "Body line");
    }

    #[test]
    fn parses_literal_block_and_escapes() {
        let input = "---\nname: \"esc\\\"name\"\ndescription: |\n  line 1\n  line 2\n---\nbody";
        let parsed = parse_markdown(input).unwrap();
        let fields = parsed.frontmatter.unwrap();
        assert_eq!(
            fields.get_str("name").unwrap().as_deref(),
            Some("esc\"name")
        );
        assert_eq!(
            fields.get_str("description").unwrap().as_deref(),
            Some("line 1\nline 2\n")
        );
    }

    #[test]
    fn empty_frontmatter_produces_empty_mapping() {
        let parsed = parse_markdown("---\n---\nbody").unwrap();
        let fields = parsed.frontmatter.unwrap();
        assert_eq!(fields.get_str("name").unwrap(), None);
        assert_eq!(parsed.body, "body");
    }

    #[test]
    fn non_mapping_root_and_bad_types_are_errors() {
        let err = parse_markdown("---\n- a\n- b\n---\nbody").unwrap_err();
        assert!(err.contains("mapping"), "unexpected error: {err}");

        let err = parse_markdown("---\nnot a field\n---\nbody").unwrap_err();
        assert!(err.contains("malformed"), "unexpected error: {err}");

        let parsed =
            parse_markdown("---\nname: 42\ndisable-model-invocation: \"yes\"\n---\nbody").unwrap();
        let fields = parsed.frontmatter.unwrap();
        assert!(fields.get_str("name").unwrap_err().contains("string"));
        assert!(
            fields
                .get_bool("disable-model-invocation")
                .unwrap_err()
                .contains("boolean")
        );
    }

    #[test]
    fn missing_closing_delimiter_is_an_error() {
        let err = parse_markdown("---\nname: alpha\n").unwrap_err();
        assert!(err.contains("closing"), "unexpected error: {err}");
    }

    #[test]
    fn without_frontmatter_whole_file_is_body() {
        let parsed = parse_markdown("\nHello {{name}}\n\n").unwrap();
        assert!(parsed.frontmatter.is_none());
        assert_eq!(parsed.body, "Hello {{name}}");
    }
}
