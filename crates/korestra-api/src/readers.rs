// SPDX-License-Identifier: Apache-2.0
//! Readers for files that hold no text:
//! a scanned PDF or a picture (OCR), a recording (a transcript), an old
//! Office or RTF file (converted text). Each is a command the operator — in
//! local mode, the owner — configures; Korestra runs it on a copy of the file and
//! reads what it prints. Nothing is sent to a model for it, and no reader is
//! ever chosen for the owner.

use std::time::Duration;

use tokio::io::AsyncReadExt;

/// Which reader a file needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reader {
    /// Text read from pixels: a scanned PDF, a picture.
    Ocr,
    /// Words heard in a recording.
    Transcript,
    /// An old binary Office file (.doc/.ppt) or RTF, converted to text.
    Convert,
}

impl Reader {
    /// The setting that names its command.
    pub fn setting(self) -> &'static str {
        match self {
            Reader::Ocr => "KORESTRA_OCR_COMMAND",
            Reader::Transcript => "KORESTRA_TRANSCRIBE_COMMAND",
            Reader::Convert => "KORESTRA_CONVERT_COMMAND",
        }
    }

    /// What its text is called, as stored in `meta.text_by`.
    pub fn as_str(self) -> &'static str {
        match self {
            Reader::Ocr => "ocr",
            Reader::Transcript => "transcript",
            Reader::Convert => "convert",
        }
    }

    /// Whether its text is uncertain: OCR and transcripts are (a misread
    /// letter, a misheard word, no speaker or time unless the reader says).
    pub fn uncertain(self) -> bool {
        !matches!(self, Reader::Convert)
    }

    /// How its text is labelled wherever it is shown.
    pub fn label(self) -> &'static str {
        match self {
            Reader::Ocr => "OCR text made by the configured reader (uncertain: read from pixels)",
            Reader::Transcript => {
                "transcript made by the configured reader (uncertain: misheard words; speakers \
                 and times only where the reader gives them)"
            }
            Reader::Convert => "text converted by the configured reader (layout lost)",
        }
    }

    /// The reader a file with no text needs, from what the file reader made
    /// of it: its kind, format and name.
    pub fn for_file(kind: &str, format: &str, name: &str) -> Option<Reader> {
        let ext = name
            .rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase())
            .unwrap_or_default();
        let format = format.to_ascii_lowercase();
        match kind {
            "image" => Some(Reader::Ocr),
            "audio" | "video" => Some(Reader::Transcript),
            _ if format == "pdf" || ext == "pdf" => Some(Reader::Ocr),
            _ if matches!(ext.as_str(), "heic" | "heif" | "avif") => Some(Reader::Ocr),
            _ if matches!(ext.as_str(), "doc" | "ppt" | "rtf") => Some(Reader::Convert),
            _ => None,
        }
    }
}

/// The command configured for `reader`, if any.
pub fn configured(reader: Reader) -> Option<String> {
    crate::settings::var(reader.setting())
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty())
}

/// How long a reader may take: `KORESTRA_READER_TIMEOUT_SECS` (default 600, at
/// most an hour).
pub fn timeout() -> Duration {
    Duration::from_secs(
        crate::settings::var("KORESTRA_READER_TIMEOUT_SECS")
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|s| *s >= 1)
            .unwrap_or(600)
            .min(3_600),
    )
}

/// The most text kept from a reader.
const MAX_TEXT_BYTES: usize = 16 * 1024 * 1024;

/// What happened when a file with no text was given to its reader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Text, made by `reader`.
    Read { reader: Reader, text: String },
    /// No reader is configured for it: why there is no text.
    NotConfigured(Reader),
    /// The reader ran and gave nothing usable.
    Failed { reader: Reader, why: String },
}

impl Outcome {
    /// Why there is no text, for a file kept without any.
    pub fn no_text_reason(&self) -> Option<String> {
        match self {
            Outcome::Read { .. } => None,
            Outcome::NotConfigured(r) => Some(format!(
                "no reader is configured for this file (set {} to a command that prints its \
                 text)",
                r.setting()
            )),
            Outcome::Failed { reader, why } => {
                Some(format!("the reader failed ({}): {why}", reader.setting()))
            }
        }
    }
}

/// Give a file with no text to its reader, when one is configured.
pub async fn read(reader: Reader, name: &str, bytes: &[u8]) -> Outcome {
    let Some(command) = configured(reader) else {
        return Outcome::NotConfigured(reader);
    };
    match run(&command, name, bytes).await {
        Ok(text) if !text.trim().is_empty() => Outcome::Read { reader, text },
        Ok(_) => Outcome::Failed {
            reader,
            why: "it printed no text".into(),
        },
        Err(why) => Outcome::Failed { reader, why },
    }
}

