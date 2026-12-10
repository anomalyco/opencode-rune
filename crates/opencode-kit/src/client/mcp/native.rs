//! Native client MCP WebSocket transport: short-lived handshake dials and reconnect timers on
//! Rune's shared task pool (`rune_core::task::{spawn, spawn_after}`), multiplexing all
//! `Conn::Open` non-blocking WebSockets onto one lazily-started shared `opencode-mcp-rune`
//! `polling::Poller` thread that exits cleanly when zero open connections remain.

use std::collections::{HashMap, VecDeque};
use std::io::ErrorKind;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rune_core::Waker;
use rune_core::time::Instant;
use serde_json::Value;
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;
use tungstenite::protocol::CloseFrame;
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

use super::protocol::{handle_frame, outbound_message};
use super::{CONNECT_TIMEOUT, CallSink, ClientMcpOptions, Conn, Outbound, Outbox, Shared, lock, transition};
use crate::client::Server;
use crate::client::polled::{PolledSocket, PolledWebSocket, tcp_ref};

/// Maximum WebSocket frames read per connection per reactor turn before yielding to sibling sockets.
const MAX_READS_PER_TURN: usize = 64;
/// Idle grace period before the shared `opencode-mcp-rune` thread drains its thread-local heap.
const IDLE_COLLECT_DELAY: Duration = Duration::from_secs(2);
/// Minimum interval between consecutive `rune_core::task::idle()` runs on `opencode-mcp-rune`.
const IDLE_COLLECT_MIN_GAP: Duration = Duration::from_secs(30);
/// Floor below which a remaining cooling delay collects immediately so millisecond-resolution
/// OS wait APIs cannot round a sub-millisecond timeout down to `0` and spin.
const MIN_WAIT_SLICE: Duration = Duration::from_millis(1);

/// Wake handle stored in [`Outbox`] so outbound replies, tool-list updates, and `ClientMcp::close`
/// mark a specific connection pending and wake the shared `polling::Poller` without taking locks.
#[derive(Clone)]
pub(super) struct ReactorWake {
    poller: Arc<polling::Poller>,
    pending: Arc<AtomicBool>,
}

impl ReactorWake {
    pub(super) fn notify(&self) {
        self.pending.store(true, Ordering::Release);
        self.poller.notify().ok();
    }
}

/// Explicit idle-heap collection state machine for the shared `opencode-mcp-rune` reactor thread
/// (`2 s` quiet grace, `30 s` minimum cooldown, zero extra wakeups once `Clean`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum McpIdle {
    Clean { last: Option<Instant> },
    Dirty { last: Option<Instant> },
    Cooling { last: Option<Instant>, deadline: Instant },
}

enum McpIdleEvent { Worked, Quiet { now: Instant } }
enum McpIdleStep { Wait(Duration), Collect, Park }

fn step_mcp_idle(state: &mut McpIdle, event: McpIdleEvent) -> McpIdleStep {
    match (*state, event) {
        (McpIdle::Clean { last } | McpIdle::Dirty { last } | McpIdle::Cooling { last, .. }, McpIdleEvent::Worked) => {
            *state = McpIdle::Dirty { last };
            McpIdleStep::Park
        }
        (McpIdle::Dirty { last }, McpIdleEvent::Quiet { now }) => {
            let quiet = now + IDLE_COLLECT_DELAY;
            let deadline = last.map_or(quiet, |prev| (prev + IDLE_COLLECT_MIN_GAP).max(quiet));
            *state = McpIdle::Cooling { last, deadline };
            McpIdleStep::Wait(deadline.saturating_duration_since(now))
        }
        (McpIdle::Cooling { deadline, .. }, McpIdleEvent::Quiet { now }) => match deadline.checked_duration_since(now) {
            Some(rem) if rem >= MIN_WAIT_SLICE => McpIdleStep::Wait(rem),
            _ => {
                *state = McpIdle::Clean { last: Some(now) };
                McpIdleStep::Collect
            }
        },
        (McpIdle::Clean { .. }, McpIdleEvent::Quiet { .. }) => McpIdleStep::Park,
    }
}

/// Explicit per-connection write-buffer flush state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WriteState { Idle, WantWrite }

