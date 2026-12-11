// SPDX-License-Identifier: Apache-2.0
//! The web: one GET of a URL a model named, connected only to addresses that
//! may be reached — checked in the resolver, so what was checked is what is
//! connected to, and on every redirect. What the page MEANS (HTML to text, a
//! file to read) is the server's work: this returns the bytes.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use reqwest::Url;
use serde::{Deserialize, Serialize};

/// Bytes read of a page; the rest is cut and marked `truncated`.
pub const MAX_PAGE_BYTES: usize = 5 * 1024 * 1024;
/// The largest file a URL may be (as a file attached in a source).
pub const MAX_FILE_BYTES: usize = 20 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const TIMEOUT_SECS: u64 = 30;

/// A further check of every URL requested and redirected to (the server's:
/// no credential-shaped URL is ever sent).
pub type Check = Arc<dyn Fn(&Url) -> Result<(), String> + Send + Sync>;

/// What one GET answered.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawPage {
    /// Where it was read, after redirects.
    pub url: String,
    pub status: u16,
    /// `Content-Type` as sent, lower case.
    pub content_type: String,
    /// The body, base64 (it may be a file).
    pub body: String,
    /// The body was longer than its limit and was cut.
    pub truncated: bool,
}

impl RawPage {
    pub fn bytes(&self) -> Result<Vec<u8>, String> {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .decode(&self.body)
            .map_err(|_| format!("{}: the answer came back damaged", self.url))
    }
}

/// What may be requested at all, before any name is looked up: `http` or
/// `https`, no user name or password, and an address literal only one that
/// may be reached.
pub fn check_address(url: &Url, allow_private: bool) -> Result<(), String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!(
            "only http and https URLs are read, not {}:",
            url.scheme()
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("a URL with a user name or password is never read".into());
    }
    let host = url.host_str().ok_or("the URL names no host")?;
    // The URL parser writes every IPv4 form (0x7f000001, 2130706433) as
    // dotted decimal and IPv6 in brackets; a name is checked when resolved.
    let Ok(ip) = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
    else {
        return Ok(());
    };
    if allowed(ip, allow_private) {
        Ok(())
    } else {
        Err(refused(ip))
    }
}

pub fn refused(ip: IpAddr) -> String {
    format!(
        "{ip} is a private, loopback, link-local or reserved address; web_fetch reads public \
         addresses only (KORESTRA_WEB_FETCH=private also allows private and loopback ones)"
    )
}

/// Whether a connection to `ip` is allowed.
pub fn allowed(ip: IpAddr, allow_private: bool) -> bool {
    if is_public(ip) {
        return true;
    }
    // Private mode still never reaches link-local (cloud metadata),
    // multicast, broadcast or unspecified addresses.
    allow_private
        && match ip {
            IpAddr::V4(v4) => {
                v4.is_loopback()
                    || v4.is_private()
                    || (v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64)
            }
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => allowed(IpAddr::V4(v4), true),
                None => v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00,
            },
        }
}

