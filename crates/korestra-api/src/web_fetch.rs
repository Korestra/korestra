// SPDX-License-Identifier: Apache-2.0
//! `web_fetch`: a web page, or an API's text
//! answer, read now with one HTTP GET — for chat and the project agent.
//!
//! The model names the URL, so the URL is untrusted: only `http`/`https`,
//! only public addresses (unless `KORESTRA_WEB_FETCH=private`), checked in the
//! resolver — so a connection can only go to an address that was checked —
//! and on every redirect hop. No credentials, cookies or proxies, ever.
//!
//! A URL that is a file — a PDF, an Office document, a picture, a recording,
//! a video — is read as a source file is: its text, or,
//! with none, the file itself for a model that takes it ([`read_file`]).

use std::net::IpAddr;
use std::sync::Arc;

use reqwest::Url;
use uuid::Uuid;

use korestra_exec::web::is_file_type;
pub use korestra_exec::web::{allowed, is_public, RawPage};

/// URLs one call may read.
pub const MAX_URLS: usize = 5;
/// Characters one call returns, shared among its URLs.
pub const CALL_CHARS: usize = 24_000;
/// No URL gets less than this of a call's share.
pub const MIN_SHARE_CHARS: usize = 4_000;
/// Bytes read from one response; the rest is cut and marked `truncated`.
pub const MAX_BODY_BYTES: usize = korestra_exec::web::MAX_PAGE_BYTES;
/// The largest file a URL may be (as a file attached in a source).
pub const MAX_FILE_BYTES: usize = korestra_exec::web::MAX_FILE_BYTES;
/// Links of a page handed to the model, so it can follow them.
pub const MAX_LINKS: usize = 40;
/// A part of a page `query` returns.
const PART_CHARS: usize = 1_500;

/// Reads web pages for one process — or has another place read them, where
/// the installed [`crate::exec_place::ExecutionPlace`] sends them.
pub struct WebFetcher {
    reader: korestra_exec::web::Reader,
    allow_private: bool,
    elsewhere: Option<std::sync::Arc<dyn crate::exec_place::Remote>>,
}

/// One page as read.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WebPage {
    /// Where the page was read, after redirects.
    pub url: String,
    pub content_type: String,
    pub title: String,
    pub text: String,
    /// `(link text, absolute URL)`, HTML only.
    pub links: Vec<(String, String)>,
    /// The body was longer than [`MAX_BODY_BYTES`].
    pub truncated: bool,
    /// A file's bytes, base64 (a PDF, an Office document, a picture, a
    /// recording, a video): [`read_file`] turns them into its text, or the
    /// file to show a model. `None` for a page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

/// A URL's file with no text, for a model that takes its kind.
#[derive(Debug, Clone)]
pub struct WebMedia {
    pub name: String,
    pub kind: korestra_model::MediaKind,
    pub media_type: String,
    pub bytes: Vec<u8>,
    pub note: Option<String>,
}

/// Read a fetched file as a source file is read: its text becomes the
/// page's text (titled with the file's name); with no text, the file to show
/// a model is returned. `Err`: not a file Korestra reads. A page is left as it is.
pub fn read_file(page: &mut WebPage) -> Result<Option<WebMedia>, String> {
    use base64::Engine as _;
    let Some(encoded) = page.file.take() else {
        return Ok(None);
    };
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| format!("{}: the file came back damaged", page.url))?;
    let name = Url::parse(&page.url)
        .ok()
        .and_then(|u| {
            u.path_segments()
                .and_then(|mut s| s.next_back().map(str::to_string))
        })
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "file".into());
    let declared = Some(page.content_type.as_str()).filter(|t| !t.is_empty());
    let p = korestra_attachments::prepare(&name, declared, &bytes, &Default::default());
    page.title = p.name.clone();
    page.text = p.text.clone().unwrap_or_default();
    if !page.text.trim().is_empty() {
        return Ok(None);
    }
    let Some(kind) = crate::chat::source_files::media_kind(p.kind, p.meta["scanned"] == true)
    else {
        return Err(format!(
            "{}: {}",
            page.url,
            p.note.unwrap_or_else(|| format!(
                "{} is not text, nor a file {product_name} reads",
                page.content_type,
                product_name = korestra_domain::PRODUCT
            ))
        ));
    };
    let (bytes, media_type) = match p.model_bytes {
        Some((b, t)) => (b, t),
        None => (bytes, p.media_type),
    };
    Ok(Some(WebMedia {
        name: p.name,
        kind,
        media_type,
        bytes,
        note: p.note,
    }))
}

