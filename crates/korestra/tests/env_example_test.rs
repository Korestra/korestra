// SPDX-License-Identifier: Apache-2.0
//! `.env.example` lists every environment variable Korestra reads, each with a
//! description.
//!
//! The variables are found where the code reads them — `korestra_domain::environment::var("X")`,
//! `var("X")`, `env("X")`, `env_secret("X")`, `number("X")`, `off("X")` — so a
//! variable added to the code without a line in the example fails here.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// The machine's, not Korestra's.
const SYSTEM: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "TMPDIR",
    "SHELL",
    "DBUS_SESSION_BUS_ADDRESS",
    "XDG_CONFIG_HOME",
];

/// Read through a computed name (`LLM_PRICE` + `_INPUT_PER_MTOK`, …).
const COMPUTED: &[&str] = &[
    "LLM_PRICE_INPUT_PER_MTOK",
    "LLM_PRICE_OUTPUT_PER_MTOK",
    "LLM_PRICE_CACHE_READ_PER_MTOK",
    "LLM_PRICE_CACHE_WRITE_PER_MTOK",
    "LLM_CHAT_PRICE_INPUT_PER_MTOK",
    "LLM_CHAT_PRICE_OUTPUT_PER_MTOK",
    "LLM_CHAT_PRICE_CACHE_READ_PER_MTOK",
    "LLM_CHAT_PRICE_CACHE_WRITE_PER_MTOK",
];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            rust_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

fn variables_read(source: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for call in [
        "var(\"",
        "var_os(\"",
        "env(\"",
        "env_secret(\"",
        "number(\"",
        "off(\"",
    ] {
        let mut rest = source;
        while let Some(at) = rest.find(call) {
            // `fn var(` is a definition, `set_var(` and `Command::env(` are writes.
            let before = &rest[..at];
            let writes = before.ends_with("set_var")
                || before.ends_with("remove_var")
                || (call == "env(\"" && before.ends_with('.'));
            rest = &rest[at + call.len()..];
            let Some(end) = rest.find('"') else { break };
            let name = &rest[..end];
            let looks_like_one = !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
            if looks_like_one && !writes {
                found.insert(name.to_string());
            }
        }
    }
    found
}

#[test]
fn every_variable_the_code_reads_is_in_the_example_with_a_description() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for krate in std::fs::read_dir(&crates).unwrap().flatten() {
        rust_files(&krate.path().join("src"), &mut files);
    }
    // What the further layers read is listed with them, not here.
    files.retain(|f| !f.components().any(|c| c.as_os_str() == "further"));
    assert!(files.len() > 50, "the sources were found: {}", files.len());

    let mut read = BTreeSet::new();
    for f in &files {
        // Test modules inside source files read the environment too; the
        // product's reads come before them.
        let text = std::fs::read_to_string(f).unwrap();
        let product = text.split("#[cfg(test)]").next().unwrap_or("");
        read.extend(variables_read(product));
    }
    read.extend(COMPUTED.iter().map(|s| s.to_string()));
    for system in SYSTEM {
        read.remove(*system);
    }
    assert!(
        read.contains("LLM_MODEL") && read.contains("KORESTRA_DATABASE_URL") && read.len() > 60,
        "the scan found the program's variables: {read:?}"
    );

    let example =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.env.example"))
            .expect(".env.example at the repository root");
    let lines: Vec<&str> = example.lines().collect();
    let mut missing = Vec::new();
    let mut undescribed = Vec::new();
    for name in &read {
        // A line that sets it, commented out or not.
        let at = lines.iter().position(|l| {
            let l = l.trim_start_matches('#').trim();
            l.strip_prefix(name.as_str())
                .is_some_and(|rest| rest.starts_with('='))
        });
        match at {
            None => missing.push(name.clone()),
            Some(i) => {
                // A description: the nearest line above that is not itself a
                // setting is a comment (its block may be shared by several
                // variables written one under the other).
                let mut j = i;
                let mut described = false;
                while j > 0 {
                    j -= 1;
                    let l = lines[j].trim();
                    let is_setting = l
                        .trim_start_matches('#')
                        .trim()
                        .split_once('=')
                        .is_some_and(|(k, _)| {
                            !k.is_empty()
                                && k.chars().all(|c| {
                                    c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'
                                })
                        });
                    if is_setting {
                        continue;
                    }
                    described = l.starts_with('#') && l.trim_start_matches('#').trim().len() > 3;
                    break;
                }
                if !described {
                    undescribed.push(name.clone());
                }
            }
        }
    }
    assert!(
        missing.is_empty(),
        "read by the code, absent from .env.example (add `NAME=` or `# NAME=default` with a description): {missing:?}"
    );
    assert!(
        undescribed.is_empty(),
        "in .env.example without a description above them: {undescribed:?}"
    );

    // And nothing more: every name the example sets is read by the code or is
    // in the settings catalog.
    let known: BTreeSet<String> = read
        .iter()
        .cloned()
        .chain(
            korestra_api::settings::CATALOG
                .iter()
                .map(|d| d.name.to_string()),
        )
        .collect();
    let extra: Vec<String> = lines
        .iter()
        .filter_map(|l| {
            let (k, _) = l.trim_start_matches('#').trim().split_once('=')?;
            let looks_like_one = !k.is_empty()
                && k.chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
            (looks_like_one && !known.contains(k)).then(|| k.to_string())
        })
        .collect();
    assert!(
        extra.is_empty(),
        "in .env.example, read by nothing here and in no catalog: {extra:?}"
    );
}
