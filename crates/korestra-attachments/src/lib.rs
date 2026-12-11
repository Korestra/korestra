// SPDX-License-Identifier: Apache-2.0
//! What Korestra reads out of a file a person attaches to a chat.
//!
//! Deterministic, no model, nothing written to disk: text that decodes as
//! text; a PDF's text layer and page count; the text of Word, PowerPoint,
//! Excel and OpenDocument files; a zip's listing (and any text entry on
//! request); images made fit for a model (PNG/JPEG/GIF/WebP, at most 2 048 px
//! a side and 4 MiB). Audio and video are recognised and kept as they are.
//! Anything else is binary: name, type and size.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What a file is, for the person and for the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Text,
    /// PDF, Word, PowerPoint, Excel, OpenDocument.
    Document,
    Image,
    Audio,
    Video,
    Archive,
    Binary,
}

impl Kind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Kind::Text => "text",
            Kind::Document => "document",
            Kind::Image => "image",
            Kind::Audio => "audio",
            Kind::Video => "video",
            Kind::Archive => "archive",
            Kind::Binary => "binary",
        }
    }
}

/// Bounds on what is read.
#[derive(Debug, Clone)]
pub struct Limits {
    pub max_text_chars: usize,
    pub image_max_side: u32,
    pub image_max_bytes: usize,
    pub zip_max_entries: usize,
    pub zip_max_entry_bytes: u64,
    pub zip_max_ratio: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_text_chars: 4_000_000,
            image_max_side: 2_048,
            image_max_bytes: 4 * 1024 * 1024,
            zip_max_entries: 2_000,
            zip_max_entry_bytes: 10 * 1024 * 1024,
            zip_max_ratio: 200,
        }
    }
}

/// A file as read.
#[derive(Debug, Clone, PartialEq)]
pub struct Prepared {
    /// The file name reduced to a safe one (no path, no control characters).
    pub name: String,
    /// The type it really is, as far as its bytes and name tell.
    pub media_type: String,
    pub kind: Kind,
    /// What `pdf` / `docx` / `xlsx` / `png` … the format is.
    pub format: String,
    /// The text read out of it, when there is any.
    pub text: Option<String>,
    /// Why there is no text, or what about it to know (cut, scanned, …).
    pub note: Option<String>,
    /// An image made fit for a model, when the original is not: its bytes
    /// and type.
    pub model_bytes: Option<(Vec<u8>, String)>,
    /// Pages, sheets, slides, width and height, entries — what was found.
    pub meta: Value,
}

/// Read a file. Never fails: what cannot be read is said in `note`.
pub fn prepare(name: &str, declared_type: Option<&str>, bytes: &[u8], limits: &Limits) -> Prepared {
    let name = safe_name(name);
    let ext = extension(&name);
    let mut f = Prepared {
        name,
        media_type: "application/octet-stream".into(),
        kind: Kind::Binary,
        format: ext.clone(),
        text: None,
        note: None,
        model_bytes: None,
        meta: Value::Object(Default::default()),
    };
    if bytes.is_empty() {
        f.note = Some("the file is empty".into());
        return f;
    }
    match sniff(bytes, &ext) {
        Some(Sniffed::Pdf) => pdf(&mut f, bytes, limits),
        Some(Sniffed::Zip) => zipped(&mut f, bytes, limits),
        Some(Sniffed::OleOffice) => ole(&mut f, bytes, limits),
        Some(Sniffed::Image(media_type, format)) => {
            picture(&mut f, bytes, media_type, format, limits)
        }
        Some(Sniffed::Media(kind, media_type, format)) => {
            f.kind = kind;
            f.media_type = media_type.into();
            f.format = format.into();
        }
        Some(Sniffed::Unopened(what)) => {
            f.note = Some(format!(
                "{what} cannot be opened here; send a .zip, or the files themselves"
            ));
        }
        None => match decode_text(bytes) {
            Some(text) => textual(&mut f, bytes, text, declared_type, limits),
            None => {
                f.note = Some("binary file: only its name, type and size are known".into());
                if let Some(t) = declared_type.filter(|t| !t.trim().is_empty()) {
                    f.media_type = t.trim().to_string();
                }
            }
        },
    }
    f
}

