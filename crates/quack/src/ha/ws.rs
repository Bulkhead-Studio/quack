// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! A minimal WebSocket client (RFC 6455) for Home Assistant's `/api/websocket`: plain TCP
//! (`ws://`), text messages, ping/pong and close; no extensions, no TLS. Small on purpose: the
//! body has no async runtime and Home Assistant only needs text frames, so this costs no
//! dependency. Reads never block for long: with a read timeout on the stream, [`WebSocket::read`]
//! returns `Ok(None)` when nothing complete arrived and keeps the partial frame for the next call.
//!
//! `Sec-WebSocket-Accept` is verified against the RFC 6455 SHA-1 handshake digest whenever
//! present, and is strictly required by [`WebSocket::connect`] / [`WebSocket::handshake_strict`].

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Larger messages are skipped. Most are a few KiB (a filtered `subscribe_entities`, a
/// forecast), but the entity registry and the states of a large installation are megabytes: 8,000
/// entities make a registry of about 6 MiB.
pub const MAX_MESSAGE: usize = 32 << 20;

/// A single frame larger than this is rejected without reading its payload.
const MAX_FRAME: u64 = 1 << 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    Text(String),
    /// The server closed the connection (close frame).
    Close,
}

pub struct WebSocket<S: Read + Write> {
    stream: S,
    /// Received bytes not yet consumed (a partial frame after a timeout).
    rbuf: Vec<u8>,
    /// The fragments of a message split over several frames.
    partial: Option<Fragmented>,
    max: usize,
    /// Payload bytes still to discard across reads, and whether this frame ends the message.
    skip: Option<(u64, bool)>,
    dropped: u32,
}

enum Fragmented {
    Text(Vec<u8>),
    /// Home Assistant only uses text, so only the binary message length is tracked.
    Binary(usize),
    Dropping,
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

fn is_timeout(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// Pseudo-random bytes from the OS CSPRNG (`/dev/urandom`), falling back to a splitmix64
/// counter/clock mixer only if `/dev/urandom` is unavailable.
fn fallback_random_u64() -> u64 {
    static STATE: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    // splitmix64 over a counter mixed with the clock.
    let mut z = STATE
        .fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed)
        .wrapping_add(nanos)
        .wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn random_bytes(out: &mut [u8]) {
    if let Ok(mut f) = std::fs::File::open("/dev/urandom")
        && f.read_exact(out).is_ok()
    {
        return;
    }
    for chunk in out.chunks_mut(8) {
        let r = fallback_random_u64().to_le_bytes();
        chunk.copy_from_slice(&r[..chunk.len()]);
    }
}

/// Pure-Rust RFC 3174 SHA-1 digest used solely for RFC 6455 `Sec-WebSocket-Accept` verification.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h0 = 0x6745_2301u32;
    let mut h1 = 0xEFCD_AB89u32;
    let mut h2 = 0x98BA_DCFEu32;
    let mut h3 = 0x1032_5476u32;
    let mut h4 = 0xC3D2_E1F0u32;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for block in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, chunk) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDCu32),
                _ => (b ^ c ^ d, 0xCA62_C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (dst, val) in out.chunks_exact_mut(4).zip([h0, h1, h2, h3, h4]) {
        dst.copy_from_slice(&val.to_be_bytes());
    }
    out
}

