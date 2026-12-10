//! SSE framing, HTTP/1.1 transfer decoding, and native `/api/event` connect handshake.
//!
//! Accumulates multi-line `data:` fields until a blank line (`\n\n` boundary), treats malformed
//! JSON as a stream error triggering reconnect/resync (`packages/client/src/promise/generated/client.ts:503-518`),
//! and enforces the 2 s `CONNECT_TIMEOUT` handshake deadline from request start until
//! `server.connected` arrives (`packages/client/src/solid/connection.ts:32,81-109`).

use serde_json::Value;

use super::Incoming;
use crate::wire_error::{WireError, WireKind};

/// Maximum buffered size for one SSE line or assembled multi-line `data:` event payload.
pub(super) const FRAME_LIMIT: usize = 32 << 20;

/// Capacity above which an idle line/frame buffer shrinks back down to [`LINE_SHRINK_FLOOR`].
const LINE_SHRINK_TRIGGER: usize = 64 * 1024;
/// Retained floor after shrinking an oversized line/frame buffer (`8 KiB` hysteresis).
const LINE_SHRINK_FLOOR: usize = 8 * 1024;

/// Explicit SSE event-block accumulator (`packages/client/src/promise/generated/client.ts:503-518`):
/// collects `data:` lines until a blank line (`\n\n` boundary), joins them with `\n`, retains a
/// bounded reusable buffer (`8 KiB` hysteresis), and fails the stream on malformed JSON or
/// oversized payloads so reconnect/resync runs.
pub(super) enum FrameAccumulator {
    /// No `data:` lines buffered in the current SSE event block.
    Idle { buf: String },
    /// One or more `data:` lines buffered, awaiting a blank-line terminator.
    Collecting { data: String },
}

pub(super) enum FrameOutcome {
    /// Still collecting, or an ignored comment / empty block / `server.heartbeat`.
    None,
    /// A parsed non-heartbeat event ready for `stream_step`.
    Event(Incoming),
    /// Malformed JSON or oversized payload: abort this stream so reconnect/resync runs.
    Error(WireError),
}

