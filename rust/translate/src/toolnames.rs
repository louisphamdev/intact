//! Tool names, and who runs the tool.
//!
//! A tool name is not an identifier an API checks. A caller declares its tools, the model answers with a name,
//! and the caller runs the call or refuses it ("No such tool available: read"). The model reaches for the
//! vocabulary it was trained on: a Codex model answers `shell` and `read_file` whatever the caller declared.
//!
//! So a name is translated on the way to the provider and translated back on the way out. The map is built on the
//! way in: the name the model answers with is a name intact sent, so the answer is a lookup and not a guess.
//!
//! Two boundaries hold whatever the name looks like.
//!
//! Who runs the tool decides whether a name may move at all. A client tool runs in the caller's application; a
//! provider tool runs on the provider's servers. Renaming one into the other changes who does the work, silently.
//!
//! Two plausible targets mean no change. Claude Code on macOS ships without Glob and Grep, and a Windows session
//! declares both Bash and PowerShell. When a name could be either it stands, and the caller reports the mismatch
//! itself: a refused call is visible, a wrongly rewritten one runs.
//!
//! A renamed tool keeps the caller's schema. opencode spells a file argument filePath and Claude Code spells it
//! file_path, so translating argument keys would need a table per pair of agents. Renaming only the name needs no
//! table: the model reads the caller's own keys, and the call it gets back validates.
//!
//! The capability names below are what each tool documents. The sources are in docs/tool-vocabulary.md.

use std::collections::{BTreeMap, HashMap};

use intact_core::{gojson, util};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Cap {
    Shell,
    Read,
    Write,
    Edit,
    Patch,
    Search,
    Glob,
    List,
    Plan,
    Web,
    WebFind,
    Monitor,
    Lsp,
    Skill,
    Agent,
    Ask,
}

/// Every tool name intact knows, in lower case, and what it is for: Claude Code (code.claude.com/docs/en/tools.md),
/// Codex CLI (openai/codex codex-rs), Gemini CLI (docs/reference/tools.md) and OpenCode (packages/opencode/src/tool).
fn name_cap(name: &str) -> Option<Cap> {
    Some(match name {
        "bash" | "powershell" | "shell" | "cmd" | "run_terminal_cmd" | "run_shell_command" => Cap::Shell,
        "read" | "notebookread" | "taskoutput" | "readmcpresourcetool" | "read_file" | "read_many_files" | "get_internal_docs" => Cap::Read,
        "write" | "write_file" => Cap::Write,
        "edit" | "multiedit" | "notebookedit" | "replace" => Cap::Edit,
        "apply_patch" => Cap::Patch,
        "grep" | "rg" | "grep_search" | "search_file_content" => Cap::Search,
        "glob" | "glob_file_search" => Cap::Glob,
        "tasklist" | "toolsearch" | "listmcpresourcestool" | "list_dir" | "list_directory" => Cap::List,
        "todowrite" | "taskcreate" | "taskget" | "taskupdate" | "taskstop" | "update_plan" | "todo_write" | "write_todos" => Cap::Plan,
        "webfetch" => Cap::Web,
        "websearch" | "google_web_search" => Cap::WebFind,
        "monitor" => Cap::Monitor,
        "lsp" => Cap::Lsp,
        "skill" | "activate_skill" => Cap::Skill,
        "agent" => Cap::Agent,
        "askuserquestion" | "ask_user" => Cap::Ask,
        _ => return None,
    })
}

