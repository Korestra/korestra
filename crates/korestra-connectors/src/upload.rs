// SPDX-License-Identifier: Apache-2.0
//! Safe document and transcript upload parser.
//!
//! Accepts authorized text/Markdown/HTML/CSV and transcript formats
//! (VTT/SRT/JSON) under strict parser limits. Guarantees:
//! - Exact raw bytes are hashed (SHA-256) and returned unmodified for the
//!   evidence store; normalized text is a SEPARATE artifact and is never
//!   presented as a verbatim quote.
//! - No active content survives: HTML/Markdown are reduced to inert plain
//!   text; script/style bodies are dropped entirely and the fact is labeled.
//! - Timestamps and speakers are preserved for transcripts; uncertain
//!   transcript/OCR input stays labeled (`uncertain`).
//! - Archives and compressed containers are never extracted. ZIP central
//!   directories are inspected deterministically to detect path traversal and
//!   decompression exhaustion, then the container is rejected.
//! - Source text can never execute anything here: this module performs no I/O
//!   and no command execution.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Hard parser limits. Bounded by construction; callers may lower, not remove.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadLimits {
    /// Maximum accepted raw byte size.
    pub max_bytes: usize,
    /// Maximum normalized characters retained (excess -> ParserLimit).
    pub max_text_chars: usize,
    /// Maximum transcript segments.
    pub max_segments: usize,
    /// Maximum central-directory entries inspected in an archive.
    pub max_zip_entries: usize,
    /// Maximum declared uncompressed total for an archive (bomb guard).
    pub max_zip_total_uncompressed: u64,
    /// Maximum declared compression ratio (uncompressed / compressed).
    pub max_zip_ratio: u64,
}