/// Explicit per-connection OS poller arming state (`polling` uses oneshot interest by default).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArmedInterest { Disarmed, Readable, ReadWrite }

/// Explicit per-connection read progress for the current reactor turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadBudget { Drained, Continue }

/// Reason an open connection leaves the shared reactor.
enum ConnExit { HandleClosed, ReceiverDropped, SocketClosed }

struct ConnContext {
    server: Server,
    url: String,
    options: ClientMcpOptions,
    calls: CallSink,
    waker: Waker,
    shared: Arc<Shared>,
    delay: Duration,
}

struct PendingAttach {
    ws: WebSocket<MaybeTlsStream<TcpStream>>,
    ctx: ConnContext,
    out: Outbox,
    out_rx: Receiver<Outbound>,
    pending: Arc<AtomicBool>,
}

struct ActiveConn {
    ws: PolledWebSocket,
    ctx: ConnContext,
    out: Outbox,
    out_rx: Receiver<Outbound>,
    outbox_pending: Arc<AtomicBool>,
    in_flight: usize,
    initialized: bool,
    pending_writes: VecDeque<Message>,
    write_state: WriteState,
    armed: ArmedInterest,
    read_budget: ReadBudget,
}

/// Explicit lifecycle state of the single process-wide `opencode-mcp-rune` reactor thread.
/// Lock order is always `REACTOR` -> `Shared::state` (never the reverse).
enum ReactorState {
    /// Zero open connections and no reactor thread running.
    Stopped,
    /// One shared `opencode-mcp-rune` thread owns `poller` and drains `incoming`.
    Running { poller: Arc<polling::Poller>, incoming: VecDeque<PendingAttach> },
}

static REACTOR: OnceLock<Mutex<ReactorState>> = OnceLock::new();

fn reactor_mutex() -> &'static Mutex<ReactorState> {
    REACTOR.get_or_init(|| Mutex::new(ReactorState::Stopped))
}

enum ConnectOutcome {
    Connected(Box<WebSocket<MaybeTlsStream<TcpStream>>>),
    Unsupported,
    Failed,
}

/// Starts a native client MCP connection by scheduling its initial handshake dial on Rune's shared
/// task pool; once connected, the socket joins the single shared `opencode-mcp-rune` poller thread.
pub(super) fn start(server: Server, options: ClientMcpOptions, calls: CallSink, waker: Waker, shared: Arc<Shared>) {
    let ctx = ConnContext {
        url: server.client_mcp_url(&options.directory, &options.name),
        delay: options.reconnect_min,
        server,
        options,
        calls,
        waker,
        shared,
    };
    spawn_dial(ctx);
}

fn spawn_dial(ctx: ConnContext) {
    if lock(&ctx.shared.state).conn.closed() {
        return;
    }
    let (fallback_shared, fallback_waker) = (ctx.shared.clone(), ctx.waker.clone());
    if rune_core::task::spawn("opencode-mcp-dial", move || dial_once(ctx)).is_err() {
        lock(&fallback_shared.state).conn = Conn::Closed;
        fallback_waker();
    }
}

fn schedule_retry(ctx: ConnContext) {
    let wait = ctx.delay;
    let next = wait.saturating_mul(2).min(ctx.options.reconnect_max);
    schedule_backoff(ctx, wait, false, next);
}

fn schedule_backoff(ctx: ConnContext, wait: Duration, unsupported: bool, next_delay: Duration) {
    if !transition(&ctx.shared, |_| Some(Conn::Waiting { unsupported }), &ctx.waker) {
        return;
    }
    schedule_waiting(ctx, wait, next_delay);
}

fn schedule_waiting(mut ctx: ConnContext, wait: Duration, next_delay: Duration) {
    ctx.delay = next_delay;
    let (fallback_shared, fallback_waker) = (ctx.shared.clone(), ctx.waker.clone());
    if rune_core::task::spawn_after("opencode-mcp-dial", wait, move || dial_once(ctx)).is_err() {
        lock(&fallback_shared.state).conn = Conn::Closed;
        fallback_waker();
    }
}

