// SPDX-License-Identifier: Apache-2.0
//! The environment, read in this one place.
//!
//! Variables are read by the names `.env.example` lists. The data directory
//! is `.korestra-data` under the working directory unless one is named
//! (`KORESTRA_DATA`, `--data-dir`).

use std::ffi::OsString;
use std::path::PathBuf;

/// Read an environment variable. A variable that is set but empty counts as
/// set, as `std::env::var` has it.
pub fn var(name: &str) -> Result<String, std::env::VarError> {
    std::env::var(name)
}

/// [`var`] for values that need not be Unicode.
pub fn var_os(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

/// The environment of this process as a map, by the names it was given.
pub fn vars() -> std::collections::BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}

/// The data directory used when none is named: `.korestra-data` under the
/// working directory.
pub fn default_data_dir() -> PathBuf {
    PathBuf::from(".korestra-data")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_variable_is_read_by_its_name() {
        let name = "KORESTRA_ENVIRONMENT_TEST_ONLY";
        std::env::remove_var(name);
        assert!(var(name).is_err());
        std::env::set_var(name, "set");
        assert_eq!(var(name).as_deref(), Ok("set"));
        assert_eq!(var_os(name).as_deref(), Some(std::ffi::OsStr::new("set")));
        assert_eq!(vars().get(name).map(String::as_str), Some("set"));
        std::env::remove_var(name);
    }

    #[test]
    fn the_default_data_directory() {
        assert_eq!(default_data_dir(), PathBuf::from(".korestra-data"));
    }
}