impl Default for UploadLimits {
    fn default() -> Self {
        Self {
            max_bytes: 8 * 1024 * 1024,      // 8 MiB
            max_text_chars: 4 * 1024 * 1024, // 4M chars
            max_segments: 200_000,
            max_zip_entries: 1_000,
            max_zip_total_uncompressed: 64 * 1024 * 1024, // 64 MiB
            max_zip_ratio: 200,                           // >200x = bomb
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UploadFormat {
    PlainText,
    Markdown,
    Html,
    Csv,
    TranscriptVtt,
    TranscriptSrt,
    TranscriptJson,
    /// A compressed/container format recognized but not extracted.
    Archive,
    /// PDF, Office, OpenDocument, an image or a recording, read by the chat's
    /// file reader; never produced by
    /// [`parse_upload`].
    Document,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptSegment {
    pub start_ms: Option<u64>,
    pub end_ms: Option<u64>,
    /// Speaker label when the source provides one (never invented).
    pub speaker: Option<String>,
    pub text: String,
    /// 1.0 = source asserted exact; <1.0 or None = uncertain (kept labeled).
    pub confidence: Option<f32>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum UploadError {
    #[error("upload is empty")]
    Empty,
    #[error("upload exceeds the maximum size limit")]
    TooLarge,
    #[error("input is not valid text in a supported encoding")]
    InvalidEncoding,
    #[error("unsupported upload format")]
    UnsupportedFormat,
    #[error("archive/compressed container is not accepted (never extracted)")]
    ArchiveRejected { reason: String },
    #[error("archive entry name escapes the extraction root (path traversal)")]
    ZipTraversal,
    #[error("archive declares decompression beyond safe limits (exhaustion guard)")]
    DecompressionExhaustion,
    #[error("parser limit exceeded")]
    ParserLimit { reason: String },
}

/// The result of a safe parse. `raw_sha256` identifies the EXACT bytes;
/// `normalized_text` is derived and must not be quoted as verbatim source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UploadOutcome {
    /// Sanitized display filename (no directories, no traversal characters).
    pub source_label: String,
    pub declared_media_type: Option<String>,
    pub detected_format: UploadFormat,
    /// Exact raw bytes hash — the evidence identity.
    pub raw_sha256: String,
    pub raw_len: usize,
    /// Inert normalized text (active content removed).
    pub normalized_text: String,
    /// Transcript segments with timestamps/speakers preserved.
    #[serde(default)]
    pub segments: Vec<TranscriptSegment>,
    /// True when active content (script/style/handlers) was removed.
    pub active_content_stripped: bool,
    /// True when the source itself is uncertain (transcript/OCR confidence).
    pub uncertain: bool,
    pub uncertainty_reason: Option<String>,
    /// How the input was decoded (utf-8 / utf-16le / utf-16be).
    pub decoded_encoding: String,
    /// When the collector observed/created this revision (always known).
    pub observed_time: DateTime<Utc>,
    /// Source-provided timestamp, when present (else unknown stays unknown).
    pub event_time: Option<DateTime<Utc>>,
}

impl UploadOutcome {
    pub fn sha256_of(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        hex::encode(hasher.finalize())
    }

    /// Map this upload to a connector-normalized record with a
    /// tenant/project-scoped identity. `account` is the project id; the native
    /// id is the sanitized source label plus the raw content hash, so
    /// re-uploading identical content is idempotent and different bytes for
    /// the same label are a distinct revision (never a collision).
    pub fn to_normalized_item(
        &self,
        tenant_id: korestra_domain::TenantId,
        project_id: korestra_domain::ProjectId,
        acl: crate::record::AclSnapshot,
    ) -> crate::record::NormalizedItem {
        let identity = crate::identity::ProviderIdentity::new(
            tenant_id,
            "upload",
            &project_id.to_string(),
            &format!("{}#{}", self.source_label, &self.raw_sha256[..16]),
        );
        let content = serde_json::json!({
            "source_label": self.source_label,
            "detected_format": self.detected_format,
            "raw_sha256": self.raw_sha256,
            "raw_len": self.raw_len,
            "normalized_text": self.normalized_text,
            "segments": self.segments,
            "uncertain": self.uncertain,
            "active_content_stripped": self.active_content_stripped,
        });
        crate::record::NormalizedItem {
            identity,
            native_version: format!("sha256:{}", self.raw_sha256),
            content_hash: crate::record::NormalizedItem::content_hash_of(&content),
            event_time: self.event_time,
            observed_time: self.observed_time,
            deleted: false,
            title: Some(self.source_label.clone()),
            acl,
            gaps: vec![],
            evidence_url: None,
            content,
        }
    }
}

/// Sanitize a client-supplied filename: strip directories, traversal
/// sequences, control characters and archive-unfriendly characters. The result
/// is a display label only — never used as a filesystem path.
pub fn sanitize_source_label(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name).trim();
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && *c != '\u{0}')
        .collect();
    // Drop traversal sequences, then any leading/trailing dots and spaces that
    // would produce a hidden or path-like label.
    let no_traversal = cleaned.replace("..", "_");
    let trimmed = no_traversal.trim_matches(['.', ' ', '_']).to_string();
    if trimmed.is_empty() {
        "upload".to_string()
    } else if trimmed.len() > 255 {
        trimmed.chars().take(255).collect()
    } else {
        trimmed
    }
}

/// Detect the format from extension + declared media type + magic bytes.
fn detect_format(
    label: &str,
    media_type: Option<&str>,
    bytes: &[u8],
) -> Result<UploadFormat, UploadError> {
    let lower = label.to_ascii_lowercase();
    let ext = lower.rsplit('.').next().unwrap_or("");
    // Magic-byte archive detection wins over extension lies.
    if bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06") {
        return Ok(UploadFormat::Archive); // ZIP (incl. docx/odt/epub)
    }
    if bytes.starts_with(&[0x1f, 0x8b]) {
        return Ok(UploadFormat::Archive); // gzip
    }
    if bytes.len() > 262 && &bytes[257..262] == b"ustar" {
        return Ok(UploadFormat::Archive); // tar
    }
    match ext {
        "zip" | "gz" | "tgz" | "tar" | "docx" | "odt" | "epub" | "7z" | "bz2" | "xz" => {
            Ok(UploadFormat::Archive)
        }
        "vtt" => Ok(UploadFormat::TranscriptVtt),
        "srt" => Ok(UploadFormat::TranscriptSrt),
        "json" => Ok(UploadFormat::TranscriptJson),
        "csv" => Ok(UploadFormat::Csv),
        "html" | "htm" => Ok(UploadFormat::Html),
        "md" | "markdown" => Ok(UploadFormat::Markdown),
        "txt" | "text" | "log" => Ok(UploadFormat::PlainText),
        _ => match media_type.unwrap_or("") {
            m if m.starts_with("text/html") => Ok(UploadFormat::Html),
            m if m.starts_with("text/markdown") => Ok(UploadFormat::Markdown),
            m if m.starts_with("text/csv") => Ok(UploadFormat::Csv),
            m if m.starts_with("text/vtt") => Ok(UploadFormat::TranscriptVtt),
            m if m.starts_with("application/json") => Ok(UploadFormat::TranscriptJson),
            m if m.starts_with("text/plain") => Ok(UploadFormat::PlainText),
            _ => Err(UploadError::UnsupportedFormat),
        },
    }
}

/// Decode bytes to text strictly. Supports UTF-8 (no BOM), UTF-8 BOM,
/// UTF-16LE/BE BOM. Rejects anything that is not valid text (malformed
/// encoding, NUL-laced binary).
fn decode_text(bytes: &[u8]) -> Result<(String, String), UploadError> {
    if bytes.is_empty() {
        return Err(UploadError::Empty);
    }
    let (decoded, encoding) = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        (
            std::str::from_utf8(&bytes[3..]).map_err(|_| UploadError::InvalidEncoding)?,
            "utf-8-bom",
        )
    } else if bytes.starts_with(&[0xFF, 0xFE]) {
        let body = &bytes[2..];
        if !body.len().is_multiple_of(2) {
            return Err(UploadError::InvalidEncoding);
        }
        let (chunks, _) = body.as_chunks::<2>();
        let units: Vec<u16> = chunks.iter().map(|c| u16::from_le_bytes(*c)).collect();
        return String::from_utf16(&units)
            .map(|s| (s, "utf-16le".to_string()))
            .map_err(|_| UploadError::InvalidEncoding);
    } else if bytes.starts_with(&[0xFE, 0xFF]) {
        let body = &bytes[2..];
        if !body.len().is_multiple_of(2) {
            return Err(UploadError::InvalidEncoding);
        }
        let (chunks, _) = body.as_chunks::<2>();
        let units: Vec<u16> = chunks.iter().map(|c| u16::from_be_bytes(*c)).collect();
        return String::from_utf16(&units)
            .map(|s| (s, "utf-16be".to_string()))
            .map_err(|_| UploadError::InvalidEncoding);
    } else {
        (
            std::str::from_utf8(bytes).map_err(|_| UploadError::InvalidEncoding)?,
            "utf-8",
        )
    };
    // Reject NUL / disallowed control characters: binary masquerading as text.
    if decoded
        .chars()
        .any(|c| c == '\u{0}' || (c.is_control() && c != '\n' && c != '\r' && c != '\t'))
    {
        return Err(UploadError::InvalidEncoding);
    }
    Ok((decoded.to_string(), encoding.to_string()))
}

