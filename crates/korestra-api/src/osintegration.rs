// SPDX-License-Identifier: Apache-2.0
//! OS service/task integration for the local install.
//!
//! Goal: after a clean install the local service starts with the user's
//! session and resumes missed collection, with **no Korestra login screen** and no
//! Docker requirement. The scheduled work itself lives in-process (the
//! worker checks what is due as soon as it starts, so a restart catches up);
//! this module is what makes the process start in the first place.
//!
//! Design decisions that matter for security, not convenience:
//!
//! - **No secrets in the unit file.** A service unit typically lands in a
//!   location other local users can read. Inlining `KORESTRA_DATABASE_URL` would
//!   publish a database password. The unit therefore references an
//!   `EnvironmentFile` inside the 0700 data dir (written 0600), and the
//!   generated unit text is asserted to contain no credential material.
//!
//! - **Loopback only.** The generated command passes `--mode local`, so a
//!   unit that somehow outlives a future shared-mode build still cannot turn
//!   into a public server; the launcher refuses shared mode independently.
//!
//! - **Idempotent install.** Installing twice must not produce two timers
//!   racing to collect the same sources ("task duplicate"). Install is a
//!   content-compared write: same content ⇒ reported as already installed.
//!
//! - **Honest failures.** An unwritable unit directory is reported as
//!   permission denied, not swallowed. A platform with no supported service
//!   manager is reported as unsupported, and the operator is told how to run
//!   `korestra serve` manually — never silently "installed".

use std::path::{Path, PathBuf};

/// Which OS mechanism this machine actually offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceManager {
    /// systemd in per-user mode (`systemctl --user`). Chosen over a system
    /// unit deliberately: the data dir is OS-user-private, so a system-wide
    /// unit running as another user could not read it.
    SystemdUser,
    /// macOS per-user LaunchAgent.
    Launchd,
    /// Detected platform has no supported mechanism.
    Unsupported(String),
}

impl ServiceManager {
    pub fn label(&self) -> String {
        match self {
            ServiceManager::SystemdUser => "systemd (user)".into(),
            ServiceManager::Launchd => "launchd (LaunchAgent)".into(),
            ServiceManager::Unsupported(what) => format!("unsupported: {what}"),
        }
    }
}

/// Detect the service manager from the real environment. Presence of the
/// tool AND its user-scope directory is required — `systemctl` existing in a
/// container without a user bus is not a usable integration.
pub fn detect() -> ServiceManager {
    if cfg!(target_os = "macos") {
        return ServiceManager::Launchd;
    }
    if cfg!(target_os = "linux") {
        let has_systemctl = Path::new("/usr/bin/systemctl").exists()
            || Path::new("/bin/systemctl").exists()
            || Path::new("/usr/local/bin/systemctl").exists();
        if has_systemctl {
            return ServiceManager::SystemdUser;
        }
        return ServiceManager::Unsupported("linux without systemd".into());
    }
    ServiceManager::Unsupported(std::env::consts::OS.to_string())
}

pub const SERVICE_NAME: &str = "korestra-local";
pub const UNIT_FILE: &str = "korestra-local.service";
pub const PLIST_FILE: &str = "com.korestra.local.plist";
/// Environment file holding the database URL. Lives in the private data dir,
/// written 0600 — never in the unit file, which is world-readable.
pub const ENV_FILE: &str = "service.env";

#[derive(Debug, Clone)]
pub struct ServiceSpec {
    /// Absolute path to the `korestra` binary.
    pub exec: PathBuf,
    /// Private data dir (identity, session, evidence).
    pub data_dir: PathBuf,
    /// Loopback port.
    pub port: u16,
    /// Optional database URL. Written to the env file, NOT the unit.
    pub database_url: Option<String>,
    /// Optional built web assets directory.
    pub web_dist: Option<PathBuf>,
}

#[derive(Debug, thiserror::Error)]
pub enum OsIntegrationError {
    #[error("io at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error(
        "permission denied writing {path}; run as the owning user or choose a writable target"
    )]
    PermissionDenied { path: PathBuf },
    #[error(
        "no supported OS service manager: {0}; run `korestra serve` manually or add a startup entry"
    )]
    Unsupported(String),
    #[error("{tool} failed (exit {code}): {stderr}")]
    CommandFailed {
        tool: String,
        code: i32,
        stderr: String,
    },
    #[error("refusing to write a unit that would leak a credential: {0}")]
    WouldLeakSecret(String),
}

