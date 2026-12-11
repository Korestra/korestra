// SPDX-License-Identifier: Apache-2.0
//! What an `mcpServers` entry is and how it is reached.

use std::collections::BTreeSet;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use korestra_mcp_client::{McpEndpoint, ServerSpec, StdioSpec};

/// How long one tool call may take.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(240);

/// Which non-read-only tools of an MCP server may run without asking each time.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlwaysAllow {
    /// Always allow every operation from this MCP server.
    #[serde(default)]
    pub all: bool,
    /// Specific tool names (as the server names them) always allowed to run.
    #[serde(default)]
    pub tools: BTreeSet<String>,
}

impl AlwaysAllow {
    /// Whether `tool` (as named by the MCP server) is always allowed.
    pub fn allows(&self, tool: &str) -> bool {
        self.all || self.tools.contains(tool)
    }

    pub fn is_empty(&self) -> bool {
        !self.all && self.tools.is_empty()
    }

    /// Normalize tool names (trim whitespace, drop empty entries; `*` sets `all`).
    pub fn normalized(mut self) -> Result<Self, String> {
        let mut clean = BTreeSet::new();
        for raw in self.tools {
            let t = raw.trim();
            if t.is_empty() {
                return Err("tool names in \"alwaysAllow\" must not be empty".into());
            }
            if t == "*" {
                self.all = true;
            } else {
                clean.insert(t.to_string());
            }
        }
        if self.all {
            clean.clear();
        }
        Ok(Self {
            all: self.all,
            tools: clean,
        })
    }
}

/// Parse `"alwaysAllow"` from an `mcpServers` entry:
/// - absent / `null` / `false` / `[]` → ask for non-read-only tools (default)
/// - `true` or `["*"]` → always allow all operations from this server
/// - `["tool_a", "tool_b"]` → always allow those specific tools
pub fn always_allow_of(name: &str, entry: &Value) -> Result<AlwaysAllow, String> {
    let Some(o) = entry.as_object() else {
        return Err(format!("{name}: a server is an object"));
    };
    match o.get("alwaysAllow") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(AlwaysAllow::default()),
        Some(Value::Bool(true)) => Ok(AlwaysAllow {
            all: true,
            tools: BTreeSet::new(),
        }),
        Some(Value::Array(items)) => {
            let mut all = false;
            let mut tools = BTreeSet::new();
            for item in items {
                let Some(s) = item.as_str() else {
                    return Err(format!(
                        "{name}: \"alwaysAllow\" is true, false, or a list of tool names"
                    ));
                };
                let t = s.trim();
                if t.is_empty() {
                    return Err(format!(
                        "{name}: \"alwaysAllow\" tool names must not be empty"
                    ));
                }
                if t == "*" {
                    all = true;
                } else {
                    tools.insert(t.to_string());
                }
            }
            if all {
                tools.clear();
            }
            Ok(AlwaysAllow { all, tools })
        }
        Some(_) => Err(format!(
            "{name}: \"alwaysAllow\" is true, false, or a list of tool names"
        )),
    }
}

/// Write `allow` into an `mcpServers` entry's `"alwaysAllow"` field (removing it
/// when empty so default configs stay clean).
pub fn set_always_allow(entry: &mut Value, allow: &AlwaysAllow) {
    let Some(o) = entry.as_object_mut() else {
        return;
    };
    if allow.all {
        o.insert("alwaysAllow".into(), Value::Bool(true));
    } else if allow.tools.is_empty() {
        o.remove("alwaysAllow");
    } else {
        let list: Vec<&str> = allow.tools.iter().map(String::as_str).collect();
        o.insert("alwaysAllow".into(), json!(list));
    }
}

/// The connection-relevant fields of an entry (everything except `"alwaysAllow"`),
/// used to decide whether a running connection must be restarted.
pub fn connection_entry(entry: &Value) -> Value {
    let mut out = entry.clone();
    if let Some(o) = out.as_object_mut() {
        o.remove("alwaysAllow");
    }
    out
}

/// Whether the connection-relevant fields of `new` differ from `old`.
pub fn connection_changed(old: Option<&Value>, new: &Value) -> bool {
    match old {
        None => true,
        Some(prev) => connection_entry(prev) != connection_entry(new),
    }
}

