// SPDX-License-Identifier: Apache-2.0
//! Running a command: `sh -c` with only a base environment and the command's
//! own variables, in its own process group, killed whole at its time limit,
//! its output kept at its start and its end. A program that keeps commands
//! inside a folder of their own supplies an [`Enclosure`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;

use std::sync::Arc;

/// A command's timeout when the model gives none, and the longest allowed.
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;
pub const MAX_TIMEOUT_SECS: u64 = 900;
/// What is kept of each stream: its start and its end.
pub const KEEP_HEAD: usize = 16 * 1024;
pub const KEEP_TAIL: usize = 48 * 1024;
/// The longest command line.
pub const MAX_COMMAND_CHARS: usize = 8_000;

/// One command to run, as handed to whoever runs it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandSpec {
    pub command: String,
    #[serde(default)]
    pub cwd: Option<String>,
    pub timeout_secs: u64,
    /// The agent's variables (values included: whoever runs it needs them).
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Names in `env` that are file variables: the command gets the path of
    /// a file holding the value, not the value.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub files: BTreeSet<String>,
    /// The agent's name, given as `KORESTRA_AGENT`.
    pub agent: String,
    /// Where an unspecified working directory is: under the directory of the
    /// place that runs it, per agent.
    #[serde(default)]
    pub workdir_key: String,
    /// A file the command writes, inside its working directory, brought back
    /// with its output: its text, or a picture, a
    /// recording or a video for the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show: Option<String>,
}

/// The largest file a command's `show` brings back.
pub const MAX_SHOW_BYTES: usize = 20 * 1024 * 1024;

/// The file a command's `show` named: its bytes (base64), or why not.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CommandFile {
    pub name: String,
    #[serde(default)]
    pub data: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

/// What a command did.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CommandOutput {
    /// `None` when it was killed (timeout) or ended by a signal.
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
    /// Bytes each stream printed in all (more than kept when cut).
    pub stdout_bytes: usize,
    pub stderr_bytes: usize,
    pub duration_ms: u64,
    /// The file `show` named, when one was asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<CommandFile>,
}

/// The file `show` names, read once the command ended: only one inside the
/// command's working directory (`cwd`), however the path is written.
pub fn shown_file(cwd: &Path, show: &str) -> CommandFile {
    use base64::Engine as _;
    let name = Path::new(show)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| show.to_string());
    let fail = |error: String| CommandFile {
        name: name.clone(),
        data: None,
        error: Some(error),
    };
    let Ok(base) = cwd.canonicalize() else {
        return fail("the command's folder is gone".into());
    };
    let Ok(real) = base.join(show).canonicalize() else {
        return fail(format!(
            "there is no file {show} inside the command's folder"
        ));
    };
    if !real.starts_with(&base) {
        return fail(format!(
            "{show} is not inside the command's folder: only a file the command wrote there can \
             be shown"
        ));
    }
    match std::fs::metadata(&real) {
        Ok(m) if !m.is_file() => fail(format!("{show} is not a file")),
        Ok(m) if m.len() as usize > MAX_SHOW_BYTES => fail(format!(
            "{show} is larger than {} MiB",
            MAX_SHOW_BYTES / 1024 / 1024
        )),
        Ok(_) => match std::fs::read(&real) {
            Ok(bytes) => CommandFile {
                name,
                data: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
                error: None,
            },
            Err(e) => fail(format!("{show} could not be read: {e}")),
        },
        Err(e) => fail(format!("{show} could not be read: {e}")),
    }
}

/// A stream kept as its start and its end, and how long it was.
fn kept(bytes: &[u8]) -> String {
    if bytes.len() <= KEEP_HEAD + KEEP_TAIL {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    format!(
        "{}\n[… {} bytes not shown …]\n{}",
        String::from_utf8_lossy(&bytes[..KEEP_HEAD]),
        bytes.len() - KEEP_HEAD - KEEP_TAIL,
        String::from_utf8_lossy(&bytes[bytes.len() - KEEP_TAIL..])
    )
}

/// Read a stream to its end, keeping its start and its last `KEEP_TAIL`
/// bytes; the total it printed.
async fn drain<R: tokio::io::AsyncRead + Unpin>(mut r: R) -> (Vec<u8>, usize) {
    let mut head = Vec::new();
    let mut tail: std::collections::VecDeque<u8> = std::collections::VecDeque::new();
    let mut total = 0usize;
    let mut buf = [0u8; 8192];
    loop {
        match r.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                total += n;
                for &b in &buf[..n] {
                    if head.len() < KEEP_HEAD {
                        head.push(b);
                    } else {
                        tail.push_back(b);
                        if tail.len() > KEEP_TAIL {
                            tail.pop_front();
                        }
                    }
                }
            }
        }
    }
    let skipped = total.saturating_sub(head.len() + tail.len());
    if skipped == 0 {
        head.extend(tail);
        return (head, total);
    }
    let mut out = head;
    out.extend_from_slice(format!("\n[… {skipped} bytes not shown …]\n").as_bytes());
    out.extend(tail);
    (out, total)
}