impl WebFetcher {
    /// `KORESTRA_WEB_FETCH` = `on` | `off` | `private`; unset, on in local mode
    /// and off in shared mode.
    ///
    /// In shared mode `private` reaches private addresses only when the
    /// operator allowed it:
    /// otherwise it reads public addresses, like `on`.
    pub fn from_env(shared: bool) -> Option<WebFetcher> {
        let setting = crate::settings::var("KORESTRA_WEB_FETCH").unwrap_or_default();
        match setting.trim().to_ascii_lowercase().as_str() {
            "off" | "0" | "false" | "no" => None,
            "private" => Some(Self::new(
                !shared || crate::settings::private_addresses_allowed(),
            )),
            "on" | "1" | "true" | "yes" | "public" => Some(Self::new(false)),
            _ => (!shared).then(|| Self::new(false)),
        }
    }

    /// `allow_private` also reaches private and loopback addresses (never
    /// link-local, multicast or unspecified ones).
    pub fn new(allow_private: bool) -> WebFetcher {
        // No credential-shaped URL is sent, redirects included.
        let secrets: korestra_exec::web::Check = Arc::new(|url: &Url| {
            if korestra_model::contains_secret_shape(url.as_str()) {
                Err("the URL looks like it carries a credential; it is never sent".into())
            } else {
                Ok(())
            }
        });
        WebFetcher {
            reader: korestra_exec::web::Reader::new(allow_private, Some(secrets)),
            allow_private,
            elsewhere: None,
        }
    }

    /// Every page is read at `remote`; `allow_private` is that place's
    /// network.
    pub fn at(
        remote: std::sync::Arc<dyn crate::exec_place::Remote>,
        allow_private: bool,
    ) -> WebFetcher {
        WebFetcher {
            elsewhere: Some(remote),
            ..Self::new(allow_private)
        }
    }

    /// Whether another place reads the pages.
    pub fn elsewhere(&self) -> bool {
        self.elsewhere.is_some()
    }

    /// The reader for the current turn or run: where people sign in, the
    /// place the installed execution place sends web reads to, when it names
    /// one (`KORESTRA_WEB_FETCH` still decides whether there is a reader and
    /// whether it reaches private addresses — that place's); else this
    /// process's ([`WebFetcher::from_env`]).
    pub async fn for_work(pool: &sqlx::PgPool, shared: bool) -> Option<WebFetcher> {
        if shared {
            if let Some(remote) =
                crate::exec_place::for_scope(pool, crate::exec_place::Work::Web).await
            {
                let setting = crate::settings::var("KORESTRA_WEB_FETCH").unwrap_or_default();
                return match setting.trim().to_ascii_lowercase().as_str() {
                    "private" => Some(WebFetcher::at(remote, true)),
                    "on" | "1" | "true" | "yes" | "public" => Some(WebFetcher::at(remote, false)),
                    _ => None,
                };
            }
        }
        WebFetcher::from_env(shared)
    }

    /// Read one URL. An HTTP error status is an error carrying the start of
    /// what the server said.
    pub async fn fetch(&self, raw: &str) -> Result<WebPage, String> {
        let url = parse_url(raw)?;
        check_url(&url, self.allow_private)?;
        let raw = match &self.elsewhere {
            // What the server can judge alone is judged above; the other
            // place checks the addresses it actually reaches.
            Some(remote) => remote.web_get(url.as_str(), self.allow_private).await?,
            None => self.reader.get(url.as_str()).await?,
        };
        page_of(&raw)
    }
}

/// What one GET answered, as a page: HTML as inert text with its links,
/// JSON pretty-printed, text as it is, a file kept for [`read_file`]. An HTTP
/// error status is an error carrying the start of what the server said.
pub fn page_of(raw: &RawPage) -> Result<WebPage, String> {
    let body = raw.bytes()?;
    let final_url = Url::parse(&raw.url).map_err(|e| format!("{}: {e}", raw.url))?;
    let content_type = raw.content_type.trim().to_ascii_lowercase();
    let truncated = raw.truncated;
    let kind = classify(&content_type, &body)?;
    let text = if matches!(kind, Kind::File) {
        String::from_utf8_lossy(&body[..body.len().min(2_048)]).into_owned()
    } else {
        decode(&content_type, &body)
    };
    if !(200..300).contains(&raw.status) {
        let said: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let said: String = said.chars().take(300).collect();
        return Err(format!("HTTP {} from {final_url}: {said}", raw.status));
    }
    let mut file = None;
    let (title, text, links) = match kind {
        Kind::File if truncated => {
            return Err(format!(
                "{final_url} is a file larger than {} MiB: it cannot be read here",
                MAX_FILE_BYTES / (1024 * 1024)
            ))
        }
        Kind::File => {
            use base64::Engine as _;
            file = Some(base64::engine::general_purpose::STANDARD.encode(&body));
            (String::new(), String::new(), vec![])
        }
        Kind::Html => html_to_text(&text, &final_url),
        Kind::Json => (
            String::new(),
            serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .and_then(|v| serde_json::to_string_pretty(&v).ok())
                .unwrap_or(text),
            vec![],
        ),
        Kind::Text => (String::new(), text, vec![]),
    };
    Ok(WebPage {
        url: final_url.to_string(),
        content_type: content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_string(),
        title,
        text,
        links,
        truncated,
        file,
    })
}