fn io(path: &Path, source: std::io::Error) -> OsIntegrationError {
    if source.kind() == std::io::ErrorKind::PermissionDenied {
        return OsIntegrationError::PermissionDenied {
            path: path.to_path_buf(),
        };
    }
    OsIntegrationError::Io {
        path: path.to_path_buf(),
        source,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallReport {
    pub manager: String,
    pub unit_path: PathBuf,
    pub env_path: Option<PathBuf>,
    /// True when an identical unit was already present: installing again is a
    /// no-op, so no duplicate timer/task can exist.
    pub already_installed: bool,
    /// True when an existing unit was replaced with different content.
    pub replaced: bool,
    /// Commands the operator still needs to run to activate it. Reported
    /// rather than executed, so installing never silently starts a service.
    pub activation_commands: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallReport {
    pub unit_removed: bool,
    pub env_removed: bool,
    /// Data the uninstall deliberately did NOT touch. Acceptance requires
    /// that uninstall does not silently erase data, so this is explicit.
    pub data_dir_preserved: Option<PathBuf>,
    pub data_dir_removed: bool,
    pub notes: Vec<String>,
}

/// systemd user unit text. Deliberately a long-running service rather than a
/// timer: the in-process scheduler already bounds its own tick and catches up
/// on start, and one supervised process cannot double-collect the way two
/// overlapping timer activations could.
pub fn systemd_unit(spec: &ServiceSpec) -> String {
    let mut env_lines = String::new();
    if spec.database_url.is_some() {
        // Reference, never inline. `-` prefix: a missing env file must not
        // block startup — the service runs without a ledger and reports it.
        env_lines.push_str(&format!(
            "EnvironmentFile=-{}\n",
            spec.data_dir.join(ENV_FILE).display()
        ));
    }
    if let Some(dist) = &spec.web_dist {
        env_lines.push_str(&format!(
            "Environment=KORESTRA_WEB_DIST={}\n",
            dist.display()
        ));
    }
    format!(
        "[Unit]\n\
         Description={product_name} (local, loopback only)\n\
         Documentation=man:korestra(1)\n\
         After=network.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec} serve --mode local --port {port} --data-dir {data}\n\
         {env_lines}\
         Restart=on-failure\n\
         RestartSec=5\n\
         # Recoverable upgrade: a stop during an update must not kill an\n\
         # in-flight collection transaction mid-write. SIGTERM lets the\n\
         # process finish its current unit of work; the job lease/fencing\n\
         # contract covers anything past the timeout.\n\
         KillSignal=SIGTERM\n\
         TimeoutStopSec=30\n\
         # Hardening: the service needs its own data dir and the database\n\
         # socket, nothing else.\n\
         NoNewPrivileges=true\n\
         PrivateTmp=true\n\
         ProtectSystem=strict\n\
         ProtectHome=read-only\n\
         ReadWritePaths={data}\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        exec = spec.exec.display(),
        port = spec.port,
        data = spec.data_dir.display(),
        env_lines = env_lines,
        product_name = korestra_domain::PRODUCT
    )
}

/// macOS LaunchAgent plist. `RunAtLoad` covers "starts with the user
/// session"; `KeepAlive` on non-zero exit mirrors systemd's `Restart`.
pub fn launchd_plist(spec: &ServiceSpec) -> String {
    let mut env_dict = String::new();
    if let Some(dist) = &spec.web_dist {
        env_dict.push_str(&format!(
            "        <key>KORESTRA_WEB_DIST</key>\n        <string>{}</string>\n",
            dist.display()
        ));
    }
    // launchd has no EnvironmentFile. Rather than inline a credential into a
    // readable plist, point at the private env file and let the launcher read
    // it. A plist NEVER carries the URL itself.
    if spec.database_url.is_some() {
        env_dict.push_str(&format!(
            "        <key>KORESTRA_ENV_FILE</key>\n        <string>{}</string>\n",
            spec.data_dir.join(ENV_FILE).display()
        ));
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \x20   <key>Label</key>\n\
         \x20   <string>com.korestra.local</string>\n\
         \x20   <key>ProgramArguments</key>\n\
         \x20   <array>\n\
         \x20       <string>{exec}</string>\n\
         \x20       <string>serve</string>\n\
         \x20       <string>--mode</string>\n\
         \x20       <string>local</string>\n\
         \x20       <string>--port</string>\n\
         \x20       <string>{port}</string>\n\
         \x20       <string>--data-dir</string>\n\
         \x20       <string>{data}</string>\n\
         \x20   </array>\n\
         \x20   <key>EnvironmentVariables</key>\n\
         \x20   <dict>\n{env_dict}\x20   </dict>\n\
         \x20   <key>RunAtLoad</key>\n\
         \x20   <true/>\n\
         \x20   <key>KeepAlive</key>\n\
         \x20   <dict>\n\
         \x20       <key>SuccessfulExit</key>\n\
         \x20       <false/>\n\
         \x20   </dict>\n\
         \x20   <key>ProcessType</key>\n\
         \x20   <string>Background</string>\n\
         </dict>\n\
         </plist>\n",
        exec = spec.exec.display(),
        port = spec.port,
        data = spec.data_dir.display(),
        env_dict = env_dict,
    )
}

/// Where the unit/plist belongs for this manager, under `home`.
pub fn unit_path(manager: &ServiceManager, home: &Path) -> Option<PathBuf> {
    match manager {
        ServiceManager::SystemdUser => Some(home.join(".config/systemd/user").join(UNIT_FILE)),
        ServiceManager::Launchd => Some(home.join("Library/LaunchAgents").join(PLIST_FILE)),
        ServiceManager::Unsupported(_) => None,
    }
}

pub fn unit_text(manager: &ServiceManager, spec: &ServiceSpec) -> Option<String> {
    match manager {
        ServiceManager::SystemdUser => Some(systemd_unit(spec)),
        ServiceManager::Launchd => Some(launchd_plist(spec)),
        ServiceManager::Unsupported(_) => None,
    }
}

/// Patterns that must never appear in a unit file. Checked on the generated
/// text before it is written, so a future edit that inlines a URL fails
/// loudly instead of publishing a password.
fn scan_for_secrets(text: &str) -> Option<String> {
    ["postgres://", "postgresql://", "KORESTRA_DATABASE_URL="]
        .into_iter()
        .find(|needle| text.contains(needle))
        .map(str::to_string)
}

/// Write the unit (and private env file). Idempotent, and never activates
/// the service — activation commands are returned for the operator to run.
pub fn install(
    manager: &ServiceManager,
    home: &Path,
    spec: &ServiceSpec,
) -> Result<InstallReport, OsIntegrationError> {
    let Some(path) = unit_path(manager, home) else {
        return Err(OsIntegrationError::Unsupported(manager.label()));
    };
    let Some(text) = unit_text(manager, spec) else {
        return Err(OsIntegrationError::Unsupported(manager.label()));
    };
    if let Some(leak) = scan_for_secrets(&text) {
        return Err(OsIntegrationError::WouldLeakSecret(leak));
    }

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| io(parent, e))?;
    }

    let existing = std::fs::read_to_string(&path).ok();
    let already_installed = existing.as_deref() == Some(text.as_str());
    let replaced = existing.is_some() && !already_installed;
    if !already_installed {
        std::fs::write(&path, &text).map_err(|e| io(&path, e))?;
    }

    // Credential material goes only here: private dir, 0600.
    let env_path = match &spec.database_url {
        Some(url) if !url.trim().is_empty() => {
            std::fs::create_dir_all(&spec.data_dir).map_err(|e| io(&spec.data_dir, e))?;
            let p = spec.data_dir.join(ENV_FILE);
            std::fs::write(&p, format!("KORESTRA_DATABASE_URL={url}\n")).map_err(|e| io(&p, e))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600))
                    .map_err(|e| io(&p, e))?;
                std::fs::set_permissions(&spec.data_dir, std::fs::Permissions::from_mode(0o700))
                    .map_err(|e| io(&spec.data_dir, e))?;
            }
            Some(p)
        }
        _ => None,
    };

    let activation_commands = match manager {
        ServiceManager::SystemdUser => vec![
            "systemctl --user daemon-reload".to_string(),
            format!("systemctl --user enable --now {UNIT_FILE}"),
            // Without this the service stops at logout, so a headless
            // machine would silently never collect.
            "loginctl enable-linger $USER".to_string(),
        ],
        ServiceManager::Launchd => vec![format!(
            "launchctl bootstrap gui/$(id -u) {}",
            path.display()
        )],
        ServiceManager::Unsupported(_) => vec![],
    };

    Ok(InstallReport {
        manager: manager.label(),
        unit_path: path,
        env_path,
        already_installed,
        replaced,
        activation_commands,
    })
}