/// Covers a name no tool documents. Only a token one vocabulary uses for one thing is listed, so a name built from
/// these words reads as one capability rather than as a guess. A name with no such token is never rewritten.
fn token_cap(token: &str) -> Option<Cap> {
    Some(match token {
        "shell" | "bash" | "sh" | "zsh" | "cmd" | "command" | "commands" | "terminal" | "console" => Cap::Shell,
        "exec" | "execute" | "run" | "spawn" | "process" => Cap::Shell,
        "monitor" => Cap::Monitor,
        "read" | "cat" | "view" | "open" => Cap::Read,
        "write" | "create" | "dump" | "save" => Cap::Write,
        "edit" | "replace" | "modify" | "multiedit" => Cap::Edit,
        "patch" | "applypatch" => Cap::Patch,
        "grep" | "rg" | "ripgrep" | "ugrep" => Cap::Search,
        "glob" | "filesearch" => Cap::Glob,
        "list" | "ls" | "dir" | "directory" => Cap::List,
        "plan" | "todo" | "todos" => Cap::Plan,
        "fetch" | "url" | "http" | "download" => Cap::Web,
        "lsp" => Cap::Lsp,
        "skill" => Cap::Skill,
        "agent" | "subagent" => Cap::Agent,
        "question" | "ask" => Cap::Ask,
        _ => return None,
    })
}

/// The name that the provider's own agent uses for a capability. `None` when it has none: a caller's Write stays
/// Write at Codex rather than becoming a patch.
///
/// Edit has no Codex entry on purpose. A caller's Edit speaks old_string/new_string and apply_patch speaks a diff
/// envelope. Renaming would not translate a tool but a payload, and a valid old_string needs the file.
fn provider_name(provider: &str, cap: Cap) -> Option<&'static str> {
    Some(match (provider, cap) {
        ("codex", Cap::Shell) => "shell",
        ("codex", Cap::Read) => "read_file",
        ("codex", Cap::List) => "list_dir",
        ("codex", Cap::Glob) => "glob_file_search",
        ("codex", Cap::Search) => "rg",
        ("codex", Cap::Plan) => "update_plan",
        ("codex", Cap::Patch) => "apply_patch",
        ("antigravity" | "gemini" | "google", _) => match cap {
            Cap::Shell => "run_shell_command",
            Cap::Read => "read_file",
            Cap::Write => "write_file",
            Cap::Edit => "replace",
            Cap::Search => "grep_search",
            Cap::Glob => "glob",
            Cap::List => "list_directory",
            Cap::Plan => "write_todos",
            Cap::Web => "web_fetch",
            Cap::WebFind => "google_web_search",
            Cap::Ask => "ask_user",
            _ => return None,
        },
        _ => return None,
    })
}

/// What a name is for: the documented one when a tool documents this exact name, else what its tokens say.
fn caps_of(name: &str) -> Vec<Cap> {
    if let Some(cap) = name_cap(&name.to_lowercase()) {
        return vec![cap];
    }
    let mut caps = Vec::new();
    for cap in tokens(name).iter().filter_map(|t| token_cap(&t.to_lowercase())) {
        if !caps.contains(&cap) {
            caps.push(cap);
        }
    }
    caps
}

/// Splits a name the way the model that wrote it saw it: TodoWrite is two words, str_replace_editor is three.
fn tokens(name: &str) -> Vec<String> {
    let mut all = vec![String::new()];
    let mut before = None;
    for c in name.chars() {
        let starts_a_word = c.is_ascii_uppercase() && before.is_some_and(|b: char| !b.is_ascii_uppercase() && !b.is_ascii_digit());
        let separator = matches!(c, '_' | '-' | '.' | ' ');
        if starts_a_word || separator {
            all.push(String::new());
        }
        if !separator {
            all.last_mut().expect("the list starts with one").push(c);
        }
        before = Some(c);
    }
    all
}

/// mcp__github__create_issue is a tool of the github server. Such a name never leaves its namespace, in either
/// direction: renamed to a local Write, the call writes a file instead of opening an issue, and it succeeds.
fn has_namespace(name: &str) -> bool {
    name.split("__").count() > 2
}

/// Translates the tool names of one request in both directions. The default changes nothing.
#[derive(Clone, Debug, Default)]
pub struct ToolNames {
    /// The caller's name to the provider's. `None` for a request whose provider takes the names as they are.
    to_provider: Option<HashMap<String, String>>,
    to_client: HashMap<String, String>,
    /// The caller's names and what they are for, for a model that ignores the list it was given.
    caps: HashMap<String, Cap>,
    /// How many of the caller's tools a name may be chosen for. One tool has no second answer to pick between.
    declared: usize,
}