impl FrameAccumulator {
    pub(super) fn new() -> Self {
        Self::Idle { buf: String::new() }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn shrink_idle(&mut self) {
        if let Self::Idle { buf } = self
            && buf.capacity() > LINE_SHRINK_FLOOR
        {
            buf.clear();
            buf.shrink_to(LINE_SHRINK_FLOOR);
        }
    }

    pub(super) fn step(&mut self, line: &str) -> FrameOutcome {
        if line.is_empty() {
            let prev = std::mem::replace(self, Self::Idle { buf: String::new() });
            let Self::Collecting { mut data } = prev else {
                *self = prev;
                return FrameOutcome::None;
            };
            let outcome = match parse_payload(&data) {
                Ok(Some(event)) => FrameOutcome::Event(event),
                Ok(None) => FrameOutcome::None,
                Err(err) => FrameOutcome::Error(err),
            };
            data.clear();
            if data.capacity() > LINE_SHRINK_TRIGGER {
                data.shrink_to(LINE_SHRINK_FLOOR);
            }
            *self = Self::Idle { buf: data };
            return outcome;
        }
        let Some(rest) = line.strip_prefix("data:") else {
            return FrameOutcome::None;
        };
        // WHATWG EventSource: strip at most one leading ASCII space after `data:`.
        let value = rest.strip_prefix(' ').unwrap_or(rest);
        match std::mem::replace(self, Self::Idle { buf: String::new() }) {
            Self::Idle { mut buf } => {
                if value.len() > FRAME_LIMIT {
                    shrink_buf(&mut buf);
                    *self = Self::Idle { buf };
                    return FrameOutcome::Error(too_large());
                }
                buf.clear();
                buf.push_str(value);
                *self = Self::Collecting { data: buf };
            }
            Self::Collecting { mut data } => {
                if data.len().saturating_add(1).saturating_add(value.len()) > FRAME_LIMIT {
                    shrink_buf(&mut data);
                    *self = Self::Idle { buf: data };
                    return FrameOutcome::Error(too_large());
                }
                data.push('\n');
                data.push_str(value);
                *self = Self::Collecting { data };
            }
        }
        FrameOutcome::None
    }
}

fn shrink_buf(buf: &mut String) {
    buf.clear();
    if buf.capacity() > LINE_SHRINK_FLOOR {
        buf.shrink_to(LINE_SHRINK_FLOOR);
    }
}

#[cold]
#[inline(never)]
fn too_large() -> WireError {
    WireError::new("GET", "/api/event", WireKind::TooLarge { limit: FRAME_LIMIT as u64, length: None })
}

#[cold]
#[inline(never)]
fn invalid_json_err(err: serde_json::Error) -> WireError {
    WireError::new("GET", "/api/event", WireKind::Dropped(format!("invalid JSON in event stream: {err}")))
}

/// Parses one complete SSE JSON payload (`packages/client/src/promise/generated/client.ts:503-518`).
/// Invalid JSON returns a stream error so the worker reconnects and resyncs; empty `type` and
/// `server.heartbeat` return `Ok(None)`.
fn parse_payload(payload: &str) -> Result<Option<Incoming>, WireError> {
    let mut v = crate::json::from_str::<Value>(payload).map_err(invalid_json_err)?;
    let ty = v["type"].as_str().unwrap_or("").to_owned();
    if ty.is_empty() || ty == "server.heartbeat" {
        return Ok(None);
    }
    let mut data = v["data"].take();
    // Compaction and notice events keep `eventID`; execution events use `executionEventID` for
    // sound dedup and `Transcript::apply_idle`.
    if let Some(id) = v["id"].as_str() {
        if ty.starts_with("session.compaction.") || ty == "session.shell.started" || crate::model::is_notice_event(&ty) {
            data["eventID"] = id.into();
        } else if ty.starts_with("session.execution.") {
            data["executionEventID"] = id.into();
        }
    }
    // When a request was asked, for the inbox's waiting age.
    if ty.starts_with("session.execution.")
        || matches!(ty.as_str(), "session.created" | "permission.asked" | "form.created" | "session.archived" | "session.unarchived")
    {
        data["eventCreated"] = v["created"].clone();
    }
    // The location an event is about (a branch change's folder, the location `location.shutdown`
    // evicted, a location-scoped catalog update).
    let location = v["location"].take();
    if !location.is_null() && (data.is_object() || data.is_null()) {
        data["eventLocation"] = location;
    }
    Ok(Some(Incoming::Event { ty, data }))
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) use native::{ChunkState, ChunkStep, ConnectedSse, SseLineBuffer, dial_sse, down};

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::io::{self, ErrorKind, Read, Write};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
    use std::time::Duration;

    use rune_core::time::Instant;

    use super::{FRAME_LIMIT, LINE_SHRINK_FLOOR, LINE_SHRINK_TRIGGER, too_large};
    use crate::client::polled::SseTransport;
    use crate::client::{Server, http, worker};
    use crate::wire_error::{WireError, WireKind};

    const MAX_HEADER_BYTES: usize = 16 * 1024;
    const ERROR_BODY_LIMIT: usize = 64 << 10;
    const MAX_CHUNK_LINE: u16 = 8 * 1024;

    pub(in crate::client) fn down(kind: WireKind) -> WireError {
        WireError::new("GET", "/api/event", kind)
    }

    #[cold]
    #[inline(never)]
    fn invalid_utf8_err(err: std::str::Utf8Error) -> WireError {
        down(WireKind::Dropped(format!("invalid UTF-8 in event stream: {err}")))
    }

    #[cold]
    #[inline(never)]
    fn malformed_chunk(reason: &'static str) -> WireError {
        down(WireKind::Dropped(reason.to_owned()))
    }

