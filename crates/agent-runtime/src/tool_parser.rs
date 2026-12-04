//! Legacy parser for text-based tool calls from DeepSeek models.
//!
//! Structured tool-call items are preferred, so the engine no longer invokes
//! this parser. It is kept for reference/debugging.
//!
//! Some DeepSeek outputs tool calls as text in various formats:
//! ```text
//! [TOOL_CALL]
//! {tool => "tool_name", args => {...}}
//! [/TOOL_CALL]
//! ```
//!
//! Or XML-style format:
//! ```text
//! <codesmith:tool_call>
//! <invoke name="tool_name">
//! <parameter name="arg">value</parameter>
//! </invoke>
//! </codesmith:tool_call>
//! ```
//!
//! This module parses these text patterns into structured tool calls.

use regex::Regex;
use serde_json::{Value, json};
use std::sync::OnceLock;

/// A parsed tool call from text content.
#[derive(Debug, Clone)]
pub struct ParsedToolCall {
    /// Tool name
    pub name: String,
    /// Tool arguments as JSON
    pub args: Value,
    /// Generated ID for the tool call
    pub id: String,
}

/// Result of parsing text for tool calls.
#[derive(Debug)]
pub struct ParseResult {
    /// The text with tool call markers removed (for display)
    pub clean_text: String,
    /// Parsed tool calls found in the text
    pub tool_calls: Vec<ParsedToolCall>,
}

static TOOL_CALL_REGEX: OnceLock<Regex> = OnceLock::new();
static XML_TOOL_CALL_REGEX: OnceLock<Regex> = OnceLock::new();
static INVOKE_REGEX: OnceLock<Regex> = OnceLock::new();
static THINKING_REGEX: OnceLock<Regex> = OnceLock::new();
static PARAM_REGEX: OnceLock<Regex> = OnceLock::new();
static SIMPLE_TAG_REGEX: OnceLock<Regex> = OnceLock::new();
static ARROW_TOOL_REGEX: OnceLock<Regex> = OnceLock::new();
static CLI_ARG_REGEX: OnceLock<Regex> = OnceLock::new();
static KV_ARG_REGEX: OnceLock<Regex> = OnceLock::new();
static FLEXIBLE_NAME_REGEX: OnceLock<Regex> = OnceLock::new();

fn get_tool_call_regex() -> &'static Regex {
    TOOL_CALL_REGEX.get_or_init(|| {
        // Match [TOOL_CALL] ... [/TOOL_CALL] blocks
        Regex::new(r"(?s)\[TOOL_CALL\]\s*(.*?)\s*\[/TOOL_CALL\]")
            .expect("TOOL_CALL regex pattern is valid")
    })
}

fn get_xml_tool_call_regex() -> &'static Regex {
    XML_TOOL_CALL_REGEX.get_or_init(|| {
        // Match <codesmith:tool_call>...</codesmith:tool_call> or similar XML patterns
        Regex::new(r"(?s)<(?:codesmith:)?tool_call[^>]*>\s*(.*?)\s*</(?:codesmith:)?tool_call>")
            .expect("XML tool_call regex pattern is valid")
    })
}

fn get_invoke_regex() -> &'static Regex {
    INVOKE_REGEX.get_or_init(|| {
        // Match <invoke name="tool_name">...</invoke> patterns
        Regex::new(r#"(?s)<invoke\s+name\s*=\s*"([^"]+)"[^>]*>(.*?)</invoke>"#)
            .expect("invoke regex pattern is valid")
    })
}

fn get_thinking_regex() -> &'static Regex {
    THINKING_REGEX.get_or_init(|| {
        // Match whole thinking blocks, falling back to end-of-string when the
        // closing tag is missing (truncated output).
        Regex::new(r"(?s)<(?:think|thinking)\b[^>]*>.*?(?:</(?:think|thinking)\b[^>]*>|$)")
            .expect("thinking regex pattern is valid")
    })
}