fn dial_once(ctx: ConnContext) {
    if !transition(&ctx.shared, |_| Some(Conn::Dialing), &ctx.waker) {
        return;
    }
    let outcome = dial(&ctx.server, &ctx.url);
    if lock(&ctx.shared.state).conn.closed() {
        if let ConnectOutcome::Connected(mut ws) = outcome {
            send_normal_close(&mut ws);
        }
        return;
    }
    match outcome {
        ConnectOutcome::Connected(ws) => {
            let ws = *ws;
            let tcp = tcp_ref(&ws);
            tcp.set_read_timeout(None).ok();
            tcp.set_write_timeout(None).ok();
            tcp.set_nonblocking(true).ok();
            attach_to_reactor(ws, ctx);
        }
        ConnectOutcome::Unsupported => {
            let (retry, keep_delay) = (ctx.options.unsupported_retry, ctx.delay);
            schedule_backoff(ctx, retry, true, keep_delay);
        }
        ConnectOutcome::Failed => schedule_retry(ctx),
    }
}

/// Transitions `ctx.shared` to `Conn::Open` wired to `poller`; returns `Err(ws)` when closed.
fn prepare_attach(
    poller: &Arc<polling::Poller>,
    ws: WebSocket<MaybeTlsStream<TcpStream>>,
    ctx: ConnContext,
) -> Result<PendingAttach, WebSocket<MaybeTlsStream<TcpStream>>> {
    let (tx, out_rx) = channel::<Outbound>();
    let pending = Arc::new(AtomicBool::new(false));
    let out = Outbox { tx, wake: ReactorWake { poller: poller.clone(), pending: pending.clone() } };
    let open = out.clone();
    if !transition(&ctx.shared, move |_| Some(Conn::Open { tcp: None, out: open, ready: None, list_changed: true }), &ctx.waker) {
        return Err(ws);
    }
    Ok(PendingAttach { ws, ctx, out, out_rx, pending })
}

fn attach_to_reactor(mut ws: WebSocket<MaybeTlsStream<TcpStream>>, ctx: ConnContext) {
    let mut state = lock(reactor_mutex());
    match &mut *state {
        ReactorState::Running { poller, incoming } => match prepare_attach(poller, ws, ctx) {
            Ok(item) => {
                incoming.push_back(item);
                let notify = poller.clone();
                drop(state);
                notify.notify().ok();
            }
            Err(mut ws) => {
                drop(state);
                send_normal_close(&mut ws);
            }
        },
        ReactorState::Stopped => {
            if lock(&ctx.shared.state).conn.closed() {
                drop(state);
                send_normal_close(&mut ws);
                return;
            }
            let Ok(poller) = polling::Poller::new() else {
                drop(state);
                send_normal_close(&mut ws);
                schedule_retry(ctx);
                return;
            };
            let poller = Arc::new(poller);
            let item = match prepare_attach(&poller, ws, ctx) {
                Ok(item) => item,
                Err(mut ws) => {
                    drop(state);
                    send_normal_close(&mut ws);
                    return;
                }
            };
            let thread_poller = poller.clone();
            let spawned = std::thread::Builder::new()
                .name("opencode-mcp-rune".to_owned())
                .spawn(move || run_reactor(thread_poller));
            if spawned.is_ok() {
                let mut incoming = VecDeque::with_capacity(4);
                incoming.push_back(item);
                *state = ReactorState::Running { poller, incoming };
                drop(state);
            } else {
                drop(state);
                let PendingAttach { mut ws, ctx, .. } = item;
                send_normal_close(&mut ws);
                schedule_retry(ctx);
            }
        }
    }
}