/// Strip active content from HTML/Markdown-ish input, returning (text,
/// had_active_content). Removes script/style/iframe/object/embed bodies
/// entirely, drops all tags, decodes a small set of entities, and neutralizes
/// javascript: / data: URLs.
fn strip_active_content(input: &str) -> (String, bool) {
    let mut active = false;
    let mut out = String::with_capacity(input.len());
    let lower = input.to_ascii_lowercase();
    let bytes = input.as_bytes();
    let mut i = 0usize;
    // Bounds the work done for dangerous tags whose close is never found:
    // each miss scans to the end, so an unbounded loop over `<script>` repeated
    // without `</script>` would be O(n^2) (CPU exhaustion within the size cap).
    let mut unclosed_dangerous = 0usize;
    const MAX_UNCLOSED_DANGEROUS: usize = 16;
    while i < input.len() {
        if bytes[i] == b'<' {
            // Find the matching tag end.
            let Some(rel_end) = input[i..].find('>') else {
                // Unterminated tag: drop the remainder (defensive).
                active = true;
                break;
            };
            let tag_end = i + rel_end;
            let tag = lower[i..=tag_end].to_string();
            let tag_name: String = tag
                .trim_start_matches('<')
                .trim_start_matches('/')
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric())
                .collect();
            let is_dangerous = matches!(
                tag_name.as_str(),
                "script"
                    | "style"
                    | "iframe"
                    | "object"
                    | "embed"
                    | "svg"
                    | "link"
                    | "meta"
                    | "base"
            );
            if is_dangerous {
                active = true;
                let close = format!("</{tag_name}");
                // Skip the entire element body when a matching close exists.
                if !tag.starts_with("</") {
                    if let Some(close_rel) = lower[tag_end + 1..].find(&close) {
                        let after = tag_end + 1 + close_rel;
                        let end = input[after..]
                            .find('>')
                            .map(|r| after + r + 1)
                            .unwrap_or(input.len());
                        i = end;
                        continue;
                    }
                    // No matching close: do not rescan the whole remainder for
                    // every tag. After a small bound, drop the rest defensively.
                    unclosed_dangerous += 1;
                    if unclosed_dangerous >= MAX_UNCLOSED_DANGEROUS {
                        break;
                    }
                }
            }
            if (tag.contains("src=") || tag.contains("href=") || tag.contains("on"))
                && (tag.contains("javascript:") || tag.contains("data:") || tag.contains(" on"))
            {
                active = true;
            }
            i = tag_end + 1;
            // Newlines from block tags keep readability without preserving markup.
            if matches!(
                tag_name.as_str(),
                "p" | "div" | "br" | "li" | "tr" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
            ) {
                out.push('\n');
            }
            continue;
        }
        // Decode a minimal, safe entity set; unknown entities are literal.
        // NOTE: `<` and `>` are deliberately NOT decoded. Decoding them after
        // tag stripping would reintroduce live markup (e.g. `&lt;script&gt;`
        // becoming literal `<script>` in normalized text), which a downstream
        // consumer that renders this text as HTML would execute.
        if bytes[i] == b'&' {
            if let Some(semi) = input[i..].find(';').filter(|&p| p <= 10) {
                let entity = &input[i + 1..i + semi];
                let decoded = match entity {
                    "amp" => Some('&'),
                    "quot" => Some('"'),
                    "apos" | "#39" => Some('\''),
                    "nbsp" => Some(' '),
                    _ => None,
                };
                if let Some(ch) = decoded {
                    out.push(ch);
                    i += semi + 1;
                    continue;
                }
            }
        }
        // Markdown emphasis/heading markers are inert markup, not active content.
        let ch = input[i..].chars().next().unwrap();
        if !matches!(ch, '*' | '_' | '`' | '#') {
            out.push(ch);
        }
        i += ch.len_utf8();
    }
    (out, active)
}