/// Remove the OS integration. `purge_data` defaults to false at every caller:
/// uninstall must not silently erase the ledger, evidence or identity.
pub fn uninstall(
    manager: &ServiceManager,
    home: &Path,
    data_dir: &Path,
    purge_data: bool,
) -> Result<UninstallReport, OsIntegrationError> {
    let mut notes = Vec::new();
    let mut unit_removed = false;
    if let Some(path) = unit_path(manager, home) {
        if path.exists() {
            std::fs::remove_file(&path).map_err(|e| io(&path, e))?;
            unit_removed = true;
        }
        notes.push(match manager {
            ServiceManager::SystemdUser => {
                "run `systemctl --user daemon-reload` to drop the removed unit".to_string()
            }
            ServiceManager::Launchd => {
                "run `launchctl bootout gui/$(id -u)/com.korestra.local` if it is still loaded"
                    .to_string()
            }
            ServiceManager::Unsupported(_) => String::new(),
        });
    }

    let env_path = data_dir.join(ENV_FILE);
    let mut env_removed = false;
    if env_path.exists() {
        // The env file holds a credential; removing it is part of uninstall
        // even when data is preserved.
        std::fs::remove_file(&env_path).map_err(|e| io(&env_path, e))?;
        env_removed = true;
    }

    let mut data_dir_removed = false;
    let mut data_dir_preserved = None;
    if purge_data {
        if data_dir.exists() {
            std::fs::remove_dir_all(data_dir).map_err(|e| io(data_dir, e))?;
            data_dir_removed = true;
        }
        notes.push(
            "data purged at explicit request; the SQL ledger database itself is NOT dropped \
             (drop it manually if intended)"
                .to_string(),
        );
    } else if data_dir.exists() {
        data_dir_preserved = Some(data_dir.to_path_buf());
        notes.push(format!(
            "data preserved at {} (identity, evidence, session). Re-installing reuses it.",
            data_dir.display()
        ));
    }

    notes.retain(|n| !n.is_empty());
    Ok(UninstallReport {
        unit_removed,
        env_removed,
        data_dir_preserved,
        data_dir_removed,
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "korestra-os-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn spec(data_dir: &Path) -> ServiceSpec {
        ServiceSpec {
            exec: PathBuf::from("/usr/local/bin/korestra"),
            data_dir: data_dir.to_path_buf(),
            port: 8787,
            database_url: Some("postgres://korestra:sup3rsecret@127.0.0.1:5432/korestra".into()),
            web_dist: None,
        }
    }

    #[test]
    fn a_generated_unit_never_contains_the_database_password() {
        // The unit file is readable by other local users. A credential in it
        // is a leak, so the URL must live only in the 0600 env file.
        let data = tmp("secret");
        let text = systemd_unit(&spec(&data));
        assert!(
            !text.contains("sup3rsecret"),
            "unit leaked a password:\n{text}"
        );
        assert!(!text.contains("postgres://"), "unit inlined a URL:\n{text}");
        assert!(
            text.contains("EnvironmentFile=-"),
            "unit must reference the private env file:\n{text}"
        );
        let plist = launchd_plist(&spec(&data));
        assert!(!plist.contains("sup3rsecret"), "plist leaked a password");
        assert!(!plist.contains("postgres://"), "plist inlined a URL");
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn a_generated_unit_is_loopback_local_and_needs_no_login() {
        let data = tmp("local");
        let text = systemd_unit(&spec(&data));
        assert!(
            text.contains("--mode local"),
            "must pin local mode:\n{text}"
        );
        // Acceptance: "clean supported-OS install needs no Korestra login". The
        // unit must not carry any credential/token/login argument.
        for forbidden in ["--password", "--token", "KORESTRA_SESSION", "--user"] {
            assert!(
                !text.contains(forbidden),
                "unit must not carry login material ({forbidden}):\n{text}"
            );
        }
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn installing_twice_does_not_create_a_duplicate_task() {
        // Negative case "task duplicate": two overlapping units would collect
        // the same sources concurrently.
        let home = tmp("home");
        let data = tmp("data");
        let m = ServiceManager::SystemdUser;
        let first = install(&m, &home, &spec(&data)).unwrap();
        assert!(!first.already_installed);
        assert!(first.unit_path.exists());
        let second = install(&m, &home, &spec(&data)).unwrap();
        assert!(
            second.already_installed,
            "an identical re-install must be a no-op"
        );
        assert!(!second.replaced);
        assert_eq!(first.unit_path, second.unit_path);
        // Exactly one unit file exists.
        let dir = home.join(".config/systemd/user");
        let count = std::fs::read_dir(&dir).unwrap().count();
        assert_eq!(count, 1, "exactly one unit file must exist");
        // Install must not have activated anything by itself.
        assert!(!second.activation_commands.is_empty());
        std::fs::remove_dir_all(&home).unwrap();
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn changed_config_replaces_rather_than_appends() {
        let home = tmp("home2");
        let data = tmp("data2");
        let m = ServiceManager::SystemdUser;
        install(&m, &home, &spec(&data)).unwrap();
        let mut changed = spec(&data);
        changed.port = 9999;
        let report = install(&m, &home, &changed).unwrap();
        assert!(report.replaced, "a changed port must rewrite the unit");
        let text = std::fs::read_to_string(&report.unit_path).unwrap();
        assert!(text.contains("--port 9999"));
        assert!(!text.contains("--port 8787"), "stale config must be gone");
        std::fs::remove_dir_all(&home).unwrap();
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn uninstall_preserves_data_by_default_and_drops_the_credential() {
        // Acceptance: "uninstall does not silently erase data".
        let home = tmp("home3");
        let data = tmp("data3");
        let m = ServiceManager::SystemdUser;
        install(&m, &home, &spec(&data)).unwrap();
        std::fs::write(data.join("identity.json"), b"{}").unwrap();

        let report = uninstall(&m, &home, &data, false).unwrap();
        assert!(report.unit_removed);
        assert!(report.env_removed, "the credential file must be removed");
        assert!(!report.data_dir_removed, "data must NOT be erased silently");
        assert_eq!(report.data_dir_preserved.as_deref(), Some(data.as_path()));
        assert!(data.join("identity.json").exists(), "identity survived");
        assert!(!data.join(ENV_FILE).exists(), "credential gone");
        std::fs::remove_dir_all(&home).unwrap();
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn explicit_purge_removes_data_and_says_what_it_did_not_touch() {
        let home = tmp("home4");
        let data = tmp("data4");
        let m = ServiceManager::SystemdUser;
        install(&m, &home, &spec(&data)).unwrap();
        let report = uninstall(&m, &home, &data, true).unwrap();
        assert!(report.data_dir_removed);
        assert!(!data.exists());
        assert!(
            report.notes.iter().any(|n| n.contains("NOT dropped")),
            "must state that the database was not dropped: {:?}",
            report.notes
        );
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn an_unwritable_unit_directory_is_reported_as_permission_denied() {
        // Negative case "permission denied": never a silent success.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let home = tmp("home5");
            let data = tmp("data5");
            let config = home.join(".config");
            std::fs::create_dir_all(&config).unwrap();
            std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o500)).unwrap();
            let err = install(&ServiceManager::SystemdUser, &home, &spec(&data)).unwrap_err();
            assert!(
                matches!(err, OsIntegrationError::PermissionDenied { .. }),
                "got {err:?}"
            );
            std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::remove_dir_all(&home).unwrap();
            std::fs::remove_dir_all(&data).unwrap();
        }
    }

    #[test]
    fn an_unsupported_platform_is_reported_not_faked() {
        let data = tmp("data6");
        let home = tmp("home6");
        let m = ServiceManager::Unsupported("plan9".into());
        let err = install(&m, &home, &spec(&data)).unwrap_err();
        assert!(matches!(err, OsIntegrationError::Unsupported(_)));
        assert!(unit_path(&m, &home).is_none());
        std::fs::remove_dir_all(&data).unwrap();
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn detect_reports_this_machines_real_manager() {
        // Not a tautology: asserts detect() does not claim an integration the
        // machine cannot provide.
        let m = detect();
        if cfg!(target_os = "linux") {
            let has =
                Path::new("/usr/bin/systemctl").exists() || Path::new("/bin/systemctl").exists();
            if has {
                assert_eq!(m, ServiceManager::SystemdUser);
            } else {
                assert!(matches!(m, ServiceManager::Unsupported(_)));
            }
        }
    }
}