fn run_reactor(poller: Arc<polling::Poller>) {
    let mut conns: HashMap<usize, ActiveConn> = HashMap::new();
    let mut next_key: usize = 1;
    let mut events = std::num::NonZeroUsize::new(64).map_or_else(polling::Events::new, polling::Events::with_capacity);
    let mut idle = McpIdle::Clean { last: None };
    let mut to_remove: Vec<(usize, ConnExit)> = Vec::new();
    let mut ready_events: Vec<(usize, bool, bool)> = Vec::new();

    loop {
        let attached: Vec<PendingAttach> = {
            let mut state = lock(reactor_mutex());
            match &mut *state {
                ReactorState::Running { incoming, .. } => {
                    if incoming.is_empty() && conns.is_empty() {
                        *state = ReactorState::Stopped;
                        drop(state);
                        rune_core::task::idle();
                        return;
                    }
                    incoming.drain(..).collect()
                }
                ReactorState::Stopped => {
                    drop(state);
                    rune_core::task::idle();
                    return;
                }
            }
        };

        for pending in attached {
            let _ = step_mcp_idle(&mut idle, McpIdleEvent::Worked);
            if lock(&pending.ctx.shared.state).conn.closed() {
                close_raw_gracefully(pending.ws);
                continue;
            }
            // `polling` reserves `usize::MAX` as its internal `NOTIFY_KEY`.
            while next_key == usize::MAX || conns.contains_key(&next_key) {
                next_key = next_key.wrapping_add(1);
            }
            let key = next_key;
            next_key = next_key.wrapping_add(1);
            match PolledSocket::add(poller.clone(), pending.ws, polling::Event::readable(key)) {
                Ok(ws) => {
                    conns.insert(
                        key,
                        ActiveConn {
                            ws,
                            ctx: pending.ctx,
                            out: pending.out,
                            out_rx: pending.out_rx,
                            outbox_pending: pending.pending,
                            in_flight: 0,
                            initialized: false,
                            pending_writes: VecDeque::new(),
                            write_state: WriteState::Idle,
                            armed: ArmedInterest::Readable,
                            // Probe once immediately so frames piggybacked onto the TLS upgrade
                            // record are read without waiting for a new OS readable edge.
                            read_budget: ReadBudget::Continue,
                        },
                    );
                }
                Err((ws, _)) => {
                    close_raw_gracefully(ws);
                    schedule_retry(pending.ctx);
                }
            }
        }

        for (key, readable, writable) in ready_events.drain(..) {
            let Some(conn) = conns.get_mut(&key) else { continue };
            conn.armed = ArmedInterest::Disarmed;
            if lock(&conn.ctx.shared.state).conn.closed() {
                to_remove.push((key, ConnExit::HandleClosed));
                continue;
            }
            if writable && conn.write_state == WriteState::WantWrite {
                let _ = step_mcp_idle(&mut idle, McpIdleEvent::Worked);
                if !flush_writes(&mut conn.ws, &mut conn.pending_writes, &mut conn.write_state) {
                    to_remove.push((key, ConnExit::SocketClosed));
                    continue;
                }
            }
            if readable || !writable {
                conn.read_budget = ReadBudget::Continue;
            }
        }

        for (&key, conn) in &mut conns {
            if let Some(exit) = check_outbox(conn, &mut idle) {
                to_remove.push((key, exit));
                continue;
            }
            if conn.read_budget == ReadBudget::Continue {
                let (worked, exit) = drive_reads(conn);
                if worked {
                    let _ = step_mcp_idle(&mut idle, McpIdleEvent::Worked);
                }
                if let Some(exit) = exit {
                    to_remove.push((key, exit));
                    continue;
                }
                // `handle_frame` (`mark_ready`) may enqueue `Outbound::ToolsChanged` while reading.
                if let Some(exit) = check_outbox(conn, &mut idle) {
                    to_remove.push((key, exit));
                }
            }
        }

        remove_closed(&mut conns, &mut to_remove, &mut idle);
        if conns.is_empty() || conns.values().any(|c| c.read_budget == ReadBudget::Continue) {
            continue;
        }

        for (&key, conn) in &mut conns {
            let wanted = match conn.write_state {
                WriteState::Idle => ArmedInterest::Readable,
                WriteState::WantWrite => ArmedInterest::ReadWrite,
            };
            if conn.armed != wanted {
                let ev = match wanted {
                    ArmedInterest::Readable => polling::Event::readable(key),
                    ArmedInterest::ReadWrite => polling::Event::all(key),
                    ArmedInterest::Disarmed => unreachable!(),
                };
                if conn.ws.modify(ev).is_err() {
                    to_remove.push((key, ConnExit::SocketClosed));
                } else {
                    conn.armed = wanted;
                }
            }
        }
        if !to_remove.is_empty() {
            remove_closed(&mut conns, &mut to_remove, &mut idle);
            continue;
        }

        let timeout = match step_mcp_idle(&mut idle, McpIdleEvent::Quiet { now: rune_core::time::now() }) {
            McpIdleStep::Collect => {
                rune_core::task::idle();
                continue;
            }
            McpIdleStep::Wait(rem) => Some(rem),
            McpIdleStep::Park => None,
        };

        events.clear();
        match poller.wait(&mut events, timeout) {
            Ok(_) => {
                for ev in events.iter() {
                    ready_events.push((ev.key, ev.readable, ev.writable));
                }
            }
            Err(ref e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => {
                teardown_reactor_on_error(&mut conns);
                rune_core::task::idle();
                return;
            }
        }
    }
}

fn check_outbox(conn: &mut ActiveConn, idle: &mut McpIdle) -> Option<ConnExit> {
    if !conn.outbox_pending.swap(false, Ordering::AcqRel) {
        return None;
    }
    if lock(&conn.ctx.shared.state).conn.closed() {
        return Some(ConnExit::HandleClosed);
    }
    match drain_outbound(conn) {
        OutboundDrain::Closed => Some(ConnExit::SocketClosed),
        OutboundDrain::Sent => {
            let _ = step_mcp_idle(idle, McpIdleEvent::Worked);
            None
        }
        OutboundDrain::Empty => None,
    }
}

fn remove_closed(conns: &mut HashMap<usize, ActiveConn>, to_remove: &mut Vec<(usize, ConnExit)>, idle: &mut McpIdle) {
    for (key, exit) in to_remove.drain(..) {
        if let Some(conn) = conns.remove(&key) {
            let _ = step_mcp_idle(idle, McpIdleEvent::Worked);
            finish_conn(conn, exit);
        }
    }
}

fn teardown_reactor_on_error(conns: &mut HashMap<usize, ActiveConn>) {
    let stranded: Vec<PendingAttach> = {
        let mut state = lock(reactor_mutex());
        match std::mem::replace(&mut *state, ReactorState::Stopped) {
            ReactorState::Running { incoming, .. } => incoming.into_iter().collect(),
            ReactorState::Stopped => Vec::new(),
        }
    };
    for (_, conn) in conns.drain() {
        let exit = if lock(&conn.ctx.shared.state).conn.closed() {
            ConnExit::HandleClosed
        } else {
            ConnExit::SocketClosed
        };
        finish_conn(conn, exit);
    }
    for pending in stranded {
        if lock(&pending.ctx.shared.state).conn.closed() {
            close_raw_gracefully(pending.ws);
        } else {
            drop(pending.ws);
            schedule_retry(pending.ctx);
        }
    }
}

fn finish_conn(mut conn: ActiveConn, exit: ConnExit) {
    conn.ws.delete();
    match exit {
        ConnExit::HandleClosed => {
            lock(&conn.ctx.shared.state).conn = Conn::Closed;
            close_polled_gracefully(conn.ws);
        }
        ConnExit::ReceiverDropped => {
            lock(&conn.ctx.shared.state).conn = Conn::Closed;
            close_polled_gracefully(conn.ws);
            (conn.ctx.waker)();
        }
        ConnExit::SocketClosed => {
            let wait = if conn.initialized { conn.ctx.options.reconnect_min } else { conn.ctx.delay };
            let next = wait.saturating_mul(2).min(conn.ctx.options.reconnect_max);
            if !transition(&conn.ctx.shared, |_| Some(Conn::Waiting { unsupported: false }), &conn.ctx.waker) {
                close_polled_gracefully(conn.ws);
                return;
            }
            drop(conn.ws);
            drop(conn.out);
            drop(conn.out_rx);
            drop(conn.pending_writes);
            schedule_waiting(conn.ctx, wait, next);
        }
    }
}

enum OutboundDrain { Empty, Sent, Closed }

fn drain_outbound(conn: &mut ActiveConn) -> OutboundDrain {
    let mut queued = false;
    loop {
        let Ok(out) = conn.out_rx.try_recv() else { break };
        let msg = outbound_message(out, &mut conn.in_flight);
        conn.pending_writes.push_back(Message::Text(msg.to_string().into()));
        queued = true;
    }
    if !queued && conn.write_state == WriteState::Idle {
        return OutboundDrain::Empty;
    }
    if flush_writes(&mut conn.ws, &mut conn.pending_writes, &mut conn.write_state) {
        if queued { OutboundDrain::Sent } else { OutboundDrain::Empty }
    } else {
        OutboundDrain::Closed
    }
}

fn drive_reads(conn: &mut ActiveConn) -> (bool, Option<ConnExit>) {
    let mut worked = false;
    for _ in 0..MAX_READS_PER_TURN {
        if lock(&conn.ctx.shared.state).conn.closed() {
            return (worked, Some(ConnExit::HandleClosed));
        }
        match conn.ws.read() {
            Ok(Message::Text(text)) => {
                worked = true;
                if let Some(exit) = dispatch_text_frame(conn, text.as_str()) {
                    return (worked, Some(exit));
                }
            }
            Ok(Message::Binary(bytes)) => {
                worked = true;
                if let Ok(text) = std::str::from_utf8(&bytes)
                    && let Some(exit) = dispatch_text_frame(conn, text)
                {
                    return (worked, Some(exit));
                }
            }
            Ok(Message::Ping(_)) => {
                worked = true;
                if !flush_writes(&mut conn.ws, &mut conn.pending_writes, &mut conn.write_state) {
                    return (worked, Some(ConnExit::SocketClosed));
                }
            }
            Ok(Message::Pong(_) | Message::Frame(_)) => worked = true,
            Ok(Message::Close(_)) => return (worked, Some(ConnExit::SocketClosed)),
            Err(tungstenite::Error::Io(ref err))
                if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) =>
            {
                conn.read_budget = ReadBudget::Drained;
                return (worked, None);
            }
            Err(_) => return (worked, Some(ConnExit::SocketClosed)),
        }
    }
    conn.read_budget = ReadBudget::Continue;
    (worked, None)
}