/// The text of one entry of a zip, by its path: bounded, ratio-checked,
/// never written anywhere.
pub fn zip_entry_text(bytes: &[u8], path: &str, limits: &Limits) -> Result<String, String> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|e| format!("not a readable zip: {e}"))?;
    let wanted = path.trim().trim_start_matches('/');
    let mut entry = archive
        .by_name(wanted)
        .map_err(|_| format!("no entry {wanted} in the archive"))?;
    if entry.is_dir() {
        return Err(format!("{wanted} is a folder"));
    }
    let size = entry.size();
    if size > limits.zip_max_entry_bytes {
        return Err(format!(
            "{wanted} is {size} bytes, more than the {} read from one entry",
            limits.zip_max_entry_bytes
        ));
    }
    let ratio = size / entry.compressed_size().max(1);
    if ratio > limits.zip_max_ratio {
        return Err(format!(
            "{wanted} has a compression ratio of {ratio}, past {}: refused",
            limits.zip_max_ratio
        ));
    }
    let mut buf = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::Read::take(&mut entry, limits.zip_max_entry_bytes + 1),
        &mut buf,
    )
    .map_err(|e| format!("{wanted} could not be read: {e}"))?;
    if buf.len() as u64 > limits.zip_max_entry_bytes {
        return Err(format!(
            "{wanted} exceeds {} uncompressed bytes: refused",
            limits.zip_max_entry_bytes
        ));
    }
    let text = decode_text(&buf).ok_or_else(|| format!("{wanted} is not text"))?;
    Ok(cut(text, limits.max_text_chars).0)
}

/// Validate zip archive entry counts, compression ratios, and cumulative
/// uncompressed bytes before handing ZIP-based Office workbooks (`.xlsx`/`.ods`)
/// to third-party parsers.
fn check_zip_limits(bytes: &[u8], limits: &Limits) -> Result<(), String> {
    if !bytes.starts_with(b"PK\x03\x04") {
        return Ok(());
    }
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|e| format!("malformed zip archive: {e}"))?;
    let max_entries = limits.zip_max_entries.max(512);
    if archive.len() > max_entries {
        return Err(format!("archive has too many entries ({})", archive.len()));
    }
    let max_entry = limits.zip_max_entry_bytes * 4;
    let max_total = limits.zip_max_entry_bytes * 8;
    let mut total: u64 = 0;
    for i in 0..archive.len() {
        let entry = archive
            .by_index_raw(i)
            .map_err(|e| format!("unreadable archive entry: {e}"))?;
        let size = entry.size();
        let ratio = size / entry.compressed_size().max(1);
        if size > max_entry || ratio > limits.zip_max_ratio {
            return Err(format!(
                "archive entry {} is too large or compressed (ratio {ratio})",
                entry.name().unwrap_or_default()
            ));
        }
        total = total.saturating_add(size);
        if total > max_total {
            return Err("archive uncompressed size exceeds safety limit".into());
        }
    }
    Ok(())
}