    /// Explicit HTTP/1.1 response body transfer-decoding state machine (identity or chunked).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(in crate::client) enum ChunkState {
        /// Identity framing: raw bytes pass straight through (bounded by `Content-Length` if set).
        Identity { remaining: Option<u64> },
        /// Chunked framing: parsing `<hex-size>[;chunk-ext]\r\n` with zero heap allocation.
        SizeLine { size: usize, digits: u8, trailing_ws: bool, in_ext: bool, saw_cr: bool, line_len: u16 },
        /// Chunked framing: forwarding the next `remaining` payload bytes of the current chunk.
        Data { remaining: usize },
        /// Chunked framing: consuming the trailing `\r\n` after a chunk's payload.
        DataCrLf { saw_cr: bool },
        /// Chunked framing: consuming optional trailer headers until the terminating empty line.
        Trailers { line_len: u16, saw_cr: bool },
        /// Terminal `0` chunk + trailers or `Content-Length` reached cleanly.
        Eof,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(in crate::client) enum ChunkStep {
        Continue,
        Stopped,
        Eof,
    }

    impl ChunkState {
        pub(in crate::client) const fn identity(remaining: Option<u64>) -> Self {
            Self::Identity { remaining }
        }

        pub(in crate::client) const fn chunked() -> Self {
            Self::SizeLine { size: 0, digits: 0, trailing_ws: false, in_ext: false, saw_cr: false, line_len: 0 }
        }

        /// Feeds raw HTTP body bytes through the transfer decoder, passing decoded payload slices
        /// to `on_bytes` (`Ok(false)` stops immediately without error).
        pub(in crate::client) fn feed(
            &mut self,
            mut input: &[u8],
            on_bytes: &mut impl FnMut(&[u8]) -> Result<bool, WireError>,
        ) -> Result<ChunkStep, WireError> {
            loop {
                match self {
                    Self::Eof => return Ok(ChunkStep::Eof),
                    Self::Identity { remaining: None } => {
                        if !input.is_empty() && !on_bytes(input)? {
                            return Ok(ChunkStep::Stopped);
                        }
                        return Ok(ChunkStep::Continue);
                    }
                    Self::Identity { remaining: Some(rem) } => {
                        if *rem == 0 {
                            *self = Self::Eof;
                            return Ok(ChunkStep::Eof);
                        }
                        if input.is_empty() {
                            return Ok(ChunkStep::Continue);
                        }
                        let take = (input.len() as u64).min(*rem) as usize;
                        let slice = &input[..take];
                        input = &input[take..];
                        *rem -= take as u64;
                        let finished = *rem == 0;
                        if !on_bytes(slice)? {
                            if finished { *self = Self::Eof; }
                            return Ok(ChunkStep::Stopped);
                        }
                        if finished {
                            *self = Self::Eof;
                            return Ok(ChunkStep::Eof);
                        }
                    }
                    Self::SizeLine { size, digits, trailing_ws, in_ext, saw_cr, line_len } => {
                        let Some((&b, rest)) = input.split_first() else { return Ok(ChunkStep::Continue) };
                        input = rest;
                        if b == b'\n' {
                            if *digits == 0 { return Err(malformed_chunk("empty HTTP chunk size")); }
                            let chunk_len = *size;
                            *self = if chunk_len == 0 {
                                Self::Trailers { line_len: 0, saw_cr: false }
                            } else {
                                Self::Data { remaining: chunk_len }
                            };
                        } else if b == b'\r' && !*saw_cr {
                            *saw_cr = true;
                        } else if *saw_cr {
                            return Err(malformed_chunk("bare CR in HTTP chunk size"));
                        } else {
                            if *line_len >= MAX_CHUNK_LINE { return Err(malformed_chunk("HTTP chunk size line too long")); }
                            *line_len += 1;
                            if *in_ext {
                                // Ignore chunk extensions until CRLF.
                            } else if b == b';' {
                                *in_ext = true;
                            } else if b == b' ' || b == b'\t' {
                                if *digits > 0 { *trailing_ws = true; }
                            } else if !*trailing_ws
                                && let Some(d) = (b as char).to_digit(16)
                            {
                                let Some(next) = size.checked_mul(16).and_then(|v| v.checked_add(d as usize)) else {
                                    return Err(malformed_chunk("HTTP chunk size overflow"));
                                };
                                *size = next;
                                *digits = digits.saturating_add(1);
                            } else {
                                return Err(malformed_chunk("invalid HTTP chunk size"));
                            }
                        }
                    }
                    Self::Data { remaining } => {
                        if input.is_empty() { return Ok(ChunkStep::Continue); }
                        let take = input.len().min(*remaining);
                        let slice = &input[..take];
                        input = &input[take..];
                        *remaining -= take;
                        if *remaining == 0 { *self = Self::DataCrLf { saw_cr: false }; }
                        if !on_bytes(slice)? { return Ok(ChunkStep::Stopped); }
                    }
                    Self::DataCrLf { saw_cr } => {
                        let Some((&b, rest)) = input.split_first() else { return Ok(ChunkStep::Continue) };
                        input = rest;
                        if !*saw_cr && b == b'\r' {
                            *saw_cr = true;
                        } else if b == b'\n' {
                            *self = Self::chunked();
                        } else {
                            return Err(malformed_chunk("missing CRLF after HTTP chunk"));
                        }
                    }
                    Self::Trailers { line_len, saw_cr } => {
                        let Some((&b, rest)) = input.split_first() else { return Ok(ChunkStep::Continue) };
                        input = rest;
                        if !*saw_cr && b == b'\r' {
                            *saw_cr = true;
                        } else if b == b'\n' {
                            if *line_len == 0 {
                                *self = Self::Eof;
                                return Ok(ChunkStep::Eof);
                            }
                            *line_len = 0;
                            *saw_cr = false;
                        } else if *saw_cr {
                            return Err(malformed_chunk("bare CR in HTTP chunk trailer"));
                        } else {
                            if *line_len >= MAX_CHUNK_LINE { return Err(malformed_chunk("HTTP chunk trailer too long")); }
                            *line_len += 1;
                        }
                    }
                }
            }
        }
    }