/// Create `parts` step-by-step under `base`, refusing any symlink encountered
/// along the way so an unconfined parent never follows a symlink planted inside
/// a confined working tree.
pub fn create_dir_nofollow(base: &Path, parts: &[&str]) -> Result<PathBuf, String> {
    match std::fs::symlink_metadata(base) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!("refusing symlink directory: {}", base.display()));
            }
            if !meta.is_dir() {
                return Err(format!("not a directory: {}", base.display()));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(base)
                .map_err(|e| format!("cannot create directory {}: {e}", base.display()))?;
        }
        Err(e) => return Err(format!("cannot inspect {}: {e}", base.display())),
    }
    let mut cur = base.to_path_buf();
    for part in parts {
        if part.is_empty() || *part == "." || *part == ".." || part.contains(['/', '\\', '\0']) {
            return Err(format!("invalid directory segment: {part:?}"));
        }
        cur.push(part);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(format!("refusing symlink directory: {}", cur.display()));
                }
                if !meta.is_dir() {
                    return Err(format!("not a directory: {}", cur.display()));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => match std::fs::create_dir(&cur) {
                Ok(()) => {}
                Err(ce) if ce.kind() == std::io::ErrorKind::AlreadyExists => {
                    let meta = std::fs::symlink_metadata(&cur)
                        .map_err(|e| format!("cannot inspect {}: {e}", cur.display()))?;
                    if meta.file_type().is_symlink() {
                        return Err(format!("refusing symlink directory: {}", cur.display()));
                    }
                    if !meta.is_dir() {
                        return Err(format!("not a directory: {}", cur.display()));
                    }
                }
                Err(ce) => {
                    return Err(format!("cannot create directory {}: {ce}", cur.display()));
                }
            },
            Err(e) => return Err(format!("cannot inspect {}: {e}", cur.display())),
        }
    }
    Ok(cur)
}

/// A command's file variables, written for it: a folder only its user
/// reads, one file per variable holding the value exactly, removed when
/// dropped (the command ended, or never started).
struct VariableFiles {
    dir: Option<PathBuf>,
    enclosure: Option<Arc<dyn Enclosure>>,
}

impl VariableFiles {
    fn write(
        spec: &CommandSpec,
        temp: &Path,
        enclosure: Option<Arc<dyn Enclosure>>,
    ) -> Result<(Self, BTreeMap<String, String>), String> {
        let mut paths = BTreeMap::new();
        let names: Vec<String> = spec
            .files
            .iter()
            .filter(|n| spec.env.contains_key(*n))
            .cloned()
            .collect();
        if names.is_empty() {
            return Ok((
                Self {
                    dir: None,
                    enclosure,
                },
                paths,
            ));
        }
        for name in &names {
            if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
                return Err(format!("invalid file variable name: {name:?}"));
            }
        }
        let meta = std::fs::symlink_metadata(temp)
            .map_err(|e| format!("cannot inspect temp directory {}: {e}", temp.display()))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!(
                "refusing non-directory or symlink temp folder: {}",
                temp.display()
            ));
        }
        let dir = temp.join(format!("korestra-files-{}", uuid::Uuid::new_v4()));
        let entries: Vec<(String, Vec<u8>)> = names
            .iter()
            .map(|n| (n.clone(), spec.env[n].as_bytes().to_vec()))
            .collect();
        for name in &names {
            paths.insert(name.clone(), dir.join(name).display().to_string());
        }
        let dir_for_write = dir.clone();
        let write_op = move || -> Result<(), String> {
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            builder
                .create(&dir_for_write)
                .map_err(|e| format!("cannot write the file variables: {e}"))?;
            for (name, bytes) in entries {
                let path = dir_for_write.join(&name);
                let mut options = std::fs::OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
                std::io::Write::write_all(
                    &mut options
                        .open(&path)
                        .map_err(|e| format!("cannot write the file variable {name}: {e}"))?,
                    &bytes,
                )
                .map_err(|e| format!("cannot write the file variable {name}: {e}"))?;
            }
            Ok(())
        };
        let files = Self {
            dir: Some(dir),
            enclosure: enclosure.clone(),
        };
        match &enclosure {
            Some(e) => e.run_confined_fs(Box::new(write_op))?,
            None => write_op()?,
        }
        Ok((files, paths))
    }
}