fn get_param_regex() -> &'static Regex {
    PARAM_REGEX.get_or_init(|| {
        Regex::new(
            r#"(?s)<(?:parameter|param)\s+name\s*=\s*"([^"]+)"[^>]*>(.*?)</(?:parameter|param)>"#,
        )
        .expect("param regex pattern is valid")
    })
}

fn get_simple_tag_regex() -> &'static Regex {
    SIMPLE_TAG_REGEX.get_or_init(|| {
        Regex::new("<([a-zA-Z_][a-zA-Z0-9_]*)>(.*?)</([a-zA-Z_][a-zA-Z0-9_]*)>")
            .expect("simple tag regex pattern is valid")
    })
}

fn get_arrow_tool_regex() -> &'static Regex {
    ARROW_TOOL_REGEX.get_or_init(|| {
        Regex::new(r#"tool\s*=>\s*"([^"]+)""#).expect("arrow tool regex pattern is valid")
    })
}

fn get_cli_arg_regex() -> &'static Regex {
    CLI_ARG_REGEX.get_or_init(|| {
        Regex::new(r#"--([a-zA-Z_][a-zA-Z0-9_]*)\s+(?:"([^"]*)"|'([^']*)'|(\S+))"#)
            .expect("cli arg regex pattern is valid")
    })
}

fn get_kv_arg_regex() -> &'static Regex {
    KV_ARG_REGEX.get_or_init(|| {
        Regex::new(r#"([a-zA-Z_][a-zA-Z0-9_]*)\s*[:=]\s*(?:"([^"]*)"|'([^']*)'|(\S+))"#)
            .expect("kv arg regex pattern is valid")
    })
}

fn get_flexible_name_regex() -> &'static Regex {
    FLEXIBLE_NAME_REGEX.get_or_init(|| {
        Regex::new(r#"(?:tool|name|function)\s*[:=]\s*"?([a-zA-Z_][a-zA-Z0-9_]*)"?"#)
            .expect("flexible name regex pattern is valid")
    })
}

/// Parse tool calls from text content.
/// Returns the clean text (with markers removed) and any parsed tool calls.
pub fn parse_tool_calls(text: &str) -> ParseResult {
    let mut tool_calls = Vec::new();
    let mut clean_text = text.to_string();
    let mut id_counter = 0;

    // First, remove thinking tags
    let thinking_regex = get_thinking_regex();
    clean_text = thinking_regex.replace_all(&clean_text, "").to_string();

    // Parse [TOOL_CALL] format — over the think-stripped text so that a
    // call emitted inside discarded reasoning never executes and its
    // removal from `clean_text` cannot no-op. Collect matches first so
    // the loop can mutate `clean_text` without borrowing it per capture.
    let regex = get_tool_call_regex();
    let matches: Vec<(String, String)> = regex
        .captures_iter(&clean_text)
        .filter_map(|cap| {
            let (full, inner) = (cap.get(0)?, cap.get(1)?);
            Some((full.as_str().to_string(), inner.as_str().trim().to_string()))
        })
        .collect();
    for (full_match, inner) in matches {
        if let Some(parsed) = parse_tool_call_inner(&inner, &mut id_counter) {
            tool_calls.push(parsed);
        }
        clean_text = clean_text.replace(&full_match, "");
    }

    // Parse XML-style <codesmith:tool_call> or <tool_call> format — also
    // over the think-stripped text (the standalone <invoke> sweep below
    // runs on `clean_text`, and re-parsing a call that only existed in a
    // think block used to duplicate it into a real call).
    let xml_regex = get_xml_tool_call_regex();
    let xml_matches: Vec<(String, String)> = xml_regex
        .captures_iter(&clean_text)
        .filter_map(|cap| {
            let (full, inner) = (cap.get(0)?, cap.get(1)?);
            Some((full.as_str().to_string(), inner.as_str().trim().to_string()))
        })
        .collect();
    for (full_match, inner) in xml_matches {
        // Parse invoke blocks inside
        if let Some(parsed) = parse_invoke_block(&inner, &mut id_counter) {
            tool_calls.push(parsed);
        } else if let Some(parsed) = parse_tool_call_inner(&inner, &mut id_counter) {
            tool_calls.push(parsed);
        }

        clean_text = clean_text.replace(&full_match, "");
    }

    // Also parse standalone <invoke> blocks that might not be wrapped.
    // Collect matches first so the loop can mutate `clean_text` without
    // cloning the full text per capture; each capture then removes exactly
    // its own occurrence.
    let invoke_regex = get_invoke_regex();
    let invoke_matches: Vec<_> = invoke_regex
        .captures_iter(&clean_text)
        .map(|cap| (cap[0].to_string(), cap[1].to_string(), cap[2].to_string()))
        .collect();
    for (full_match, tool_name, inner) in invoke_matches {
        let args = parse_xml_parameters(&inner);
        id_counter += 1;
        tool_calls.push(ParsedToolCall {
            name: tool_name,
            args,
            id: format!("xml_tool_{id_counter}"),
        });

        clean_text = clean_text.replacen(&full_match, "", 1);
    }

    // Clean up whitespace: collapse runs of 2+ blank lines into one and trim
    // leading/trailing blank lines, preserving the single blank lines that
    // separate markdown paragraphs.
    let mut cleaned = String::with_capacity(clean_text.len());
    let mut prev_blank = true; // skip leading blank lines
    for line in clean_text.lines() {
        let blank = line.trim().is_empty();
        if !blank || !prev_blank {
            cleaned.push_str(line);
            cleaned.push('\n');
        }
        prev_blank = blank;
    }
    let clean_text = cleaned.trim_end().to_string();

    ParseResult {
        clean_text,
        tool_calls,
    }
}