    /// Incremental UTF-8 SSE line scanner with zero-copy fast path and `8 KiB` shrink hysteresis.
    pub(in crate::client) struct SseLineBuffer {
        buf: Vec<u8>,
    }

    impl SseLineBuffer {
        pub(in crate::client) fn new() -> Self {
            Self { buf: Vec::new() }
        }

        pub(in crate::client) fn shrink_idle(&mut self) {
            if self.buf.is_empty() && self.buf.capacity() > LINE_SHRINK_FLOOR {
                self.buf.shrink_to(LINE_SHRINK_FLOOR);
            }
        }

        /// Splits `bytes` on `\n`, calling `on_line` for each complete line (with trailing `\r`
        /// stripped) and enforcing [`FRAME_LIMIT`] (`32 MiB`) per line.
        pub(in crate::client) fn feed(
            &mut self,
            mut bytes: &[u8],
            on_line: &mut impl FnMut(&str) -> Result<bool, WireError>,
        ) -> Result<bool, WireError> {
            while !bytes.is_empty() {
                match bytes.iter().position(|&b| b == b'\n') {
                    Some(nl) => {
                        let seg = &bytes[..nl];
                        bytes = &bytes[nl + 1..];
                        if self.buf.is_empty() {
                            // `+ 1` counts the terminating `\n`, matching `BufRead::read_line`.
                            if seg.len().saturating_add(1) > FRAME_LIMIT {
                                return Err(too_large());
                            }
                            let raw = seg.strip_suffix(b"\r").unwrap_or(seg);
                            let line = std::str::from_utf8(raw).map_err(invalid_utf8_err)?;
                            if !on_line(line)? { return Ok(false); }
                        } else {
                            if self.buf.len().saturating_add(seg.len()).saturating_add(1) > FRAME_LIMIT {
                                self.buf.clear();
                                self.buf.shrink_to(LINE_SHRINK_FLOOR);
                                return Err(too_large());
                            }
                            self.buf.extend_from_slice(seg);
                            let raw = self.buf.strip_suffix(b"\r").unwrap_or(&self.buf);
                            let res = std::str::from_utf8(raw)
                                .map_err(invalid_utf8_err)
                                .and_then(|line| on_line(line));
                            let shrink = self.buf.capacity() > LINE_SHRINK_TRIGGER;
                            self.buf.clear();
                            if shrink { self.buf.shrink_to(LINE_SHRINK_FLOOR); }
                            if !res? { return Ok(false); }
                        }
                    }
                    None => {
                        if self.buf.len().saturating_add(bytes.len()) > FRAME_LIMIT {
                            self.buf.clear();
                            self.buf.shrink_to(LINE_SHRINK_FLOOR);
                            return Err(too_large());
                        }
                        self.buf.extend_from_slice(bytes);
                        break;
                    }
                }
            }
            Ok(true)
        }
    }

