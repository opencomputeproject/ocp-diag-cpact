// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! `binascii` base64 as Python implements it (`b2a_base64` / non-strict `a2b_base64`).
//!
//! paramiko decodes `known_hosts` keys with `base64.decodebytes` (non-strict: characters
//! outside the alphabet are skipped) and prints keys with `encodebytes`; record/replay
//! captures store non-UTF-8 bytes in base64 as well.

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// `binascii.Error` text.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Base64Error(pub String);

/// Standard base64 with `=` padding and no newlines.
#[must_use]
pub fn encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3).saturating_mul(4));
    for chunk in data.chunks(3) {
        let b0 = chunk.first().copied().unwrap_or(0);
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        let idx = [b0 >> 2, ((b0 & 0x03) << 4) | (b1 >> 4), ((b1 & 0x0f) << 2) | (b2 >> 6), b2 & 0x3f];
        let emit = chunk.len().saturating_add(1);
        for (i, &v) in idx.iter().enumerate() {
            if i < emit {
                out.push(char::from(ALPHABET.get(usize::from(v)).copied().unwrap_or(b'A')));
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn decode_char(c: u8) -> Option<u8> {
    match c {
        b'A'..=b'Z' => Some(c.wrapping_sub(b'A')),
        b'a'..=b'z' => Some(c.wrapping_sub(b'a').wrapping_add(26)),
        b'0'..=b'9' => Some(c.wrapping_sub(b'0').wrapping_add(52)),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// `binascii.a2b_base64(data)` (non-strict), as `base64.decodebytes` calls it.
///
/// # Errors
/// `Incorrect padding`, or the "1 more than a multiple of 4" message, exactly as
/// CPython 3.11 raises them.
pub fn decode_lenient(data: &[u8]) -> Result<Vec<u8>, Base64Error> {
    let mut out = Vec::with_capacity(data.len().saturating_mul(3) / 4);
    let mut quad_pos = 0u8;
    let mut leftchar = 0u8;
    let mut pads = 0u8;
    for &ch in data {
        if ch == b'=' {
            pads = pads.saturating_add(1);
            if quad_pos >= 2 && quad_pos.saturating_add(pads) >= 4 {
                return Ok(out);
            }
            continue;
        }
        let Some(v) = decode_char(ch) else { continue };
        match quad_pos {
            0 => {
                quad_pos = 1;
                leftchar = v;
            }
            1 => {
                quad_pos = 2;
                out.push((leftchar << 2) | (v >> 4));
                leftchar = v & 0x0f;
            }
            2 => {
                quad_pos = 3;
                out.push((leftchar << 4) | (v >> 2));
                leftchar = v & 0x03;
            }
            _ => {
                quad_pos = 0;
                out.push((leftchar << 6) | v);
                leftchar = 0;
            }
        }
    }
    match quad_pos {
        0 => Ok(out),
        1 => Err(Base64Error(format!(
            "Invalid base64-encoded string: number of data characters ({}) cannot be 1 more than a multiple of 4",
            (out.len() / 3).saturating_mul(4).saturating_add(1)
        ))),
        // CATCH-ALL: quad positions 2 and 3 both mean missing padding.
        _ => Err(Base64Error("Incorrect padding".to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_python_errors() {
        assert_eq!(encode(b""), "");
        assert_eq!(encode(b"f"), "Zg==");
        assert_eq!(encode(b"fo"), "Zm8=");
        assert_eq!(encode(b"foo"), "Zm9v");
        assert_eq!(decode_lenient(b"Zm9v").unwrap(), b"foo");
        assert_eq!(decode_lenient(b"Zm8=").unwrap(), b"fo");
        assert_eq!(decode_lenient(b"Z m\n9v!").unwrap(), b"foo");
        assert_eq!(decode_lenient(b"Zm8").unwrap_err().to_string(), "Incorrect padding");
        assert_eq!(
            decode_lenient(b"Zm9vZ").unwrap_err().to_string(),
            "Invalid base64-encoded string: number of data characters (5) cannot be 1 more than a multiple of 4"
        );
    }
}