enum Sniffed {
    Pdf,
    Zip,
    OleOffice,
    Image(&'static str, &'static str),
    Media(Kind, &'static str, &'static str),
    Unopened(&'static str),
}

fn sniff(b: &[u8], ext: &str) -> Option<Sniffed> {
    let at = |i: usize, m: &[u8]| b.len() >= i + m.len() && &b[i..i + m.len()] == m;
    if at(0, b"%PDF-") {
        return Some(Sniffed::Pdf);
    }
    if at(0, b"PK\x03\x04") {
        return Some(Sniffed::Zip);
    }
    if at(0, &[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]) {
        return Some(Sniffed::OleOffice);
    }
    if at(0, b"\x89PNG\r\n\x1a\n") {
        return Some(Sniffed::Image("image/png", "png"));
    }
    if at(0, &[0xFF, 0xD8, 0xFF]) {
        return Some(Sniffed::Image("image/jpeg", "jpeg"));
    }
    if at(0, b"GIF87a") || at(0, b"GIF89a") {
        return Some(Sniffed::Image("image/gif", "gif"));
    }
    if at(0, b"RIFF") && at(8, b"WEBP") {
        return Some(Sniffed::Image("image/webp", "webp"));
    }
    if at(0, b"BM") && b.len() > 26 && matches!(ext, "bmp" | "dib") {
        return Some(Sniffed::Image("image/bmp", "bmp"));
    }
    if at(0, b"II*\x00") || at(0, b"MM\x00*") {
        return Some(Sniffed::Image("image/tiff", "tiff"));
    }
    if at(0, b"RIFF") && at(8, b"WAVE") {
        return Some(Sniffed::Media(Kind::Audio, "audio/wav", "wav"));
    }
    if at(0, b"RIFF") && at(8, b"AVI ") {
        return Some(Sniffed::Media(Kind::Video, "video/x-msvideo", "avi"));
    }
    if at(0, b"ID3") || (b.len() > 2 && b[0] == 0xFF && matches!(b[1], 0xFB | 0xF3 | 0xF2 | 0xFA)) {
        return Some(Sniffed::Media(Kind::Audio, "audio/mpeg", "mp3"));
    }
    if at(0, &[0xFF, 0xF1]) || at(0, &[0xFF, 0xF9]) {
        return Some(Sniffed::Media(Kind::Audio, "audio/aac", "aac"));
    }
    if at(0, b"fLaC") {
        return Some(Sniffed::Media(Kind::Audio, "audio/flac", "flac"));
    }
    if at(0, b"OggS") {
        return Some(if matches!(ext, "ogv") {
            Sniffed::Media(Kind::Video, "video/ogg", "ogv")
        } else {
            Sniffed::Media(Kind::Audio, "audio/ogg", "ogg")
        });
    }
    if at(0, b"FORM") && at(8, b"AIFF") {
        return Some(Sniffed::Media(Kind::Audio, "audio/aiff", "aiff"));
    }
    if at(0, &[0x1A, 0x45, 0xDF, 0xA3]) {
        return Some(match ext {
            "mkv" => Sniffed::Media(Kind::Video, "video/x-matroska", "mkv"),
            "weba" => Sniffed::Media(Kind::Audio, "audio/webm", "webm"),
            _ => Sniffed::Media(Kind::Video, "video/webm", "webm"),
        });
    }
    if at(4, b"ftyp") {
        let brand = b.get(8..12).unwrap_or(b"");
        return Some(match brand {
            b"M4A " | b"M4B " | b"M4P " => Sniffed::Media(Kind::Audio, "audio/mp4", "m4a"),
            b"qt  " => Sniffed::Media(Kind::Video, "video/quicktime", "mov"),
            b"heic" | b"heix" | b"mif1" | b"msf1" | b"avif" => {
                Sniffed::Unopened("a HEIC/AVIF image (convert it to JPEG or PNG)")
            }
            b"3gp4" | b"3gp5" | b"3g2a" => Sniffed::Media(Kind::Video, "video/3gpp", "3gp"),
            _ if matches!(ext, "m4a" | "m4b") => Sniffed::Media(Kind::Audio, "audio/mp4", "m4a"),
            _ => Sniffed::Media(Kind::Video, "video/mp4", "mp4"),
        });
    }
    if at(0, &[0x30, 0x26, 0xB2, 0x75]) {
        return Some(Sniffed::Media(Kind::Video, "video/x-ms-wmv", "wmv"));
    }
    if at(0, b"FLV") {
        return Some(Sniffed::Media(Kind::Video, "video/x-flv", "flv"));
    }
    if at(0, &[0x00, 0x00, 0x01, 0xBA]) || at(0, &[0x00, 0x00, 0x01, 0xB3]) {
        return Some(Sniffed::Media(Kind::Video, "video/mpeg", "mpeg"));
    }
    if at(0, &[0x1F, 0x8B]) {
        return Some(Sniffed::Unopened("a gzip archive"));
    }
    if at(0, b"7z\xBC\xAF\x27\x1C") {
        return Some(Sniffed::Unopened("a 7-Zip archive"));
    }
    if at(0, b"Rar!") {
        return Some(Sniffed::Unopened("a RAR archive"));
    }
    if at(257, b"ustar") {
        return Some(Sniffed::Unopened("a tar archive"));
    }
    if at(0, b"{\\rtf") {
        return None; // RTF is text with control words: read as text.
    }
    None
}

/// The file name without any path, control or reserved characters, at most
/// 160 characters (its extension kept).
pub fn safe_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && !"<>:\"|?*".contains(*c))
        .collect();
    let cleaned = cleaned.trim().trim_matches('.').trim().to_string();
    if cleaned.is_empty() {
        return "file".into();
    }
    if cleaned.chars().count() <= 160 {
        return cleaned;
    }
    let ext = extension(&cleaned);
    let keep = 160 - ext.len().min(20) - 1;
    let stem: String = cleaned.chars().take(keep).collect();
    if ext.is_empty() || ext.len() > 20 {
        cleaned.chars().take(160).collect()
    } else {
        format!("{stem}.{ext}")
    }
}

