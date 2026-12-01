// SPDX-License-Identifier: Apache-2.0
//! Every variable in `.env.example` is read by its name, through the one
//! module that reads the environment.
//!
//! The environment belongs to the whole process, so one test here changes it;
//! the other reads source files only.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use korestra_domain::environment;

fn example_variables() -> BTreeSet<String> {
    let example =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.env.example"))
            .expect(".env.example at the repository root");
    example
        .lines()
        .filter_map(|l| {
            let l = l.trim_start_matches('#').trim();
            let (name, _) = l.split_once('=')?;
            let is_name = !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
            is_name.then(|| name.to_string())
        })
        .collect()
}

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

#[test]
fn every_variable_is_read_by_its_name() {
    let names = example_variables();
    assert!(names.len() > 100, "the example was read: {}", names.len());
    let mut with_prefix = 0;
    for name in &names {
        std::env::remove_var(name);
        assert!(environment::var(name).is_err(), "{name} starts unset");
        std::env::set_var(name, "set");
        assert_eq!(environment::var(name).as_deref(), Ok("set"), "{name}");
        assert_eq!(
            environment::var_os(name).as_deref(),
            Some(std::ffi::OsStr::new("set")),
            "{name}"
        );
        assert_eq!(
            environment::vars().get(name).map(String::as_str),
            Some("set")
        );
        std::env::remove_var(name);
        if name.starts_with("KORESTRA_") {
            with_prefix += 1;
        }
    }
    assert!(
        with_prefix > 50,
        "prefixed names were walked: {with_prefix}"
    );
}

/// The walk above proves the function; this proves the function is the only
/// reader, so what holds for it holds for every setting.
#[test]
fn the_environment_is_read_in_one_place() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for krate in std::fs::read_dir(&crates).unwrap().flatten() {
        rust_files(&krate.path().join("src"), &mut files);
    }
    assert!(files.len() > 50, "the sources were found: {}", files.len());
    let mut direct = Vec::new();
    for f in &files {
        if f.ends_with("korestra-domain/src/environment.rs") {
            continue;
        }
        let text = std::fs::read_to_string(f).unwrap();
        for (n, line) in text.lines().enumerate() {
            let reads = ["env::var(", "env::var_os(", "env::vars(", "env::vars_os("]
                .iter()
                .any(|call| line.contains(call));
            if reads {
                direct.push(format!("{}:{}", f.display(), n + 1));
            }
        }
    }
    assert!(
        direct.is_empty(),
        "read the environment through `korestra_domain::environment` (var, var_os, vars): {direct:?}"
    );
}