fn collapse_blank_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blank_run = 0;
    for line in text.lines() {
        let trimmed = line.trim_end();
        if trimmed.trim().is_empty() {
            blank_run += 1;
            if blank_run > 1 {
                continue;
            }
        } else {
            blank_run = 0;
        }
        out.push_str(trimmed);
        out.push('\n');
    }
    out.trim_end().to_string()
}

fn ms_from_timestamp(ts: &str) -> Option<u64> {
    // Accept HH:MM:SS.mmm, MM:SS.mmm, or HH:MM:SS,mmm (SRT comma).
    let ts = ts.replace(',', ".");
    let parts: Vec<&str> = ts.split(':').collect();
    let (h, m, s) = match parts.len() {
        3 => (
            parts[0].parse::<u64>().ok()?,
            parts[1].parse::<u64>().ok()?,
            parts[2].parse::<f64>().ok()?,
        ),
        2 => (
            0,
            parts[0].parse::<u64>().ok()?,
            parts[1].parse::<f64>().ok()?,
        ),
        _ => return None,
    };
    Some(h * 3_600_000 + m * 60_000 + (s * 1000.0).round() as u64)
}

/// Parse a WebVTT transcript: cues, optional `<v Speaker>` voice tags.
fn parse_vtt(
    text: &str,
    limits: &UploadLimits,
) -> Result<(String, Vec<TranscriptSegment>), UploadError> {
    let mut segments = Vec::new();
    let mut normalized = String::new();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        if line.contains("-->") {
            let mut parts = line.split("-->");
            let start = parts
                .next()
                .map(|s| ms_from_timestamp(s.trim()))
                .unwrap_or(None);
            let end = parts
                .next()
                .map(|s| ms_from_timestamp(s.split_whitespace().next().unwrap_or("")))
                .unwrap_or(None);
            let mut body = String::new();
            while let Some(next) = lines.peek() {
                if next.trim().is_empty() || next.contains("-->") {
                    break;
                }
                body.push_str(next);
                body.push(' ');
                lines.next();
            }
            let body = body.trim().to_string();
            let (speaker, text_only) = extract_speaker(&body);
            if !text_only.is_empty() {
                normalized.push_str(&text_only);
                normalized.push('\n');
                segments.push(TranscriptSegment {
                    start_ms: start,
                    end_ms: end,
                    speaker,
                    text: text_only,
                    confidence: None,
                });
            }
        }
    }
    if segments.len() > limits.max_segments {
        return Err(UploadError::ParserLimit {
            reason: "too many transcript segments".into(),
        });
    }
    Ok((normalized, segments))
}

/// Extract a leading `Speaker:` or `<v Speaker>` label without inventing one.
fn extract_speaker(body: &str) -> (Option<String>, String) {
    let mut s = body.trim().to_string();
    let mut speaker = None;
    if let Some(rest) = s.strip_prefix("<v ") {
        if let Some(end) = rest.find('>') {
            let name = rest[..end].trim().to_string();
            if !name.is_empty() {
                speaker = Some(name);
            }
            s = rest[end + 1..].trim().to_string();
        }
    } else if let Some(colon) = s.find(':') {
        let candidate = &s[..colon];
        if !candidate.is_empty()
            && candidate.len() <= 64
            && candidate
                .chars()
                .all(|c| c.is_alphanumeric() || c == ' ' || c == '-' || c == '_' || c == '.')
        {
            speaker = Some(candidate.trim().to_string());
            s = s[colon + 1..].trim().to_string();
        }
    }
    (speaker, s)
}

/// Parse SRT (numeric index lines + timestamps + speaker-prefixed text).
fn parse_srt(
    text: &str,
    limits: &UploadLimits,
) -> Result<(String, Vec<TranscriptSegment>), UploadError> {
    let mut segments = Vec::new();
    let mut normalized = String::new();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        if line.contains("-->") {
            let mut parts = line.split("-->");
            let start = parts
                .next()
                .map(|s| ms_from_timestamp(s.trim()))
                .unwrap_or(None);
            let end = parts
                .next()
                .map(|s| ms_from_timestamp(s.trim()))
                .unwrap_or(None);
            let mut body = String::new();
            while let Some(next) = lines.peek() {
                if next.trim().is_empty() {
                    break;
                }
                body.push_str(next);
                body.push(' ');
                lines.next();
            }
            let body = body.trim().to_string();
            let (speaker, text_only) = extract_speaker(&body);
            if !text_only.is_empty() {
                normalized.push_str(&text_only);
                normalized.push('\n');
                segments.push(TranscriptSegment {
                    start_ms: start,
                    end_ms: end,
                    speaker,
                    text: text_only,
                    confidence: None,
                });
            }
        }
    }
    if segments.len() > limits.max_segments {
        return Err(UploadError::ParserLimit {
            reason: "too many transcript segments".into(),
        });
    }
    Ok((normalized, segments))
}