fn extension(name: &str) -> String {
    name.rsplit_once('.')
        .map(|(_, e)| e.to_lowercase())
        .filter(|e| !e.is_empty() && e.len() <= 10 && e.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or_default()
}

/// Text as it is, when the bytes are text: UTF-8 (a BOM dropped), UTF-16
/// with a BOM, or nearly-UTF-8 with the odd bad byte replaced.
fn decode_text(b: &[u8]) -> Option<String> {
    if let Some(rest) = b.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return Some(String::from_utf8_lossy(rest).into_owned());
    }
    let utf16 = |rest: &[u8], le: bool| {
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| {
                if le {
                    u16::from_le_bytes(*c)
                } else {
                    u16::from_be_bytes(*c)
                }
            })
            .collect();
        String::from_utf16(&units).ok()
    };
    if let Some(rest) = b.strip_prefix(&[0xFF, 0xFE]) {
        return utf16(rest, true);
    }
    if let Some(rest) = b.strip_prefix(&[0xFE, 0xFF]) {
        return utf16(rest, false);
    }
    let head = &b[..b.len().min(8_192)];
    if head.contains(&0) {
        return None;
    }
    let text = match std::str::from_utf8(b) {
        Ok(t) => t.to_string(),
        Err(_) => {
            let lossy = String::from_utf8_lossy(b).into_owned();
            let bad = lossy.chars().filter(|c| *c == '\u{FFFD}').count();
            if bad * 100 > lossy.chars().count().max(1) {
                return None;
            }
            lossy
        }
    };
    let control = text
        .chars()
        .take(8_192)
        .filter(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t' | '\x0c'))
        .count();
    (control * 50 <= text.chars().take(8_192).count().max(1)).then_some(text)
}

/// At most `max` characters, and whether it was cut.
fn cut(text: String, max: usize) -> (String, bool) {
    if text.chars().count() <= max {
        (text, false)
    } else {
        (text.chars().take(max).collect(), true)
    }
}

fn set_text(f: &mut Prepared, text: String, limits: &Limits) {
    let (text, was_cut) = cut(text, limits.max_text_chars);
    if was_cut {
        f.note = Some(format!(
            "only the first {} characters were read",
            limits.max_text_chars
        ));
    }
    f.meta["characters"] = Value::from(text.chars().count());
    f.text = Some(text);
}

fn text_media_type(ext: &str) -> &'static str {
    match ext {
        "md" | "markdown" => "text/markdown",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "json" | "jsonl" | "ndjson" | "ipynb" => "application/json",
        "yaml" | "yml" => "application/yaml",
        "xml" | "xsd" | "plist" => "application/xml",
        "html" | "htm" | "xhtml" => "text/html",
        "svg" => "image/svg+xml",
        "vtt" => "text/vtt",
        "srt" => "application/x-subrip",
        "rtf" => "application/rtf",
        _ => "text/plain",
    }
}

fn textual(f: &mut Prepared, bytes: &[u8], text: String, declared: Option<&str>, limits: &Limits) {
    let ext = extension(&f.name);
    f.kind = Kind::Text;
    f.media_type = text_media_type(&ext).into();
    if f.media_type == "text/plain" {
        if let Some(t) = declared
            .map(|t| t.split(';').next().unwrap_or("").trim().to_lowercase())
            .filter(|t| t.starts_with("text/") && t != "text/html")
        {
            f.media_type = t;
        }
    }
    let looks_html = {
        let head: String = text.chars().take(512).collect::<String>().to_lowercase();
        head.trim_start().starts_with("<!doctype html") || head.trim_start().starts_with("<html")
    };
    if f.media_type == "text/html" || looks_html {
        f.media_type = "text/html".into();
        // Read inert: scripts, styles and handlers never reach the text.
        let limits_up = korestra_connectors::upload::UploadLimits::default();
        let name = if ext == "html" || ext == "htm" {
            f.name.clone()
        } else {
            format!("{}.html", f.name)
        };
        if let Ok(out) =
            korestra_connectors::upload::parse_upload(&name, Some("text/html"), bytes, &limits_up)
        {
            set_text(f, out.normalized_text, limits);
            return;
        }
    }
    set_text(f, text, limits);
}

