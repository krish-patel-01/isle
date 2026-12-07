// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 the K-Isle authors

//! K-Isle's link with a paired phone (the K-Isle Android app), with nothing of Windows in it so it is tested on
//! Linux: how the two find each other, the frames they send, the keys every frame is sealed with, and what is said.
//!
//! The phone listens and the laptop connects to it: on the phone's own hotspot the phone is the laptop's gateway,
//! and Windows lets out what it would not let in (a hotspot is a "public" network to it, its firewall closed).
//!
//! - Pairing: the island's Phone code carries, after its address, `#kisle=<secret>`, a secret for this sharing only.
//!   The app scans it and listens for a laptop that knows it; the laptop asks for `pair` and gives the phone its
//!   own id and lasting secret, sealed.
//! - Finding: the laptop tries its gateways and the phone's last address, then asks each network aloud (UDP
//!   broadcast, `PORT`) for its phone by id; only that phone answers.
//! - Every connection: each side's 16 random bytes in the clear, then keys made from the secret and both
//!   (HMAC-SHA256), one for each way, and every frame after sealed with AES-256-GCM, its nonce a count. The
//!   first sealed frame each way (`Hi`) shows the other side knows the secret.

use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};

/// The phone's port: TCP for the link, UDP for being found.
pub const PORT: u16 = 47829;
/// What both sides say first, and which protocol.
pub const MAGIC: &str = "kisle";
pub const VERSION: u32 = 1;
/// The id the laptop asks for while pairing.
pub const PAIR: &str = "pair";
/// The biggest frame: a file's piece and its seal, or a long text.
pub const MAX_FRAME: usize = 1 << 20;
/// A file is sent in pieces this big.
pub const CHUNK: usize = 64 * 1024;
/// A sealed frame's tag.
pub const TAG: usize = 16;
/// The most text sent at once (a clipboard of a whole book stays at home).
pub const MAX_TEXT: usize = 256 * 1024;
/// The biggest file either side takes.
pub const MAX_FILE: u64 = 4_000_000_000;
/// A file piece's first byte; a message's is `{`.
pub const PIECE: u8 = 1;

/// What the laptop says first, in the clear.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    pub k: String,
    pub v: u32,
    /// The phone's id, as the laptop paired it; `PAIR` while pairing.
    pub id: String,
    /// 16 random bytes, base64url.
    pub n: String,
}

/// The phone's answer, in the clear: its own random bytes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Answer {
    pub n: String,
}

/// The laptop's probe for its phone, and the phone's answer, over UDP.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Probe {
    pub k: String,
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Found {
    pub k: String,
    pub port: u16,
}

/// What is said once sealed, either way.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum Message {
    /// First, each way: the sender's name (the phone's model, the computer's name).
    Hi {
        name: String,
    },
    /// Pairing, laptop to phone: the phone's id and its lasting secret (base64url).
    Paired {
        id: String,
        secret: String,
    },
    /// Either way, while nothing else is said.
    Ping,
    /// Phone to laptop: its battery.
    Battery {
        level: u8,
        charging: bool,
    },
    /// Either way: the clipboard's text.
    Clip {
        text: String,
    },
    /// Either way: a link to open.
    Link {
        url: String,
    },
    /// Phone to laptop: text shared (not a link).
    Text {
        text: String,
    },
    /// A file begins; its pieces follow, then `End`.
    File {
        id: u32,
        name: String,
        size: u64,
    },
    End {
        id: u32,
    },
    /// The receiver has it all, or gives it up.
    Got {
        id: u32,
    },
    Cancel {
        id: u32,
    },
    /// Either side forgot the other.
    Unpair,
}

impl Message {
    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }
}

/// A sealed frame opened: a message, or a piece of a file.
#[derive(Debug, PartialEq)]
pub enum Frame {
    Message(Message),
    Piece { id: u32, bytes: Vec<u8> },
}

impl Frame {
    pub fn parse(plain: &[u8]) -> Option<Self> {
        match plain.first()? {
            &PIECE if plain.len() >= 5 => {
                let id = u32::from_be_bytes(plain[1..5].try_into().ok()?);
                Some(Frame::Piece {
                    id,
                    bytes: plain[5..].to_vec(),
                })
            }
            b'{' => serde_json::from_slice(plain).ok().map(Frame::Message),
            _ => None,
        }
    }
}

/// A piece of file `id`, ready to seal.
pub fn piece(id: u32, bytes: &[u8]) -> Vec<u8> {
    let mut plain = Vec::with_capacity(5 + bytes.len());
    plain.push(PIECE);
    plain.extend_from_slice(&id.to_be_bytes());
    plain.extend_from_slice(bytes);
    plain
}