/// Parse a JSON transcript: `{"segments":[{start|start_ms,end,speaker,text,confidence}]}`.
/// A missing confidence marks the transcript uncertain (never assumed exact).
fn parse_transcript_json(
    text: &str,
    limits: &UploadLimits,
) -> Result<(String, Vec<TranscriptSegment>, bool, Option<String>), UploadError> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|_| UploadError::InvalidEncoding)?;
    let arr = value
        .get("segments")
        .and_then(|v| v.as_array())
        .ok_or(UploadError::UnsupportedFormat)?;
    if arr.len() > limits.max_segments {
        return Err(UploadError::ParserLimit {
            reason: "too many transcript segments".into(),
        });
    }
    let mut segments = Vec::new();
    let mut normalized = String::new();
    let mut any_uncertain = false;
    for seg in arr {
        let start = seg
            .get("start_ms")
            .or_else(|| seg.get("start"))
            .and_then(|v| v.as_f64())
            .map(|v| v as u64);
        let end = seg
            .get("end_ms")
            .or_else(|| seg.get("end"))
            .and_then(|v| v.as_f64())
            .map(|v| v as u64);
        let speaker = seg
            .get("speaker")
            .and_then(|v| v.as_str())
            .map(String::from);
        let text_only = seg
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let confidence = seg
            .get("confidence")
            .and_then(|v| v.as_f64())
            .map(|v| v as f32);
        if confidence.map(|c| c < 1.0).unwrap_or(true) {
            any_uncertain = true;
        }
        if !text_only.is_empty() {
            normalized.push_str(&text_only);
            normalized.push('\n');
        }
        segments.push(TranscriptSegment {
            start_ms: start,
            end_ms: end,
            speaker,
            text: text_only,
            confidence,
        });
    }
    Ok((
        normalized,
        segments,
        any_uncertain,
        if any_uncertain {
            Some("source did not assert full transcript confidence".into())
        } else {
            None
        },
    ))
}

/// Inspect a ZIP central directory WITHOUT extracting: detects traversal
/// entry names and declared decompression exhaustion, then rejects.
fn inspect_zip(bytes: &[u8], limits: &UploadLimits) -> Result<(), UploadError> {
    // EOCD signature 0x06054b50, scanned from the end (max comment 64KiB).
    let scan_start = bytes.len().saturating_sub(65_557);
    let eocd = bytes[scan_start..]
        .windows(4)
        .rposition(|w| w == b"PK\x05\x06")
        .map(|p| scan_start + p);
    let Some(eocd) = eocd else {
        return Err(UploadError::ArchiveRejected {
            reason: "zip end-of-central-directory not found".into(),
        });
    };
    if eocd + 22 > bytes.len() {
        return Err(UploadError::ArchiveRejected {
            reason: "truncated zip directory".into(),
        });
    }
    let read_u16 = |off: usize| u16::from_le_bytes([bytes[off], bytes[off + 1]]) as usize;
    let read_u32 = |off: usize| {
        u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]]) as usize
    };
    let entry_count = read_u16(eocd + 10);
    if entry_count > limits.max_zip_entries {
        return Err(UploadError::ParserLimit {
            reason: "archive has too many entries".into(),
        });
    }
    let cd_offset = read_u32(eocd + 16);
    let mut cursor = cd_offset;
    let mut total_uncompressed: u64 = 0;
    let mut total_compressed: u64 = 0;
    for _ in 0..entry_count {
        if cursor + 46 > bytes.len() || &bytes[cursor..cursor + 4] != b"PK\x01\x02" {
            return Err(UploadError::ArchiveRejected {
                reason: "malformed zip central directory".into(),
            });
        }
        let method = read_u16(cursor + 10);
        let compressed = read_u32(cursor + 20) as u64;
        let uncompressed = read_u32(cursor + 24) as u64;
        let name_len = read_u16(cursor + 28);
        let extra_len = read_u16(cursor + 30);
        let comment_len = read_u16(cursor + 32);
        let name_start = cursor + 46;
        if name_start + name_len > bytes.len() {
            return Err(UploadError::ArchiveRejected {
                reason: "zip entry name out of bounds".into(),
            });
        }
        let name = String::from_utf8_lossy(&bytes[name_start..name_start + name_len]).to_string();
        // Path traversal: absolute, drive-letter, backslash, or `..` segment.
        let normalized_name = name.replace('\\', "/");
        let is_abs = normalized_name.starts_with('/')
            || normalized_name.starts_with("//")
            || normalized_name.chars().nth(1) == Some(':');
        let has_dotdot = normalized_name
            .split('/')
            .any(|seg| seg == ".." || seg == ".");
        if is_abs || has_dotdot {
            return Err(UploadError::ZipTraversal);
        }
        total_uncompressed = total_uncompressed.saturating_add(uncompressed);
        total_compressed = total_compressed.saturating_add(compressed);
        // Compression method 0 = stored; >0 counts toward the ratio.
        let _ = method;
        cursor = name_start + name_len + extra_len + comment_len;
    }
    if total_uncompressed > limits.max_zip_total_uncompressed {
        return Err(UploadError::DecompressionExhaustion);
    }
    let ratio = if total_compressed == 0 {
        total_uncompressed
    } else {
        total_uncompressed / total_compressed.max(1)
    };
    if ratio > limits.max_zip_ratio {
        return Err(UploadError::DecompressionExhaustion);
    }
    Err(UploadError::ArchiveRejected {
        reason: "archive containers are not accepted; upload files individually".into(),
    })
}