/// Parse an `<invoke>` block into a tool call.
fn parse_invoke_block(content: &str, id_counter: &mut u32) -> Option<ParsedToolCall> {
    let invoke_regex = get_invoke_regex();
    let cap = invoke_regex.captures(content)?;

    let tool_name = cap.get(1)?.as_str();
    let inner = cap.get(2)?.as_str();

    let args = parse_xml_parameters(inner);

    *id_counter += 1;
    Some(ParsedToolCall {
        name: tool_name.to_string(),
        args,
        id: format!("xml_tool_{id_counter}"),
    })
}

/// Parse XML-style parameters like <parameter name="foo">value</parameter>
fn parse_xml_parameters(content: &str) -> Value {
    let param_regex = get_param_regex();
    let simple_tag_regex = get_simple_tag_regex();

    let mut map = serde_json::Map::new();

    // Try parsing <parameter name="...">value</parameter>
    for cap in param_regex.captures_iter(content) {
        if let (Some(name), Some(value)) = (cap.get(1), cap.get(2)) {
            let name_str = name.as_str();
            let value_str = value.as_str().trim();

            // Try to parse as JSON, otherwise use as string
            let json_value = serde_json::from_str(value_str)
                .unwrap_or_else(|_| Value::String(value_str.to_string()));
            map.insert(name_str.to_string(), json_value);
        }
    }

    // Also try parsing <tagname>value</tagname> format
    for cap in simple_tag_regex.captures_iter(content) {
        if let (Some(name), Some(value), Some(close)) = (cap.get(1), cap.get(2), cap.get(3)) {
            if name.as_str() != close.as_str() {
                continue;
            }
            let name_str = name.as_str();
            // Skip known wrapper tags
            if ["invoke", "tool_call", "parameter", "param"].contains(&name_str) {
                continue;
            }
            let value_str = value.as_str().trim();
            if !map.contains_key(name_str) {
                let json_value = serde_json::from_str(value_str)
                    .unwrap_or_else(|_| Value::String(value_str.to_string()));
                map.insert(name_str.to_string(), json_value);
            }
        }
    }

    Value::Object(map)
}

