//! App-independent Luau `WebSocket` service (`WebSocket:Connect`) with an explicit lifecycle
//! state machine, bounded outbound/inbound queues, TLS via `net-trust`, and automatic teardown
//! when the owning plugin half reloads or stops.

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use mlua::{FromLua, Function, Lua, MultiValue, Table, Value};
use opencode_plugin_spec as spec;
use rune_luau::Data;

use crate::luau::method;

/// Bounded outbound frames per socket.
const MAX_OUTBOUND: usize = 256;

/// Bounded queued inbound events per plugin half.
const MAX_INBOUND: usize = 1024;

/// Maximum incoming WebSocket message size (16 MiB).
#[cfg(not(target_arch = "wasm32"))]
const MAX_MESSAGE_BYTES: usize = 16 << 20;

/// Maximum incoming WebSocket frame size (4 MiB).
#[cfg(not(target_arch = "wasm32"))]
const MAX_FRAME_BYTES: usize = 4 << 20;

/// Explicit lifecycle phase of a plugin WebSocket connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WsPhase {
    Connecting,
    Open,
    Closing,
    Closed,
}

impl WsPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Open => "open",
            Self::Closing => "closing",
            Self::Closed => "closed",
        }
    }
}

/// Inputs driving [`step`].
#[derive(Debug)]
pub enum WsEvent {
    Connected,
    MessageText(String),
    MessageBinary(Vec<u8>),
    CloseRequested { code: u16, reason: String },
    PeerClosed { code: u16, reason: String },
    Failed(String),
}

/// Effects emitted by [`step`] for the caller to execute.
#[derive(Debug)]
pub enum WsEffect {
    EmitOpened,
    EmitMessage { text: Option<String>, bytes: Option<Vec<u8>>, binary: bool },
    EmitError(String),
    EmitClosed { code: u16, reason: String },
    SendClose { code: u16, reason: String },
}

/// Pure transition function for a WebSocket connection's explicit state machine.
pub fn step(phase: &mut WsPhase, event: WsEvent) -> Vec<WsEffect> {
    match (*phase, event) {
        (WsPhase::Connecting, WsEvent::Connected) => {
            *phase = WsPhase::Open;
            vec![WsEffect::EmitOpened]
        }
        (WsPhase::Connecting | WsPhase::Open, WsEvent::CloseRequested { code, reason }) => {
            *phase = WsPhase::Closing;
            vec![WsEffect::SendClose { code, reason }]
        }
        (WsPhase::Open, WsEvent::MessageText(text)) => {
            vec![WsEffect::EmitMessage { text: Some(text), bytes: None, binary: false }]
        }
        (WsPhase::Open, WsEvent::MessageBinary(bytes)) => {
            vec![WsEffect::EmitMessage { text: None, bytes: Some(bytes), binary: true }]
        }
        (WsPhase::Connecting | WsPhase::Open | WsPhase::Closing, WsEvent::PeerClosed { code, reason }) => {
            *phase = WsPhase::Closed;
            vec![WsEffect::EmitClosed { code, reason }]
        }
        (WsPhase::Connecting | WsPhase::Open | WsPhase::Closing, WsEvent::Failed(message)) => {
            *phase = WsPhase::Closed;
            vec![WsEffect::EmitError(message.clone()), WsEffect::EmitClosed { code: 1006, reason: message }]
        }
        _ => Vec::new(),
    }
}

/// Signal payload ready to marshal directly into Luau (preserving native `buffer` for binary frames).
pub enum WsPayload {
    Empty,
    Message { text: Option<String>, bytes: Option<Vec<u8>>, binary: bool },
    Closed { code: i64, reason: String },
    Error { message: String },
}

impl WsPayload {
    pub fn into_lua_args(&self, lua: &Lua) -> mlua::Result<MultiValue> {
        let mut args = MultiValue::new();
        match self {
            Self::Empty => {}
            Self::Message { text, bytes, binary } => {
                let t = lua.create_table()?;
                t.raw_set("binary", *binary)?;
                if let Some(s) = text {
                    t.raw_set("text", s.as_str())?;
                }
                if let Some(b) = bytes {
                    t.raw_set("bytes", lua.create_buffer(b)?)?;
                }
                args.push_back(Value::Table(t));
            }
            Self::Closed { code, reason } => {
                let t = lua.create_table()?;
                t.raw_set("code", *code)?;
                t.raw_set("reason", reason.as_str())?;
                args.push_back(Value::Table(t));
            }
            Self::Error { message } => {
                let t = lua.create_table()?;
                t.raw_set("message", message.as_str())?;
                args.push_back(Value::Table(t));
            }
        }
        Ok(args)
    }
}