/// A URL as a model writes it: trimmed, `https://` when it names no scheme.
pub fn parse_url(raw: &str) -> Result<Url, String> {
    let raw = raw
        .trim()
        .trim_matches(|c| c == '<' || c == '>' || c == '"');
    if raw.is_empty() {
        return Err("an empty URL".into());
    }
    let with_scheme = if raw.contains("://") {
        raw.to_string()
    } else {
        format!("https://{raw}")
    };
    Url::parse(&with_scheme).map_err(|e| format!("{raw:?} is not a URL ({e})"))
}

/// What may be requested at all, before any address is looked up: never a
/// URL that carries a credential, then the address check of the place that
/// reads it.
pub fn check_url(url: &Url, allow_private: bool) -> Result<(), String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!(
            "only http and https URLs are read, not {}:",
            url.scheme()
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("a URL with a user name or password is never read".into());
    }
    if korestra_model::contains_secret_shape(url.as_str()) {
        return Err("the URL looks like it carries a credential; it is never sent".into());
    }
    korestra_exec::web::check_address(url, allow_private)
}

/// Why a setting may not point the server at `ip`: private and loopback
/// addresses only when the server's operator allows them, the rest never.
fn not_public(what: &str, ip: IpAddr) -> String {
    if allowed(ip, true) {
        format!(
            "{what} is a private or loopback address: this server reaches the public internet \
             only, unless its operator allows its own network (KORESTRA_ALLOW_PRIVATE_FETCH=on \
             where it runs)"
        )
    } else {
        format!(
            "{what} is a link-local, multicast or reserved address: this server never reaches \
             one, not even where private and loopback addresses are allowed"
        )
    }
}

/// A URL a project setting points the server at (a model endpoint, an MCP
/// server) must reach the public internet: its literal address, and every
/// address its name resolves to now.
pub async fn check_public_url(url: &reqwest::Url) -> Result<(), String> {
    let host = url.host_str().ok_or("the URL names no host")?;
    if let Ok(ip) = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
    {
        if !allowed(ip, false) {
            return Err(not_public(&ip.to_string(), ip));
        }
    }
    check_url(url, false)?;
    if host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .is_ok()
    {
        return Ok(());
    }
    let port = url.port_or_known_default().unwrap_or(443);
    let addrs = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| format!("{host} does not resolve: {e}"))?;
    let mut any = false;
    for a in addrs {
        any = true;
        if !allowed(a.ip(), false) {
            return Err(not_public(
                &format!("{host} resolves to {}, which", a.ip()),
                a.ip(),
            ));
        }
    }
    if any {
        Ok(())
    } else {
        Err(format!("{host} does not resolve"))
    }
}

#[derive(Debug, PartialEq)]
enum Kind {
    Html,
    Json,
    Text,
    /// A document or media, read by [`read_file`].
    File,
}

fn classify(content_type: &str, body: &[u8]) -> Result<Kind, String> {
    let mime = content_type.split(';').next().unwrap_or("").trim();
    let start: String = String::from_utf8_lossy(&body[..body.len().min(512)])
        .trim_start()
        .chars()
        .take(20)
        .collect::<String>()
        .to_ascii_lowercase();
    if mime == "text/html" || mime == "application/xhtml+xml" {
        return Ok(Kind::Html);
    }
    if mime == "application/json" || mime == "text/json" || mime.ends_with("+json") {
        return Ok(Kind::Json);
    }
    if is_file_type(mime) {
        return Ok(Kind::File);
    }
    let binary = ["font/", "model/"].iter().any(|p| mime.starts_with(p))
        || matches!(
            mime,
            "application/gzip"
                | "application/x-gzip"
                | "application/x-tar"
                | "application/x-7z-compressed"
                | "application/wasm"
        );
    if binary {
        return Err(format!(
            "the answer is {mime}: web_fetch reads text, documents, pictures, recordings and \
             videos only"
        ));
    }
    if mime.starts_with("text/") || mime.ends_with("+xml") || mime.ends_with("/xml") {
        return Ok(
            if start.starts_with("<!doctype html") || start.starts_with("<html") {
                Kind::Html
            } else {
                Kind::Text
            },
        );
    }
    // Anything else (octet-stream, yaml, javascript, no type) is read when
    // it is text.
    let sample = &body[..body.len().min(8_192)];
    // A body cut at the byte limit may end inside a character.
    let broken = matches!(std::str::from_utf8(body), Err(e) if e.error_len().is_some());
    if sample.contains(&0) || (broken && !is_latin1(content_type)) {
        // Not text: a file, maybe (a download sent as octet-stream);
        // `read_file` says whether Korestra reads it.
        return Ok(Kind::File);
    }
    Ok(
        if start.starts_with("<!doctype html") || start.starts_with("<html") {
            Kind::Html
        } else if (start.starts_with('{') || start.starts_with('['))
            && serde_json::from_slice::<serde_json::Value>(body).is_ok()
        {
            Kind::Json
        } else {
            Kind::Text
        },
    )
}