    /// Handshaked non-blocking `/api/event` stream ready to attach to the shared poller reactor.
    pub(in crate::client) struct ConnectedSse {
        pub transport: SseTransport,
        pub leftover: Vec<u8>,
        pub chunk_state: ChunkState,
        pub handshake_deadline: Instant,
    }

    struct ParsedBase {
        tls: bool,
        host_header: String,
        connect_host: String,
        port: u16,
        path_prefix: String,
    }

    struct ResponseHead {
        status: u16,
        content_type: String,
        location: Option<String>,
        chunked: bool,
        content_length: Option<u64>,
    }

    /// Opens a blocking TCP + optional TLS (`net_trust`) connection to `server`'s `/api/event`
    /// endpoint, validates the `HTTP/1.1 200 text/event-stream` response headers within
    /// `CONNECT_TIMEOUT` (2 s), switches the socket to non-blocking mode, and returns it ready
    /// for the shared `opencode-events-rune` reactor.
    pub(in crate::client) fn dial_sse(server: &Server) -> Result<ConnectedSse, WireError> {
        let deadline = Instant::now() + worker::CONNECT_TIMEOUT;
        let parsed = parse_base(&server.base)?;
        let addrs = resolve_addrs(&parsed.connect_host, parsed.port)?;
        let tcp = connect_tcp(&addrs, deadline)?;
        tcp.set_nodelay(true).ok();

        let mut transport = if parsed.tls {
            let rem = remaining(deadline)?;
            let tls = net_trust::TlsTcpStream::connect(tcp, &parsed.connect_host, rem).map_err(map_tls_err)?;
            SseTransport::Tls(Box::new(tls))
        } else {
            SseTransport::Plain(tcp)
        };

        let mut req = String::with_capacity(192);
        req.push_str("GET ");
        req.push_str(&parsed.path_prefix);
        req.push_str("/api/event HTTP/1.1\r\nHost: ");
        req.push_str(&parsed.host_header);
        req.push_str("\r\nAccept: text/event-stream\r\nCache-Control: no-cache\r\nAccept-Encoding: identity\r\nConnection: close\r\n");
        if let Some(auth) = &server.auth {
            req.push_str("Authorization: ");
            req.push_str(auth);
            req.push_str("\r\n");
        }
        req.push_str("\r\n");
        write_all_deadline(&mut transport, req.as_bytes(), deadline)?;

        let (head, leftover) = read_response_head(&mut transport, deadline)?;
        let chunk_state = if head.chunked {
            ChunkState::chunked()
        } else {
            ChunkState::identity(head.content_length)
        };

        if head.status != 200 {
            let body = read_error_body(&mut transport, &leftover, chunk_state, deadline);
            let answer = http::Answer {
                status: head.status,
                content_type: head.content_type,
                location: head.location,
                body,
                first_byte: Instant::now(),
            };
            return Err(answer
                .json("GET", "/api/event")
                .err()
                .unwrap_or_else(|| down(WireKind::Shape("an empty answer".into()))));
        }

        if !head.content_type.trim_start().to_ascii_lowercase().starts_with("text/event-stream") {
            return Err(down(WireKind::NotOpenCode {
                status: 200,
                what: http::kind_of(&head.content_type, false),
            }));
        }

        let tcp = transport.tcp();
        tcp.set_read_timeout(None).ok();
        tcp.set_write_timeout(None).ok();
        if let Err(err) = tcp.set_nonblocking(true) {
            return Err(down(WireKind::Other(format!("failed to set SSE socket non-blocking: {err}"))));
        }

        Ok(ConnectedSse { transport, leftover, chunk_state, handshake_deadline: deadline })
    }