impl Drop for VariableFiles {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take() {
            let cleanup = move || -> Result<(), String> {
                if let Ok(meta) = std::fs::symlink_metadata(&dir) {
                    if !meta.file_type().is_symlink() {
                        let _ = std::fs::remove_dir_all(&dir);
                    }
                }
                Ok(())
            };
            match &self.enclosure {
                Some(e) => {
                    let _ = e.run_confined_fs(Box::new(cleanup));
                }
                None => {
                    let _ = cleanup();
                }
            }
        }
    }
}

/// What keeps a command inside a folder of its own while it runs, for a
/// program that runs commands that way: where the command may work, what it
/// is told, what is done to its process before it starts, and how the file
/// it shows is read.
pub trait Enclosure: Send + Sync {
    /// `path` as the command may reach it, or why it may not.
    fn reachable(&self, path: &Path) -> Result<PathBuf, String>;
    /// Variables the command gets beside its own.
    fn env(&self) -> Result<Vec<(String, String)>, String>;
    /// The command's temporary folder.
    fn temp(&self) -> Result<PathBuf, String>;
    /// Done to the command just before it starts.
    fn before_start(&self, cmd: &mut tokio::process::Command) -> Result<(), String>;
    /// What an error adds when the command could not start.
    fn start_hint(&self) -> String;
    /// The file `show` names in `cwd`, read under the same rules ([`shown_file`]).
    /// Called on a blocking thread.
    fn read_shown(&self, cwd: &Path, show: &str) -> CommandFile;
    /// Run a filesystem operation under the same confinement rules as the
    /// command so symlinks planted inside a writable root can never redirect
    /// parent filesystem mutations outside the enclosure.
    fn run_confined_fs(
        &self,
        f: Box<dyn FnOnce() -> Result<(), String> + Send>,
    ) -> Result<(), String> {
        f()
    }
}

/// Run `spec` on this machine: `sh -c`, only the base environment plus the
/// agent's variables (a file variable as its file's path), in its own
/// process group (killed whole at the timeout). `base_dir` holds the agents'
/// default working directories.
pub async fn run_here(spec: &CommandSpec, base_dir: &Path) -> Result<CommandOutput, String> {
    run_in(spec, base_dir, &[], None).await
}