/// `stdio` | `http` | `sse`, or why the entry is not a server.
pub fn kind_of(name: &str, entry: &Value) -> Result<&'static str, String> {
    let Some(o) = entry.as_object() else {
        return Err(format!("{name}: a server is an object"));
    };
    let strings = |key: &str| -> Result<(), String> {
        match o.get(key) {
            None | Some(Value::Null) => Ok(()),
            Some(Value::Object(m)) if m.values().all(|v| v.is_string()) => Ok(()),
            Some(_) => Err(format!("{name}: \"{key}\" is an object of text values")),
        }
    };
    if let Some(Value::Bool(_)) | None = o.get("disabled") {
    } else {
        return Err(format!("{name}: \"disabled\" is true or false"));
    }
    always_allow_of(name, entry)?;
    match (o.get("command"), o.get("url")) {
        (Some(Value::String(c)), None) if !c.trim().is_empty() => {
            match o.get("args") {
                None | Some(Value::Null) => {}
                Some(Value::Array(a)) if a.iter().all(|v| v.is_string()) => {}
                Some(_) => return Err(format!("{name}: \"args\" is a list of text")),
            }
            strings("env")?;
            match o.get("cwd") {
                None | Some(Value::Null) | Some(Value::String(_)) => {}
                Some(_) => return Err(format!("{name}: \"cwd\" is a folder path")),
            }
            Ok("stdio")
        }
        (None, Some(Value::String(u))) => {
            let parsed = reqwest::Url::parse(u.trim())
                .map_err(|_| format!("{name}: \"url\" is not a URL"))?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(format!("{name}: \"url\" must be http or https"));
            }
            strings("headers")?;
            match o.get("type").and_then(|t| t.as_str()) {
                None | Some("http" | "streamable-http" | "streamableHttp") => Ok("http"),
                Some("sse") => Ok("sse"),
                Some(other) => Err(format!(
                    "{name}: \"type\" {other:?} is not known (http, streamable-http or sse)"
                )),
            }
        }
        (Some(_), Some(_)) => Err(format!(
            "{name}: give either \"command\" (a local program) or \"url\" (a remote server), not both"
        )),
        _ => Err(format!(
            "{name}: give \"command\" (a local program) or \"url\" (a remote server)"
        )),
    }
}

/// How to reach a server, from its entry.
pub fn spec_of(entry: &Value) -> Result<ServerSpec, String> {
    spec_of_with_dns(entry, None)
}

/// How to reach a server, from its entry, with an optional DNS resolver applied
/// to remote HTTP/SSE endpoints (for request-time SSRF protection).
pub fn spec_of_with_dns(
    entry: &Value,
    dns_resolver: Option<std::sync::Arc<dyn reqwest::dns::Resolve>>,
) -> Result<ServerSpec, String> {
    let texts = |key: &str| -> Vec<(String, String)> {
        entry[key]
            .as_object()
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                    .collect()
            })
            .unwrap_or_default()
    };
    match kind_of("server", entry)? {
        "stdio" => Ok(ServerSpec::Stdio(StdioSpec {
            command: entry["command"].as_str().unwrap_or("").trim().to_string(),
            args: entry["args"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default(),
            env: texts("env"),
            cwd: entry["cwd"]
                .as_str()
                .filter(|c| !c.trim().is_empty())
                .map(std::path::PathBuf::from),
            timeout: CALL_TIMEOUT,
            before_exec: None,
        })),
        kind => {
            let mut endpoint = McpEndpoint::new(entry["url"].as_str().unwrap_or("").trim())
                .timeout(CALL_TIMEOUT)
                .allow_any_tool();
            if let Some(resolver) = dns_resolver {
                endpoint = endpoint.with_dns_resolver(resolver);
            }
            for (k, v) in texts("headers") {
                endpoint = endpoint.header(&k, &v);
            }
            Ok(if kind == "sse" {
                ServerSpec::Sse(endpoint)
            } else {
                ServerSpec::Http(endpoint)
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn always_allow_parsing_validation_and_connection_diff() {
        let base = json!({"command": "npx", "args": ["-y", "srv"]});
        assert!(always_allow_of("s", &base).unwrap().is_empty());

        let specific = json!({"command": "npx", "alwaysAllow": ["add_note", "create_issue"]});
        let parsed = always_allow_of("s", &specific).unwrap();
        assert!(!parsed.all);
        assert!(parsed.allows("add_note"));
        assert!(parsed.allows("create_issue"));
        assert!(!parsed.allows("delete_all"));

        let all_bool = json!({"command": "npx", "alwaysAllow": true});
        assert!(always_allow_of("s", &all_bool).unwrap().all);
        assert!(always_allow_of("s", &all_bool).unwrap().allows("anything"));

        let all_star = json!({"command": "npx", "alwaysAllow": ["*"]});
        assert!(always_allow_of("s", &all_star).unwrap().all);

        for bad in [
            json!({"command": "npx", "alwaysAllow": "add_note"}),
            json!({"command": "npx", "alwaysAllow": [123]}),
            json!({"command": "npx", "alwaysAllow": [""]}),
            json!({"command": "npx", "alwaysAllow": {"a": true}}),
        ] {
            assert!(kind_of("s", &bad).is_err(), "{bad}");
        }

        // Changing only alwaysAllow does not count as a connection change.
        let mut edited = base.clone();
        set_always_allow(&mut edited, &parsed);
        assert!(!connection_changed(Some(&base), &edited));
        assert_eq!(edited["alwaysAllow"], json!(["add_note", "create_issue"]));

        set_always_allow(
            &mut edited,
            &AlwaysAllow {
                all: true,
                tools: BTreeSet::new(),
            },
        );
        assert_eq!(edited["alwaysAllow"], json!(true));
        assert!(!connection_changed(Some(&base), &edited));

        set_always_allow(&mut edited, &AlwaysAllow::default());
        assert!(edited.get("alwaysAllow").is_none());
    }
}
