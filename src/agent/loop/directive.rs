use serde::Deserialize;
use serde_json::{json, Value};

use super::native_calls::parse_native_calls;

pub(crate) const FILE_BEGIN: &str = "<<<FILE";
pub(crate) const FILE_END: &str = "FILE>>>";

const GENERAL_HINT: &str = "Respond with exactly one JSON object. Previous turn was not executed. Do not repeat the rejected body. Put the file text in arguments.content as a JSON string. Use body \"raw\" and a complete <<<FILE newline file-bytes newline FILE>>> block only after a previous home.write of that path via arguments.content was not executed because the JSON object was unterminated.";

const NATIVE_TOOL_MARKUP_HINT: &str = "Previous turn was not executed: it used the model's native function-call markup, which this agent does not read. Tools are called only through the JSON object. Reply with exactly one JSON object and nothing else: {\"done\":false,\"thought\":\"...\",\"tool_calls\":[{\"server\":\"<server>\",\"tool\":\"<tool>\",\"arguments\":{...}}],\"result\":null}. Put the same calls into tool_calls.";

/// Markers of provider-native tool-call formats that leak into `content`
/// when the request carries no `tools`.
const NATIVE_TOOL_MARKERS: &[&str] = &[
    "｜DSML｜",
    "<tool_call>",
    "<function_calls>",
    "<invoke name=",
];

/// Why a model reply was rejected before any tool ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirectiveFailureKind {
    /// JSON shape, trailing text, or another protocol mistake.
    Other,
    /// `body` is `"raw"` and the reply has no `<<<FILE` body.
    MissingRawBody,
    /// `<<<FILE` started and the closing `FILE>>>` line is absent.
    TruncatedRawBody,
    /// The reply is provider-native tool-call markup instead of the JSON object.
    NativeToolMarkup,
    /// The JSON object repeats a key.
    DuplicateField,
}

impl DirectiveFailureKind {
    #[must_use]
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Other => "other",
            Self::MissingRawBody => "missing_raw_body",
            Self::TruncatedRawBody => "truncated_raw_body",
            Self::NativeToolMarkup => "native_tool_markup",
            Self::DuplicateField => "duplicate_field",
        }
    }
}

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
pub(crate) struct ToolCallDirective {
    pub(crate) server: String,
    pub(crate) tool: String,
    #[serde(default)]
    pub(crate) arguments: Value,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ModelDirective {
    pub(crate) done: bool,
    #[allow(dead_code)]
    pub(crate) thought: Option<String>,
    #[serde(default)]
    pub(crate) tool_calls: Vec<ToolCallDirective>,
    #[serde(default)]
    pub(crate) result: Option<String>,
}

/// JSON object kept in history, plus the directive with raw file bytes already
/// copied into `arguments.content`.
#[derive(Debug, Clone)]
pub(crate) struct ParsedDirective {
    pub(crate) directive: ModelDirective,
    /// The JSON object only. A raw file body is not included.
    pub(crate) json_text: String,
    /// The reply was native tool-call markup; `json_text` is the equivalent
    /// JSON object, so history shows the model the expected form.
    pub(crate) recovered_native_markup: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct DirectiveParseError {
    message: String,
    hint: String,
    kind: DirectiveFailureKind,
}

impl DirectiveParseError {
    fn new(
        message: impl Into<String>,
        hint: impl Into<String>,
        kind: DirectiveFailureKind,
    ) -> Self {
        Self {
            message: message.into(),
            hint: hint.into(),
            kind,
        }
    }

    #[must_use]
    pub(crate) fn hint(&self) -> &str {
        &self.hint
    }