fn pdf(f: &mut Prepared, bytes: &[u8], limits: &Limits) {
    f.kind = Kind::Document;
    f.media_type = "application/pdf".into();
    f.format = "pdf".into();
    let pages = lopdf::Document::load_mem(bytes)
        .ok()
        .map(|d| d.get_pages().len());
    if let Some(p) = pages {
        f.meta["pages"] = Value::from(p);
    }
    // The extractor can panic on a malformed file: that is a file it could
    // not read, not a failed request.
    let extracted = std::panic::catch_unwind(|| pdf_extract::extract_text_from_mem(bytes));
    match extracted {
        Ok(Ok(text)) => {
            let text = tidy(&text);
            if text.trim().is_empty() {
                f.meta["scanned"] = Value::Bool(true);
                f.note = Some(
                    "the PDF has no text layer (a scan or images): only a model that reads PDFs \
                     can read it"
                        .into(),
                );
            } else {
                set_text(f, text, limits);
            }
        }
        Ok(Err(e)) => f.note = Some(format!("the PDF's text could not be read: {e}")),
        Err(_) => f.note = Some("the PDF's text could not be read (malformed file)".into()),
    }
    if pages.is_none() && f.text.is_none() && f.note.is_none() {
        f.note = Some("not a readable PDF".into());
    }
}

/// Lines trimmed of trailing space, runs of blank lines kept to one.
fn tidy(text: &str) -> String {
    let mut out = String::new();
    let mut blank = 0;
    for line in text.lines() {
        let line = line.trim_end();
        if line.trim().is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
        } else {
            blank = 0;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.trim().to_string()
}

fn zipped(f: &mut Prepared, bytes: &[u8], limits: &Limits) {
    let Ok(mut archive) = zip::ZipArchive::new(std::io::Cursor::new(bytes)) else {
        f.note = Some("not a readable zip".into());
        return;
    };
    let names: Vec<String> = archive
        .file_names()
        .filter_map(Result::ok)
        .map(|n| n.into_owned())
        .collect();
    let has = |n: &str| names.iter().any(|x| x == n);
    let ext = extension(&f.name);
    let mimetype = if has("mimetype") {
        entry_bytes(&mut archive, "mimetype", limits)
            .ok()
            .map(|b| String::from_utf8_lossy(&b).trim().to_string())
    } else {
        None
    };
    let odf = |kind: &str| {
        mimetype.as_deref() == Some(&format!("application/vnd.oasis.opendocument.{kind}")[..])
    };
    if has("word/document.xml") {
        office(
            f,
            "docx",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        );
        match entry_bytes(&mut archive, "word/document.xml", limits) {
            Ok(xml) => set_text(f, word_text(&xml), limits),
            Err(e) => f.note = Some(e),
        }
    } else if names.iter().any(|n| n.starts_with("ppt/slides/slide")) {
        office(
            f,
            "pptx",
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        );
        slides_text(f, &mut archive, &names, limits);
    } else if has("xl/workbook.xml") || odf("spreadsheet") || ext == "ods" {
        let (format, media) = if has("xl/workbook.xml") {
            (
                "xlsx",
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            )
        } else {
            ("ods", "application/vnd.oasis.opendocument.spreadsheet")
        };
        office(f, format, media);
        sheets_text(f, bytes, limits);
    } else if has("content.xml")
        && (odf("text") || odf("presentation") || matches!(ext.as_str(), "odt" | "odp"))
    {
        let presentation = odf("presentation") || ext == "odp";
        let (format, media) = if presentation {
            ("odp", "application/vnd.oasis.opendocument.presentation")
        } else {
            ("odt", "application/vnd.oasis.opendocument.text")
        };
        office(f, format, media);
        match entry_bytes(&mut archive, "content.xml", limits) {
            Ok(xml) => set_text(f, odf_text(&xml), limits),
            Err(e) => f.note = Some(e),
        }
    } else {
        listing(f, &mut archive, limits);
    }
}

fn office(f: &mut Prepared, format: &str, media_type: &str) {
    f.kind = Kind::Document;
    f.format = format.into();
    f.media_type = media_type.into();
}

/// One entry's bytes, bounded and ratio-checked.
fn entry_bytes<R: std::io::Read + std::io::Seek>(
    archive: &mut zip::ZipArchive<R>,
    name: &str,
    limits: &Limits,
) -> Result<Vec<u8>, String> {
    let mut entry = archive
        .by_name(name)
        .map_err(|_| format!("no entry {name}"))?;
    let size = entry.size();
    let ratio = size / entry.compressed_size().max(1);
    if size > limits.zip_max_entry_bytes * 4 || ratio > limits.zip_max_ratio {
        return Err(format!("{name} is too large or too compressed to read"));
    }
    let mut buf = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::Read::take(&mut entry, limits.zip_max_entry_bytes * 4 + 1),
        &mut buf,
    )
    .map_err(|e| format!("{name} could not be read: {e}"))?;
    Ok(buf)
}