    fn remaining(deadline: Instant) -> Result<Duration, WireError> {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() { Err(down(WireKind::TimedOut)) } else { Ok(rem) }
    }

    fn parse_base(base: &str) -> Result<ParsedBase, WireError> {
        let trimmed = base.trim();
        let Some((scheme, rest)) = trimmed.split_once("://") else {
            return Err(down(WireKind::Other(format!("invalid server URL: {trimmed}"))));
        };
        let (tls, default_port) = if scheme.eq_ignore_ascii_case("http") {
            (false, 80u16)
        } else if scheme.eq_ignore_ascii_case("https") {
            (true, 443u16)
        } else {
            return Err(down(WireKind::Other(format!("unsupported URL scheme: {scheme}"))));
        };

        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        let path_raw = rest[authority_end..].split(['?', '#']).next().unwrap_or("");
        let path_prefix = path_raw.trim_end_matches('/').to_owned();
        let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        if host_port.is_empty() {
            return Err(down(WireKind::Other(format!("missing host in server URL: {trimmed}"))));
        }

        let (connect_host, port) = if let Some(after_open) = host_port.strip_prefix('[') {
            let Some((host, after_close)) = after_open.split_once(']') else {
                return Err(down(WireKind::Other(format!("malformed IPv6 host: {host_port}"))));
            };
            let port = if let Some(p) = after_close.strip_prefix(':') {
                p.parse::<u16>().map_err(|_| down(WireKind::Other(format!("invalid port in server URL: {host_port}"))))?
            } else if after_close.is_empty() {
                default_port
            } else {
                return Err(down(WireKind::Other(format!("malformed authority: {host_port}"))));
            };
            (host.to_owned(), port)
        } else if let Some((h, p)) = host_port.rsplit_once(':')
            && let Ok(port) = p.parse::<u16>()
        {
            (h.to_owned(), port)
        } else {
            (host_port.to_owned(), default_port)
        };

        if connect_host.is_empty() {
            return Err(down(WireKind::Other(format!("missing host in server URL: {trimmed}"))));
        }
        Ok(ParsedBase { tls, host_header: host_port.to_owned(), connect_host, port, path_prefix })
    }