impl ToolNames {
    /// The translation for one request. `client_tools` are the names of the function tools the caller declared, and
    /// `provider` is where the request goes.
    ///
    /// The tools are counted for every provider: a Zen or Qwen model answers `shell` whichever OpenAI-compatible
    /// endpoint serves it, and `to_client` matches that. A provider without a vocabulary only gets no other names.
    pub fn new(client_tools: &[String], provider: &str) -> Self {
        let mut names = Self::default();
        let mut to_provider = HashMap::new();
        let mut by_cap: HashMap<Cap, Vec<&String>> = HashMap::new();
        for name in client_tools {
            if name.is_empty() || has_namespace(name) {
                continue;
            }
            if let Some(&cap) = caps_of(name).first() {
                names.declared += 1;
                names.caps.insert(name.clone(), cap);
                by_cap.entry(cap).or_default().push(name);
            }
        }
        for name in client_tools.iter().filter(|n| n.len() > MAX_TOOL_NAME) {
            let short = short_tool_name(name);
            names.to_client.insert(short.clone(), name.clone());
            to_provider.insert(name.clone(), short);
        }
        for (cap, all) in by_cap {
            // Which one of several tools the model meant is not knowable, and picking one runs the wrong tool.
            let ([name], Some(target)) = (all.as_slice(), provider_name(provider, cap)) else { continue };
            if target != *name {
                to_provider.insert((*name).clone(), target.into());
                names.to_client.insert(target.into(), (*name).clone());
            }
        }
        names.to_provider = Some(to_provider);
        names
    }

    /// Only the way back, for a request whose names were changed in another way.
    pub(crate) fn back(to_client: HashMap<String, String>) -> Self {
        Self { to_client, ..Self::default() }
    }

    /// The name to declare upstream.
    pub fn to_provider(&self, name: &str) -> String {
        match &self.to_provider {
            None => name.into(),
            // A long name that no declared tool carries (a trimmed tool, still in the transcript) is refused all the same.
            Some(names) => names.get(name).cloned().unwrap_or_else(|| short_tool_name(name)),
        }
    }

    /// The caller's own name for a call the model made.
    ///
    /// A name intact sent maps straight back. Another one is matched on capability, and only when exactly one
    /// declared tool fits: a caller with both Bash and PowerShell cannot run the one it did not get.
    pub fn to_client(&self, name: &str) -> String {
        if let Some(own) = self.to_client.get(name) {
            return own.clone();
        }
        if name.is_empty() || self.declared < 2 || has_namespace(name) {
            return name.into();
        }
        let mut hit = None;
        for cap in caps_of(name) {
            let mut fitting = self.caps.iter().filter(|(_, c)| **c == cap).map(|(own, _)| own);
            // A name that asks for two things does not fit a tool that does one.
            match (fitting.next(), fitting.next()) {
                (Some(only), None) if hit.is_none_or(|h| h == only) => hit = Some(only),
                _ => return name.into(),
            }
        }
        hit.map_or(name, String::as_str).into()
    }
}

/// The longest tool name a chat upstream takes ("function tool names must be 1-64 letters, digits, underscores or
/// hyphens").
pub const MAX_TOOL_NAME: usize = 64;

/// Fits a longer name under the limit. The hash keeps two names with one prefix apart, and the same name always gets
/// the same short name, so a turn of the transcript still matches its tool.
pub fn short_tool_name(name: &str) -> String {
    if name.len() <= MAX_TOOL_NAME {
        return name.into();
    }
    format!("{}_{}", util::head(name, 55), util::hex(&util::sha256(name.as_bytes())[..4]))
}