fn is_latin1(content_type: &str) -> bool {
    content_type.split(';').skip(1).any(|p| {
        let p = p.trim();
        p.strip_prefix("charset=").is_some_and(|c| {
            matches!(
                c.trim_matches('"'),
                "iso-8859-1" | "latin1" | "latin-1" | "windows-1252" | "cp1252" | "us-ascii"
            )
        })
    })
}

fn decode(content_type: &str, body: &[u8]) -> String {
    if is_latin1(content_type) {
        body.iter().map(|&b| b as char).collect()
    } else {
        String::from_utf8_lossy(body).into_owned()
    }
}

/// HTML as inert text: `(title, text, links)`. Scripts, styles and other
/// non-content elements are dropped; headings, list items and table rows
/// become lines; whitespace outside `<pre>` is collapsed.
pub fn html_to_text(html: &str, base: &Url) -> (String, String, Vec<(String, String)>) {
    const SKIP: &[&str] = &[
        "script", "style", "noscript", "template", "svg", "math", "iframe", "object", "canvas",
        "select",
    ];
    let lower = html.to_ascii_lowercase();
    let bytes = html.as_bytes();
    let mut out = String::with_capacity(html.len() / 2);
    let mut title = String::new();
    let mut in_title = false;
    let mut pre = 0usize;
    let mut links: Vec<(String, String)> = Vec::new();
    // The link being read: its URL and where its text starts in `out`.
    let mut link: Option<(String, usize)> = None;
    let mut unclosed = 0usize;
    let mut i = 0usize;
    while i < html.len() {
        if bytes[i] == b'<' {
            let next = bytes.get(i + 1).copied().unwrap_or(b' ');
            if lower[i..].starts_with("<!--") {
                i = lower[i..]
                    .find("-->")
                    .map(|e| i + e + 3)
                    .unwrap_or(html.len());
                continue;
            }
            if next.is_ascii_alphabetic() || next == b'/' || next == b'!' || next == b'?' {
                let Some(end) = tag_end(bytes, i) else {
                    break;
                };
                let raw = &html[i + 1..end];
                let closing = raw.starts_with('/');
                let name: String = raw
                    .trim_start_matches(['/', '!', '?'])
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric())
                    .collect::<String>()
                    .to_ascii_lowercase();
                i = end + 1;
                if !closing && SKIP.contains(&name.as_str()) && !raw.ends_with('/') {
                    // Skip to the matching close; after a few that never
                    // close, stop looking (each miss scans to the end).
                    match lower[i..].find(&format!("</{name}")) {
                        Some(c) => {
                            let after = i + c;
                            i = lower[after..]
                                .find('>')
                                .map(|e| after + e + 1)
                                .unwrap_or(html.len());
                        }
                        None => {
                            unclosed += 1;
                            if unclosed > 16 {
                                break;
                            }
                        }
                    }
                    continue;
                }
                match name.as_str() {
                    "title" => in_title = !closing,
                    "pre" | "textarea" => {
                        if closing {
                            pre = pre.saturating_sub(1);
                        } else {
                            pre += 1;
                        }
                        newline(&mut out);
                    }
                    "br" => out.push('\n'),
                    "li" | "dt" if !closing => {
                        newline(&mut out);
                        out.push_str("- ");
                    }
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                        newline(&mut out);
                        if !closing {
                            let level = name[1..].parse::<usize>().unwrap_or(1);
                            out.push_str(&"#".repeat(level));
                            out.push(' ');
                        }
                    }
                    "td" | "th" if !closing => {
                        if !out.ends_with('\n') && !out.is_empty() {
                            out.push_str(" | ");
                        }
                    }
                    "a" if closing => {
                        if let Some((href, start)) = link.take() {
                            let text: String = out[start.min(out.len())..]
                                .split_whitespace()
                                .collect::<Vec<_>>()
                                .join(" ");
                            if links.len() < MAX_LINKS && !links.iter().any(|(_, u)| *u == href) {
                                links.push((text.chars().take(100).collect(), href));
                            }
                        }
                    }
                    "a" => {
                        link = attr(raw, "href")
                            .and_then(|h| base.join(&decode_entities(&h)).ok())
                            .filter(|u| matches!(u.scheme(), "http" | "https"))
                            .map(|mut u| {
                                u.set_fragment(None);
                                u.to_string()
                            })
                            .filter(|u| {
                                let mut here = base.clone();
                                here.set_fragment(None);
                                *u != here.as_str()
                            })
                            .map(|u| (u, out.len()));
                    }
                    "p" | "div" | "tr" | "table" | "ul" | "ol" | "dl" | "dd" | "section"
                    | "article" | "header" | "footer" | "nav" | "main" | "aside" | "blockquote"
                    | "figure" | "figcaption" | "form" | "hr" | "li" | "dt" | "details"
                    | "summary" | "caption" | "thead" | "tbody" | "body" | "html" | "head" => {
                        newline(&mut out)
                    }
                    _ => {}
                }
                continue;
            }
        }
        if bytes[i] == b'&' {
            if let Some((c, len)) = entity(&html[i..]) {
                push_char(&mut out, &mut title, in_title, pre > 0, c);
                i += len;
                continue;
            }
        }
        let c = html[i..].chars().next().unwrap_or(' ');
        push_char(&mut out, &mut title, in_title, pre > 0, c);
        i += c.len_utf8();
    }
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    (title, tidy(&out), links)
}