/// A globally routable unicast address.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || o[0] == 0
        // 100.64.0.0/10, shared address space (carrier NAT)
        || (o[0] == 100 && (o[1] & 0xc0) == 64)
        // 192.0.0.0/24, protocol assignments
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)
        // 198.18.0.0/15, benchmarking
        || (o[0] == 198 && (o[1] & 0xfe) == 18)
        // 240.0.0.0/4, reserved
        || o[0] >= 240)
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    let embedded = |hi: u16, lo: u16| {
        is_public_v4(Ipv4Addr::new(
            (hi >> 8) as u8,
            hi as u8,
            (lo >> 8) as u8,
            lo as u8,
        ))
    };
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_v4(v4);
    }
    // ::a.b.c.d (IPv4-compatible) and ::, ::1
    if s[..6] == [0; 6] {
        return !ip.is_unspecified() && !ip.is_loopback() && embedded(s[6], s[7]);
    }
    // 64:ff9b::/96 (NAT64 well-known prefix) carries an IPv4 address in its last 32 bits.
    if s[0] == 0x0064 && s[1] == 0xff9b && s[2..6] == [0; 4] {
        return embedded(s[6], s[7]);
    }
    // 64:ff9b:1::/48 (RFC 8215 local-use NAT64) is never globally routable.
    if s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0x0001 {
        return false;
    }
    // ::ffff:0:0:0/96 (RFC 2765 IPv4-translated) carries an IPv4 address in its last 32 bits.
    if s[..5] == [0, 0, 0, 0, 0xffff] && s[5] == 0 {
        return embedded(s[6], s[7]);
    }
    // 2002::/16 (6to4) carries one in bits 16..48.
    if s[0] == 0x2002 {
        return embedded(s[1], s[2]);
    }
    !(ip.is_multicast()
        // fc00::/7 unique local
        || (s[0] & 0xfe00) == 0xfc00
        // fe80::/10 link-local, fec0::/10 site-local
        || (s[0] & 0xffc0) == 0xfe80
        || (s[0] & 0xffc0) == 0xfec0
        // 2001:db8::/32 documentation, 2001::/32 Teredo, 2001:2::/48 benchmarking,
        // 2001:10::/28 ORCHID, 2001:20::/28 ORCHIDv2
        || (s[0] == 0x2001
            && (s[1] == 0x0db8
                || s[1] == 0
                || (s[1] == 0x0002 && s[2] == 0)
                || (s[1] & 0xfff0) == 0x0010
                || (s[1] & 0xfff0) == 0x0020))
        // 100::/64 discard-only
        || (s[0] == 0x100 && s[1..4] == [0; 3]))
}

/// Looks names up and hands the connector only addresses that may be
/// reached: what was checked is what is connected to.
pub struct GuardedResolver {
    pub allow_private: bool,
}

/// Build a DNS resolver suitable for [`reqwest::ClientBuilder::dns_resolver`].
pub fn guarded_resolver(allow_private: bool) -> Arc<dyn reqwest::dns::Resolve> {
    Arc::new(GuardedResolver { allow_private })
}

impl reqwest::dns::Resolve for GuardedResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let allow_private = self.allow_private;
        let host = name.as_str().to_string();
        Box::pin(async move {
            let found: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            let ok: Vec<SocketAddr> = found
                .iter()
                .copied()
                .filter(|a| allowed(a.ip(), allow_private))
                .collect();
            match (ok.is_empty(), found.first()) {
                (false, _) => Ok(Box::new(ok.into_iter()) as reqwest::dns::Addrs),
                (true, Some(a)) => {
                    Err(format!("{host} resolves to {}: {}", a.ip(), refused(a.ip())).into())
                }
                (true, None) => Err(format!("{host} has no address").into()),
            }
        })
    }
}

/// An error with its causes, which carry the useful part.
fn describe(e: &reqwest::Error) -> String {
    let mut out = if e.is_timeout() {
        format!("timed out after {TIMEOUT_SECS} s")
    } else {
        e.to_string()
    };
    let mut source = std::error::Error::source(e);
    while let Some(s) = source {
        let s_text = s.to_string();
        if !out.contains(&s_text) {
            out.push_str(&format!(": {s_text}"));
        }
        source = s.source();
    }
    out
}

/// A type read as a file, not as text: documents and media (an SVG is text).
pub fn is_file_type(mime: &str) -> bool {
    (["image/", "audio/", "video/"]
        .iter()
        .any(|p| mime.starts_with(p))
        && mime != "image/svg+xml")
        || mime.starts_with("application/vnd.openxmlformats-officedocument.")
        || mime.starts_with("application/vnd.oasis.opendocument.")
        || matches!(
            mime,
            "application/pdf"
                | "application/msword"
                | "application/vnd.ms-excel"
                | "application/vnd.ms-powerpoint"
                | "application/zip"
                | "application/rtf"
        )
}

/// Reads URLs for one process: guarded addresses, no proxy, no cookies.
#[derive(Clone)]
pub struct Reader {
    client: reqwest::Client,
    check: Option<Check>,
    allow_private: bool,
}