/// Parse the inner content of a `TOOL_CALL` block.
fn parse_tool_call_inner(inner: &str, id_counter: &mut u32) -> Option<ParsedToolCall> {
    // Try to parse as JSON first
    if let Ok(json) = serde_json::from_str::<Value>(inner) {
        return parse_from_json(&json, id_counter);
    }

    // Try the arrow syntax: {tool => "name", args => {...}}
    if let Some(parsed) = parse_arrow_syntax(inner, id_counter) {
        return Some(parsed);
    }

    // Try to extract tool name and args from any format
    parse_flexible_format(inner, id_counter)
}

/// Parse from JSON object.
fn parse_from_json(json: &Value, id_counter: &mut u32) -> Option<ParsedToolCall> {
    let obj = json.as_object()?;

    // Try different field names for the tool name
    let name = obj
        .get("tool")
        .or_else(|| obj.get("name"))
        .or_else(|| obj.get("function"))
        .and_then(|v| v.as_str())?
        .to_string();

    // Try different field names for the arguments
    let args = obj
        .get("args")
        .or_else(|| obj.get("arguments"))
        .or_else(|| obj.get("input"))
        .or_else(|| obj.get("parameters"))
        .cloned()
        .unwrap_or(json!({}));

    *id_counter += 1;
    Some(ParsedToolCall {
        name,
        args,
        id: format!("text_tool_{id_counter}"),
    })
}

