// SPDX-License-Identifier: Apache-2.0
//! AWS's binary event-stream framing (`application/vnd.amazon.eventstream`),
//! which Bedrock's `ConverseStream` answers with.
//! Each
//! frame: total length (u32 BE), headers length (u32 BE), prelude CRC-32,
//! headers, payload, message CRC-32. Both CRCs are checked; a frame that does
//! not add up ends the stream as a failure, never as text.

/// One decoded frame: its headers (string-valued ones) and payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub headers: Vec<(String, String)>,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// A frame larger than this is refused (AWS caps a message at 16 MiB).
const MAX_FRAME: usize = 16 * 1024 * 1024 + 1024;

pub fn crc32(bytes: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, slot) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    (c >> 1) ^ 0xEDB8_8320
                } else {
                    c >> 1
                };
            }
            *slot = c;
        }
        t
    });
    let mut crc = 0xFFFF_FFFFu32;
    for b in bytes {
        crc = table[((crc ^ u32::from(*b)) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

/// Bytes in, frames out, however the bytes were cut into chunks.
#[derive(Debug, Default)]
pub struct Decoder {
    buf: Vec<u8>,
}

impl Decoder {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// The next whole frame, `Ok(None)` when more bytes are needed.
    pub fn next_frame(&mut self) -> Result<Option<Frame>, String> {
        if self.buf.len() < 12 {
            return Ok(None);
        }
        let be = |b: &[u8]| u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        let total = be(&self.buf[0..4]) as usize;
        let headers_len = be(&self.buf[4..8]) as usize;
        if crc32(&self.buf[0..8]) != be(&self.buf[8..12]) {
            return Err("event stream: prelude checksum mismatch".into());
        }
        if !(16..=MAX_FRAME).contains(&total) || headers_len > total - 16 {
            return Err(format!("event stream: bad frame length {total}"));
        }
        if self.buf.len() < total {
            return Ok(None);
        }
        let frame: Vec<u8> = self.buf.drain(..total).collect();
        if crc32(&frame[..total - 4]) != be(&frame[total - 4..]) {
            return Err("event stream: message checksum mismatch".into());
        }
        let headers = parse_headers(&frame[12..12 + headers_len])?;
        Ok(Some(Frame {
            headers,
            payload: frame[12 + headers_len..total - 4].to_vec(),
        }))
    }
}

/// String headers kept; other value types skipped by their documented size.
fn parse_headers(mut h: &[u8]) -> Result<Vec<(String, String)>, String> {
    let bad = || "event stream: bad header".to_string();
    let mut out = Vec::new();
    while !h.is_empty() {
        let name_len = h[0] as usize;
        if h.len() < 1 + name_len + 1 {
            return Err(bad());
        }
        let name = String::from_utf8_lossy(&h[1..1 + name_len]).to_string();
        let kind = h[1 + name_len];
        h = &h[2 + name_len..];
        let fixed = match kind {
            0 | 1 => Some(0),
            2 => Some(1),
            3 => Some(2),
            4 => Some(4),
            5 | 8 => Some(8),
            9 => Some(16),
            6 | 7 => None,
            _ => return Err(bad()),
        };
        match fixed {
            Some(n) => {
                if h.len() < n {
                    return Err(bad());
                }
                h = &h[n..];
            }
            None => {
                if h.len() < 2 {
                    return Err(bad());
                }
                let len = u16::from_be_bytes([h[0], h[1]]) as usize;
                if h.len() < 2 + len {
                    return Err(bad());
                }
                if kind == 7 {
                    out.push((name, String::from_utf8_lossy(&h[2..2 + len]).to_string()));
                }
                h = &h[2 + len..];
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(headers: &[(&str, &str)], payload: &[u8]) -> Vec<u8> {
        let mut h = Vec::new();
        for (name, value) in headers {
            h.push(name.len() as u8);
            h.extend_from_slice(name.as_bytes());
            h.push(7);
            h.extend_from_slice(&(value.len() as u16).to_be_bytes());
            h.extend_from_slice(value.as_bytes());
        }
        // A non-string header too, which is skipped.
        h.push(3);
        h.extend_from_slice(b"num");
        h.push(4);
        h.extend_from_slice(&7u32.to_be_bytes());
        let total = 12 + h.len() + payload.len() + 4;
        let mut out = Vec::new();
        out.extend_from_slice(&(total as u32).to_be_bytes());
        out.extend_from_slice(&(h.len() as u32).to_be_bytes());
        let p = crc32(&out);
        out.extend_from_slice(&p.to_be_bytes());
        out.extend_from_slice(&h);
        out.extend_from_slice(payload);
        let m = crc32(&out);
        out.extend_from_slice(&m.to_be_bytes());
        out
    }

    #[test]
    fn the_crc_is_the_standard_one() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn frames_are_read_however_the_bytes_are_cut() {
        let bytes = [
            frame(&[(":event-type", "a")], b"{\"x\":1}"),
            frame(&[(":event-type", "b")], b"{}"),
        ]
        .concat();
        let mut d = Decoder::default();
        let mut got = Vec::new();
        for chunk in bytes.chunks(5) {
            d.push(chunk);
            while let Some(f) = d.next_frame().unwrap() {
                got.push(f);
            }
        }
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].header(":event-type"), Some("a"));
        assert_eq!(got[0].payload, b"{\"x\":1}");
        assert_eq!(got[1].header(":event-type"), Some("b"));
    }

    #[test]
    fn a_corrupted_frame_is_an_error_not_text() {
        let mut bytes = frame(&[(":event-type", "a")], b"{\"x\":1}");
        let n = bytes.len();
        bytes[n - 6] ^= 0xFF;
        let mut d = Decoder::default();
        d.push(&bytes);
        assert!(d.next_frame().is_err());
    }
}