/// Parse one uploaded file safely. No I/O, no extraction, no interpretation
/// beyond the bounded formats above.
pub fn parse_upload(
    filename: &str,
    declared_media_type: Option<&str>,
    bytes: &[u8],
    limits: &UploadLimits,
) -> Result<UploadOutcome, UploadError> {
    if bytes.is_empty() {
        return Err(UploadError::Empty);
    }
    if bytes.len() > limits.max_bytes {
        return Err(UploadError::TooLarge);
    }
    let source_label = sanitize_source_label(filename);
    let format = detect_format(&source_label, declared_media_type, bytes)?;
    if format == UploadFormat::Archive {
        inspect_zip(bytes, limits)?; // always returns Err (precise reason)
        unreachable!("inspect_zip always rejects");
    }
    let (text, encoding) = decode_text(bytes)?;
    // MAX remaining budget guard before expensive normalization.
    if text.chars().count() > limits.max_text_chars {
        return Err(UploadError::ParserLimit {
            reason: "normalized text exceeds the character limit".into(),
        });
    }

    let mut active_content_stripped = false;
    let mut uncertain = false;
    let mut uncertainty_reason = None;
    let mut segments: Vec<TranscriptSegment> = Vec::new();
    // Source-provided event time is not inferred here; unknown stays unknown.
    let event_time: Option<DateTime<Utc>> = None;

    let normalized_text = match format {
        UploadFormat::TranscriptVtt => {
            let (t, s) = parse_vtt(&text, limits)?;
            segments = s;
            t
        }
        UploadFormat::TranscriptSrt => {
            let (t, s) = parse_srt(&text, limits)?;
            segments = s;
            t
        }
        UploadFormat::TranscriptJson => {
            let (t, s, u, r) = parse_transcript_json(&text, limits)?;
            segments = s;
            uncertain = u;
            uncertainty_reason = r;
            t
        }
        UploadFormat::Html | UploadFormat::Markdown => {
            let (t, active) = strip_active_content(&text);
            active_content_stripped = active;
            t
        }
        UploadFormat::PlainText
        | UploadFormat::Csv
        | UploadFormat::Archive
        | UploadFormat::Document => text,
    };

    // Transcripts without any timing/confidence signal are uncertain by
    // nature (e.g. a raw transcript with no source confidence): label them.
    if matches!(
        format,
        UploadFormat::TranscriptVtt | UploadFormat::TranscriptSrt
    ) && segments.iter().all(|s| s.confidence.is_none())
    {
        uncertain = true;
        uncertainty_reason = Some("transcript carries no source confidence signal".into());
    }

    let normalized_text = collapse_blank_lines(&normalized_text);
    if normalized_text.chars().count() > limits.max_text_chars {
        return Err(UploadError::ParserLimit {
            reason: "normalized text exceeds the character limit".into(),
        });
    }

    Ok(UploadOutcome {
        source_label,
        declared_media_type: declared_media_type.map(String::from),
        detected_format: format,
        raw_sha256: UploadOutcome::sha256_of(bytes),
        raw_len: bytes.len(),
        normalized_text,
        segments,
        active_content_stripped,
        uncertain,
        uncertainty_reason,
        decoded_encoding: encoding,
        observed_time: Utc::now(),
        event_time,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a minimal but structurally valid ZIP for parser tests:
    /// [central directory entries][EOCD]. The inspector reads only the central
    /// directory, so local file headers are unnecessary for these tests.
    fn build_zip(entries: &[(&str, u32, u32)]) -> Vec<u8> {
        let mut cd: Vec<u8> = Vec::new();
        for (name, uncompressed, compressed) in entries {
            cd.extend_from_slice(b"PK\x01\x02");
            cd.extend_from_slice(&[0u8; 4]); // version made by / needed
            cd.extend_from_slice(&0u16.to_le_bytes()); // flags
            cd.extend_from_slice(&8u16.to_le_bytes()); // method deflate
            cd.extend_from_slice(&0u16.to_le_bytes()); // mod time
            cd.extend_from_slice(&0u16.to_le_bytes()); // mod date
            cd.extend_from_slice(&0u32.to_le_bytes()); // crc32
            cd.extend_from_slice(&compressed.to_le_bytes());
            cd.extend_from_slice(&uncompressed.to_le_bytes());
            cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes()); // extra len
            cd.extend_from_slice(&0u16.to_le_bytes()); // comment len
            cd.extend_from_slice(&0u16.to_le_bytes()); // disk start
            cd.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
            cd.extend_from_slice(&0u32.to_le_bytes()); // external attrs
            cd.extend_from_slice(&0u32.to_le_bytes()); // local header offset
            cd.extend_from_slice(name.as_bytes());
        }
        let cd_offset = 0u32;
        let cd_size = cd.len() as u32;
        let mut eocd: Vec<u8> = Vec::new();
        eocd.extend_from_slice(b"PK\x05\x06");
        eocd.extend_from_slice(&0u16.to_le_bytes()); // disk number
        eocd.extend_from_slice(&0u16.to_le_bytes()); // cd start disk
        eocd.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        eocd.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        eocd.extend_from_slice(&cd_size.to_le_bytes());
        eocd.extend_from_slice(&cd_offset.to_le_bytes());
        eocd.extend_from_slice(&0u16.to_le_bytes()); // comment len
        cd.extend_from_slice(&eocd);
        cd
    }

    fn limits() -> UploadLimits {
        UploadLimits {
            max_bytes: 4096,
            max_text_chars: 4096,
            max_segments: 100,
            max_zip_entries: 10,
            max_zip_total_uncompressed: 4096,
            max_zip_ratio: 10,
        }
    }

    #[test]
    fn markdown_parses_and_hash_matches_exact_bytes() {
        let raw = b"# Title\n\nBody **bold**";
        let out = parse_upload("notes.md", None, raw, &limits()).unwrap();
        assert_eq!(out.detected_format, UploadFormat::Markdown);
        assert!(out.normalized_text.contains("Title"));
        assert_eq!(out.raw_sha256, UploadOutcome::sha256_of(raw));
        assert_eq!(out.raw_len, raw.len());
    }

    #[test]
    fn script_html_is_stripped_and_labeled_no_active_content() {
        let raw =
            br#"<h1>Hi</h1><script>alert('xss')</script><p>Body</p><img src=x onerror=alert(1)>"#;
        let out = parse_upload("page.html", None, raw, &limits()).unwrap();
        assert!(
            out.active_content_stripped,
            "active content must be flagged"
        );
        assert!(
            !out.normalized_text.contains("alert"),
            "script body must be dropped"
        );
        assert!(!out.normalized_text.contains("onerror"));
        assert!(!out.normalized_text.contains("<"));
        assert!(out.normalized_text.contains("Hi"));
        assert!(out.normalized_text.contains("Body"));
    }

    #[test]
    fn escaped_markup_never_becomes_active_content() {
        // Regression: decoding &lt;/&gt; after tag stripping would turn escaped
        // markup into literal `<script>` in normalized text, which a downstream
        // HTML renderer would execute. `<`/`>` must never appear in output.
        let raw = br"&lt;script&gt;alert(1)&lt;/script&gt; and &amp; text";
        let out = parse_upload("esc.html", None, raw, &limits()).unwrap();
        assert!(!out.normalized_text.contains('<'));
        assert!(!out.normalized_text.contains('>'));
        assert!(out.normalized_text.contains('&'), "amp still decodes");
        assert!(
            out.normalized_text.contains("alert(1)"),
            "escaped text is preserved as inert text"
        );
    }

    #[test]
    fn repeated_unclosed_dangerous_tags_terminate() {
        // Regression: an unbounded "find matching close" loop over many
        // unterminated `<script>` tags is O(n^2) and can exhaust CPU within the
        // size cap. 200k tags (~1.6 MB) must terminate promptly.
        let big_limits = UploadLimits {
            max_bytes: 4 * 1024 * 1024,
            max_text_chars: 4 * 1024 * 1024,
            ..limits()
        };
        let input = "<script>".repeat(200_000);
        let out = parse_upload("flood.html", None, input.as_bytes(), &big_limits).unwrap();
        assert!(out.active_content_stripped);
        assert!(!out.normalized_text.contains('<'));
    }

    #[test]
    fn oversized_input_rejected() {
        let big = vec![b'a'; 5000];
        assert_eq!(
            parse_upload("big.txt", None, &big, &limits()).unwrap_err(),
            UploadError::TooLarge
        );
    }

    #[test]
    fn malformed_encoding_rejected() {
        // Invalid UTF-8 sequence.
        let bad = b"valid \xFF\xFE\xFA start";
        assert_eq!(
            parse_upload("bad.txt", None, bad, &limits()).unwrap_err(),
            UploadError::InvalidEncoding
        );
        // NUL-laced binary masquerading as text.
        let nul = b"text\x00more";
        assert_eq!(
            parse_upload("nul.txt", None, nul, &limits()).unwrap_err(),
            UploadError::InvalidEncoding
        );
    }

    #[test]
    fn utf16_bom_is_decoded() {
        let mut bytes = vec![0xFF, 0xFE];
        for u in "Hello".encode_utf16() {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
        let out = parse_upload("u16.txt", None, &bytes, &limits()).unwrap();
        assert_eq!(out.decoded_encoding, "utf-16le");
        assert!(out.normalized_text.contains("Hello"));
    }

    #[test]
    fn vtt_preserves_timestamps_and_speakers_and_labels_uncertainty() {
        let vtt = "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\n<v Alice>Hello there\n\n00:00:03.000 --> 00:00:05.000\n<v Bob>Hi Alice\n";
        let out = parse_upload("meeting.vtt", None, vtt.as_bytes(), &limits()).unwrap();
        assert_eq!(out.segments.len(), 2);
        assert_eq!(out.segments[0].speaker.as_deref(), Some("Alice"));
        assert_eq!(out.segments[0].start_ms, Some(1000));
        assert_eq!(out.segments[0].end_ms, Some(3000));
        assert_eq!(out.segments[1].speaker.as_deref(), Some("Bob"));
        assert!(out.uncertain, "no confidence signal -> labeled uncertain");
        assert!(out.uncertainty_reason.is_some());
    }

    #[test]
    fn srt_speaker_prefix_is_preserved() {
        let srt = "1\n00:00:00,500 --> 00:00:02,000\nCarol: Hello\n\n2\n00:00:02,000 --> 00:00:03,000\nDone\n";
        let out = parse_upload("cap.srt", None, srt.as_bytes(), &limits()).unwrap();
        assert_eq!(out.segments.len(), 2);
        assert_eq!(out.segments[0].speaker.as_deref(), Some("Carol"));
        assert_eq!(out.segments[0].start_ms, Some(500));
        assert!(out.normalized_text.contains("Hello"));
    }

    #[test]
    fn json_transcript_confidence_below_one_is_uncertain() {
        let json =
            r#"{"segments":[{"start":0,"end":1000,"speaker":"A","text":"hi","confidence":0.7}]}"#;
        let out = parse_upload("t.json", None, json.as_bytes(), &limits()).unwrap();
        assert!(out.uncertain);
        assert_eq!(out.segments[0].speaker.as_deref(), Some("A"));
        assert_eq!(out.segments[0].confidence, Some(0.7));
    }

    #[test]
    fn zip_path_traversal_is_rejected() {
        let zip = build_zip(&[("../../etc/passwd", 100, 50)]);
        assert_eq!(
            parse_upload("evil.zip", None, &zip, &limits()).unwrap_err(),
            UploadError::ZipTraversal
        );
        // Absolute path variant.
        let zip = build_zip(&[("/etc/shadow", 10, 5)]);
        assert_eq!(
            parse_upload("evil2.zip", None, &zip, &limits()).unwrap_err(),
            UploadError::ZipTraversal
        );
    }

    #[test]
    fn decompression_exhaustion_is_rejected() {
        // Declared uncompressed far beyond the limit.
        let zip = build_zip(&[("bomb.txt", 10_000_000, 100)]);
        assert_eq!(
            parse_upload("bomb.zip", None, &zip, &limits()).unwrap_err(),
            UploadError::DecompressionExhaustion
        );
        // Ratio-based bomb within the absolute limit.
        let zip = build_zip(&[("ratio.txt", 4000, 10)]);
        assert_eq!(
            parse_upload("ratio.zip", None, &zip, &limits()).unwrap_err(),
            UploadError::DecompressionExhaustion
        );
    }

    #[test]
    fn safe_zip_is_still_rejected_as_unsupported_container() {
        let zip = build_zip(&[("ok.txt", 100, 50)]);
        assert!(matches!(
            parse_upload("ok.zip", None, &zip, &limits()).unwrap_err(),
            UploadError::ArchiveRejected { .. }
        ));
    }

    #[test]
    fn docx_magic_is_treated_as_archive_not_parsed() {
        let mut bytes = b"PK\x03\x04".to_vec();
        bytes.extend_from_slice(&[0u8; 64]);
        assert!(matches!(
            parse_upload("report.docx", None, &bytes, &limits()).unwrap_err(),
            UploadError::ArchiveRejected { .. } | UploadError::ZipTraversal
        ));
    }

    #[test]
    fn gzip_magic_is_rejected_as_archive() {
        let bytes = [0x1f, 0x8b, 0x08, 0x00, 0x00];
        assert!(matches!(
            parse_upload("data.gz", None, &bytes, &limits()).unwrap_err(),
            UploadError::ArchiveRejected { .. }
        ));
    }

    #[test]
    fn source_label_sanitized_against_traversal() {
        assert_eq!(sanitize_source_label("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_source_label("a/b\\c.txt"), "c.txt");
        assert_eq!(sanitize_source_label("..."), "upload");
        assert_eq!(sanitize_source_label(""), "upload");
        assert!(!sanitize_source_label("..\\..\\x").contains(".."));
    }

    #[test]
    fn unsupported_format_rejected() {
        assert_eq!(
            parse_upload("image.png", Some("image/png"), b"\x89PNG\r\n", &limits()).unwrap_err(),
            UploadError::UnsupportedFormat
        );
    }

    #[test]
    fn normalized_item_identity_is_idempotent_for_identical_bytes() {
        use korestra_domain::{ProjectId, TenantId};
        let raw = b"same content";
        let a = parse_upload("a.txt", None, raw, &limits()).unwrap();
        let b = parse_upload("a.txt", None, raw, &limits()).unwrap();
        let acl = crate::record::AclSnapshot {
            visibility: crate::record::AclVisibility::Private,
            allowed: vec![],
            incomplete: false,
        };
        // Same tenant + project + identical bytes => identical identity.
        let tenant = TenantId::new();
        let project = ProjectId::new();
        let ia = a.to_normalized_item(tenant, project, acl.clone());
        let ib = b.to_normalized_item(tenant, project, acl);
        assert_eq!(ia.identity.namespaced_key(), ib.identity.namespaced_key());
        assert_eq!(ia.content_hash, ib.content_hash);
    }
}