fn push_char(out: &mut String, title: &mut String, in_title: bool, pre: bool, c: char) {
    if in_title {
        title.push(c);
        return;
    }
    if pre {
        out.push(c);
    } else if c.is_whitespace() {
        if !out.is_empty() && !out.ends_with([' ', '\n']) {
            out.push(' ');
        }
    } else {
        out.push(c);
    }
}

fn newline(out: &mut String) {
    while out.ends_with(' ') {
        out.pop();
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

/// Where the tag starting at `start` ends (`>` outside quotes).
fn tag_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (j, &b) in bytes.iter().enumerate().skip(start + 1) {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(j),
            None => {}
        }
    }
    None
}

/// An attribute's value in a tag's text.
fn attr(raw: &str, name: &str) -> Option<String> {
    let lower = raw.to_ascii_lowercase();
    let mut from = 0;
    while let Some(p) = lower[from..].find(name) {
        let at = from + p;
        from = at + name.len();
        let before = lower[..at].chars().last().unwrap_or(' ');
        if !before.is_whitespace() {
            continue;
        }
        let rest = raw[at + name.len()..].trim_start();
        let Some(rest) = rest.strip_prefix('=') else {
            continue;
        };
        let rest = rest.trim_start();
        return Some(match rest.chars().next() {
            Some(q @ ('"' | '\'')) => rest[1..].split(q).next().unwrap_or("").to_string(),
            _ => rest
                .split(|c: char| c.is_whitespace() || c == '>')
                .next()
                .unwrap_or("")
                .to_string(),
        });
    }
    None
}

/// One character entity at the start of `s`, and its length.
fn entity(s: &str) -> Option<(char, usize)> {
    let semi = s[..s.len().min(12)].find(';')?;
    let name = &s[1..semi];
    let c = if let Some(num) = name.strip_prefix('#') {
        let n = match num.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => num.parse().ok()?,
        };
        char::from_u32(n).filter(|c| *c != '\0')?
    } else {
        match name {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            "nbsp" => ' ',
            "copy" => '©',
            "reg" => '®',
            "trade" => '™',
            "hellip" => '…',
            "mdash" => '—',
            "ndash" => '–',
            "lsquo" => '‘',
            "rsquo" => '’',
            "ldquo" => '“',
            "rdquo" => '”',
            "laquo" => '«',
            "raquo" => '»',
            "middot" => '·',
            "bull" => '•',
            "times" => '×',
            "deg" => '°',
            "euro" => '€',
            "pound" => '£',
            "larr" => '←',
            "rarr" => '→',
            _ => return None,
        }
    };
    Some((c, semi + 1))
}

fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s.as_bytes()[i] == b'&' {
            if let Some((c, len)) = entity(&s[i..]) {
                out.push(c);
                i += len;
                continue;
            }
        }
        let c = s[i..].chars().next().unwrap_or(' ');
        out.push(c);
        i += c.len_utf8();
    }
    out
}

