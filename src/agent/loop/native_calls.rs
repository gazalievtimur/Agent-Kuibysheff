//! Strict reader for DeepSeek DSML tool-call markup that leaks into `content`.
//!
//! Accepted shape, and nothing else:
//!
//! ```text
//! <｜｜DSML｜｜ calls>
//! <｜｜DSML｜｜ invoke name="SERVER">
//! <｜｜DSML｜｜ parameter name="tool" string="true">TOOL</｜｜DSML｜｜ parameter>
//! <｜｜DSML｜｜ parameter name="arguments" string="false">{JSON object}</｜｜DSML｜｜ parameter>
//! </｜｜DSML｜｜ invoke>
//! </｜｜DSML｜｜ calls>
//! ```
//!
//! `invoke name="SERVER.TOOL"` without a `tool` parameter and a `server`
//! parameter equal to the invoke name are also accepted. Any other attribute,
//! parameter, text between tags, or a malformed JSON object rejects the whole reply.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

use super::directive::ToolCallDirective;

static CALLS_OPEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^<｜+DSML｜+\s*calls>").expect("valid calls open regex"));
static CALLS_CLOSE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"</｜+DSML｜+\s*calls>$").expect("valid calls close regex"));
static INVOKE_OPEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^<｜+DSML｜+\s*invoke name="([^"<>]+)">"#).expect("valid invoke open regex")
});
static INVOKE_CLOSE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^</｜+DSML｜+\s*invoke>").expect("valid invoke close regex"));
static PARAM_OPEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^<｜+DSML｜+\s*parameter name="([^"<>]+)" string="(true|false)">"#)
        .expect("valid parameter open regex")
});
static PARAM_CLOSE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"</｜+DSML｜+\s*parameter>").expect("valid parameter close regex")
});

struct Parameter {
    is_string: bool,
    value: String,
}

/// Tool calls from a well-formed DSML block, or `None` when any part is off-shape.
pub(crate) fn parse_native_calls(text: &str) -> Option<Vec<ToolCallDirective>> {
    let text = text.trim();
    let open = CALLS_OPEN.find(text)?;
    let close = CALLS_CLOSE.find(text)?;
    if close.start() < open.end() {
        return None;
    }
    let mut rest = &text[open.end()..close.start()];
    let mut calls = Vec::new();
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        let (call, after) = parse_invoke(rest)?;
        calls.push(call);
        rest = after;
    }
    if calls.is_empty() {
        None
    } else {
        Some(calls)
    }
}

fn parse_invoke(text: &str) -> Option<(ToolCallDirective, &str)> {
    let open = INVOKE_OPEN.captures(text)?;
    let name = open.get(1)?.as_str().trim();
    let mut rest = &text[open.get(0)?.end()..];
    let mut params: BTreeMap<String, Parameter> = BTreeMap::new();
    loop {
        rest = rest.trim_start();
        if let Some(close) = INVOKE_CLOSE.find(rest) {
            rest = &rest[close.end()..];
            break;
        }
        let param = PARAM_OPEN.captures(rest)?;
        let param_name = param.get(1)?.as_str().to_string();
        let is_string = param.get(2)?.as_str() == "true";
        let body_start = param.get(0)?.end();
        let body_close = PARAM_CLOSE.find(&rest[body_start..])?;
        let value = rest[body_start..body_start + body_close.start()].to_string();
        rest = &rest[body_start + body_close.end()..];
        if params
            .insert(param_name, Parameter { is_string, value })
            .is_some()
        {
            return None;
        }
    }
    let call = build_call(name, params)?;
    Some((call, rest))
}