enum Inbound {
    Opened,
    Message { text: Option<String>, bytes: Option<Vec<u8>>, binary: bool },
    Closed { code: u16, reason: String },
    Error(String),
}

enum OutboundCmd {
    Text(String),
    Binary(Vec<u8>),
    Close { code: u16, reason: String },
    Abort,
}

#[derive(Clone)]
struct Control {
    phase: Arc<Mutex<WsPhase>>,
    #[cfg(not(target_arch = "wasm32"))]
    tx: std::sync::mpsc::SyncSender<OutboundCmd>,
    #[cfg(not(target_arch = "wasm32"))]
    pending_close: Arc<Mutex<Option<(u16, String)>>>,
    inbox: Arc<Mutex<VecDeque<(u64, Inbound)>>>,
    id: u64,
    waker: Option<rune::Waker>,
}

impl Control {
    fn state(&self) -> WsPhase {
        self.phase.lock().map(|g| *g).unwrap_or(WsPhase::Closed)
    }

    fn send(&self, cmd: OutboundCmd) -> bool {
        let phase = self.state();
        if !matches!(phase, WsPhase::Connecting | WsPhase::Open) {
            return false;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.tx.try_send(cmd).is_ok()
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = cmd;
            false
        }
    }

    fn close(&self, code: u16, reason: String) {
        let effects = match self.phase.lock() {
            Ok(mut p) => step(&mut p, WsEvent::CloseRequested { code, reason }),
            Err(_) => return,
        };
        for effect in effects {
            if let WsEffect::SendClose { code, reason } = effect {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    if let Ok(mut slot) = self.pending_close.lock() {
                        *slot = Some((code, reason.clone()));
                    }
                    self.tx.try_send(OutboundCmd::Close { code, reason }).ok();
                }
                #[cfg(target_arch = "wasm32")]
                {
                    let _ = (code, reason);
                    self.apply_event(WsEvent::PeerClosed { code: 1000, reason: String::new() });
                }
            }
        }
    }

    fn abort(&self) {
        if let Ok(mut p) = self.phase.lock() {
            *p = WsPhase::Closed;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.tx.try_send(OutboundCmd::Abort).ok();
        }
    }

    fn apply_event(&self, event: WsEvent) {
        let effects = match self.phase.lock() {
            Ok(mut p) => step(&mut p, event),
            Err(_) => return,
        };
        if effects.is_empty() {
            return;
        }
        if let Ok(mut q) = self.inbox.lock() {
            for effect in effects {
                let item = match effect {
                    WsEffect::EmitOpened => Inbound::Opened,
                    WsEffect::EmitMessage { text, bytes, binary } => {
                        if q.len() >= MAX_INBOUND {
                            continue;
                        }
                        Inbound::Message { text, bytes, binary }
                    }
                    WsEffect::EmitError(msg) => Inbound::Error(msg),
                    WsEffect::EmitClosed { code, reason } => Inbound::Closed { code, reason },
                    WsEffect::SendClose { .. } => continue,
                };
                q.push_back((self.id, item));
            }
        }
        if let Some(w) = &self.waker {
            w();
        }
    }
}

struct WsEntry {
    vm: u64,
    control: Control,
    opened: Value,
    message: Value,
    closed: Value,
    error: Value,
}

/// All live WebSockets belonging to one plugin half.
#[derive(Default)]
pub struct WebSockets {
    conns: RefCell<HashMap<u64, WsEntry>>,
    inbox: Arc<Mutex<VecDeque<(u64, Inbound)>>>,
}

impl Drop for WebSockets {
    fn drop(&mut self) {
        self.reap(None);
    }
}

impl WebSockets {
    /// Whether this half has any open or connecting WebSockets.
    pub fn is_busy(&self) -> bool {
        !self.conns.borrow().is_empty()
    }

    /// Drains queued WebSocket events for `vm` as `(signal, payload)` pairs.
    pub fn drain(&self, vm: u64) -> Vec<(Value, WsPayload)> {
        let events: Vec<(u64, Inbound)> = match self.inbox.lock() {
            Ok(mut q) if !q.is_empty() => q.drain(..).collect(),
            _ => return Vec::new(),
        };
        let mut out = Vec::new();
        let mut conns = self.conns.borrow_mut();
        for (id, ev) in events {
            let Some(entry) = conns.get(&id).filter(|e| e.vm == vm) else { continue };
            match ev {
                Inbound::Opened => out.push((entry.opened.clone(), WsPayload::Empty)),
                Inbound::Message { text, bytes, binary } => {
                    out.push((entry.message.clone(), WsPayload::Message { text, bytes, binary }));
                }
                Inbound::Error(message) => {
                    out.push((entry.error.clone(), WsPayload::Error { message }));
                }
                Inbound::Closed { code, reason } => {
                    out.push((entry.closed.clone(), WsPayload::Closed { code: i64::from(code), reason }));
                    conns.remove(&id);
                }
            }
        }
        out
    }