    #[must_use]
    pub(crate) fn kind(&self) -> DirectiveFailureKind {
        self.kind
    }
}

impl std::fmt::Display for DirectiveParseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl From<serde_json::Error> for DirectiveParseError {
    fn from(err: serde_json::Error) -> Self {
        let message = err.to_string();
        if let Some(field) = duplicate_field_name(&message) {
            let hint = format!(
                "Previous turn was not executed: the JSON object sets `{field}` more than once. Each key appears once. Reply with the same object and a single `{field}`."
            );
            return Self::new(message, hint, DirectiveFailureKind::DuplicateField);
        }
        Self::new(message, GENERAL_HINT, DirectiveFailureKind::Other)
    }
}

/// Field name from serde's ``duplicate field `name` `` message.
fn duplicate_field_name(message: &str) -> Option<&str> {
    let rest = message.strip_prefix("duplicate field `")?;
    let end = rest.find('`')?;
    Some(&rest[..end])
}

fn is_native_tool_markup(text: &str) -> bool {
    NATIVE_TOOL_MARKERS
        .iter()
        .any(|marker| text.contains(marker))
}

pub(crate) fn parse_directive(raw: &str) -> Result<ParsedDirective, DirectiveParseError> {
    let prepared = strip_opening_fence(raw.trim());
    if !prepared.starts_with('{') {
        if is_native_tool_markup(prepared) {
            if let Some(tool_calls) = parse_native_calls(prepared) {
                return recovered_directive(tool_calls);
            }
            return Err(DirectiveParseError::new(
                "native tool-call markup instead of a JSON object",
                NATIVE_TOOL_MARKUP_HINT,
                DirectiveFailureKind::NativeToolMarkup,
            ));
        }
        return Err(DirectiveParseError::new(
            "expected a JSON object",
            GENERAL_HINT,
            DirectiveFailureKind::Other,
        ));
    }
    let (json_text, rest) = split_json_object(prepared)?;
    let mut directive: ModelDirective = serde_json::from_str(json_text)?;
    attach_raw_body(&mut directive, rest)?;
    Ok(ParsedDirective {
        directive,
        json_text: json_text.to_string(),
        recovered_native_markup: false,
    })
}

fn recovered_directive(
    tool_calls: Vec<ToolCallDirective>,
) -> Result<ParsedDirective, DirectiveParseError> {
    let json_text = json!({
        "done": false,
        "thought": null,
        "tool_calls": tool_calls,
        "result": null,
    })
    .to_string();
    let mut directive = ModelDirective {
        done: false,
        thought: None,
        tool_calls,
        result: None,
    };
    attach_raw_body(&mut directive, "")?;
    Ok(ParsedDirective {
        directive,
        json_text,
        recovered_native_markup: true,
    })
}

/// Rough count of top-level JSON objects in a model reply (detects multi-JSON turns).
pub(crate) fn approx_json_object_count(content: &str) -> usize {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return 0;
    }
    let mut count = 0usize;
    if trimmed.starts_with('{') {
        count = count.saturating_add(1);
    }
    count = count.saturating_add(trimmed.matches("\n{").count());
    count
}

pub(crate) fn content_preview(content: &str, max_chars: usize) -> String {
    let trimmed = content.trim();
    let mut preview: String = trimmed.chars().take(max_chars).collect();
    if trimmed.chars().count() > max_chars {
        preview.push('…');
    }
    preview
}

fn strip_opening_fence(trimmed: &str) -> &str {
    let without = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .unwrap_or(trimmed);
    without.trim_start_matches(['\r', '\n'])
}

/// Returns `(object, remainder)` where `object` is the first JSON value and
/// `remainder` is everything after it.
fn split_json_object(input: &str) -> Result<(&str, &str), DirectiveParseError> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escape = false;
    for (index, ch) in input.char_indices() {
        if in_string {
            if escape {
                escape = false;
                continue;
            }
            match ch {
                '\\' => escape = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth = depth.saturating_add(1),
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    let end = index + ch.len_utf8();
                    return Ok((&input[..end], &input[end..]));
                }
            }
            _ => {}
        }
    }
    Err(DirectiveParseError::new(
        "unterminated JSON object",
        GENERAL_HINT,
        DirectiveFailureKind::Other,
    ))
}

fn attach_raw_body(directive: &mut ModelDirective, rest: &str) -> Result<(), DirectiveParseError> {
    let mut raw_indexes = Vec::new();
    for (index, call) in directive.tool_calls.iter().enumerate() {
        if !is_home_write(call) {
            continue;
        }
        match call.arguments.get("body") {
            None | Some(Value::Null) => {}
            Some(Value::String(value)) if value == "raw" => {
                if has_content(&call.arguments) {
                    return Err(DirectiveParseError::new(
                        "home.write cannot set both content and body \"raw\"",
                        GENERAL_HINT,
                        DirectiveFailureKind::Other,
                    ));
                }
                raw_indexes.push(index);
            }
            Some(_) => {
                return Err(DirectiveParseError::new(
                    "home.write body must be \"raw\" when present",
                    GENERAL_HINT,
                    DirectiveFailureKind::Other,
                ));
            }
        }
    }

    if raw_indexes.is_empty() {
        let trailing = strip_closing_fence(rest);
        if !trailing.is_empty() {
            return Err(DirectiveParseError::new(
                "unexpected text after the JSON object",
                GENERAL_HINT,
                DirectiveFailureKind::Other,
            ));
        }
        return Ok(());
    }
    if raw_indexes.len() > 1 {
        return Err(DirectiveParseError::new(
            "only one raw home.write body is allowed per turn",
            GENERAL_HINT,
            DirectiveFailureKind::Other,
        ));
    }

    let index = raw_indexes[0];
    let path = directive.tool_calls[index]
        .arguments
        .get("path")
        .and_then(Value::as_str)
        .map(str::to_string);
    let body = extract_raw_body(rest, path.as_deref())?;
    let Some(map) = directive.tool_calls[index].arguments.as_object_mut() else {
        return Err(DirectiveParseError::new(
            "home.write arguments must be an object",
            GENERAL_HINT,
            DirectiveFailureKind::Other,
        ));
    };
    map.remove("body");
    map.insert("content".to_string(), Value::String(body));
    Ok(())
}