fn dispatch_text_frame(conn: &mut ActiveConn, text: &str) -> Option<ConnExit> {
    let mut write_failed = false;
    let keep = handle_frame(
        &conn.ctx.server,
        &mut |m| {
            let ok = enqueue_write(
                &mut conn.ws,
                &mut conn.pending_writes,
                &mut conn.write_state,
                Message::Text(m.to_string().into()),
            );
            if !ok {
                write_failed = true;
            }
            ok
        },
        text,
        &conn.ctx.options,
        &conn.ctx.calls,
        &conn.ctx.waker,
        &conn.ctx.shared,
        &conn.out,
        &mut conn.in_flight,
        &mut conn.initialized,
    );
    if !keep {
        return Some(ConnExit::ReceiverDropped);
    }
    if write_failed { Some(ConnExit::SocketClosed) } else { None }
}

fn enqueue_write(
    ws: &mut PolledWebSocket,
    pending_writes: &mut VecDeque<Message>,
    write_state: &mut WriteState,
    msg: Message,
) -> bool {
    pending_writes.push_back(msg);
    flush_writes(ws, pending_writes, write_state)
}

fn flush_writes(
    ws: &mut PolledWebSocket,
    pending_writes: &mut VecDeque<Message>,
    write_state: &mut WriteState,
) -> bool {
    loop {
        let before = pending_writes.len();
        while let Some(msg) = pending_writes.pop_front() {
            match ws.write(msg) {
                Ok(()) => {}
                Err(tungstenite::Error::WriteBufferFull(back)) => {
                    pending_writes.push_front(*back);
                    break;
                }
                Err(tungstenite::Error::Io(ref e))
                    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
                {
                    *write_state = WriteState::WantWrite;
                    return true;
                }
                Err(_) => return false,
            }
        }
        match ws.flush() {
            Ok(()) => {
                if pending_writes.is_empty() {
                    *write_state = WriteState::Idle;
                    return true;
                }
                if pending_writes.len() == before {
                    *write_state = WriteState::WantWrite;
                    return true;
                }
            }
            Err(tungstenite::Error::Io(ref e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
            {
                *write_state = WriteState::WantWrite;
                return true;
            }
            Err(_) => return false,
        }
    }
}

fn dial(server: &Server, url: &str) -> ConnectOutcome {
    let Ok(mut req) = url.into_client_request() else { return ConnectOutcome::Failed };
    if let Some(auth) = &server.auth
        && let Ok(val) = HeaderValue::from_str(auth)
    {
        req.headers_mut().insert("Authorization", val);
    }
    let Some(addr) = resolve_ws_addr(url) else { return ConnectOutcome::Failed };
    let Ok(tcp) = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) else { return ConnectOutcome::Failed };
    tcp.set_nodelay(true).ok();
    tcp.set_read_timeout(Some(CONNECT_TIMEOUT)).ok();
    tcp.set_write_timeout(Some(CONNECT_TIMEOUT)).ok();
    // A `wss://` server's certificate is checked as the operating system checks it (`net_trust`);
    // a `ws://` one (the local server) builds no TLS configuration.
    let tls = url.starts_with("wss:");
    match tungstenite::client_tls_with_config(req, tcp, None, tls.then(net_trust::rustls_client_config).flatten().map(tungstenite::Connector::Rustls)) {
        Ok((ws, _)) => ConnectOutcome::Connected(Box::new(ws)),
        Err(tungstenite::HandshakeError::Failure(tungstenite::Error::Http(resp)))
            if matches!(resp.status().as_u16(), 404 | 405 | 501) =>
        {
            // A 404 tagged `LocationNotFoundError` means the route exists but the location is
            // missing, not that the server lacks the client-MCP endpoint.
            if resp.status().as_u16() == 404
                && resp
                    .body()
                    .as_deref()
                    .and_then(|b| serde_json::from_slice::<Value>(b).ok())
                    .is_some_and(|v| v["_tag"].as_str() == Some("LocationNotFoundError"))
            {
                ConnectOutcome::Failed
            } else {
                ConnectOutcome::Unsupported
            }
        }
        Err(_) => ConnectOutcome::Failed,
    }
}

fn resolve_ws_addr(url: &str) -> Option<SocketAddr> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?']).next()?;
    let default_port = if scheme == "wss" || scheme == "https" { 443 } else { 80 };
    let host_port = if authority.starts_with('[') {
        if authority.contains("]:") { authority.to_owned() } else { format!("{authority}:{default_port}") }
    } else if authority.rsplit_once(':').is_some_and(|(_, p)| p.parse::<u16>().is_ok()) {
        authority.replace("localhost", "127.0.0.1")
    } else {
        format!("{}:{default_port}", authority.replace("localhost", "127.0.0.1"))
    };
    if let Ok(a) = host_port.parse() {
        return Some(a);
    }
    host_port.to_socket_addrs().ok()?.next()
}