/// Lines trimmed, at most one blank line in a row.
fn tidy(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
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

/// `max_chars` of `text` from character `offset`, ending at a line break
/// when one is near, and where the next window starts if any is left.
pub fn window(text: &str, offset: usize, max_chars: usize) -> (String, Option<usize>) {
    let total = text.chars().count();
    if offset >= total {
        return (String::new(), None);
    }
    let part: String = text.chars().skip(offset).take(max_chars).collect();
    let taken = part.chars().count();
    if offset + taken >= total {
        return (part, None);
    }
    // Prefer to stop after a whole line, when that keeps most of the window.
    let cut = part
        .rfind('\n')
        .map(|b| part[..=b].chars().count())
        .filter(|n| *n * 4 >= taken * 3)
        .unwrap_or(taken);
    let part: String = part.chars().take(cut).collect();
    (part, Some(offset + cut))
}

/// The parts of `text` that contain the words of `query`, best first then
/// in page order, within `max_chars`: `(offset, part)`, and how many parts
/// matched at all.
pub fn find(text: &str, query: &str, max_chars: usize) -> (Vec<(usize, String)>, usize) {
    let words: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-' && c != '/')
        .filter(|w| w.chars().count() >= 2)
        .map(|w| w.to_lowercase())
        .collect();
    if words.is_empty() {
        return (vec![], 0);
    }
    // Parts of whole lines, about PART_CHARS each, with their offsets.
    let mut parts: Vec<(usize, String)> = Vec::new();
    let mut current = String::new();
    let mut start = 0usize;
    let mut at = 0usize;
    for line in text.split_inclusive('\n') {
        let n = line.chars().count();
        if !current.is_empty() && current.chars().count() + n > PART_CHARS {
            parts.push((start, std::mem::take(&mut current)));
            start = at;
        }
        current.extend(line.chars().take(PART_CHARS));
        at += n;
    }
    if !current.trim().is_empty() {
        parts.push((start, current));
    }
    let mut scored: Vec<(usize, usize, usize)> = parts
        .iter()
        .enumerate()
        .filter_map(|(i, (_, p))| {
            let lower = p.to_lowercase();
            let distinct = words.iter().filter(|w| lower.contains(w.as_str())).count();
            let hits: usize = words
                .iter()
                .map(|w| lower.matches(w.as_str()).count())
                .sum();
            (distinct > 0).then_some((i, distinct, hits))
        })
        .collect();
    let matched = scored.len();
    scored.sort_by(|a, b| b.1.cmp(&a.1).then(b.2.cmp(&a.2)).then(a.0.cmp(&b.0)));
    let mut chosen = Vec::new();
    let mut used = 0;
    for (i, _, _) in scored {
        let len = parts[i].1.chars().count();
        if used + len > max_chars {
            continue;
        }
        used += len;
        chosen.push(i);
    }
    chosen.sort_unstable();
    (
        chosen
            .into_iter()
            .map(|i| (parts[i].0, parts[i].1.trim_end().to_string()))
            .collect(),
        matched,
    )
}

/// The URLs a call names: `url`, `urls` (a list, or one string of several),
/// or a usual synonym.
pub fn urls_of(args: &serde_json::Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |s: &str| {
        for part in s.split(|c: char| c.is_whitespace() || c == ',') {
            let part = part.trim();
            if !part.is_empty() && !out.iter().any(|u| u == part) {
                out.push(part.to_string());
            }
        }
    };
    let as_list = |v: &serde_json::Value| -> Vec<String> {
        match v {
            serde_json::Value::String(s) => vec![s.clone()],
            serde_json::Value::Array(a) => a
                .iter()
                .filter_map(|x| {
                    x.as_str()
                        .map(String::from)
                        .or_else(|| x.get("url").and_then(|u| u.as_str()).map(String::from))
                })
                .collect(),
            _ => vec![],
        }
    };
    match args {
        serde_json::Value::String(s) => push(s),
        serde_json::Value::Array(_) => as_list(args).iter().for_each(|s| push(s)),
        _ => {
            for key in [
                "url", "urls", "uri", "link", "links", "href", "page", "pages",
            ] {
                if let Some(v) = args.get(key) {
                    as_list(v).iter().for_each(|s| push(s));
                }
            }
        }
    }
    out
}

/// Whether `url` is one the owner gave, or under one: same scheme, host and
/// port, and a path under the given path.
pub fn under_any(url: &Url, given: &[Url]) -> bool {
    given.iter().any(|g| {
        if g.scheme() != url.scheme()
            || g.host_str() != url.host_str()
            || g.port_or_known_default() != url.port_or_known_default()
        {
            return false;
        }
        let base = g.path().trim_end_matches('/');
        let path = url.path();
        let inside = base.is_empty()
            || path == base
            || path
                .strip_prefix(base)
                .is_some_and(|rest| rest.starts_with('/'));
        // A link to one page with a query is that page with that query.
        inside && (g.query().is_none() || g.query() == url.query())
    })
}

/// Every http(s) URL written in `text`.
pub fn urls_in(text: &str) -> Vec<Url> {
    let mut out: Vec<Url> = Vec::new();
    for word in text.split(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\'')) {
        let Some(at) = word.find("http://").or_else(|| word.find("https://")) else {
            continue;
        };
        let raw = word[at..].trim_end_matches(['.', ',', ';', ':', ')', ']', '}', '!', '?']);
        if let Ok(u) = Url::parse(raw) {
            if !out.contains(&u) {
                out.push(u);
            }
        }
    }
    out
}

/// A page's text with credential lines withheld, and how many were; `None`
/// when it still looks like it carries one — as for every live read.
pub fn without_secrets(text: &str) -> Option<(String, usize)> {
    let (text, withheld) = crate::distill::withhold_secret_lines(text);
    (!korestra_model::contains_secret_shape(&text)).then_some((text, withheld))
}