fn is_home_write(call: &ToolCallDirective) -> bool {
    call.server == "home" && call.tool == "write"
}

fn has_content(arguments: &Value) -> bool {
    match arguments.get("content") {
        None | Some(Value::Null) => false,
        Some(_) => true,
    }
}

fn strip_closing_fence(rest: &str) -> &str {
    let trimmed = rest.trim();
    trimmed.strip_suffix("```").unwrap_or(trimmed).trim()
}

fn missing_raw_body_hint(path: Option<&str>) -> String {
    let path = path.unwrap_or("the requested path");
    format!(
        "Previous turn was not executed. home.write of `{path}` set body to \"raw\" but the reply had no <<<FILE body, so no file bytes were written. Put the entire file in arguments.content as a JSON string; escape quotes and newlines by JSON rules. Use body \"raw\", mode create, and a complete <<<FILE newline file-bytes newline FILE>>> block only after a previous home.write of this path via arguments.content was not executed because the JSON object was unterminated."
    )
}

fn truncated_raw_body_hint(path: Option<&str>) -> String {
    let path = path.unwrap_or("the requested path");
    format!(
        "Previous turn was not executed. The <<<FILE body for `{path}` had no closing FILE>>> line, so those bytes were discarded and are not on disk. Put the entire file in arguments.content as a JSON string."
    )
}

fn extract_raw_body(rest: &str, path: Option<&str>) -> Result<String, DirectiveParseError> {
    let tail = strip_closing_fence_prefix(rest.trim_start());
    let Some(after_marker) = tail.strip_prefix(FILE_BEGIN) else {
        return Err(DirectiveParseError::new(
            "raw home.write is missing the <<<FILE body",
            missing_raw_body_hint(path),
            DirectiveFailureKind::MissingRawBody,
        ));
    };
    let after_newline = after_marker
        .strip_prefix("\r\n")
        .or_else(|| after_marker.strip_prefix('\n'))
        .ok_or_else(|| {
            DirectiveParseError::new(
                "<<<FILE must be followed by a newline",
                missing_raw_body_hint(path),
                DirectiveFailureKind::MissingRawBody,
            )
        })?;
    let content = take_until_end_marker(after_newline).ok_or_else(|| {
        DirectiveParseError::new(
            "raw file body is missing FILE>>>",
            truncated_raw_body_hint(path),
            DirectiveFailureKind::TruncatedRawBody,
        )
    })?;
    Ok(content.to_string())
}

/// Drops a closing markdown fence that some models place between the JSON
/// object and the raw body.
fn strip_closing_fence_prefix(tail: &str) -> &str {
    let Some(rest) = tail.strip_prefix("```") else {
        return tail;
    };
    rest.trim_start()
}

/// Content is everything before a line whose entire text is `FILE>>>`.
fn take_until_end_marker(body: &str) -> Option<&str> {
    if marker_line(body).is_some() {
        return Some("");
    }
    let mut search_from = 0usize;
    let bytes = body.as_bytes();
    while let Some(rel) = body[search_from..].find(FILE_END) {
        let abs = search_from + rel;
        let at_line_start = abs == 0 || bytes.get(abs.wrapping_sub(1)) == Some(&b'\n');
        if at_line_start {
            if marker_line(&body[abs..]).is_none() {
                search_from = abs + FILE_END.len();
                continue;
            }
            if abs == 0 {
                return Some("");
            }
            let mut end = abs - 1;
            if end > 0 && bytes.get(end - 1) == Some(&b'\r') {
                end -= 1;
            }
            return Some(&body[..end]);
        }
        search_from = abs + FILE_END.len();
    }
    None
}