fn build_call(name: &str, mut params: BTreeMap<String, Parameter>) -> Option<ToolCallDirective> {
    let tool_param = take_string(&mut params, "tool")?;
    let server_param = take_string(&mut params, "server")?;
    let arguments = match params.remove("arguments") {
        None => Value::Object(Map::new()),
        Some(Parameter {
            is_string: false,
            value,
        }) => match serde_json::from_str::<Value>(value.trim()).ok()? {
            object @ Value::Object(_) => object,
            _ => return None,
        },
        Some(_) => return None,
    };
    if !params.is_empty() {
        return None;
    }

    let (server, tool) = match tool_param {
        Some(tool) => (name.to_string(), tool),
        None => {
            let (server, tool) = name.split_once('.')?;
            (server.to_string(), tool.to_string())
        }
    };
    if server.is_empty() || tool.is_empty() || !is_identifier(&server) || !is_identifier(&tool) {
        return None;
    }
    if server_param.is_some_and(|value| value != server) {
        return None;
    }
    Some(ToolCallDirective {
        server,
        tool,
        arguments,
    })
}

/// `Some(None)` when absent, `None` when present but not a non-empty string parameter.
fn take_string(params: &mut BTreeMap<String, Parameter>, key: &str) -> Option<Option<String>> {
    match params.remove(key) {
        None => Some(None),
        Some(Parameter {
            is_string: true,
            value,
        }) => {
            let value = value.trim();
            (!value.is_empty()).then(|| Some(value.to_string()))
        }
        Some(_) => None,
    }
}

