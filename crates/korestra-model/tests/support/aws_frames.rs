// SPDX-License-Identifier: Apache-2.0
//! AWS event-stream frames as AWS documents them (prelude, string headers,
//! JSON payload, CRCs) — what Bedrock's ConverseStream sends.
#![allow(dead_code)]

use serde_json::Value;

pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for b in bytes {
        crc ^= u32::from(*b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// One frame: total length, headers length, prelude CRC, string headers, the
/// JSON payload, message CRC.
pub fn frame(headers: &[(&str, &str)], payload: &Value) -> Vec<u8> {
    let mut h = Vec::new();
    for (name, value) in headers {
        h.push(name.len() as u8);
        h.extend_from_slice(name.as_bytes());
        h.push(7);
        h.extend_from_slice(&(value.len() as u16).to_be_bytes());
        h.extend_from_slice(value.as_bytes());
    }
    let body = payload.to_string().into_bytes();
    let total = 12 + h.len() + body.len() + 4;
    let mut out = Vec::new();
    out.extend_from_slice(&(total as u32).to_be_bytes());
    out.extend_from_slice(&(h.len() as u32).to_be_bytes());
    let prelude = crc32(&out);
    out.extend_from_slice(&prelude.to_be_bytes());
    out.extend_from_slice(&h);
    out.extend_from_slice(&body);
    let message = crc32(&out);
    out.extend_from_slice(&message.to_be_bytes());
    out
}

pub fn event(kind: &str, payload: Value) -> Vec<u8> {
    frame(
        &[
            (":event-type", kind),
            (":content-type", "application/json"),
            (":message-type", "event"),
        ],
        &payload,
    )
}