/// The id of a project's "Web pages" source, where kept pages are recorded.
pub fn web_source_id(project: Uuid) -> Uuid {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(format!("{}-web-source\x1f", korestra_domain::stored::label()).as_bytes());
    h.update(project.as_bytes());
    let digest = h.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    // RFC 4122 version 8 (custom), variant 1.
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

/// Create the project's "Web pages" source if it is not there yet.
pub async fn ensure_web_source(
    pool: &sqlx::PgPool,
    tenant: Uuid,
    project: Uuid,
) -> Result<Uuid, sqlx::Error> {
    let source = web_source_id(project);
    sqlx::query(
        r#"
        INSERT INTO sources (tenant_id, project_id, id, provider, name, account, config,
                             visibility, created_at, updated_at)
        VALUES ($1, $2, $3, 'web', 'Web pages', '', '{"kind":"web"}'::jsonb,
                CASE WHEN EXISTS (SELECT 1 FROM tenants WHERE id = $1 AND mode = 'shared')
                     THEN 'shared' ELSE 'personal' END,
                NOW(), NOW())
        ON CONFLICT (tenant_id, project_id, id) DO NOTHING
        "#,
    )
    .bind(tenant)
    .bind(project)
    .bind(source)
    .execute(pool)
    .await?;
    Ok(source)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_addresses_are_reached_unless_private_is_allowed() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "192.0.2.1",
            "198.18.0.1",
            "240.0.0.1",
            "::1",
            "::",
            "fc00::1",
            "fd12::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::127.0.0.1",
            "64:ff9b::a9fe:a9fe",
            "2002:7f00:1::",
            "2001:db8::1",
        ] {
            let ip: IpAddr = ip.parse().unwrap();
            assert!(!is_public(ip), "{ip} must not count as public");
            assert!(!allowed(ip, false), "{ip} must be refused");
        }
        for ip in [
            "93.184.216.34",
            "1.1.1.1",
            "2606:4700:4700::1111",
            "::ffff:8.8.8.8",
        ] {
            let ip: IpAddr = ip.parse().unwrap();
            assert!(allowed(ip, false), "{ip} is public");
        }
        // Private mode: a local API's docs, never cloud metadata.
        for ip in [
            "127.0.0.1",
            "10.0.0.5",
            "192.168.1.9",
            "::1",
            "fd00::5",
            "::ffff:10.0.0.1",
        ] {
            assert!(allowed(ip.parse().unwrap(), true), "{ip} in private mode");
        }
        for ip in ["169.254.169.254", "fe80::1", "0.0.0.0", "224.0.0.1", "::"] {
            assert!(
                !allowed(ip.parse().unwrap(), true),
                "{ip} even in private mode"
            );
        }
    }

    #[test]
    fn urls_are_checked_before_any_request() {
        let bad = [
            "file:///etc/passwd",
            "ftp://example.com/x",
            "http://user:pw@example.com/",
            "http://127.0.0.1:8080/api",
            "http://[::1]/",
            "http://169.254.169.254/latest/meta-data/",
            "http://0x7f000001/",
            "http://2130706433/",
        ];
        for raw in bad {
            let url = parse_url(raw).unwrap();
            assert!(check_url(&url, false).is_err(), "{raw} must be refused");
        }
        let token = format!("https://example.com/?key=ghp_{}", "a".repeat(36));
        assert!(check_url(&parse_url(&token).unwrap(), false).is_err());
        assert!(check_url(&parse_url("example.com/docs").unwrap(), false).is_ok());
        assert_eq!(
            parse_url("example.com/docs").unwrap().as_str(),
            "https://example.com/docs"
        );
    }

    #[test]
    fn html_becomes_inert_text_with_title_and_links() {
        let base = Url::parse("https://docs.example.com/guide/").unwrap();
        let html = r##"<!DOCTYPE html><html><head><title>Refund API &amp; more</title>
            <style>body{color:red}</style><script>alert("SCRIPT-MARKER")</script></head>
            <body><nav><a href="/">Home</a></nav>
            <h2>Refunds</h2><p>Call <code>POST /refunds</code> within&nbsp;30 days.</p>
            <ul><li>one</li><li>two &lt;T&gt;</li></ul>
            <pre>line 1
  line 2</pre>
            <table><tr><th>Field</th><th>Type</th></tr><tr><td>amount</td><td>int</td></tr></table>
            <!-- COMMENT-MARKER -->
            <a href="refunds.html#top">Refund details</a> <a href="javascript:x()">bad</a>
            <a href="#here">self</a>
            <p>2 &lt; 3 and a < b</p></body></html>"##;
        let (title, text, links) = html_to_text(html, &base);
        assert_eq!(title, "Refund API & more");
        assert!(!text.contains("SCRIPT-MARKER") && !text.contains("color:red"));
        assert!(!text.contains("COMMENT-MARKER"));
        assert!(text.contains("## Refunds"), "{text}");
        assert!(
            text.contains("Call POST /refunds within 30 days."),
            "{text}"
        );
        assert!(text.contains("- two <T>"), "{text}");
        assert!(text.contains("line 1\n  line 2"), "{text}");
        assert!(
            text.contains("Field | Type") && text.contains("amount | int"),
            "{text}"
        );
        assert!(text.contains("2 < 3 and a < b"), "{text}");
        assert_eq!(
            links,
            vec![
                ("Home".to_string(), "https://docs.example.com/".to_string()),
                (
                    "Refund details".to_string(),
                    "https://docs.example.com/guide/refunds.html".to_string()
                ),
            ]
        );
    }

    #[test]
    fn content_is_read_only_when_it_is_text() {
        assert_eq!(classify("application/json", b"{}").unwrap(), Kind::Json);
        assert_eq!(
            classify("application/vnd.oai.openapi+json", b"{}").unwrap(),
            Kind::Json
        );
        assert_eq!(classify("", b"  {\"a\": 1}").unwrap(), Kind::Json);
        assert_eq!(
            classify("application/yaml", b"openapi: 3.0.0").unwrap(),
            Kind::Text
        );
        assert_eq!(
            classify("text/plain", b"<!DOCTYPE html><p>x").unwrap(),
            Kind::Html
        );
        assert_eq!(
            classify("application/octet-stream", b"a: b").unwrap(),
            Kind::Text
        );
        // Documents and media are files; fonts are not.
        assert_eq!(classify("image/png", b"\x89PNG").unwrap(), Kind::File);
        assert_eq!(
            classify("application/pdf", b"%PDF-1.7").unwrap(),
            Kind::File
        );
        assert_eq!(
            classify("application/octet-stream", b"ab\0cd").unwrap(),
            Kind::File
        );
        assert_eq!(classify("image/svg+xml", b"<svg/>").unwrap(), Kind::Text);
        assert!(classify("font/woff2", b"wOF2").is_err());
        assert_eq!(
            decode(
                "text/plain; charset=ISO-8859-1"
                    .to_ascii_lowercase()
                    .as_str(),
                b"caf\xe9"
            ),
            "café"
        );
    }

    #[test]
    fn long_pages_are_read_in_windows_and_searched_in_parts() {
        let text: String = (0..3_000).map(|i| format!("line {i}\n")).collect();
        let (first, next) = window(&text, 0, 1_000);
        assert!(first.ends_with('\n') && first.starts_with("line 0\n"));
        let next = next.unwrap();
        let (second, _) = window(&text, next, 1_000);
        assert!(
            second.starts_with("line "),
            "a window starts at a line: {second:.20}"
        );
        assert_eq!(
            window(&text, text.chars().count(), 10),
            (String::new(), None)
        );

        let doc = format!(
            "{}\nPOST /refunds creates a refund\n{}\nGET /refunds/{{id}} reads one refund\n{}",
            "intro\n".repeat(400),
            "filler\n".repeat(400),
            "tail\n".repeat(400)
        );
        let (parts, matched) = find(&doc, "refunds", 10_000);
        assert_eq!(matched, 2);
        assert!(parts[0].1.contains("POST /refunds") && parts[1].1.contains("GET /refunds/{id}"));
        let o = parts[0].0;
        assert!(doc
            .chars()
            .skip(o)
            .collect::<String>()
            .starts_with(&parts[0].1[..5]));
    }

    #[test]
    fn owner_urls_scope_the_agent_to_what_they_point_at() {
        let given =
            urls_in("Docs at https://api.example.com/v2/docs, spec: https://x.org/openapi.json.");
        assert_eq!(given.len(), 2);
        let ok = |u: &str| under_any(&Url::parse(u).unwrap(), &given);
        assert!(ok("https://api.example.com/v2/docs"));
        assert!(ok("https://api.example.com/v2/docs/refunds"));
        assert!(ok("https://x.org/openapi.json"));
        assert!(!ok("https://api.example.com/v2/docs-evil"));
        assert!(!ok("https://api.example.com/v1/"));
        assert!(!ok("http://api.example.com/v2/docs"));
        assert!(!ok(
            "https://evil.example/?q=https://api.example.com/v2/docs"
        ));
    }

    #[test]
    fn a_call_names_its_urls_in_the_usual_ways() {
        use serde_json::json;
        assert_eq!(urls_of(&json!({"url": "https://a.io"})), ["https://a.io"]);
        assert_eq!(
            urls_of(&json!({"urls": ["https://a.io", "https://b.io"]})).len(),
            2
        );
        assert_eq!(
            urls_of(&json!({"urls": "https://a.io, https://b.io"})).len(),
            2
        );
        assert_eq!(
            urls_of(&json!({"links": [{"url": "https://a.io"}]})),
            ["https://a.io"]
        );
        assert_eq!(urls_of(&json!("https://a.io")), ["https://a.io"]);
    }
}
