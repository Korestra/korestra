// SPDX-License-Identifier: Apache-2.0
//! The settings catalog, the code and `.env.example` stay in step.
//!
//! * a project or person setting is never read with `std::env::var` outside
//!   `settings.rs` — that read would hand a shared-mode project the
//!   operator's own environment;
//! * every catalog entry is documented in `.env.example`;
//! * every background task starts through `settings::spawn`, which carries
//!   the project's settings into it.

use std::path::{Path, PathBuf};

use korestra_api::settings::{Scope, CATALOG};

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

/// The product part of a source file (test modules come after it).
fn product(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap();
    text.split("#[cfg(test)]").next().unwrap_or("").to_string()
}

fn api_sources() -> Vec<PathBuf> {
    let mut files = Vec::new();
    rust_files(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    assert!(files.len() > 40, "the sources were found");
    files
}

#[test]
fn no_project_or_person_setting_is_read_from_the_environment_directly() {
    let mut offenders = Vec::new();
    for f in api_sources() {
        if f.ends_with("settings.rs") {
            continue;
        }
        let text = product(&f);
        for d in CATALOG.iter().filter(|d| d.scope != Scope::Platform) {
            for call in [
                format!("korestra_domain::environment::var(\"{}\")", d.name),
                format!("korestra_domain::environment::var_os(\"{}\")", d.name),
            ] {
                if text.contains(&call) {
                    offenders.push(format!("{}: {call}", f.display()));
                }
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "read through crate::settings::var instead: {offenders:?}"
    );
}

#[test]
fn every_catalog_setting_is_in_the_example() {
    let example =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.env.example"))
            .expect(".env.example at the repository root");
    let missing: Vec<&str> = CATALOG
        .iter()
        .map(|d| d.name)
        .filter(|name| {
            !example.lines().any(|l| {
                l.trim_start_matches('#')
                    .trim()
                    .strip_prefix(name)
                    .is_some_and(|rest| rest.starts_with('='))
            })
        })
        .collect();
    assert!(
        missing.is_empty(),
        "in the catalog, not in .env.example: {missing:?}"
    );
    // A project setting the screen shows has words for it.
    for d in CATALOG.iter().filter(|d| d.scope != Scope::Platform) {
        assert!(!d.label.trim().is_empty(), "{} has no label", d.name);
    }
}

#[test]
fn every_background_task_carries_the_projects_settings() {
    let mut offenders = Vec::new();
    for f in api_sources() {
        if f.ends_with("settings.rs") {
            continue;
        }
        let text = product(&f);
        for call in [
            "tokio::spawn(",
            "tokio::task::spawn_blocking(",
            "task::spawn(",
        ] {
            for (i, _) in text.match_indices(call) {
                let before = &text[..i];
                if before.ends_with("settings::") || before.ends_with("crate::settings::") {
                    continue;
                }
                offenders.push(format!("{}: {call}", f.display()));
            }
        }
    }
    // platform.rs hashes passwords off the async threads; nothing there reads
    // a setting.
    offenders.retain(|o| !(o.contains("platform.rs") && o.contains("spawn_blocking")));
    assert!(
        offenders.is_empty(),
        "start background work with crate::settings::spawn: {offenders:?}"
    );
}