fn expected_accept(key_b64: &str) -> String {
    const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
    let mut input = Vec::with_capacity(key_b64.len() + WS_GUID.len());
    input.extend_from_slice(key_b64.as_bytes());
    input.extend_from_slice(WS_GUID.as_bytes());
    base64(&sha1(&input))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

fn base64(data: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
pub(crate) fn accept_response_for_request(req_bytes: &[u8]) -> String {
    let req = String::from_utf8_lossy(req_bytes);
    let key = req
        .lines()
        .find_map(|line| {
            let (name, val) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("sec-websocket-key")
                .then(|| val.trim())
        })
        .expect("client upgrade request missing Sec-WebSocket-Key");
    format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
        expected_accept(key)
    )
}

/// One frame, masked as a client must.
pub fn encode_frame(opcode: u8, payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
    let mut f = Vec::with_capacity(payload.len() + 14);
    f.push(0x80 | opcode);
    match payload.len() {
        n if n < 126 => f.push(0x80 | n as u8),
        n if n <= 0xFFFF => {
            f.push(0x80 | 126);
            f.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            f.push(0x80 | 127);
            f.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    f.extend_from_slice(&mask);
    f.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    f
}

/// A frame read from the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub fin: bool,
    pub opcode: u8,
    pub payload: Vec<u8>,
    /// Bytes of the buffer it took.
    pub used: usize,
    /// Payload bytes following an oversized frame header that the reader must discard.
    pub skip: u64,
}

/// A complete frame or an oversized frame's header; None = more bytes needed.
pub fn decode_frame(buf: &[u8]) -> io::Result<Option<Frame>> {
    decode_frame_max(buf, MAX_MESSAGE, MAX_MESSAGE)
}

fn decode_frame_max(
    buf: &[u8],
    max: usize,
    continuation_budget: usize,
) -> io::Result<Option<Frame>> {
    if buf.len() < 2 {
        return Ok(None);
    }
    let fin = buf[0] & 0x80 != 0;
    if buf[0] & 0x70 != 0 {
        return Err(invalid(
            "websocket: reserved bits set (no extension was negotiated)",
        ));
    }
    let opcode = buf[0] & 0x0F;
    let masked = buf[1] & 0x80 != 0;
    let (len, mut at) = match buf[1] & 0x7F {
        126 => {
            if buf.len() < 4 {
                return Ok(None);
            }
            (u16::from_be_bytes([buf[2], buf[3]]) as u64, 4)
        }
        127 => {
            if buf.len() < 10 {
                return Ok(None);
            }
            (u64::from_be_bytes(buf[2..10].try_into().unwrap()), 10)
        }
        n => (n as u64, 2),
    };
    if len > MAX_FRAME {
        return Err(invalid(format!("websocket: frame of {len} bytes")));
    }
    let mask = if masked {
        if buf.len() < at + 4 {
            return Ok(None);
        }
        let m = [buf[at], buf[at + 1], buf[at + 2], buf[at + 3]];
        at += 4;
        Some(m)
    } else {
        None
    };
    let budget = match opcode {
        0x0 => continuation_budget,
        0x1 | 0x2 => max,
        _ => MAX_MESSAGE,
    };
    if len > budget as u64 {
        if opcode > 0x2 {
            return Err(invalid(format!(
                "websocket: unexpected frame of {len} bytes"
            )));
        }
        return Ok(Some(Frame {
            fin,
            opcode,
            payload: Vec::new(),
            used: at,
            skip: len,
        }));
    }
    let end = at + len as usize;
    if buf.len() < end {
        return Ok(None);
    }
    let mut payload = buf[at..end].to_vec();
    if let Some(m) = mask {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= m[i % 4];
        }
    }
    Ok(Some(Frame {
        fin,
        opcode,
        payload,
        used: end,
        skip: 0,
    }))
}

impl WebSocket<TcpStream> {
    /// Connects to `host:port`, upgrades `path` and leaves a 1 s read timeout on the stream.
    pub fn connect(host: &str, port: u16, path: &str, timeout: Duration) -> io::Result<Self> {
        let addr = (host, port).to_socket_addrs()?.next().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, format!("{host}: no address"))
        })?;
        let stream = TcpStream::connect_timeout(&addr, timeout)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        let host_header = if port == 80 {
            host.to_string()
        } else {
            format!("{host}:{port}")
        };
        let ws = WebSocket::handshake_strict(stream, &host_header, path)?;
        ws.stream.set_read_timeout(Some(Duration::from_secs(1)))?;
        Ok(ws)
    }
}

impl WebSocket<TcpStream> {
    /// How long `read` waits for a message before it returns `None` (1 s after `connect`).
    pub fn set_read_timeout(&self, d: Duration) -> io::Result<()> {
        self.stream.set_read_timeout(Some(d))
    }
}