/// [`run_here`], telling the command `tell` (variables saying where it runs)
/// and inside `enclosure` when one is given.
pub async fn run_in(
    spec: &CommandSpec,
    base_dir: &Path,
    tell: &[(String, String)],
    enclosure: Option<Arc<dyn Enclosure>>,
) -> Result<CommandOutput, String> {
    if spec.command.trim().is_empty() {
        return Err("no command given".into());
    }
    let asked = spec.cwd.as_deref().map(str::trim).filter(|c| !c.is_empty());
    let cwd = match asked {
        Some(c) => std::path::PathBuf::from(c),
        None => {
            let key: String = spec
                .workdir_key
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
                .collect();
            let leaf = if key.is_empty() {
                "default".to_string()
            } else {
                key
            };
            let base = base_dir.to_path_buf();
            let dir = base.join("agents").join(&leaf);
            let make_dir = move || -> Result<(), String> {
                create_dir_nofollow(&base, &["agents", &leaf])?;
                Ok(())
            };
            match &enclosure {
                Some(e) => e.run_confined_fs(Box::new(make_dir))?,
                None => make_dir()?,
            }
            dir
        }
    };
    let cwd = match &enclosure {
        Some(e) => e.reachable(&cwd)?,
        None => cwd,
    };
    if !cwd.is_dir() {
        return Err(format!("no such directory: {}", cwd.display()));
    }
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c").arg(&spec.command).env_clear();
    for name in korestra_mcp_client::servers::INHERITED_ENV {
        if let Ok(v) = korestra_domain::environment::var(name) {
            cmd.env(name, v);
        }
    }
    let temp = match &enclosure {
        Some(e) => {
            cmd.envs(e.env()?);
            e.temp()?
        }
        None => std::env::temp_dir(),
    };
    let (_files, paths) = VariableFiles::write(spec, &temp, enclosure.clone())?;
    for (k, v) in &spec.env {
        cmd.env(k, paths.get(k).unwrap_or(v));
    }
    // What Korestra tells the command (written to its environment, never read).
    cmd.envs([("KORESTRA_AGENT", spec.agent.as_str())]);
    cmd.envs(tell.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    cmd.current_dir(&cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    if let Some(e) = &enclosure {
        e.before_start(&mut cmd)?;
    }
    let started = Instant::now();
    let mut child = cmd.spawn().map_err(|err| {
        let hint = enclosure
            .as_ref()
            .map(|e| e.start_hint())
            .unwrap_or_default();
        format!("the command could not start: {err}{hint}")
    })?;
    let pid = child.id();
    let out = child.stdout.take().ok_or("no stdout")?;
    let err = child.stderr.take().ok_or("no stderr")?;
    let reading = tokio::spawn(async move { tokio::join!(drain(out), drain(err)) });
    let timeout = Duration::from_secs(spec.timeout_secs.clamp(1, MAX_TIMEOUT_SECS));
    let (status, timed_out) = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(s) => (s.ok(), false),
        Err(_) => {
            kill_group(pid);
            let _ = child.kill().await;
            (child.wait().await.ok(), true)
        }
    };
    // What a child left running in the group is ended with it.
    kill_group(pid);
    let ((stdout, stdout_bytes), (stderr, stderr_bytes)) =
        match tokio::time::timeout(Duration::from_secs(5), reading).await {
            Ok(Ok(r)) => r,
            _ => ((vec![], 0), (vec![], 0)),
        };
    let shown = spec
        .show
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let file = match shown {
        Some(show) => Some(file_to_show(&cwd, show, enclosure.as_ref()).await),
        None => None,
    };
    Ok(CommandOutput {
        exit_code: if timed_out {
            None
        } else {
            status.and_then(|s| s.code())
        },
        timed_out,
        stdout: kept(&stdout),
        stderr: kept(&stderr),
        stdout_bytes,
        stderr_bytes,
        duration_ms: started.elapsed().as_millis() as u64,
        file,
    })
}

/// [`shown_file`], read under the enclosure's rules when there is one: what
/// the command left running could turn the checked path into a link before
/// it is read.
async fn file_to_show(
    cwd: &Path,
    show: &str,
    enclosure: Option<&Arc<dyn Enclosure>>,
) -> CommandFile {
    let Some(e) = enclosure.cloned() else {
        return shown_file(cwd, show);
    };
    let (cwd, show) = (cwd.to_path_buf(), show.to_string());
    let name = show.clone();
    tokio::task::spawn_blocking(move || e.read_shown(&cwd, &show))
        .await
        .unwrap_or_else(|e| CommandFile {
            name,
            data: None,
            error: Some(e.to_string()),
        })
}

#[cfg(unix)]
fn kill_group(pid: Option<u32>) {
    if let Some(pid) = pid.and_then(|p| i32::try_from(p).ok()) {
        // SAFETY: killpg only sends a signal; a gone group is ESRCH.
        unsafe {
            libc::killpg(pid, libc::SIGKILL);
        }
    }
}

#[cfg(not(unix))]
fn kill_group(_pid: Option<u32>) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_stream_keeps_its_start_and_its_end() {
        let mut bytes = vec![b'a'; KEEP_HEAD];
        bytes.extend(vec![b'b'; 10_000]);
        bytes.extend(vec![b'c'; KEEP_TAIL]);
        let k = kept(&bytes);
        assert!(k.starts_with('a') && k.ends_with('c'));
        assert!(k.contains("[… 10000 bytes not shown …]"));
    }

    #[tokio::test]
    async fn a_command_runs_with_only_the_base_environment_and_its_variables() {
        let dir = std::env::temp_dir().join(format!("korestra-cmd-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut env = BTreeMap::new();
        env.insert("DEPLOY_HOST".to_string(), "staging.example".to_string());
        let spec = CommandSpec {
            command: "echo host=$DEPLOY_HOST agent=$KORESTRA_AGENT db=${DATABASE_URL:-none}; \
                      echo oops >&2; exit 3"
                .into(),
            cwd: None,
            timeout_secs: 10,
            env,
            files: BTreeSet::new(),
            agent: "deployer".into(),
            workdir_key: "a1".into(),
            show: None,
        };
        let out = run_here(&spec, &dir).await.unwrap();
        assert_eq!(out.exit_code, Some(3));
        assert_eq!(
            out.stdout.trim(),
            "host=staging.example agent=deployer db=none"
        );
        assert_eq!(out.stderr.trim(), "oops");
        assert!(dir.join("agents").join("a1").is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_dir_nofollow_creates_missing_base_directory() {
        let base = std::env::temp_dir()
            .join(format!("korestra-missing-base-{}", uuid::Uuid::new_v4()))
            .join(".korestra-data");
        assert!(!base.exists());
        let created = create_dir_nofollow(&base, &["agents", "default"]).unwrap();
        assert!(created.is_dir());
        let _ = std::fs::remove_dir_all(base.parent().unwrap());
    }

    #[tokio::test]
    async fn a_command_past_its_timeout_is_killed_with_its_children() {
        let dir = std::env::temp_dir().join(format!("korestra-cmd-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let spec = CommandSpec {
            command: "sleep 30 & sleep 30; echo never".into(),
            cwd: Some(dir.display().to_string()),
            timeout_secs: 1,
            env: BTreeMap::new(),
            files: BTreeSet::new(),
            agent: "a".into(),
            workdir_key: String::new(),
            show: None,
        };
        let started = Instant::now();
        let out = run_here(&spec, &dir).await.unwrap();
        assert!(out.timed_out);
        assert_eq!(out.exit_code, None);
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(!out.stdout.contains("never"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
