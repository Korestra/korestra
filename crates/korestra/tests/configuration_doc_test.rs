// SPDX-License-Identifier: Apache-2.0
//! `docs/configuration.md` is the settings catalog as people read it. It is
//! generated: when a setting changes, `cargo test -p korestra --test
//! configuration_doc_test -- --ignored` writes the file again, and this test
//! fails until it is.

use std::path::PathBuf;

use korestra::api::settings::{screen_help, Kind, Scope, SettingDef, CATALOG};

fn doc_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/configuration.md")
}

fn cell(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('|', "\\|")
}

fn kind(def: &SettingDef) -> String {
    let what = match def.kind {
        Kind::Text => "text".to_string(),
        Kind::Url => "web address".to_string(),
        Kind::Number { min, max } => format!("number, {min}–{max}"),
        Kind::Choice(values) => values
            .iter()
            .map(|v| format!("`{v}`"))
            .collect::<Vec<_>>()
            .join(", "),
        Kind::Switch => "`on`, `off`".to_string(),
    };
    if def.secret {
        format!("{what}; secret")
    } else {
        what
    }
}

fn help(def: &SettingDef) -> String {
    let alone = screen_help(def, false);
    let team = screen_help(def, true);
    if alone == team {
        cell(alone)
    } else {
        format!(
            "Without sign-in: {} With sign-in: {}",
            cell(alone),
            cell(team)
        )
    }
}

fn render() -> String {
    let mut out = String::from(
        "# Configuration\n\n\
         <!-- Generated from the settings catalog by `cargo test -p korestra --test \
         configuration_doc_test -- --ignored`. Do not edit by hand. -->\n\n\
         Every project-level setting Korestra supports. These keys are **stored in PostgreSQL** \
         (sealed where they are secret) and configured in the web UI or via `korestra project settings` \
         / `korestra connector set`: connector logins on the **Connectors** page (or, where people \
         sign in, **Project settings → Connectors**), the rest on the project's **Settings** page, \
         and where people sign in the organization's model on **Organization → Model**.\n\n\
         **Not read from the environment:** Setting these keys in `.env` or your shell has no \
         effect. Server-level environment variables (database URL, port, bind address, master keys, \
         and reader commands) are documented in [Environment Variables](/environment-variables) and \
         section 1 of [`.env.example`](https://github.com/Korestra/korestra/blob/main/.env.example) \
         (or [`deploy/.env.example`](https://github.com/Korestra/korestra/blob/main/deploy/.env.example) \
         for Docker Compose).\n",
    );
    let mut groups: Vec<&str> = Vec::new();
    for def in CATALOG {
        if def.scope != Scope::Platform && !groups.contains(&def.group) {
            groups.push(def.group);
        }
    }
    for group in groups {
        out.push_str(&format!(
            "\n## {group}\n\n| Setting | Name on the screen | Value | What it does |\n|---|---|---|---|\n"
        ));
        for def in CATALOG
            .iter()
            .filter(|d| d.group == group && d.scope != Scope::Platform)
        {
            out.push_str(&format!(
                "| `{}` | {} | {} | {} |\n",
                def.name,
                cell(def.label),
                kind(def),
                help(def)
            ));
        }
    }
    let machine: Vec<String> = CATALOG
        .iter()
        .filter(|d| d.scope == Scope::Platform)
        .map(|d| format!("`{}`", d.name))
        .collect();
    if !machine.is_empty() {
        out.push_str(&format!(
            "\n## The machine's own\n\nRead from the environment only, never set on a page \
             (see [Environment Variables](/environment-variables) and \
             [`.env.example`](https://github.com/Korestra/korestra/blob/main/.env.example)): {}.\n",
            machine.join(", ")
        ));
    }
    out
}

#[test]
fn the_configuration_document_is_the_catalog() {
    let written = std::fs::read_to_string(doc_path()).unwrap_or_default();
    assert!(
        written == render(),
        "docs/configuration.md is not the settings catalog: run `cargo test -p korestra \
         --test configuration_doc_test -- --ignored` and commit the file"
    );
}

#[test]
#[ignore = "writes docs/configuration.md"]
fn write_the_configuration_document() {
    std::fs::write(doc_path(), render()).unwrap();
}
