use intact_core::gojson;
use serde_json::{Map, Value, json};

use super::json::list;
use crate::{first_object, websearch};

/// Gives an Anthropic-defined client tool the schema Anthropic keeps on its side. A request declares bash, the
/// text editor or the memory tool by type and name alone ({"type":"bash_20250124","name":"bash"}) because Claude
/// was trained on their input; any other model needs the schema to call them. The client still runs them. It
/// returns the body with the schemas added (`None` when it added none), and the tools that are still without one:
/// a provider that is not Anthropic cannot take those, so the request goes without them.
pub fn fill_client_tools(body: &[u8]) -> (Option<Vec<u8>>, Vec<String>) {
    let Ok(mut m) = first_object(body) else { return (None, Vec::new()) };
    let mut dropped = Vec::new();
    let mut changed = false;
    if let Some(Value::Array(tools)) = m.get_mut("tools") {
        for tool in tools {
            let Value::Object(definition) = tool else { continue };
            if definition.get("input_schema").is_some_and(|s| !s.is_null()) {
                continue;
            }
            let kind = definition.get("type").and_then(Value::as_str).unwrap_or("").to_owned();
            if let Some((description, schema)) = fixed_schema(&kind) {
                definition.insert("input_schema".to_owned(), schema);
                if definition.get("description").and_then(Value::as_str).unwrap_or("").is_empty() {
                    definition.insert("description".to_owned(), description.into());
                }
                changed = true;
                continue;
            }
            if intact_runs(tool, &kind) {
                continue;
            }
            let name = tool["name"].as_str().unwrap_or("");
            dropped.push(if kind.is_empty() { name.to_owned() } else { format!("{kind} ({name})") });
        }
    }
    (changed.then(|| gojson::marshal(&m)), dropped)
}

/// Whether intact answers for the tool itself.
fn intact_runs(tool: &Value, kind: &str) -> bool {
    websearch::is_hosted_tool(tool) || kind.starts_with("web_fetch") || kind.starts_with("tool_search_tool_") || kind == "mcp_toolset"
}

pub(super) fn schema(properties: Value, required: &[&str]) -> Value {
    let mut s = Map::from_iter([("type".to_owned(), json!("object")), ("properties".to_owned(), properties)]);
    if !required.is_empty() {
        s.insert("required".to_owned(), required.into());
    }
    Value::Object(s)
}

fn param(kind: &str, description: &str) -> Value {
    json!({"type": kind, "description": description})
}

/// The `command` of a tool that has several.
fn command(of: &[&str]) -> Value {
    json!({"type": "string", "enum": of, "description": "The command to run."})
}

/// The description and input schema of an Anthropic-defined client tool, by its type.
fn fixed_schema(kind: &str) -> Option<(&'static str, Value)> {
    if kind.starts_with("bash_") {
        let properties = json!({
            "command": param("string", "The bash command to run. Required unless restart is true."),
            "restart": param("boolean", "Set to true to restart the bash session."),
        });
        return Some(("Run commands in a persistent bash session. Set restart to true to restart the session.", schema(properties, &[])));
    }
    let view_range = |description: &str| json!({"type": "array", "items": {"type": "integer"}, "description": description});
    if kind.starts_with("text_editor_") {
        let mut commands = vec!["view", "create", "str_replace", "insert"];
        if list(&json!(["text_editor_20250124", "text_editor_20241022"])).iter().any(|old| old == kind) {
            commands.push("undo_edit");
        }
        let properties = json!({
            "command": command(&commands),
            "path": param("string", "Path of the file or directory."),
            "file_text": param("string", "Content of the file, for create."),
            "old_str": param("string", "Text to replace, for str_replace. It must match exactly once."),
            "new_str": param("string", "Replacement text, for str_replace."),
            "insert_line": param("integer", "Line after which to insert, for insert. 0 inserts at the start."),
            "insert_text": param("string", "Text to insert, for insert."),
            "view_range": view_range("Start and end line to view, 1-indexed. An end of -1 reads to the end of the file."),
        });
        let description = "View and edit text files. Commands: view (a file or a directory), create, str_replace, insert.";
        return Some((description, schema(properties, &["command", "path"])));
    }
    if kind.starts_with("memory_") {
        let properties = json!({
            "command": command(&["view", "create", "str_replace", "insert", "delete", "rename"]),
            "path": param("string", "Path under /memories."),
            "file_text": param("string", "Content of the file, for create."),
            "old_str": param("string", "Text to replace, for str_replace."),
            "new_str": param("string", "Replacement text, for str_replace."),
            "insert_line": param("integer", "Line after which to insert, for insert. 0 inserts at the start."),
            "insert_text": param("string", "Text to insert, for insert."),
            "old_path": param("string", "Current path, for rename."),
            "new_path": param("string", "New path, for rename."),
            "view_range": view_range("Start and end line to view, 1-indexed."),
        });
        let description = "Store and retrieve information across conversations in files under /memories. \
            Commands: view, create, str_replace, insert, delete, rename.";
        return Some((description, schema(properties, &["command"])));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_tools_get_their_schemas() {
        let body = br#"{"tools":[{"type":"bash_20250124","name":"bash"},{"type":"text_editor_20250124","name":"a"},
            {"type":"text_editor_20250728","name":"b"},{"type":"memory_20250818","name":"memory"},
            {"type":"web_search_20250305","name":"web_search"},{"type":"web_fetch_20250910","name":"web_fetch"},
            {"type":"tool_search_tool_regex_20251119","name":"s"},{"type":"computer_20250124","name":"computer"},
            {"name":"mine","input_schema":{"type":"object"}}]}"#;
        let (out, dropped) = fill_client_tools(body);
        let out: Value = serde_json::from_slice(&out.unwrap()).unwrap();
        let commands = |i: usize| list(&out["tools"][i]["input_schema"]["properties"]["command"]["enum"]).len();
        assert_eq!([commands(1), commands(2), commands(3)], [5, 4, 6]);
        assert!(out["tools"][0]["input_schema"].is_object() && out["tools"][4]["input_schema"].is_null());
        assert_eq!(dropped, ["computer_20250124 (computer)"]);
        assert_eq!(fill_client_tools(br#"{"tools":[{"name":"x","input_schema":{}}]}"#), (None, vec![]));
    }
}