/// Collects the strings at the end of a path, where `[]` stands for each item of a list. `None` for a body with another
/// type on the way, which the upstream has to judge.
fn strings_at<'a>(value: &'a Value, path: &[&str], found: &mut Vec<&'a str>) -> Option<()> {
    match (path, value) {
        (_, Value::Null) => {}
        ([], Value::String(text)) => found.push(text),
        (["[]", rest @ ..], Value::Array(all)) => return all.iter().try_for_each(|item| strings_at(item, rest, found)),
        ([key, rest @ ..], Value::Object(_)) if *key != "[]" => return strings_at(&value[key], rest, found),
        _ => return None,
    }
    Some(())
}

/// Shortens, in a Chat Completions request that passes through, every tool name a chat upstream would refuse for its
/// length. It returns the new body and the map from the short name to the caller's, or `None` when nothing changes.
/// Every other byte stays as the caller sent it.
pub fn shorten_chat_tool_names(body: &[u8]) -> Option<(Vec<u8>, BTreeMap<String, String>)> {
    let chat = gojson::parse_exact(body).ok()?;
    let mut names = Vec::new();
    strings_at(&chat, &["tools", "[]", "function", "name"], &mut names)?;
    strings_at(&chat, &["messages", "[]", "tool_calls", "[]", "function", "name"], &mut names)?;
    let long = names.into_iter().filter(|name| name.len() > MAX_TOOL_NAME);
    let back: BTreeMap<_, _> = long.map(|name| (short_tool_name(name), name.to_owned())).collect();
    if back.is_empty() {
        return None;
    }
    let mut body = body.to_vec();
    for (short, long) in &back {
        body = replace_all(&body, &gojson::marshal(long), &gojson::marshal(short));
    }
    Some((body, back))
}

fn replace_all(data: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut rest = data;
    while let Some(at) = rest.windows(from.len()).position(|w| w == from) {
        out.extend_from_slice(&rest[..at]);
        out.extend_from_slice(to);
        rest = &rest[at + from.len()..];
    }
    out.extend_from_slice(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(tools: &[&str], provider: &str) -> ToolNames {
        ToolNames::new(&tools.iter().map(ToString::to_string).collect::<Vec<_>>(), provider)
    }

    #[test]
    fn a_name_goes_out_as_the_providers_and_comes_back_as_the_callers() {
        let long = "mcp__a_server_with_a_long_name__a_tool_with_a_name_that_is_far_too_long";
        let short = short_tool_name(long);
        assert_eq!((short.len(), &short[..55]), (64, &long[..55]));
        for (tools, provider, own, sent) in [
            (&["Read", "Bash", "Edit"][..], "codex", "Bash", "shell"),
            (&["Read", "Bash", "Edit"], "codex", "Edit", "Edit"),
            (&["Read", "Write", "Edit"], "antigravity", "Edit", "replace"),
            (&["Bash", "PowerShell", "Read"], "codex", "Bash", "Bash"),
            (&["Bash", "PowerShell", "Read"], "codex", "Read", "read_file"),
            (&["Write", "Read", "mcp__github__create_issue"], "codex", "mcp__github__create_issue", "mcp__github__create_issue"),
            (&["Read", "Bash"], "groq", "Bash", "Bash"),
            (&[long], "groq", long, &short),
        ] {
            let names = names(tools, provider);
            assert_eq!(names.to_provider(own), sent, "{own} at {provider}");
            assert_eq!(names.to_client(sent), own, "{sent} from {provider}");
        }
    }

    #[test]
    fn a_name_the_model_invented_is_matched_only_when_one_tool_fits() {
        for (tools, invented, want) in [
            (&["Read", "Bash"][..], "shell", "Bash"),
            (&["Read", "Bash"], "run_shell", "Bash"),
            (&["Read", "Bash"], "deploy", "deploy"),
            (&["Read", "Bash"], "read_and_run", "read_and_run"),
            (&["Bash"], "shell", "shell"),
            (&["Bash", "PowerShell"], "shell", "shell"),
        ] {
            assert_eq!(names(tools, "bifrost").to_client(invented), want, "{invented} with {tools:?}");
        }
        assert_eq!(ToolNames::default().to_client("shell"), "shell");
    }
}