impl<S: Read + Write> WebSocket<S> {
    /// The HTTP upgrade on an open stream (verifies `Sec-WebSocket-Accept` if present).
    pub fn handshake(stream: S, host: &str, path: &str) -> io::Result<Self> {
        Self::handshake_inner(stream, host, path, false)
    }

    /// The HTTP upgrade on an open stream, requiring a valid `Sec-WebSocket-Accept` header.
    pub fn handshake_strict(stream: S, host: &str, path: &str) -> io::Result<Self> {
        Self::handshake_inner(stream, host, path, true)
    }

    fn handshake_inner(
        mut stream: S,
        host: &str,
        path: &str,
        require_accept: bool,
    ) -> io::Result<Self> {
        let mut key = [0u8; 16];
        random_bytes(&mut key);
        let key_b64 = base64(&key);
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: {key_b64}\r\nSec-WebSocket-Version: 13\r\n\r\n",
        );
        stream.write_all(req.as_bytes())?;
        stream.flush()?;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        let head_end = loop {
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            if buf.len() > 16 * 1024 {
                return Err(invalid("websocket: response header too long"));
            }
            let n = stream.read(&mut chunk)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "websocket: closed during the handshake",
                ));
            }
            buf.extend_from_slice(&chunk[..n]);
        };
        let head = String::from_utf8_lossy(&buf[..head_end]);
        let mut lines = head.lines();
        let status = lines.next().unwrap_or("");
        if status.split_whitespace().nth(1) != Some("101") {
            return Err(invalid(format!("websocket: upgrade refused: {status}")));
        }
        let mut has_upgrade_websocket = false;
        let mut accept_header: Option<&str> = None;
        for line in lines {
            if line.trim().is_empty() {
                continue;
            }
            if let Some((name, value)) = line.split_once(':') {
                let name = name.trim();
                let value = value.trim();
                if name.eq_ignore_ascii_case("upgrade")
                    && value
                        .split(',')
                        .any(|token| token.trim().eq_ignore_ascii_case("websocket"))
                {
                    has_upgrade_websocket = true;
                } else if name.eq_ignore_ascii_case("sec-websocket-accept") {
                    if accept_header.is_some() {
                        return Err(invalid("websocket: duplicate Sec-WebSocket-Accept"));
                    }
                    accept_header = Some(value);
                }
            }
        }
        if !has_upgrade_websocket {
            return Err(invalid("websocket: missing Upgrade: websocket header"));
        }
        let expected = expected_accept(&key_b64);
        match accept_header {
            Some(actual) => {
                if !constant_time_eq(actual.as_bytes(), expected.as_bytes()) {
                    return Err(invalid("websocket: invalid Sec-WebSocket-Accept"));
                }
            }
            None if require_accept => {
                return Err(invalid("websocket: missing Sec-WebSocket-Accept"));
            }
            None => {}
        }
        let rbuf = buf[head_end..].to_vec();
        Ok(WebSocket {
            stream,
            rbuf,
            partial: None,
            max: MAX_MESSAGE,
            skip: None,
            dropped: 0,
        })
    }

    fn send(&mut self, opcode: u8, payload: &[u8]) -> io::Result<()> {
        let mut mask = [0u8; 4];
        random_bytes(&mut mask);
        self.stream
            .write_all(&encode_frame(opcode, payload, mask))?;
        self.stream.flush()
    }

    pub fn send_text(&mut self, text: &str) -> io::Result<()> {
        self.send(0x1, text.as_bytes())
    }

    /// Sends a close frame (best effort).
    pub fn close(&mut self) {
        let _ = self.send(0x8, &1000u16.to_be_bytes());
    }

    /// Number of oversized messages fully discarded since the last call.
    pub fn take_dropped(&mut self) -> u32 {
        std::mem::take(&mut self.dropped)
    }

    /// The next message; `Ok(None)` when the read timed out first. Pings are answered here.
    /// Oversized messages are skipped as they arrive (see [`Self::take_dropped`]).
    pub fn read(&mut self) -> io::Result<Option<Message>> {
        loop {
            if let Some((remaining, fin)) = self.skip {
                let n = remaining.min(self.rbuf.len() as u64) as usize;
                self.rbuf.drain(..n);
                let remaining = remaining - n as u64;
                self.skip = (remaining > 0).then_some((remaining, fin));
                if remaining == 0 && fin {
                    self.partial = None;
                    self.dropped = self.dropped.saturating_add(1);
                }
            }
            let continuation_budget = match &self.partial {
                Some(Fragmented::Dropping) => 0,
                Some(Fragmented::Text(p)) => self.max - p.len(),
                Some(Fragmented::Binary(len)) => self.max - len,
                None => self.max,
            };
            if self.skip.is_none()
                && let Some(Frame {
                    fin,
                    opcode,
                    payload,
                    used,
                    skip,
                }) = decode_frame_max(&self.rbuf, self.max, continuation_budget)?
            {
                self.rbuf.drain(..used);
                if opcode == 0 && self.partial.is_none() {
                    return Err(invalid("websocket: continuation without a message"));
                }
                if skip > 0 || (opcode == 0 && matches!(self.partial, Some(Fragmented::Dropping))) {
                    self.partial = Some(Fragmented::Dropping);
                    self.skip = Some((skip, fin));
                    continue;
                }
                match (opcode, &mut self.partial) {
                    (0x0, Some(Fragmented::Text(p))) => {
                        p.extend_from_slice(&payload);
                        if fin {
                            let p = std::mem::take(p);
                            self.partial = None;
                            return text(p).map(Some);
                        }
                    }
                    (0x0, Some(Fragmented::Binary(len))) => {
                        *len += payload.len();
                        if fin {
                            self.partial = None;
                        }
                    }
                    (0x1, _) if fin => return text(payload).map(Some),
                    (0x1, _) => self.partial = Some(Fragmented::Text(payload)),
                    (0x2, _) if !fin => self.partial = Some(Fragmented::Binary(payload.len())),
                    (0x2 | 0xA, _) => {}
                    (0x8, _) => return Ok(Some(Message::Close)),
                    (0x9, _) => self.send(0xA, &payload)?,
                    (op, _) => return Err(invalid(format!("websocket: opcode {op}"))),
                }
                continue;
            }
            let mut chunk = [0u8; 4096];
            match self.stream.read(&mut chunk) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "websocket: connection closed",
                    ));
                }
                Ok(n) => self.rbuf.extend_from_slice(&chunk[..n]),
                Err(e) if is_timeout(&e) => return Ok(None),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }
}