fn listing<R: std::io::Read + std::io::Seek>(
    f: &mut Prepared,
    archive: &mut zip::ZipArchive<R>,
    limits: &Limits,
) {
    f.kind = Kind::Archive;
    f.media_type = "application/zip".into();
    f.format = "zip".into();
    let total = archive.len();
    let mut entries = Vec::new();
    let mut text = format!(
        "Zip archive with {total} entr{}:\n",
        if total == 1 { "y" } else { "ies" }
    );
    for i in 0..total.min(limits.zip_max_entries) {
        let Ok(e) = archive.by_index_raw(i) else {
            continue;
        };
        if e.is_dir() {
            continue;
        }
        let Ok(name) = e.name() else {
            continue;
        };
        let name = name.into_owned();
        text.push_str(&format!("- {name} ({} bytes)\n", e.size()));
        entries.push(serde_json::json!({"path": name, "size": e.size()}));
    }
    if total > limits.zip_max_entries {
        text.push_str(&format!(
            "… and {} more entries not listed\n",
            total - limits.zip_max_entries
        ));
    }
    f.meta["entries"] = Value::Array(entries);
    set_text(f, text, limits);
}

/// A Word document's text: paragraphs on their own lines, table cells
/// joined with " | ", tabs and breaks kept.
fn word_text(xml: &[u8]) -> String {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut out = String::new();
    let mut in_t = false;
    let mut cell: Option<String> = None;
    let mut row: Option<Vec<String>> = None;
    let push = |out: &mut String, cell: &mut Option<String>, s: &str| match cell {
        Some(c) => c.push_str(s),
        None => out.push_str(s),
    };
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                b"t" => in_t = true,
                b"tr" => row = Some(Vec::new()),
                b"tc" => cell = Some(String::new()),
                b"tab" => push(&mut out, &mut cell, "\t"),
                b"br" | b"cr" => push(&mut out, &mut cell, "\n"),
                _ => {}
            },
            Ok(Event::Empty(e)) => match e.local_name().as_ref() {
                b"tab" => push(&mut out, &mut cell, "\t"),
                b"br" | b"cr" => push(&mut out, &mut cell, "\n"),
                _ => {}
            },
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                b"t" => in_t = false,
                b"p" => {
                    let end = if cell.is_some() { " " } else { "\n" };
                    push(&mut out, &mut cell, end)
                }
                b"tc" => {
                    if let (Some(c), Some(r)) = (cell.take(), row.as_mut()) {
                        r.push(c.split_whitespace().collect::<Vec<_>>().join(" "));
                    }
                }
                b"tr" => {
                    if let Some(r) = row.take() {
                        out.push_str(&r.join(" | "));
                        out.push('\n');
                    }
                }
                _ => {}
            },
            Ok(Event::Text(t)) if in_t => {
                if let Ok(s) = t.decode() {
                    push(&mut out, &mut cell, &s);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    tidy(&out)
}

/// The text of DrawingML paragraphs (`a:t`, a line per `a:p`).
fn drawing_text(xml: &[u8]) -> String {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut out = String::new();
    let mut in_t = false;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.local_name().as_ref() == b"t" => in_t = true,
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                b"t" => in_t = false,
                b"p" => out.push('\n'),
                _ => {}
            },
            Ok(Event::Empty(e)) if e.local_name().as_ref() == b"br" => out.push('\n'),
            Ok(Event::Text(t)) if in_t => {
                if let Ok(s) = t.decode() {
                    out.push_str(&s);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    tidy(&out)
}

fn numbered(name: &str, prefix: &str) -> Option<u32> {
    name.strip_prefix(prefix)?
        .strip_suffix(".xml")?
        .parse()
        .ok()
}

fn slides_text<R: std::io::Read + std::io::Seek>(
    f: &mut Prepared,
    archive: &mut zip::ZipArchive<R>,
    names: &[String],
    limits: &Limits,
) {
    let mut slides: Vec<(u32, String)> = names
        .iter()
        .filter_map(|n| numbered(n, "ppt/slides/slide").map(|i| (i, n.clone())))
        .collect();
    slides.sort();
    f.meta["slides"] = Value::from(slides.len());
    let mut text = String::new();
    let max_total = (limits.zip_max_entry_bytes as usize).saturating_mul(4);
    let mut total_read: usize = 0;
    for (i, name) in &slides {
        if total_read >= max_total {
            break;
        }
        text.push_str(&format!("## Slide {i}\n"));
        if let Ok(xml) = entry_bytes(archive, name, limits) {
            total_read = total_read.saturating_add(xml.len());
            text.push_str(&drawing_text(&xml));
            text.push('\n');
        }
        let notes = format!("ppt/notesSlides/notesSlide{i}.xml");
        if total_read < max_total && names.contains(&notes) {
            if let Ok(xml) = entry_bytes(archive, &notes, limits) {
                total_read = total_read.saturating_add(xml.len());
                let n = drawing_text(&xml);
                if !n.trim().is_empty() {
                    text.push_str(&format!("Notes: {}\n", n.replace('\n', " ")));
                }
            }
        }
        text.push('\n');
    }
    set_text(f, tidy(&text), limits);
}

/// One sheet's rows, first row first. Empty when the bytes are not a workbook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SheetGrid {
    pub name: String,
    pub rows: Vec<Vec<String>>,
}

/// Every sheet of a workbook, as text cells. Used so a read can return one
/// sheet and one row instead of the whole file.
pub fn spreadsheet_grids(bytes: &[u8]) -> Vec<SheetGrid> {
    use calamine::Reader;
    if check_zip_limits(bytes, &Limits::default()).is_err() {
        return Vec::new();
    }
    let opened = std::panic::catch_unwind(|| {
        calamine::open_workbook_auto_from_rs(std::io::Cursor::new(bytes.to_vec()))
    });
    let mut book = match opened {
        Ok(Ok(b)) => b,
        _ => return Vec::new(),
    };
    let names = book.sheet_names().to_vec();
    let mut out = Vec::new();
    for name in names {
        let Ok(range) = book.worksheet_range(&name) else {
            continue;
        };
        let rows = range
            .rows()
            .map(|row| row.iter().map(|c| c.to_string()).collect())
            .filter(|cells: &Vec<String>| cells.iter().any(|c| !c.trim().is_empty()))
            .collect();
        out.push(SheetGrid { name, rows });
    }
    out
}

fn sheets_text(f: &mut Prepared, bytes: &[u8], limits: &Limits) {
    use calamine::Reader;
    if let Err(why) = check_zip_limits(bytes, limits) {
        f.note = Some(format!("the spreadsheet was refused: {why}"));
        return;
    }
    let opened = std::panic::catch_unwind(|| {
        calamine::open_workbook_auto_from_rs(std::io::Cursor::new(bytes.to_vec()))
    });
    let mut book = match opened {
        Ok(Ok(b)) => b,
        Ok(Err(e)) => {
            f.note = Some(format!("the spreadsheet could not be read: {e}"));
            return;
        }
        Err(_) => {
            f.note = Some("the spreadsheet could not be read (malformed file)".into());
            return;
        }
    };
    let names = book.sheet_names().to_vec();
    f.meta["sheets"] = Value::from(names.clone());
    let mut text = String::new();
    for name in names {
        text.push_str(&format!("## Sheet {name}\n"));
        if let Ok(range) = book.worksheet_range(&name) {
            for row in range.rows() {
                let cells: Vec<String> = row.iter().map(|c| c.to_string()).collect();
                let last = cells.iter().rposition(|c| !c.trim().is_empty());
                if let Some(last) = last {
                    text.push_str(&cells[..=last].join("\t"));
                    text.push('\n');
                }
                if text.len() > limits.max_text_chars * 4 {
                    break;
                }
            }
        }
        text.push('\n');
    }
    set_text(f, text.trim_end().to_string(), limits);
}

/// An OpenDocument text's or presentation's words: paragraphs and headings
/// on their own lines; `text:s`, `text:tab`, `text:line-break` kept.
fn odf_text(xml: &[u8]) -> String {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut out = String::new();
    let mut depth = 0usize;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                if matches!(e.local_name().as_ref(), b"p" | b"h") {
                    depth += 1;
                }
            }
            Ok(Event::Empty(e)) => match e.local_name().as_ref() {
                b"s" => {
                    let n = e
                        .try_get_attribute("text:c")
                        .ok()
                        .flatten()
                        .and_then(|a| String::from_utf8_lossy(&a.value).parse::<usize>().ok())
                        .unwrap_or(1);
                    out.push_str(&" ".repeat(n.min(100)));
                }
                b"tab" => out.push('\t'),
                b"line-break" => out.push('\n'),
                _ => {}
            },
            Ok(Event::End(e)) => {
                if matches!(e.local_name().as_ref(), b"p" | b"h") {
                    depth = depth.saturating_sub(1);
                    out.push('\n');
                }
            }
            Ok(Event::Text(t)) if depth > 0 => {
                if let Ok(s) = t.decode() {
                    out.push_str(&s);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    tidy(&out)
}

/// Old binary Excel (`.xls`) is read; old Word and PowerPoint are not.
fn ole(f: &mut Prepared, bytes: &[u8], limits: &Limits) {
    match extension(&f.name).as_str() {
        "xls" => {
            office(f, "xls", "application/vnd.ms-excel");
            sheets_text(f, bytes, limits);
        }
        other => {
            f.format = other.to_string();
            f.note = Some(
                "an old binary Office file (.doc/.ppt) cannot be read here; save it as .docx, \
                 .pptx or PDF"
                    .into(),
            );
        }
    }
}

fn picture(
    f: &mut Prepared,
    bytes: &[u8],
    media_type: &'static str,
    format: &'static str,
    limits: &Limits,
) {
    let mut img_limits = image::Limits::default();
    img_limits.max_image_width = Some(16_384);
    img_limits.max_image_height = Some(16_384);
    img_limits.max_alloc = Some(64 * 1024 * 1024);
    let decoded = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()
        .and_then(|mut r| {
            r.limits(img_limits);
            r.decode().ok()
        });
    let Some(img) = decoded else {
        f.note = Some(format!(
            "it looks like a {format} image but could not be read"
        ));
        return;
    };
    f.kind = Kind::Image;
    f.media_type = media_type.into();
    f.format = format.into();
    let (w, h) = (img.width(), img.height());
    f.meta["width"] = Value::from(w);
    f.meta["height"] = Value::from(h);
    let model_takes = matches!(format, "png" | "jpeg" | "gif" | "webp");
    let too_big = w.max(h) > limits.image_max_side || bytes.len() > limits.image_max_bytes;
    if model_takes && !too_big {
        return;
    }
    let scaled = if w.max(h) > limits.image_max_side {
        img.resize(
            limits.image_max_side,
            limits.image_max_side,
            image::imageops::FilterType::Triangle,
        )
    } else {
        img
    };
    let alpha = scaled.color().has_alpha();
    let encode = |as_png: bool| -> Option<(Vec<u8>, String)> {
        let mut out = std::io::Cursor::new(Vec::new());
        if as_png {
            scaled.write_to(&mut out, image::ImageFormat::Png).ok()?;
            Some((out.into_inner(), "image/png".into()))
        } else {
            let rgb = image::DynamicImage::ImageRgb8(scaled.to_rgb8());
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85);
            enc.encode_image(&rgb).ok()?;
            Some((out.into_inner(), "image/jpeg".into()))
        }
    };
    // Converted only: PNG keeps it exact. Scaled: JPEG unless it has alpha.
    let prefer_png = alpha || !too_big;
    let mut made = encode(prefer_png);
    if made
        .as_ref()
        .is_some_and(|(b, _)| b.len() > limits.image_max_bytes)
        && prefer_png
    {
        made = encode(false);
    }
    match made {
        Some((b, t)) if b.len() <= limits.image_max_bytes => {
            f.note = Some(if (scaled.width(), scaled.height()) != (w, h) {
                format!(
                    "scaled from {w}×{h} to {}×{} for the model",
                    scaled.width(),
                    scaled.height()
                )
            } else {
                format!("converted from {format} to {} for the model", &t[6..])
            });
            f.model_bytes = Some((b, t));
        }
        _ => {
            f.note = Some("the image is too large to send to a model, even scaled down".into());
        }
    }
}