/// Run `command` on a private copy of the file. `{file}` in the command is
/// the copy's path (quoted); without it, the path is added at the end.
async fn run(command: &str, name: &str, bytes: &[u8]) -> Result<String, String> {
    let dir = std::env::temp_dir().join(format!("korestra-reader-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).map_err(|e| format!("no room for the file: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    let result = run_in(&dir, command, name, bytes).await;
    let _ = std::fs::remove_dir_all(&dir);
    result
}

fn quoted(path: &std::path::Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

async fn run_in(
    dir: &std::path::Path,
    command: &str,
    name: &str,
    bytes: &[u8],
) -> Result<String, String> {
    // The copy keeps the file's extension (readers often go by it), never
    // its name: a name is the uploader's text.
    let ext: String = name
        .rsplit_once('.')
        .map(|(_, e)| e)
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(10)
        .collect();
    let file = dir.join(if ext.is_empty() {
        "input".to_string()
    } else {
        format!("input.{ext}")
    });
    std::fs::write(&file, bytes).map_err(|e| format!("could not write the copy: {e}"))?;
    let line = if command.contains("{file}") {
        command.replace("{file}", &quoted(&file))
    } else {
        format!("{command} {}", quoted(&file))
    };
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c").arg(&line).env_clear();
    for name in korestra_mcp_client::servers::INHERITED_ENV {
        if let Ok(v) = korestra_domain::environment::var(name) {
            cmd.env(name, v);
        }
    }
    cmd.current_dir(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("it could not start: {e}"))?;
    let pid = child.id();
    let out = child.stdout.take().ok_or("no output")?;
    let err = child.stderr.take().ok_or("no error output")?;
    let reading = async move {
        let mut o = Vec::new();
        let mut e = Vec::new();
        let mut out = out.take(MAX_TEXT_BYTES as u64);
        let mut err = err.take(64 * 1024);
        let _ = tokio::join!(out.read_to_end(&mut o), err.read_to_end(&mut e));
        (o, e)
    };
    let waited = tokio::time::timeout(timeout(), async {
        let (o, e) = reading.await;
        (child.wait().await, o, e)
    })
    .await;
    #[cfg(unix)]
    if let Some(pid) = pid.and_then(|p| i32::try_from(p).ok()) {
        // SAFETY: killpg only sends a signal; a gone group is ESRCH.
        unsafe {
            libc::killpg(pid, libc::SIGKILL);
        }
    }
    let Ok((status, stdout, stderr)) = waited else {
        return Err(format!("it took longer than {} s", timeout().as_secs()));
    };
    let status = status.map_err(|e| e.to_string())?;
    if !status.success() {
        let said = String::from_utf8_lossy(&stderr);
        let said = said.trim();
        let tail: String = said
            .chars()
            .rev()
            .take(300)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        return Err(format!(
            "it exited with {}{}",
            status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "a signal".into()),
            if tail.is_empty() {
                String::new()
            } else {
                format!(": {tail}")
            }
        ));
    }
    Ok(String::from_utf8_lossy(&stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_of_file_has_its_reader() {
        assert_eq!(Reader::for_file("image", "png", "a.png"), Some(Reader::Ocr));
        assert_eq!(
            Reader::for_file("document", "pdf", "scan.pdf"),
            Some(Reader::Ocr)
        );
        assert_eq!(
            Reader::for_file("audio", "mp3", "a.mp3"),
            Some(Reader::Transcript)
        );
        assert_eq!(
            Reader::for_file("video", "mp4", "a.mp4"),
            Some(Reader::Transcript)
        );
        assert_eq!(
            Reader::for_file("binary", "", "photo.HEIC"),
            Some(Reader::Ocr)
        );
        assert_eq!(
            Reader::for_file("document", "doc", "old.doc"),
            Some(Reader::Convert)
        );
        assert_eq!(
            Reader::for_file("text", "rtf", "memo.rtf"),
            Some(Reader::Convert)
        );
        assert_eq!(Reader::for_file("text", "txt", "a.txt"), None);
        assert!(Reader::Ocr.uncertain() && !Reader::Convert.uncertain());
    }

    #[tokio::test]
    async fn a_reader_gets_a_private_copy_and_its_output_is_the_text() {
        let text = run(
            "wc -c < {file} | tr -d ' \\n'; printf ' bytes'",
            "x y'z.pdf",
            b"12345",
        )
        .await
        .unwrap();
        assert_eq!(text, "5 bytes");
        // Without {file} the path is added at the end.
        assert_eq!(run("cat", "a.txt", b"hello").await.unwrap(), "hello");
        let failed = run("echo nope >&2; exit 4", "a.pdf", b"x")
            .await
            .unwrap_err();
        assert!(
            failed.contains("exited with 4") && failed.contains("nope"),
            "{failed}"
        );
    }
}