    fn resolve_addrs(host: &str, port: u16) -> Result<Vec<SocketAddr>, WireError> {
        if let Ok(ip) = host.parse::<IpAddr>() {
            return Ok(vec![SocketAddr::new(ip, port)]);
        }
        if host.eq_ignore_ascii_case("localhost") {
            return Ok(vec![
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
                SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port),
            ]);
        }
        let addrs: Vec<SocketAddr> = (host, port)
            .to_socket_addrs()
            .map_err(|_| down(WireKind::Unreachable("host not found".into())))?
            .collect();
        if addrs.is_empty() {
            return Err(down(WireKind::Unreachable("host not found".into())));
        }
        Ok(addrs)
    }

    fn connect_tcp(addrs: &[SocketAddr], deadline: Instant) -> Result<TcpStream, WireError> {
        let mut last_err: Option<io::Error> = None;
        for (idx, addr) in addrs.iter().enumerate() {
            let rem = remaining(deadline)?;
            let left = (addrs.len() - idx) as u32;
            let slice = if left > 1 { (rem / left).max(Duration::from_millis(500)).min(rem) } else { rem };
            match TcpStream::connect_timeout(addr, slice) {
                Ok(tcp) => return Ok(tcp),
                Err(err) => last_err = Some(err),
            }
        }
        Err(match last_err {
            Some(err) if matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => down(WireKind::TimedOut),
            Some(err) => down(WireKind::Unreachable(err.to_string())),
            None => down(WireKind::Unreachable("no connection".into())),
        })
    }

    fn map_io_err(err: io::Error) -> WireKind {
        match err.kind() {
            ErrorKind::TimedOut | ErrorKind::WouldBlock => WireKind::TimedOut,
            ErrorKind::ConnectionRefused
            | ErrorKind::AddrNotAvailable
            | ErrorKind::NetworkUnreachable
            | ErrorKind::HostUnreachable
            | ErrorKind::NetworkDown => WireKind::Unreachable(err.to_string()),
            _ => WireKind::Dropped(err.to_string()),
        }
    }

    fn map_tls_err(err: net_trust::TlsConnectError) -> WireError {
        match err {
            net_trust::TlsConnectError::InvalidHost => down(WireKind::Tls("invalid TLS server name".into())),
            net_trust::TlsConnectError::Tls(msg) => down(WireKind::Tls(msg)),
            net_trust::TlsConnectError::Io(io_err) => down(map_io_err(io_err)),
        }
    }

    fn write_all_deadline(transport: &mut SseTransport, mut data: &[u8], deadline: Instant) -> Result<(), WireError> {
        while !data.is_empty() {
            let rem = remaining(deadline)?;
            transport.tcp().set_write_timeout(Some(rem)).ok();
            match transport.write(data) {
                Ok(0) => return Err(down(WireKind::Dropped("connection closed while sending request".into()))),
                Ok(n) => data = &data[n..],
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => return Err(down(map_io_err(err))),
            }
        }
        loop {
            let rem = remaining(deadline)?;
            transport.tcp().set_write_timeout(Some(rem)).ok();
            match transport.flush() {
                Ok(()) => return Ok(()),
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => return Err(down(map_io_err(err))),
            }
        }
    }

    fn find_header_end(buf: &[u8], from: usize) -> Option<(usize, usize)> {
        let mut i = from.saturating_sub(3);
        while i + 1 < buf.len() {
            if buf[i] == b'\r' && i + 3 < buf.len() && &buf[i..i + 4] == b"\r\n\r\n" {
                return Some((i, i + 4));
            }
            if buf[i] == b'\n' && buf[i + 1] == b'\n' {
                return Some((i, i + 2));
            }
            i += 1;
        }
        None
    }

    fn read_response_head(transport: &mut SseTransport, deadline: Instant) -> Result<(ResponseHead, Vec<u8>), WireError> {
        let mut buf = Vec::with_capacity(2048);
        let mut tmp = [0u8; 4096];
        loop {
            let rem = remaining(deadline)?;
            transport.tcp().set_read_timeout(Some(rem)).ok();
            match transport.read(&mut tmp) {
                Ok(0) => return Err(down(WireKind::Dropped("the stream ended before headers".into()))),
                Ok(n) => {
                    let prev = buf.len();
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some((head_end, body_start)) = find_header_end(&buf, prev) {
                        if head_end > MAX_HEADER_BYTES {
                            return Err(down(WireKind::Other("response headers too large".into())));
                        }
                        let head = parse_response_head(&buf[..head_end])?;
                        return Ok((head, buf[body_start..].to_vec()));
                    }
                    if buf.len() > MAX_HEADER_BYTES + 4 {
                        return Err(down(WireKind::Other("response headers too large".into())));
                    }
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => return Err(down(map_io_err(err))),
            }
        }
    }

    fn parse_response_head(raw: &[u8]) -> Result<ResponseHead, WireError> {
        let mut lines = raw.split(|&b| b == b'\n');
        let first = lines.next().map(|l| l.strip_suffix(b"\r").unwrap_or(l)).unwrap_or(&[]);
        let status = parse_status_line(first)?;
        let mut content_type = String::new();
        let mut location = None;
        let mut chunked = false;
        let mut content_length = None;

        for line in lines {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            let Some(colon) = line.iter().position(|&b| b == b':') else { continue };
            let name = line[..colon].trim_ascii();
            let val = line[colon + 1..].trim_ascii();
            if name.eq_ignore_ascii_case(b"content-type") {
                content_type = String::from_utf8_lossy(val).into_owned();
            } else if name.eq_ignore_ascii_case(b"location") {
                location = Some(String::from_utf8_lossy(val).into_owned());
            } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
                chunked |= std::str::from_utf8(val)
                    .ok()
                    .is_some_and(|s| s.split(',').any(|tok| tok.trim().eq_ignore_ascii_case("chunked")));
            } else if name.eq_ignore_ascii_case(b"content-length")
                && let Ok(s) = std::str::from_utf8(val)
                && let Ok(n) = s.parse::<u64>()
            {
                content_length = Some(n);
            }
        }
        Ok(ResponseHead { status, content_type, location, chunked, content_length })
    }

    fn parse_status_line(line: &[u8]) -> Result<u16, WireError> {
        if !line.starts_with(b"HTTP/") {
            return Err(down(WireKind::NotOpenCode { status: 0, what: "an invalid HTTP response".into() }));
        }
        let Some(sp) = line.iter().position(|&b| b == b' ') else {
            return Err(down(WireKind::NotOpenCode { status: 0, what: "an invalid HTTP status line".into() }));
        };
        let rest = &line[sp + 1..];
        let code_end = rest.iter().position(|&b| b == b' ').unwrap_or(rest.len());
        let code_bytes = &rest[..code_end];
        if code_bytes.len() != 3 {
            return Err(down(WireKind::NotOpenCode { status: 0, what: "an invalid HTTP status code".into() }));
        }
        std::str::from_utf8(code_bytes)
            .ok()
            .and_then(|s| s.parse::<u16>().ok())
            .filter(|&s| (100..=599).contains(&s))
            .ok_or_else(|| down(WireKind::NotOpenCode { status: 0, what: "an invalid HTTP status code".into() }))
    }

    fn push_error_body(body: &mut Vec<u8>, slice: &[u8]) -> Result<bool, WireError> {
        let space = ERROR_BODY_LIMIT.saturating_sub(body.len());
        let take = slice.len().min(space);
        body.extend_from_slice(&slice[..take]);
        Ok(body.len() < ERROR_BODY_LIMIT)
    }

    fn read_error_body(
        transport: &mut SseTransport,
        leftover: &[u8],
        mut chunk_state: ChunkState,
        deadline: Instant,
    ) -> Vec<u8> {
        let mut body = Vec::new();
        if !leftover.is_empty() {
            match chunk_state.feed(leftover, &mut |slice| push_error_body(&mut body, slice)) {
                Ok(ChunkStep::Continue) => {}
                Ok(ChunkStep::Stopped | ChunkStep::Eof) | Err(_) => return body,
            }
        }
        if chunk_state == ChunkState::Eof || body.len() >= ERROR_BODY_LIMIT {
            return body;
        }
        let mut tmp = [0u8; 4096];
        while body.len() < ERROR_BODY_LIMIT && chunk_state != ChunkState::Eof {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() { break; }
            transport.tcp().set_read_timeout(Some(rem)).ok();
            match transport.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => match chunk_state.feed(&tmp[..n], &mut |slice| push_error_body(&mut body, slice)) {
                    Ok(ChunkStep::Continue) => {}
                    Ok(ChunkStep::Stopped | ChunkStep::Eof) | Err(_) => break,
                },
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        body
    }
}