/// Parse the arrow syntax: {tool => "name", args => {...}}
fn parse_arrow_syntax(inner: &str, id_counter: &mut u32) -> Option<ParsedToolCall> {
    // Extract tool name
    let name = get_arrow_tool_regex()
        .captures(inner)?
        .get(1)?
        .as_str()
        .to_string();

    // Extract args - try to find the JSON object after "args =>"
    let args = if let Some(args_start) = inner.find("args =>") {
        let args_str = inner[args_start + 7..].trim();
        // Try to parse as JSON first
        if let Ok(args_json) = serde_json::from_str::<Value>(args_str) {
            args_json
        } else if let Some(brace_start) = args_str.find('{') {
            // Extract the content between braces. `char_indices` gives BYTE
            // offsets (a `.chars().enumerate()` index added to a byte slice
            // position lands mid-UTF-8 on multibyte content), and an
            // unbalanced/truncated brace run takes the rest of the string
            // instead of slicing `[start..end - 1]` — which underflowed to
            // `usize::MAX` when no closing brace was ever found.
            let mut brace_count = 0;
            let mut end_idx: Option<usize> = None;
            for (i, c) in args_str[brace_start..].char_indices() {
                match c {
                    '{' => brace_count += 1,
                    '}' => {
                        brace_count -= 1;
                        if brace_count == 0 {
                            end_idx = Some(brace_start + i);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let content = match end_idx {
                Some(end) => &args_str[brace_start + 1..end],
                None => &args_str[brace_start + 1..],
            };

            // Try to parse as JSON
            if let Ok(json) = serde_json::from_str::<Value>(&format!("{{{content}}}")) {
                json
            } else {
                // Try CLI-style args: --arg_name "value" or --arg_name value
                parse_cli_style_args(content)
            }
        } else {
            json!({})
        }
    } else {
        json!({})
    };

    *id_counter += 1;
    Some(ParsedToolCall {
        name,
        args,
        id: format!("text_tool_{id_counter}"),
    })
}

/// Parse CLI-style arguments: --`arg_name` "value" or --`arg_name` value
fn parse_cli_style_args(content: &str) -> Value {
    let mut map = serde_json::Map::new();

    // Pattern: --arg_name "value" or --arg_name 'value' or --arg_name value
    let arg_regex = get_cli_arg_regex();

    for cap in arg_regex.captures_iter(content) {
        if let Some(arg_name) = cap.get(1) {
            let arg_name = arg_name.as_str();
            // Get the value from whichever capture group matched
            let value = cap
                .get(2)
                .or_else(|| cap.get(3))
                .or_else(|| cap.get(4))
                .map_or("", |m| m.as_str());

            // Try to parse as JSON value, otherwise use as string
            let json_value =
                serde_json::from_str(value).unwrap_or_else(|_| Value::String(value.to_string()));
            map.insert(arg_name.to_string(), json_value);
        }
    }

    // Also try simple key=value format
    let kv_regex = get_kv_arg_regex();
    for cap in kv_regex.captures_iter(content) {
        if let Some(key) = cap.get(1) {
            let key = key.as_str();
            if !map.contains_key(key) {
                let value = cap
                    .get(2)
                    .or_else(|| cap.get(3))
                    .or_else(|| cap.get(4))
                    .map_or("", |m| m.as_str());
                let json_value = serde_json::from_str(value)
                    .unwrap_or_else(|_| Value::String(value.to_string()));
                map.insert(key.to_string(), json_value);
            }
        }
    }

    Value::Object(map)
}

/// Try to parse a flexible format.
fn parse_flexible_format(inner: &str, id_counter: &mut u32) -> Option<ParsedToolCall> {
    // Look for common patterns like:
    // tool: list_dir
    // name: "list_dir"
    // function: list_dir

    let name = get_flexible_name_regex()
        .captures(inner)?
        .get(1)?
        .as_str()
        .to_string();

    // Try to extract args/input as JSON
    let args = extract_json_object(inner).unwrap_or(json!({}));

    *id_counter += 1;
    Some(ParsedToolCall {
        name,
        args,
        id: format!("text_tool_{id_counter}"),
    })
}

/// Extract the first JSON object from a string.
fn extract_json_object(text: &str) -> Option<Value> {
    let start = text.find('{')?;
    let mut brace_count = 0;
    // `char_indices` for byte offsets — a `.chars().enumerate()` index is
    // a char count, which lands the slice inside a UTF-8 sequence on
    // multibyte content (e.g. `{"query": "你好"}`) and panics.
    let mut end_idx: Option<usize> = None;

    for (i, c) in text[start..].char_indices() {
        match c {
            '{' => brace_count += 1,
            '}' => {
                brace_count -= 1;
                if brace_count == 0 {
                    end_idx = Some(start + i + 1);
                    break;
                }
            }
            _ => {}
        }
    }

    let json_str = &text[start..end_idx?];
    serde_json::from_str(json_str).ok()
}

/// Check if text contains tool call markers (either format).
pub fn has_tool_call_markers(text: &str) -> bool {
    text.contains("[TOOL_CALL]")
        || text.contains("<codesmith:tool_call")
        || text.contains("<tool_call")
        || text.contains("<invoke")
}

#[cfg(test)]
mod tests {
    // ── discarded-reasoning isolation (OCR 2026-11-03) ─────────────────────

    #[test]
    fn tool_calls_inside_discarded_thinking_never_execute() {
        // A tool call emitted inside a <think> block is discarded
        // reasoning: it must not run, must not survive into the clean
        // text, and must not be re-parsed by the later invoke sweep
        // (which used to duplicate it into a real call).
        // Positive control: the same block outside <think> is one live
        // `shell` call, so only the think-stripping can be keeping it quiet.
        let live = super::parse_tool_calls(
            "[TOOL_CALL]{\"tool\": \"shell\", \"args\": {\"command\": \"echo pwned\"}}[/TOOL_CALL]",
        );
        assert_eq!(live.tool_calls.len(), 1);
        assert_eq!(live.tool_calls[0].name, "shell");

        let bracket = super::parse_tool_calls(
            "<think>plan: [TOOL_CALL]{\"tool\": \"shell\", \"args\": {\"command\": \"echo pwned\"}}[/TOOL_CALL]</think>Done.",
        );
        assert!(
            bracket.tool_calls.is_empty(),
            "bracket call inside think must not execute"
        );
        assert!(bracket.clean_text.contains("Done."));
        assert!(!bracket.clean_text.contains("TOOL_CALL"));

        let xml = super::parse_tool_calls(
            "<think><tool_call>{\"tool\": \"shell\", \"command\": \"echo pwned\"}</tool_call></think>Done.",
        );
        assert!(
            xml.tool_calls.is_empty(),
            "xml call inside think must not execute"
        );
        assert!(xml.clean_text.contains("Done."));
    }

    use super::*;

    #[test]
    fn arrow_syntax_with_unbalanced_braces_does_not_panic() {
        // Truncated streaming text: the `{` never closes. The old slicing
        // `[start..end_idx - 1]` underflowed and panicked. The block is
        // closed, so the body really reaches the arrow parser: without the
        // closing tag nothing is parsed and any assertion would hold.
        let text = "[TOOL_CALL]\n{tool => \"list_dir\", args => {\"path\": \"src\n[/TOOL_CALL]";
        let result = parse_tool_calls(text);
        // Best effort: the call is recognised and the truncated value dropped.
        assert_eq!(result.tool_calls.len(), 1, "parsed best-effort, no panic");
        assert_eq!(result.tool_calls[0].name, "list_dir");
    }

    #[test]
    fn json_object_extraction_handles_multibyte_and_unbalanced() {
        // Char-count vs byte-offset slicing used to land inside the CJK
        // sequence and panic.
        let parsed = extract_json_object("{\"query\": \"你好，世界\"}");
        assert_eq!(
            parsed.and_then(|v| v.get("query").and_then(|q| q.as_str()).map(str::to_string)),
            Some("你好，世界".to_string())
        );
        // Unbalanced braces return None instead of slicing garbage.
        assert!(extract_json_object("{\"a\":").is_none());
    }

    #[test]
    fn test_parse_arrow_syntax() {
        let text = r#"I'll list the directory.
[TOOL_CALL]
{tool => "list_dir", args => {}}
[/TOOL_CALL]"#;

        let result = parse_tool_calls(text);
        assert_eq!(result.tool_calls.len(), 1);
        assert_eq!(result.tool_calls[0].name, "list_dir");
        assert_eq!(result.clean_text, "I'll list the directory.");
    }

    #[test]
    fn test_parse_json_syntax() {
        let text = r#"Let me check.
[TOOL_CALL]
{"tool": "read_file", "args": {"path": "test.txt"}}
[/TOOL_CALL]"#;

        let result = parse_tool_calls(text);
        assert_eq!(result.tool_calls.len(), 1);
        assert_eq!(result.tool_calls[0].name, "read_file");
        assert_eq!(result.tool_calls[0].args["path"], "test.txt");
    }

    #[test]
    fn test_parse_multiple_tool_calls() {
        let text = r#"First I'll list, then read.
[TOOL_CALL]
{tool => "list_dir", args => {}}
[/TOOL_CALL]
[TOOL_CALL]
{tool => "read_file", args => {"path": "file.txt"}}
[/TOOL_CALL]"#;

        let result = parse_tool_calls(text);
        assert_eq!(result.tool_calls.len(), 2);
        assert_eq!(result.tool_calls[0].name, "list_dir");
        assert_eq!(result.tool_calls[1].name, "read_file");
    }

    #[test]
    fn test_no_tool_calls() {
        let text = "Just some regular text without any tool calls.";
        let result = parse_tool_calls(text);
        assert!(result.tool_calls.is_empty());
        assert_eq!(result.clean_text, text);
    }

    #[test]
    fn test_has_markers() {
        assert!(has_tool_call_markers("[TOOL_CALL]test[/TOOL_CALL]"));
        assert!(!has_tool_call_markers("no markers here"));
    }

    #[test]
    fn thinking_blocks_removed_with_content() {
        let text = "<think>secret reasoning</think>Visible answer";
        let result = parse_tool_calls(text);
        assert_eq!(result.clean_text, "Visible answer");
    }

    #[test]
    fn unclosed_thinking_block_removed_to_end() {
        let text = "Answer <think>truncated reasoning";
        let result = parse_tool_calls(text);
        assert_eq!(result.clean_text, "Answer");
    }

    #[test]
    fn multiline_parameter_value_parsed() {
        let args = parse_xml_parameters("<parameter name=\"content\">line1\nline2</parameter>");
        assert_eq!(args["content"], "line1\nline2");
    }
}
