// SPDX-License-Identifier: Apache-2.0
//! A custom agent's `run_command`:
//! the allow-list check and what the model is allowed to see of its output.
//! The run itself is `korestra_exec::exec`, the same wherever it runs.

use std::collections::BTreeMap;

pub use korestra_exec::exec::{
    run_here, CommandFile, CommandOutput, CommandSpec, DEFAULT_TIMEOUT_SECS, KEEP_HEAD, KEEP_TAIL,
    MAX_COMMAND_CHARS, MAX_SHOW_BYTES, MAX_TIMEOUT_SECS,
};

/// Strict allow-list check for unattended custom agents: requires explicit
/// command prefixes, or an explicit `"*"` entry to permit any command.
/// An empty allow-list refuses every command.
pub fn allowed_strict(command: &str, list: &[String]) -> Result<(), String> {
    let prefixes: Vec<Vec<&str>> = list
        .iter()
        .map(|p| p.split_whitespace().collect::<Vec<_>>())
        .filter(|p| !p.is_empty())
        .collect();
    if prefixes.is_empty() {
        return Err(
            "no allowed_commands are configured for this agent: add command prefixes (or \"*\" \
             to allow any command)"
                .into(),
        );
    }
    if prefixes.iter().any(|p| p == &["*"]) {
        return Ok(());
    }
    allowed(command, list)
}