impl Reader {
    /// `allow_private` also reaches private and loopback addresses (never
    /// link-local, multicast or unspecified ones); `check` is asked about
    /// every URL too, redirects included.
    pub fn new(allow_private: bool, check: Option<Check>) -> Reader {
        let on_redirect = check.clone();
        let client = reqwest::Client::builder()
            // A proxy would resolve names this process never checked.
            .no_proxy()
            .dns_resolver(Arc::new(GuardedResolver { allow_private }))
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() >= MAX_REDIRECTS {
                    return attempt.error(format!("more than {MAX_REDIRECTS} redirects"));
                }
                let checked = check_address(attempt.url(), allow_private)
                    .and_then(|()| on_redirect.as_ref().map_or(Ok(()), |c| c(attempt.url())));
                match checked {
                    Ok(()) => attempt.follow(),
                    Err(e) => attempt.error(format!("redirected to a URL that is refused: {e}")),
                }
            }))
            .timeout(Duration::from_secs(TIMEOUT_SECS))
            .connect_timeout(Duration::from_secs(10))
            .user_agent(concat!(
                concat!(korestra_domain::product!(), "-web-fetch/"),
                env!("CARGO_PKG_VERSION")
            ))
            .build()
            .expect("a client with no TLS or proxy settings of its own builds");
        Reader {
            client,
            check,
            allow_private,
        }
    }

    /// GET one URL: its status, type and body (a page up to
    /// [`MAX_PAGE_BYTES`], cut beyond; a file up to [`MAX_FILE_BYTES`]).
    pub async fn get(&self, raw: &str) -> Result<RawPage, String> {
        let url = Url::parse(raw.trim()).map_err(|e| format!("{raw:?} is not a URL ({e})"))?;
        check_address(&url, self.allow_private)?;
        if let Some(c) = &self.check {
            c(&url)?;
        }
        let mut response = self
            .client
            .get(url)
            .header(
                reqwest::header::ACCEPT,
                "text/html,application/xhtml+xml,application/json,text/plain;q=0.9,*/*;q=0.5",
            )
            .send()
            .await
            .map_err(|e| describe(&e))?;
        let final_url = response.url().to_string();
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        // A file may be larger than a page.
        let mime = content_type.split(';').next().unwrap_or("").trim();
        let limit = if is_file_type(mime) || mime.is_empty() || mime == "application/octet-stream" {
            MAX_FILE_BYTES
        } else {
            MAX_PAGE_BYTES
        };
        let mut body = Vec::new();
        let mut truncated = false;
        while let Some(chunk) = response.chunk().await.map_err(|e| describe(&e))? {
            let room = limit - body.len();
            if chunk.len() > room {
                body.extend_from_slice(&chunk[..room]);
                truncated = true;
                break;
            }
            body.extend_from_slice(&chunk);
        }
        use base64::Engine as _;
        Ok(RawPage {
            url: final_url,
            status,
            content_type,
            body: base64::engine::general_purpose::STANDARD.encode(&body),
            truncated,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_literal_is_checked_before_any_request() {
        for raw in [
            "file:///etc/passwd",
            "ftp://example.com/x",
            "http://user:pw@example.com/",
            "http://127.0.0.1:8080/api",
            "http://[::1]/",
            "http://169.254.169.254/latest/meta-data/",
            "http://0x7f000001/",
            "http://[64:ff9b:1::1]/",
            "http://[::ffff:0:127.0.0.1]/",
        ] {
            let url = Url::parse(raw).unwrap();
            assert!(check_address(&url, false).is_err(), "{raw} must be refused");
        }
        assert!(check_address(&Url::parse("http://127.0.0.1:8080/").unwrap(), true).is_ok());
        assert!(
            check_address(&Url::parse("http://169.254.169.254/").unwrap(), true).is_err(),
            "cloud metadata even in private mode"
        );
        assert!(check_address(&Url::parse("https://example.com/").unwrap(), false).is_ok());
    }

    #[tokio::test]
    async fn a_loopback_page_is_read_only_when_private_addresses_are_allowed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await;
                let body = "hello from a loopback page";
                let _ = s
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await;
            }
        });
        let url = format!("http://localhost:{port}/x");
        assert!(Reader::new(false, None).get(&url).await.is_err());
        let page = Reader::new(true, None).get(&url).await.unwrap();
        assert_eq!(page.status, 200);
        assert_eq!(page.content_type, "text/plain");
        assert_eq!(page.bytes().unwrap(), b"hello from a loopback page");
        let refuse_all: Check = Arc::new(|_| Err("no".into()));
        assert!(Reader::new(true, Some(refuse_all)).get(&url).await.is_err());
    }
}