/// `FILE>>>` at the start of `text`, optionally followed only by a newline.
fn marker_line(text: &str) -> Option<()> {
    let rest = text.strip_prefix(FILE_END)?;
    if rest.is_empty() || rest.starts_with('\n') || rest.starts_with("\r\n") {
        Some(())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_directive_accepts_plain_json() {
        let parsed =
            parse_directive(r#"{"done":true,"thought":"ok","tool_calls":[],"result":"finished"}"#)
                .expect("plain json should parse");

        assert!(parsed.directive.done);
        assert_eq!(parsed.directive.result.as_deref(), Some("finished"));
        assert!(parsed.directive.tool_calls.is_empty());
    }

    #[test]
    fn parse_directive_strips_markdown_fences() {
        let parsed = parse_directive(
            "```json\n{\"done\":false,\"thought\":\"step\",\"tool_calls\":[],\"result\":null}\n```",
        )
        .expect("fenced json should parse");

        assert!(!parsed.directive.done);
        assert_eq!(parsed.directive.thought.as_deref(), Some("step"));
    }

    #[test]
    fn parse_directive_rejects_invalid_json() {
        assert!(parse_directive("not json at all").is_err());
        assert!(parse_directive("```json\n{broken\n```").is_err());
    }

    #[test]
    fn parse_directive_rejects_trailing_second_object() {
        let multi = concat!(
            r#"{"done":false,"thought":"a","tool_calls":[],"result":null}"#,
            "\n\n",
            r#"{"done":true,"thought":"b","tool_calls":[],"result":"1"}"#,
        );
        let err = parse_directive(multi).expect_err("two objects");
        assert!(err.to_string().contains("unexpected text"));
    }

    #[test]
    fn parse_directive_extracts_raw_body_with_quotes() {
        let raw = concat!(
            r#"{"done":false,"thought":"write","tool_calls":[{"server":"home","tool":"write","arguments":{"path":"out/src/Module.bsl","body":"raw","mode":"create"}}],"result":null}"#,
            "\n<<<FILE\n",
            "Процедура Тест()\n\tСообщить(\"ok\");\nКонецПроцедуры\n",
            "FILE>>>\n",
        );
        let parsed = parse_directive(raw).expect("raw body");
        let args = &parsed.directive.tool_calls[0].arguments;
        assert_eq!(args["path"], "out/src/Module.bsl");
        assert_eq!(args["mode"], "create");
        assert!(args.get("body").is_none());
        assert_eq!(
            args["content"],
            "Процедура Тест()\n\tСообщить(\"ok\");\nКонецПроцедуры"
        );
        assert!(!parsed.json_text.contains("Сообщить"));
    }

    #[test]
    fn parse_directive_rejects_content_and_raw_body_together() {
        let raw = concat!(
            r#"{"done":false,"thought":"write","tool_calls":[{"server":"home","tool":"write","arguments":{"path":"out/a.bsl","content":"x","body":"raw"}}],"result":null}"#,
            "\n<<<FILE\nx\nFILE>>>\n",
        );
        let err = parse_directive(raw).expect_err("both");
        assert!(err.to_string().contains("both content and body"));
    }

    #[test]
    fn parse_directive_missing_file_marker_asks_for_content() {
        let raw = r#"{"done":false,"thought":"write","tool_calls":[{"server":"home","tool":"write","arguments":{"path":"out/a.bsl","body":"raw"}}],"result":null}"#;
        let err = parse_directive(raw).expect_err("missing body");
        assert_eq!(err.kind(), DirectiveFailureKind::MissingRawBody);
        assert!(err.to_string().contains("<<<FILE"));
        assert!(err.hint().contains("arguments.content"));
        assert!(err.hint().contains("out/a.bsl"));
        assert!(!err.hint().contains("append"));
    }

    #[test]
    fn parse_directive_file_marker_without_newline_is_a_missing_body() {
        let raw = concat!(
            r#"{"done":false,"thought":"write","tool_calls":[{"server":"home","tool":"write","arguments":{"path":"out/a.bsl","body":"raw"}}],"result":null}"#,
            "\n<<<FILE Процедура",
        );
        let err = parse_directive(raw).expect_err("marker without newline");
        assert_eq!(err.kind(), DirectiveFailureKind::MissingRawBody);
        assert!(!err.hint().contains("append"));
    }

    #[test]
    fn parse_directive_missing_end_marker_discards_partial_body() {
        let raw = concat!(
            r#"{"done":false,"thought":"write","tool_calls":[{"server":"home","tool":"write","arguments":{"path":"out/a.bsl","body":"raw"}}],"result":null}"#,
            "\n<<<FILE\nПроцедура Тест()\n",
        );
        let err = parse_directive(raw).expect_err("truncated");
        assert_eq!(err.kind(), DirectiveFailureKind::TruncatedRawBody);
        assert!(err.to_string().contains("FILE>>>"));
        assert!(err.hint().contains("arguments.content"));
        assert!(err.hint().contains("out/a.bsl"));
        assert!(!err.hint().contains("append"));
    }

    const DSML_WELL_FORMED: &str = "\n\n<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"profile\">\n<｜｜DSML｜｜ parameter name=\"tool\" string=\"true\">read_skill</｜｜DSML｜｜ parameter>\n<｜｜DSML｜｜ parameter name=\"arguments\" string=\"false\">{\"name\": \"cfe-diff\"}</｜｜DSML｜｜ parameter>\n</｜｜DSML｜｜ invoke>\n</｜｜DSML｜｜ calls>";

    const DSML_BROKEN: &str = "\n\n<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"home\" string=\"true\">x</｜｜DSML｜｜ parameter>\n</｜｜DSML｜｜ invoke>\n</｜｜DSML｜｜ calls>";

    const DSML_THEN_JSON: &str = "\n\n<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"home\", \"tool\": \"read\", \"arguments\": {\"path\": \"in/agreements-protocol.md\"}}";

    #[test]
    fn broken_native_markup_gets_its_own_hint() {
        for raw in [DSML_BROKEN, DSML_THEN_JSON] {
            let err = parse_directive(raw).expect_err("broken markup");
            assert_eq!(err.kind(), DirectiveFailureKind::NativeToolMarkup);
            assert!(err.hint().contains("native function-call markup"));
            assert!(err.hint().contains("\"tool_calls\""));
            assert!(!err.hint().contains("DSML"));
        }
    }

    #[test]
    fn plain_text_keeps_the_general_hint() {
        let err = parse_directive("Готово, файл записан.").expect_err("text");
        assert_eq!(err.kind(), DirectiveFailureKind::Other);
        assert_eq!(err.hint(), GENERAL_HINT);
    }

    #[test]
    fn well_formed_native_markup_becomes_a_json_directive() {
        let parsed = parse_directive(DSML_WELL_FORMED).expect("recovered");
        assert!(parsed.recovered_native_markup);
        assert!(!parsed.directive.done);
        assert_eq!(parsed.directive.tool_calls.len(), 1);
        assert_eq!(parsed.directive.tool_calls[0].server, "profile");
        assert_eq!(parsed.directive.tool_calls[0].tool, "read_skill");

        let history: Value = serde_json::from_str(&parsed.json_text).expect("json history");
        assert_eq!(history["done"], false);
        assert_eq!(history["tool_calls"][0]["tool"], "read_skill");
        assert_eq!(history["tool_calls"][0]["arguments"]["name"], "cfe-diff");
        assert!(!parsed.json_text.contains("DSML"));
    }

    #[test]
    fn recovered_raw_write_without_body_is_rejected() {
        let raw = DSML_WELL_FORMED
            .replace("profile", "home")
            .replace("read_skill", "write")
            .replace(
                "{\"name\": \"cfe-diff\"}",
                "{\"path\": \"out/a.bsl\", \"body\": \"raw\"}",
            );
        let err = parse_directive(&raw).expect_err("raw body cannot follow markup");
        assert_eq!(err.kind(), DirectiveFailureKind::MissingRawBody);
    }

    #[test]
    fn json_replies_are_not_marked_recovered() {
        let parsed =
            parse_directive(r#"{"done":false,"tool_calls":[],"result":null}"#).expect("plain json");
        assert!(!parsed.recovered_native_markup);
    }

    #[test]
    fn duplicate_field_names_the_key() {
        let raw = r#"{"done": false, "thought": "Финал", "tool_calls": [], "result": "План готов", "done": true}"#;
        let err = parse_directive(raw).expect_err("duplicate done");
        assert_eq!(err.kind(), DirectiveFailureKind::DuplicateField);
        assert!(err.to_string().starts_with("duplicate field `done`"));
        assert!(err.hint().contains("`done` more than once"));
    }

    #[test]
    fn approx_json_object_count_detects_multi_json() {
        let multi = concat!(
            r#"{"done":false,"thought":"a","tool_calls":[],"result":null}"#,
            "\n\n",
            r#"{"done":true,"thought":"b","tool_calls":[],"result":"1"}"#,
        );
        assert_eq!(approx_json_object_count(multi), 2);
        assert_eq!(
            approx_json_object_count(r#"{"done":true,"tool_calls":[],"result":null}"#),
            1
        );
        assert_eq!(approx_json_object_count(""), 0);
    }

    #[test]
    fn content_preview_truncates() {
        let preview = content_preview("abcdefghij", 4);
        assert_eq!(preview, "abcd…");
    }
}