    /// Aborts and drops every WebSocket of this half whose VM is not `keep_vm`.
    pub fn reap(&self, keep_vm: Option<u64>) {
        self.conns.borrow_mut().retain(|_, entry| {
            let keep = Some(entry.vm) == keep_vm;
            if !keep {
                entry.control.abort();
            }
            keep
        });
    }
}

static NEXT_WS: AtomicU64 = AtomicU64::new(1);

/// Populates the `WebSocket` service table (`Connect`).
pub fn build(
    lua: &Lua,
    t: &Table,
    sockets: Rc<WebSockets>,
    get_vm: impl Fn() -> u64 + 'static,
    script_signal: Function,
    get_waker: fn() -> Option<rune::Waker>,
) -> mlua::Result<()> {
    method(lua, t, "Connect", move |lua, (url, opts): (String, Value)| {
        connect(lua, &sockets, get_vm(), &script_signal, get_waker, url, opts)
    })
}

fn connect(
    lua: &Lua,
    sockets: &Rc<WebSockets>,
    vm: u64,
    script_signal: &Function,
    get_waker: fn() -> Option<rune::Waker>,
    url: String,
    opts_val: Value,
) -> mlua::Result<Table> {
    let opts: spec::WsConnectOptions = if opts_val.is_nil() {
        spec::WsConnectOptions::default()
    } else {
        Data::from_lua(opts_val, lua)?
            .decode()
            .map_err(|e| mlua::Error::runtime(format!("WsConnectOptions: {e}")))?
    };

    let id = NEXT_WS.fetch_add(1, Ordering::Relaxed);
    let phase = Arc::new(Mutex::new(WsPhase::Connecting));
    let waker = get_waker();

    #[cfg(not(target_arch = "wasm32"))]
    let (tx, rx) = std::sync::mpsc::sync_channel::<OutboundCmd>(MAX_OUTBOUND);

    let control = Control {
        phase,
        #[cfg(not(target_arch = "wasm32"))]
        tx,
        #[cfg(not(target_arch = "wasm32"))]
        pending_close: Arc::new(Mutex::new(None)),
        inbox: sockets.inbox.clone(),
        id,
        waker,
    };

    #[cfg(not(target_arch = "wasm32"))]
    {
        let worker = control.clone();
        let headers = opts.headers.unwrap_or_default();
        let protocols = opts.protocols.unwrap_or_default();
        let spawned = std::thread::Builder::new()
            .name(format!("plugin-ws-{id}"))
            .spawn(move || native::run(worker, url, headers, protocols, rx));
        if let Err(e) = spawned {
            control.apply_event(WsEvent::Failed(format!("failed to start WebSocket worker: {e}")));
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (url, opts);
        control.apply_event(WsEvent::Failed("WebSocket service is not available on wasm32".into()));
    }

    let opened: Value = script_signal.call(())?;
    let message: Value = script_signal.call(())?;
    let closed: Value = script_signal.call(())?;
    let error: Value = script_signal.call(())?;

    sockets.conns.borrow_mut().insert(
        id,
        WsEntry {
            vm,
            control: control.clone(),
            opened: opened.clone(),
            message: message.clone(),
            closed: closed.clone(),
            error: error.clone(),
        },
    );

    let h = lua.create_table()?;
    h.raw_set("Opened", opened)?;
    h.raw_set("Message", message)?;
    h.raw_set("Closed", closed)?;
    h.raw_set("Error", error)?;

    let c = control.clone();
    method(lua, &h, "Send", move |_, data: Value| match data {
        Value::String(s) => Ok(c.send(OutboundCmd::Text(s.to_string_lossy()))),
        Value::Buffer(b) => Ok(c.send(OutboundCmd::Binary(b.to_vec()))),
        _ => Err(mlua::Error::runtime("WebSocketHandle:Send expects a string or buffer")),
    })?;

    let c = control.clone();
    method(lua, &h, "Close", move |_, (code, reason): (Option<i64>, Option<String>)| {
        let code = code.and_then(|n| u16::try_from(n).ok()).unwrap_or(1000);
        c.close(code, reason.unwrap_or_default());
        Ok(())
    })?;

    let c = control;
    method(lua, &h, "State", move |_, ()| Ok(c.state().as_str()))?;

    Ok(h)
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::collections::BTreeMap;
    use std::io::ErrorKind;
    use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
    use std::sync::mpsc::Receiver;
    use std::time::Duration;

    use tungstenite::client::IntoClientRequest;
    use tungstenite::http::header::{HeaderName, HeaderValue};
    use tungstenite::protocol::frame::coding::CloseCode;
    use tungstenite::protocol::{CloseFrame, WebSocketConfig};
    use tungstenite::stream::MaybeTlsStream;
    use tungstenite::{Error as WsError, Message, WebSocket};

    use super::{Control, MAX_FRAME_BYTES, MAX_MESSAGE_BYTES, OutboundCmd, WsEvent, WsPhase};

    const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
    const READ_POLL: Duration = Duration::from_millis(25);
    const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

    pub(super) fn run(
        control: Control,
        url: String,
        headers: BTreeMap<String, String>,
        protocols: Vec<String>,
        rx: Receiver<OutboundCmd>,
    ) {
        let mut ws = match dial(&url, &headers, &protocols) {
            Ok(ws) => ws,
            Err(err) => {
                control.apply_event(WsEvent::Failed(err));
                return;
            }
        };

        match control.state() {
            WsPhase::Connecting => control.apply_event(WsEvent::Connected),
            WsPhase::Closing => {
                let (code, reason) = control
                    .pending_close
                    .lock()
                    .ok()
                    .and_then(|mut s| s.take())
                    .unwrap_or((1000, String::new()));
                let frame = CloseFrame { code: CloseCode::from(code), reason: reason.clone().into() };
                ws.close(Some(frame)).ok();
                ws.flush().ok();
                control.apply_event(WsEvent::PeerClosed { code, reason });
                return;
            }
            WsPhase::Closed | WsPhase::Open => {
                ws.close(None).ok();
                ws.flush().ok();
                return;
            }
        }

        let tcp = tcp_ref(&ws);
        tcp.set_read_timeout(Some(READ_POLL)).ok();
        tcp.set_write_timeout(Some(WRITE_TIMEOUT)).ok();

        loop {
            if !drain_outbound(&mut ws, &rx, &control) {
                return;
            }
            match ws.read() {
                Ok(Message::Text(text)) => control.apply_event(WsEvent::MessageText(text.to_string())),
                Ok(Message::Binary(bytes)) => control.apply_event(WsEvent::MessageBinary(bytes.to_vec())),
                Ok(Message::Ping(_)) => {
                    if let Err(e) = ws.flush() {
                        control.apply_event(WsEvent::Failed(e.to_string()));
                        return;
                    }
                }
                Ok(Message::Pong(_) | Message::Frame(_)) => {}
                Ok(Message::Close(frame)) => {
                    let (code, reason) = frame.map_or((1000, String::new()), |f| (u16::from(f.code), f.reason.to_string()));
                    control.apply_event(WsEvent::PeerClosed { code, reason });
                    return;
                }
                Err(WsError::Io(ref err))
                    if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {}
                Err(WsError::ConnectionClosed | WsError::AlreadyClosed) => {
                    control.apply_event(WsEvent::PeerClosed { code: 1000, reason: String::new() });
                    return;
                }
                Err(e) => {
                    control.apply_event(WsEvent::Failed(e.to_string()));
                    return;
                }
            }
        }
    }

    fn drain_outbound(
        ws: &mut WebSocket<MaybeTlsStream<TcpStream>>,
        rx: &Receiver<OutboundCmd>,
        control: &Control,
    ) -> bool {
        if control.state() == WsPhase::Closed {
            ws.close(None).ok();
            ws.flush().ok();
            return false;
        }
        let mut wrote = false;
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                OutboundCmd::Text(text) => {
                    if let Err(e) = ws.write(Message::Text(text.into())) {
                        control.apply_event(WsEvent::Failed(e.to_string()));
                        return false;
                    }
                    wrote = true;
                }
                OutboundCmd::Binary(bytes) => {
                    if let Err(e) = ws.write(Message::Binary(bytes.into())) {
                        control.apply_event(WsEvent::Failed(e.to_string()));
                        return false;
                    }
                    wrote = true;
                }
                OutboundCmd::Close { code, reason } => {
                    let frame = CloseFrame { code: CloseCode::from(code), reason: reason.clone().into() };
                    ws.close(Some(frame)).ok();
                    ws.flush().ok();
                    control.apply_event(WsEvent::PeerClosed { code, reason });
                    return false;
                }
                OutboundCmd::Abort => {
                    ws.close(None).ok();
                    ws.flush().ok();
                    return false;
                }
            }
        }
        if wrote && let Err(e) = ws.flush() {
            control.apply_event(WsEvent::Failed(e.to_string()));
            return false;
        }
        // Honor a Close() request even if the bounded outbound queue was full when Close() ran.
        if control.state() == WsPhase::Closing {
            let (code, reason) = control
                .pending_close
                .lock()
                .ok()
                .and_then(|mut s| s.take())
                .unwrap_or((1000, String::new()));
            let frame = CloseFrame { code: CloseCode::from(code), reason: reason.clone().into() };
            ws.close(Some(frame)).ok();
            ws.flush().ok();
            control.apply_event(WsEvent::PeerClosed { code, reason });
            return false;
        }
        true
    }

    fn dial(
        url: &str,
        headers: &BTreeMap<String, String>,
        protocols: &[String],
    ) -> Result<WebSocket<MaybeTlsStream<TcpStream>>, String> {
        let tls = if url.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("wss://")) {
            true
        } else if url.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("ws://")) {
            false
        } else {
            return Err("WebSocket URL must start with ws:// or wss://".into());
        };
        let mut req = url.into_client_request().map_err(|e| format!("invalid WebSocket URL: {e}"))?;
        for (k, v) in headers {
            let name = HeaderName::from_bytes(k.as_bytes()).map_err(|e| format!("invalid header name {k:?}: {e}"))?;
            let value = HeaderValue::from_str(v).map_err(|e| format!("invalid header value for {k:?}: {e}"))?;
            req.headers_mut().insert(name, value);
        }
        if !protocols.is_empty() {
            let joined = protocols.join(", ");
            let value = HeaderValue::from_str(&joined).map_err(|e| format!("invalid protocols header: {e}"))?;
            req.headers_mut().insert("Sec-WebSocket-Protocol", value);
        }
        let addrs = resolve_addrs(url)?;
        let mut last_err = String::from("could not connect");
        let mut connected = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
                Ok(tcp) => {
                    connected = Some(tcp);
                    break;
                }
                Err(e) => last_err = e.to_string(),
            }
        }
        let tcp = connected.ok_or_else(|| format!("WebSocket connect failed: {last_err}"))?;
        tcp.set_nodelay(true).ok();
        tcp.set_read_timeout(Some(CONNECT_TIMEOUT)).ok();
        tcp.set_write_timeout(Some(CONNECT_TIMEOUT)).ok();

        let cfg = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE_BYTES))
            .max_frame_size(Some(MAX_FRAME_BYTES));
        let connector = tls.then(net_trust::rustls_client_config).flatten().map(tungstenite::Connector::Rustls);
        match tungstenite::client_tls_with_config(req, tcp, Some(cfg), connector) {
            Ok((ws, _)) => Ok(ws),
            Err(tungstenite::HandshakeError::Failure(e)) => Err(format!("WebSocket handshake failed: {e}")),
            Err(tungstenite::HandshakeError::Interrupted(_)) => Err("WebSocket handshake interrupted".into()),
        }
    }

    fn resolve_addrs(url: &str) -> Result<Vec<SocketAddr>, String> {
        let (scheme, rest) = url.split_once("://").ok_or_else(|| "invalid WebSocket URL".to_owned())?;
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let authority = authority.rsplit('@').next().unwrap_or(authority);
        let default_port = if scheme == "wss" { 443 } else { 80 };
        let host_port = if authority.starts_with('[') {
            if authority.contains("]:") { authority.to_owned() } else { format!("{authority}:{default_port}") }
        } else if authority.rsplit_once(':').is_some_and(|(_, p)| p.parse::<u16>().is_ok()) {
            authority.to_owned()
        } else {
            format!("{authority}:{default_port}")
        };
        if let Ok(addr) = host_port.parse::<SocketAddr>() {
            return Ok(vec![addr]);
        }
        let addrs: Vec<SocketAddr> = host_port
            .to_socket_addrs()
            .map_err(|e| format!("failed to resolve {host_port}: {e}"))?
            .collect();
        if addrs.is_empty() {
            return Err(format!("no addresses resolved for {host_port}"));
        }
        Ok(addrs)
    }

    fn tcp_ref(ws: &WebSocket<MaybeTlsStream<TcpStream>>) -> &TcpStream {
        match ws.get_ref() {
            MaybeTlsStream::Plain(s) => s,
            MaybeTlsStream::Rustls(s) => s.get_ref(),
            #[allow(unreachable_patterns)]
            _ => unreachable!(),
        }
    }
}