fn text(p: Vec<u8>) -> io::Result<Message> {
    String::from_utf8(p)
        .map(Message::Text)
        .map_err(|_| invalid("websocket: text is not UTF-8"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_rfc_examples() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64(&[0u8; 16]).len(), 24);
    }

    #[test]
    fn frames_round_trip_at_every_length_encoding() {
        for len in [0usize, 5, 125, 126, 300, 65535, 65536, 70000] {
            let payload: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let f = encode_frame(0x1, &payload, [1, 2, 3, 4]);
            // Every prefix is "not yet".
            assert!(decode_frame(&f[..f.len() - 1]).unwrap().is_none());
            let fr = decode_frame(&f).unwrap().unwrap();
            assert!(fr.fin);
            assert_eq!(fr.opcode, 1);
            assert_eq!(fr.payload, payload);
            assert_eq!(fr.used, f.len());
        }
    }

    #[test]
    fn rejects_huge_frames_and_reserved_bits() {
        let mut f = vec![0x81, 127];
        f.extend_from_slice(&(u64::MAX).to_be_bytes());
        assert!(decode_frame(&f).is_err());
        assert!(decode_frame(&[0xC1, 0]).is_err());
    }

    #[test]
    fn a_large_installations_registry_fits() {
        // The registry of a Home Assistant with ~8,000 entities (issue #1): about 5.8 MB.
        let payload = vec![b' '; 5_764_325];
        let f = encode_frame(0x1, &payload, [1, 2, 3, 4]);
        let frame = decode_frame(&f).unwrap().unwrap();
        assert_eq!(frame.payload.len(), payload.len());
        let mut f = vec![0x81, 127];
        f.extend_from_slice(&((MAX_MESSAGE as u64) + 1).to_be_bytes());
        let fr = decode_frame(&f).unwrap().unwrap();
        assert_eq!(
            (fr.used, fr.skip, fr.payload.len()),
            (10, MAX_MESSAGE as u64 + 1, 0)
        );
    }

    /// An in-memory stream: what the "server" sent, what the client wrote.
    struct Pipe {
        input: io::Cursor<Vec<u8>>,
        output: Vec<u8>,
    }

    impl Read for Pipe {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.input.read(buf)?;
            if n == 0 && !buf.is_empty() {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            Ok(n)
        }
    }

    impl Write for Pipe {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.output.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn server_frame(fin: bool, opcode: u8, payload: &[u8]) -> Vec<u8> {
        let mut f = vec![if fin { 0x80 } else { 0 } | opcode, payload.len() as u8];
        f.extend_from_slice(payload);
        f
    }

    fn socket_with_limit(max: usize) -> WebSocket<Pipe> {
        let pipe = Pipe {
            input: io::Cursor::new(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n".to_vec(),
            ),
            output: Vec::new(),
        };
        let mut ws = WebSocket::handshake(pipe, "ha.example", "/api/websocket").unwrap();
        ws.stream.output.clear();
        ws.max = max;
        ws
    }

    #[test]
    fn oversized_frame_streams_across_timeouts_and_delivers_next_text() {
        let mut ws = socket_with_limit(8);
        // Only part of the payload has arrived when the first read times out.
        let frame = server_frame(true, 1, &[b'x'; 100]);
        let input = &mut ws.stream.input;
        input.get_mut().extend_from_slice(&frame[..32]);
        assert_eq!(ws.read().unwrap(), None);
        assert!(ws.rbuf.is_empty());
        assert_eq!(ws.take_dropped(), 0);
        let input = ws.stream.input.get_mut();
        input.extend_from_slice(&frame[32..]);
        input.extend(server_frame(true, 1, b"12345678"));
        assert_eq!(ws.read().unwrap(), Some(Message::Text("12345678".into())));
        assert_eq!(ws.take_dropped(), 1);
        assert_eq!(ws.take_dropped(), 0);
    }

    #[test]
    fn oversized_fragmented_messages_preserve_ping_and_next_text() {
        let mut ws = socket_with_limit(8);
        let input = ws.stream.input.get_mut();
        input.extend(server_frame(false, 1, b"123456"));
        let continuation = server_frame(false, 0, b"789");
        input.extend_from_slice(&continuation[..2]);
        assert_eq!(ws.read().unwrap(), None);
        assert!(matches!(ws.partial, Some(Fragmented::Dropping)));
        assert_eq!(ws.take_dropped(), 0);
        let input = ws.stream.input.get_mut();
        input.extend_from_slice(&continuation[2..]);
        input.extend(server_frame(true, 9, b"ping"));
        input.extend(server_frame(false, 0, b"tail"));
        input.extend(server_frame(true, 0, b""));
        // Cross the aggregate limit in the final continuation, too.
        input.extend(server_frame(false, 1, b"12345678"));
        input.extend(server_frame(true, 0, b"9"));
        input.extend(server_frame(true, 1, b"ok"));
        assert_eq!(ws.read().unwrap(), Some(Message::Text("ok".into())));
        let pong = decode_frame(&ws.stream.output).unwrap().unwrap();
        assert_eq!((pong.opcode, pong.payload.as_slice()), (0xA, &b"ping"[..]));
        assert_eq!(ws.take_dropped(), 2);
        assert_eq!(ws.take_dropped(), 0);
    }

    #[test]
    fn oversized_fragmented_binary_is_counted_and_skipped() {
        let mut ws = socket_with_limit(8);
        let input = ws.stream.input.get_mut();
        input.extend(server_frame(false, 2, &[0xff; 4]));
        input.extend(server_frame(false, 0, &[0xff; 4]));
        input.extend(server_frame(true, 0, &[0xff]));
        input.extend(server_frame(true, 1, b"ok"));
        assert_eq!(ws.read().unwrap(), Some(Message::Text("ok".into())));
        assert_eq!(ws.take_dropped(), 1);
    }

    #[test]
    fn frames_over_one_gib_are_rejected_from_the_header() {
        let mut header = vec![0x81, 127];
        header.extend((1_u64 << 30).to_be_bytes());
        let frame = decode_frame(&header).unwrap().unwrap();
        assert_eq!(frame.skip, 1 << 30);
        assert!(frame.payload.is_empty());
        let mut ws = socket_with_limit(8);
        let input = ws.stream.input.get_mut();
        input.extend([0x81, 127]);
        input.extend(((1_u64 << 30) + 1).to_be_bytes());
        assert_eq!(ws.read().unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn handshake_then_fragments_pings_and_close() {
        let mut input = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n".to_vec();
        input.extend(server_frame(false, 0x1, b"{\"type\":"));
        input.extend(server_frame(true, 0x9, b"hi"));
        input.extend(server_frame(true, 0x0, b"\"auth_required\"}"));
        input.extend(server_frame(true, 0x8, &[3, 232]));
        let pipe = Pipe {
            input: io::Cursor::new(input),
            output: Vec::new(),
        };
        let mut ws = WebSocket::handshake(pipe, "example.home:8123", "/api/websocket").unwrap();
        let req = String::from_utf8(ws.stream.output.clone()).unwrap();
        assert!(req.starts_with("GET /api/websocket HTTP/1.1\r\n"));
        assert!(req.contains("Sec-WebSocket-Version: 13\r\n"));
        ws.stream.output.clear();
        assert_eq!(
            ws.read().unwrap(),
            Some(Message::Text("{\"type\":\"auth_required\"}".into()))
        );
        // The ping was answered with a masked pong carrying the same payload.
        let fr = decode_frame(&ws.stream.output).unwrap().unwrap();
        assert_eq!((fr.opcode, fr.payload.as_slice()), (0xA, b"hi".as_slice()));
        assert_eq!(ws.read().unwrap(), Some(Message::Close));
        // Nothing more: a timeout, not an error.
        assert_eq!(ws.read().unwrap(), None);
    }

    #[test]
    fn handshake_refused() {
        let pipe = Pipe {
            input: io::Cursor::new(b"HTTP/1.1 404 Not Found\r\n\r\n".to_vec()),
            output: Vec::new(),
        };
        assert!(WebSocket::handshake(pipe, "h", "/api/websocket").is_err());
    }

    #[test]
    fn expected_accept_matches_rfc6455_vector() {
        assert_eq!(
            expected_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn handshake_rejects_mismatched_sec_websocket_accept() {
        let pipe = Pipe {
            input: io::Cursor::new(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: invalid-digest=\r\n\r\n"
                    .to_vec(),
            ),
            output: Vec::new(),
        };
        let err = match WebSocket::handshake(pipe, "example.home:8123", "/api/websocket") {
            Ok(_) => panic!("expected mismatched Sec-WebSocket-Accept to fail"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("invalid Sec-WebSocket-Accept"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn handshake_strict_requires_sec_websocket_accept() {
        let pipe = Pipe {
            input: io::Cursor::new(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n".to_vec(),
            ),
            output: Vec::new(),
        };
        let err = match WebSocket::handshake_strict(pipe, "example.home:8123", "/api/websocket") {
            Ok(_) => panic!("expected missing Sec-WebSocket-Accept to fail in strict mode"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("missing Sec-WebSocket-Accept"),
            "unexpected error: {err}"
        );
    }
}