fn is_identifier(value: &str) -> bool {
    value
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    const WELL_FORMED: &str = "\n\n<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"profile\">\n<｜｜DSML｜｜ parameter name=\"tool\" string=\"true\">read_skill</｜｜DSML｜｜ parameter>\n<｜｜DSML｜｜ parameter name=\"arguments\" string=\"false\">{\"name\": \"cfe-diff\"}</｜｜DSML｜｜ parameter>\n</｜｜DSML｜｜ invoke>\n</｜｜DSML｜｜ calls>";

    const TWO_CALLS: &str = "\n\n<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"code-index\">\n<｜｜DSML｜｜ parameter name=\"tool\" string=\"true\">read_file</｜｜DSML｜｜ parameter>\n<｜｜DSML｜｜ parameter name=\"arguments\" string=\"false\">{\"line_end\": 1080, \"line_start\": 900, \"path\": \"DataProcessors/ПодборТоваровВДокументПродажи/Forms/Форма/Ext/Form/Module.bsl\", \"repo\": \"cf\"}</｜｜DSML｜｜ parameter>\n</｜｜DSML｜｜ invoke>\n<｜｜DSML｜｜ invoke name=\"code-index\">\n<｜｜DSML｜｜ parameter name=\"tool\" string=\"true\">grep_body</｜｜DSML｜｜ parameter>\n<｜｜DSML｜｜ parameter name=\"arguments\" string=\"false\">{\"limit\": 40, \"path_glob\": \"CommonModules/**\", \"pattern\": \"ПриИзмененииОтображенияОстатковПоСкладамДокумента\", \"repo\": \"cf\"}</｜｜DSML｜｜ parameter>\n</｜｜DSML｜｜ invoke>\n</｜｜DSML｜｜ calls>";

    const DOTTED_NAME: &str = "\n\n<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"home.run\">\n<｜｜DSML｜｜ parameter name=\"arguments\" string=\"false\">{\"args\": [\"out/tools/cfe-borrow.py\", \"-ExtensionPath\", \"out/src\"], \"program\": \"python\", \"timeout_ms\": 180000}</｜｜DSML｜｜ parameter>\n</｜｜DSML｜｜ invoke>\n</｜｜DSML｜｜ calls>";

    const TOOL_NAME_AS_PARAMETER: &str = "\n\n<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"code-index\">\n<｜｜DSML｜｜ parameter name=\"find_symbol\" string=\"true\">code-index</｜｜DSML｜｜ parameter>\n<｜｜DSML｜｜ parameter name=\"arguments\" string=\"false\">{\"repo\": \"cf\", \"name\": \"ПолучитьИнформациюОТовареПриПродаже\"}</｜｜DSML｜｜ parameter>\n</｜｜DSML｜｜ invoke>\n</｜｜DSML｜｜ calls>";

    const ATTRIBUTE_ON_INVOKE: &str = "\n\n<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"profile\" string=\"true\">read_skill</｜｜DSML｜｜ parameter>\n<｜｜DSML｜｜ parameter name=\"arguments\" string=\"false\">{\"name\": \"cfe-init\"}</｜｜DSML｜｜ parameter>\n</｜｜DSML｜｜ invoke>\n</｜｜DSML｜｜ calls>";

    const EMPTY_INVOKE: &str = "\n\n<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"home\" string=\"true\">x</｜｜DSML｜｜ parameter>\n</｜｜DSML｜｜ invoke>\n</｜｜DSML｜｜ calls>";

    const MIXED_WITH_JSON: &str = "\n\n<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"home\", \"tool\": \"read\", \"arguments\": {\"path\": \"in/agreements-protocol.md\"}}";

    #[test]
    fn reads_single_call() {
        let calls = parse_native_calls(WELL_FORMED).expect("well formed");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].server, "profile");
        assert_eq!(calls[0].tool, "read_skill");
        assert_eq!(calls[0].arguments["name"], "cfe-diff");
    }

    #[test]
    fn reads_several_calls_with_cyrillic_arguments() {
        let calls = parse_native_calls(TWO_CALLS).expect("two calls");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].tool, "read_file");
        assert_eq!(calls[0].arguments["line_start"], 900);
        assert_eq!(calls[1].tool, "grep_body");
        assert_eq!(
            calls[1].arguments["pattern"],
            "ПриИзмененииОтображенияОстатковПоСкладамДокумента"
        );
    }

    #[test]
    fn splits_dotted_invoke_name_without_tool_parameter() {
        let calls = parse_native_calls(DOTTED_NAME).expect("dotted");
        assert_eq!(calls[0].server, "home");
        assert_eq!(calls[0].tool, "run");
        assert_eq!(calls[0].arguments["program"], "python");
    }

    #[test]
    fn rejects_off_shape_replies() {
        assert!(parse_native_calls(TOOL_NAME_AS_PARAMETER).is_none());
        assert!(parse_native_calls(ATTRIBUTE_ON_INVOKE).is_none());
        assert!(parse_native_calls(EMPTY_INVOKE).is_none());
        assert!(parse_native_calls(MIXED_WITH_JSON).is_none());
    }

    #[test]
    fn rejects_text_outside_tags_and_bad_arguments() {
        let trailing = format!("{WELL_FORMED}\nи ещё текст");
        assert!(parse_native_calls(&trailing).is_none());
        let not_object = WELL_FORMED.replace("{\"name\": \"cfe-diff\"}", "[1]");
        assert!(parse_native_calls(&not_object).is_none());
        let broken_json = WELL_FORMED.replace("{\"name\": \"cfe-diff\"}", "{\"name\": ");
        assert!(parse_native_calls(&broken_json).is_none());
        let string_arguments = WELL_FORMED.replace(
            "name=\"arguments\" string=\"false\"",
            "name=\"arguments\" string=\"true\"",
        );
        assert!(parse_native_calls(&string_arguments).is_none());
    }

    #[test]
    fn rejects_mismatched_server_parameter() {
        let mismatched = WELL_FORMED.replace(
            "</｜｜DSML｜｜ invoke>",
            "<｜｜DSML｜｜ parameter name=\"server\" string=\"true\">home</｜｜DSML｜｜ parameter>\n</｜｜DSML｜｜ invoke>",
        );
        assert!(parse_native_calls(&mismatched).is_none());
        let matching = WELL_FORMED.replace(
            "</｜｜DSML｜｜ invoke>",
            "<｜｜DSML｜｜ parameter name=\"server\" string=\"true\">profile</｜｜DSML｜｜ parameter>\n</｜｜DSML｜｜ invoke>",
        );
        assert_eq!(
            parse_native_calls(&matching).expect("matching server")[0].server,
            "profile"
        );
    }

    #[test]
    fn rejects_duplicate_parameter() {
        let duplicated = WELL_FORMED.replace(
            "</｜｜DSML｜｜ invoke>",
            "<｜｜DSML｜｜ parameter name=\"tool\" string=\"true\">list_skill</｜｜DSML｜｜ parameter>\n</｜｜DSML｜｜ invoke>",
        );
        assert!(parse_native_calls(&duplicated).is_none());
    }
}