/// A frame: its length (4 bytes, big-endian), then it.
pub fn write_frame(to: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    let length = u32::try_from(bytes.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
    let mut all = Vec::with_capacity(4 + bytes.len());
    all.extend_from_slice(&length.to_be_bytes());
    all.extend_from_slice(bytes);
    to.write_all(&all)?;
    to.flush()
}

pub fn read_frame(from: &mut impl Read) -> io::Result<Vec<u8>> {
    read_frame_up_to(from, MAX_FRAME + TAG + 5)
}

/// The most a frame may be before either side has shown it knows the secret: a greeting, never a file's piece, so
/// a stranger on the network can't have a megabyte held for it.
pub const MAX_GREETING: usize = 1024;

/// A frame no bigger than `most` bytes.
pub fn read_frame_up_to(from: &mut impl Read, most: usize) -> io::Result<Vec<u8>> {
    let mut length = [0u8; 4];
    from.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length > most {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too big"));
    }
    let mut bytes = vec![0u8; length];
    from.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// The nonce of a way's `count`th frame: 4 zero bytes, then the count.
pub fn nonce(count: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[4..].copy_from_slice(&count.to_be_bytes());
    nonce
}

/// What the keys of one connection are made from: the label, then the laptop's bytes, then the phone's.
pub fn key_input(laptop: &[u8], phone: &[u8]) -> Vec<u8> {
    let mut input = b"k-isle link 1".to_vec();
    input.extend_from_slice(laptop);
    input.extend_from_slice(phone);
    input
}

/// Each way's label, its key HMAC(base, label).
pub const TO_PHONE: &[u8] = b"laptop to phone";
pub const TO_LAPTOP: &[u8] = b"phone to laptop";

/// The pairing secret on the end of the island's Phone code.
pub fn pairing_fragment(secret: &[u8]) -> String {
    format!("#{MAGIC}={}", base64url(secret))
}

/// Whether `text` is one web link and nothing more.
pub fn is_link(text: &str) -> bool {
    let text = text.trim();
    (text.starts_with("https://") || text.starts_with("http://"))
        && !text.chars().any(char::is_whitespace)
        && text.len() < 4096
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

pub fn base64url(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..=chunk.len() {
            out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

pub fn from_base64url(text: &str) -> Option<Vec<u8>> {
    let text = text.trim_end_matches('=');
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let mut n = 0u32;
    let mut bits = 0;
    for c in text.bytes() {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        };
        n = (n << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((n >> bits) as u8);
        }
    }
    Some(out)
}

/// A phone paired, as kept beside Settings (its secret sealed by Windows for this user alone).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Paired {
    pub id: String,
    pub name: String,
    /// The secret, sealed (DPAPI), base64url.
    pub secret: String,
    /// Where it was last found.
    #[serde(default)]
    pub address: Option<String>,
    pub added_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_both_ways() {
        for bytes in [&b""[..], b"h", b"hi", b"hi!", b"\xfb\xff\xbf\x00\x01"] {
            assert_eq!(from_base64url(&base64url(bytes)).unwrap(), bytes);
        }
        assert_eq!(base64url(b"\xfb\xff\xbf"), "-_-_");
        assert!(from_base64url("a b").is_none());
    }

    #[test]
    fn frames_round_trip() {
        let mut wire = Vec::new();
        write_frame(&mut wire, b"hello").unwrap();
        write_frame(&mut wire, b"").unwrap();
        let mut from = &wire[..];
        assert_eq!(read_frame(&mut from).unwrap(), b"hello");
        assert_eq!(read_frame(&mut from).unwrap(), b"");
        assert!(read_frame(&mut from).is_err());
        let too_big = ((MAX_FRAME + 100) as u32).to_be_bytes();
        assert!(read_frame(&mut &too_big[..]).is_err());
        let mut greeting = Vec::new();
        write_frame(&mut greeting, &[b'x'; MAX_GREETING + 1]).unwrap();
        assert!(read_frame_up_to(&mut &greeting[..], MAX_GREETING).is_err());
    }

    #[test]
    fn messages_and_pieces() {
        let message = Message::Battery {
            level: 83,
            charging: true,
        };
        let bytes = message.to_bytes();
        assert_eq!(
            String::from_utf8(bytes.clone()).unwrap(),
            r#"{"t":"battery","level":83,"charging":true}"#
        );
        assert_eq!(Frame::parse(&bytes), Some(Frame::Message(message)));
        assert_eq!(
            Frame::parse(&Message::Ping.to_bytes()),
            Some(Frame::Message(Message::Ping))
        );
        assert_eq!(
            Frame::parse(&piece(7, b"abc")),
            Some(Frame::Piece {
                id: 7,
                bytes: b"abc".to_vec()
            })
        );
        assert_eq!(Frame::parse(b"x"), None);
        assert_eq!(Frame::parse(br#"{"t":"nope"}"#), None);
    }

    #[test]
    fn nonces_count() {
        assert_eq!(nonce(0), [0; 12]);
        assert_eq!(nonce(258)[10..], [1, 2]);
    }

    #[test]
    fn links_are_known() {
        assert!(is_link("https://example.com/a?b=c"));
        assert!(is_link("  http://x.y  "));
        assert!(!is_link("see https://example.com"));
        assert!(!is_link("ftp://x"));
    }

    #[test]
    fn the_code_carries_the_secret() {
        assert_eq!(pairing_fragment(b"hi"), "#kisle=aGk");
    }
}