fn try_nonblocking_close(ws: &mut WebSocket<MaybeTlsStream<TcpStream>>) -> bool {
    let close_ok = ws.close(Some(CloseFrame { code: CloseCode::Normal, reason: "".into() }));
    let flush_ok = ws.flush();
    matches!(close_ok, Err(tungstenite::Error::Io(ref e)) if e.kind() == ErrorKind::WouldBlock)
        || matches!(flush_ok, Err(tungstenite::Error::Io(ref e)) if e.kind() == ErrorKind::WouldBlock)
}

fn close_raw_gracefully(mut ws: WebSocket<MaybeTlsStream<TcpStream>>) {
    if try_nonblocking_close(&mut ws) {
        drop(rune_core::task::spawn("opencode-mcp-close", move || send_normal_close(&mut ws)));
    }
}

fn close_polled_gracefully(mut ws: PolledWebSocket) {
    if try_nonblocking_close(ws.deregister_mut()) {
        drop(rune_core::task::spawn("opencode-mcp-close", move || send_normal_close(ws.deregister_mut())));
    }
}

fn send_normal_close(ws: &mut WebSocket<MaybeTlsStream<TcpStream>>) {
    let tcp = tcp_ref(ws);
    tcp.set_nonblocking(false).ok();
    tcp.set_write_timeout(Some(Duration::from_millis(250))).ok();
    ws.close(Some(CloseFrame { code: CloseCode::Normal, reason: "".into() })).ok();
    ws.flush().ok();
}