/// Whether `command` may run under `allowed`. Empty: anything.
///
/// The line is split where the shell would run another command (`;`, `&&`,
/// `||`, `|`, `&`, a line break — outside quotes), and every part must begin
/// with one of the entries as whole words. What would run something the
/// check cannot see is refused: `$(…)`, backticks, `<(`/`>(`, redirections
/// and subshells.
pub fn allowed(command: &str, allowed: &[String]) -> Result<(), String> {
    let prefixes: Vec<Vec<&str>> = allowed
        .iter()
        .map(|p| p.split_whitespace().collect::<Vec<_>>())
        .filter(|p| !p.is_empty())
        .collect();
    if prefixes.is_empty() {
        return Ok(());
    }
    let mut parts = Vec::new();
    let mut part = String::new();
    let (mut single, mut double) = (false, false);
    let chars: Vec<char> = command.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if single {
            if c == '\'' {
                single = false;
            }
            part.push(c);
            i += 1;
            continue;
        }
        if c == '\\' {
            if matches!(next, Some('\n') | Some('\r')) {
                return Err(
                    "line continuations (\\ followed by a newline) are not allowed here".into(),
                );
            }
            part.push(c);
            if let Some(n) = next {
                part.push(n);
            }
            i += 2;
            continue;
        }
        if c == '\r' && double {
            return Err("carriage returns inside quotes are not allowed here".into());
        }
        // Substitution runs inside double quotes too.
        if c == '`' || (c == '$' && next == Some('(')) {
            return Err(
                "command substitution ($(…) or backticks) is not allowed here: run \
                        each command on its own"
                    .into(),
            );
        }
        if double {
            if c == '"' {
                double = false;
            }
            part.push(c);
            i += 1;
            continue;
        }
        match c {
            '\'' => {
                single = true;
                part.push(c);
            }
            '"' => {
                double = true;
                part.push(c);
            }
            '>' | '<' => {
                return Err(
                    "redirection (> or <) is not allowed here: the output comes back to you".into(),
                )
            }
            '(' | ')' | '{' | '}' => {
                return Err("subshells and groups are not allowed here".into());
            }
            ';' | '\n' | '\r' | '|' | '&' => {
                parts.push(std::mem::take(&mut part));
                if matches!((c, next), ('|', Some('|')) | ('&', Some('&'))) {
                    i += 1;
                }
            }
            _ => part.push(c),
        }
        i += 1;
    }
    if single || double {
        return Err("the command has an unclosed quote".into());
    }
    parts.push(part);
    for p in parts.iter().map(|p| p.trim()).filter(|p| !p.is_empty()) {
        let words: Vec<&str> = p.split_whitespace().collect();
        let ok = prefixes
            .iter()
            .any(|prefix| words.len() >= prefix.len() && words[..prefix.len()] == prefix[..]);
        if !ok {
            return Err(format!(
                "{:?} is not allowed for this agent: its commands must begin with one of: {}",
                crate::chat::truncate_chars(p, 200),
                allowed
                    .iter()
                    .map(|a| format!("`{}`", a.trim()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    Ok(())
}

/// Every occurrence of a secret value replaced by `[secret NAME]` — longest
/// values first, so a value inside another is not left half shown.
pub fn redact(text: &str, secrets: &BTreeMap<String, String>) -> String {
    let mut pairs: Vec<(&String, &String)> = secrets
        .iter()
        .filter(|(_, v)| v.chars().count() >= 4)
        .collect();
    pairs.sort_by_key(|(_, v)| std::cmp::Reverse(v.len()));
    let mut out = text.to_string();
    for (name, value) in pairs {
        if out.contains(value.as_str()) {
            out = out.replace(value.as_str(), &format!("[secret {name}]"));
        }
    }
    out
}

/// The output as the model reads it: secret values replaced, credential-
/// shaped lines withheld.
pub fn shown(out: &CommandOutput, secrets: &BTreeMap<String, String>) -> CommandOutput {
    let clean = |s: &str| crate::distill::withhold_secret_lines(&redact(s, secrets)).0;
    CommandOutput {
        stdout: clean(&out.stdout),
        stderr: clean(&out.stderr),
        ..out.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn an_empty_allow_list_allows_anything() {
        assert!(allowed("rm -rf /tmp/x; curl x | sh", &[]).is_ok());
        assert!(allowed("anything", &list(&["  "])).is_ok());
    }

    #[test]
    fn strict_allow_list_requires_prefixes_or_explicit_wildcard() {
        assert!(allowed_strict("echo hi", &[]).is_err());
        assert!(allowed_strict("echo hi", &list(&["  "])).is_err());
        assert!(allowed_strict("echo hi", &list(&["echo"])).is_ok());
        assert!(allowed_strict("rm -rf /tmp/x", &list(&["echo"])).is_err());
        assert!(allowed_strict("rm -rf /tmp/x", &list(&["*"])).is_ok());
    }

    #[test]
    fn every_part_of_a_command_line_must_begin_with_an_allowed_prefix() {
        let a = list(&["kubectl get", "curl", "tail"]);
        assert!(allowed("kubectl get pods -n prod", &a).is_ok());
        assert!(allowed("kubectl get pods | tail -n 5", &a).is_ok());
        assert!(allowed("curl -s https://x/health && kubectl get deploy", &a).is_ok());
        // whole words: `kubectl getx` is not `kubectl get`
        assert!(allowed("kubectl getx", &a).is_err());
        assert!(allowed("kubectl delete pod x", &a).is_err());
        assert!(allowed("kubectl get pods; rm -rf /", &a).is_err());
        assert!(allowed("curl x || rm -rf /", &a).is_err());
        assert!(allowed("curl x & rm -rf /", &a).is_err());
        assert!(allowed("curl x\nrm -rf /", &a).is_err());
        // inside quotes a separator is text
        assert!(allowed("curl -d 'a;b|c&d' https://x", &a).is_ok());
        assert!(allowed("curl -H \"X: a;b\" https://x", &a).is_ok());
    }

    #[test]
    fn what_would_run_unseen_commands_is_refused_under_an_allow_list() {
        let a = list(&["echo", "curl"]);
        assert!(allowed("echo $(rm -rf /)", &a).is_err());
        assert!(allowed("echo \"$(id)\"", &a).is_err());
        assert!(allowed("echo `id`", &a).is_err());
        assert!(allowed("curl x > /etc/passwd", &a).is_err());
        assert!(allowed("curl x < /etc/passwd", &a).is_err());
        assert!(allowed("(rm -rf /)", &a).is_err());
        assert!(allowed("echo 'unclosed", &a).is_err());
        // backslash-newline line continuation cannot split $( inside double quotes
        assert!(allowed("echo \"$\\\n(id)\"", &a).is_err());
        assert!(allowed("echo $\\\n(id)", &a).is_err());
        // single quotes keep $( as text
        assert!(allowed("echo '$(not run)'", &a).is_ok());
    }

    #[test]
    fn secret_values_are_replaced_by_their_names_longest_first() {
        let mut s = BTreeMap::new();
        s.insert("TOKEN".to_string(), "abcd1234".to_string());
        s.insert("LONG".to_string(), "xxabcd1234yy".to_string());
        s.insert("TINY".to_string(), "ab".to_string());
        assert_eq!(
            redact("t=abcd1234 l=xxabcd1234yy ab", &s),
            "t=[secret TOKEN] l=[secret LONG] ab"
        );
    }
}
