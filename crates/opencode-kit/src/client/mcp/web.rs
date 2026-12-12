//! Client MCP from a page. A page's `WebSocket` can't carry the `Authorization` header, so it
//! first asks for a one-use ticket (`POST /api/experimental/client-mcp/token`, with the header
//! and `x-opencode-ticket: 1`, as official `packages/client` does from a browser) and opens the
//! socket with it; then it serves the same JSON-RPC as natively (`handle_frame`), on a task of the
//! page's event loop that waits on the socket and never on the main thread.

#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::mpsc::channel;
use std::time::Duration;

use rune_core::Waker;
use rune_core::time::Instant;
use serde_json::Value;
use wasm_bindgen::{JsCast, JsValue, closure::Closure};
use wasm_bindgen_futures::JsFuture;

use super::{
    CallSink, ClientMcpOptions, Conn, FrameAction, Outbox, SendOutcome, Shared, handle_frame, lock,
    outbound_message, transition,
};
use crate::client::{Server, encode_component};

/// Hard bound on `POST /api/experimental/client-mcp/token` (headers + body) so a stalled token
/// fetch never hangs the worker indefinitely.
const TOKEN_FETCH_TIMEOUT_MS: u64 = 10_000;

/// Official `resumeThreshold = 20_000` (`packages/client/src/solid/connection.ts:36-38,219-240`):
/// returning visible after at least 20 s hidden/idle forces a clean reconnect.
const RESUME_IDLE_MS: u64 = 20_000;

/// Interval for noticing `ClientMcp::close()` during non-`Open` phases (token fetch, connecting,
/// backoff, offline), where `Outbox`'s bell is not yet registered.
const CLOSE_POLL_MS: i32 = 500;

/// Monotonic + wall-clock sample so OS/mobile sleep (where `performance.now()` pauses while
/// `Date.now()` advances) measures true elapsed time while ignoring backwards jumps.
#[derive(Clone, Copy, Debug)]
struct ClockSample {
    mono: Instant,
    wall_ms: f64,
}

impl ClockSample {
    fn now() -> Self { Self { mono: Instant::now(), wall_ms: js_sys::Date::now() } }

    fn elapsed_ms_since(self, earlier: Self) -> u64 {
        let mono_ms = self.mono.saturating_duration_since(earlier.mono).as_millis().min(u64::MAX as u128) as u64;
        let wall_delta = self.wall_ms - earlier.wall_ms;
        let wall_ms = if wall_delta.is_finite() { wall_delta.max(0.0) as u64 } else { 0 };
        mono_ms.max(wall_ms)
    }
}

/// Cancels a pending `setTimeout` when dropped early.
struct ClearTimeout(Option<i32>);

impl Drop for ClearTimeout {
    fn drop(&mut self) {
        if let (Some(window), Some(handle)) = (web_sys::window(), self.0) {
            window.clear_timeout_with_handle(handle);
        }
    }
}

/// Cancels a pending `setInterval` before dropping its JS closure.
struct ClearInterval {
    handle: Option<i32>,
    _cb: Option<Closure<dyn FnMut()>>,
}

impl Drop for ClearInterval {
    fn drop(&mut self) {
        if let (Some(window), Some(handle)) = (web_sys::window(), self.handle) {
            window.clear_interval_with_handle(handle);
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct BackoffConfig {
    reconnect_min: Duration,
    reconnect_max: Duration,
    unsupported_retry: Duration,
}

/// Explicit browser Client MCP connection lifecycle state machine.
/// Each variant carries only the data valid in that state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Browser reported `offline` (non-loopback server): parked with zero reconnect churn.
    Offline,
    /// Ready to start a fresh dial immediately (initial online state, after backoff, or recovery).
    DialReady { delay: Duration },
    /// Fetching a one-use ticket via `POST /api/experimental/client-mcp/token`.
    FetchingToken { delay: Duration },
    /// Connecting or serving JSON-RPC frames over the active WebSocket.
    Serving { delay: Duration, initialized: bool },
    /// Waiting out exponential backoff (or `unsupported_retry`) before the next dial.
    Backoff { wait: Duration, next_delay: Duration, unsupported: bool },
    /// Permanently closed (`ClientMcp::close`, handle dropped, or call receiver dropped).
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    BeginTokenFetch,
    TokenFetched,
    TokenUnsupported,
    TokenFailed,
    SocketInitialized,
    SocketEnded,
    BackoffElapsed,
    WentOffline,
    CameOnline,
    BecameVisible { online: bool, slept_past_threshold: bool },
    Shutdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Effect {
    None,
    /// Abort any active token fetch and wake any active socket, backoff, or offline wait.
    Interrupt,
}

fn step(state: &mut State, event: Event, cfg: BackoffConfig) -> Effect {
    let (next, effect) = match (*state, event) {
        (State::Closed, _) => (State::Closed, Effect::None),
        (_, Event::Shutdown) => (State::Closed, Effect::Interrupt),
        (State::DialReady { delay }, Event::BeginTokenFetch) => (State::FetchingToken { delay }, Effect::None),
        (State::FetchingToken { delay }, Event::TokenFetched) => (State::Serving { delay, initialized: false }, Effect::None),
        (State::FetchingToken { delay }, Event::TokenUnsupported) => {
            (State::Backoff { wait: cfg.unsupported_retry, next_delay: delay, unsupported: true }, Effect::None)
        }
        (State::FetchingToken { delay }, Event::TokenFailed) => (
            State::Backoff { wait: delay, next_delay: delay.saturating_mul(2).min(cfg.reconnect_max), unsupported: false },
            Effect::None,
        ),
        (State::Serving { .. }, Event::SocketInitialized) => {
            (State::Serving { delay: cfg.reconnect_min, initialized: true }, Effect::None)
        }
        (State::Serving { delay, initialized }, Event::SocketEnded) => {
            let wait = if initialized { cfg.reconnect_min } else { delay };
            (State::Backoff { wait, next_delay: wait.saturating_mul(2).min(cfg.reconnect_max), unsupported: false }, Effect::None)
        }
        (State::Backoff { next_delay, .. }, Event::BackoffElapsed) => (State::DialReady { delay: next_delay }, Effect::None),
        (State::Offline, Event::WentOffline | Event::BecameVisible { online: false, .. }) => (State::Offline, Effect::None),
        (_, Event::WentOffline | Event::BecameVisible { online: false, .. }) => (State::Offline, Effect::Interrupt),
        (_, Event::CameOnline)
        | (State::Offline | State::Backoff { .. }, Event::BecameVisible { online: true, .. })
        | (State::FetchingToken { .. } | State::Serving { .. }, Event::BecameVisible { online: true, slept_past_threshold: true }) => {
            (State::DialReady { delay: cfg.reconnect_min }, Effect::Interrupt)
        }
        (State::DialReady { .. }, Event::BecameVisible { online: true, .. }) => {
            (State::DialReady { delay: cfg.reconnect_min }, Effect::None)
        }
        (other, _) => (other, Effect::None),
    };
    *state = next;
    effect
}

/// Explicit document visibility tracking so brief tab switches do not disrupt a live quiet socket
/// while long hidden/sleep gaps trigger recovery on return.
#[derive(Clone, Copy, Debug)]
enum PageVisibility {
    Visible,
    Hidden { since: ClockSample },
}

struct McpControl {
    cfg: BackoffConfig,
    loopback: bool,
    state: State,
    visibility: PageVisibility,
    last_activity: ClockSample,
    active_abort: Option<web_sys::AbortController>,
    wake: Option<js_sys::Function>,
    socket_events: Option<Weak<RefCell<Events>>>,
}

impl McpControl {
    fn new(cfg: BackoffConfig, loopback: bool) -> Rc<RefCell<Self>> {
        let now = ClockSample::now();
        let (online, hidden) = web_sys::window().map_or((true, false), |w| {
            (is_window_online(&w, loopback), w.document().is_some_and(|d| d.hidden()))
        });
        let state = if online { State::DialReady { delay: cfg.reconnect_min } } else { State::Offline };
        let visibility = if hidden { PageVisibility::Hidden { since: now } } else { PageVisibility::Visible };
        Rc::new(RefCell::new(Self {
            cfg,
            loopback,
            state,
            visibility,
            last_activity: now,
            active_abort: None,
            wake: None,
            socket_events: None,
        }))
    }
}

fn is_window_online(window: &web_sys::Window, loopback: bool) -> bool {
    loopback || window.navigator().on_line()
}

fn lifecycle_state(control: &Rc<RefCell<McpControl>>) -> State { control.borrow().state }

fn socket_state(events: &Rc<RefCell<Events>>) -> SocketState { events.borrow().state }

fn is_closed(shared: &Shared) -> bool { lock(&shared.state).conn.closed() }

fn apply_event(control: &Rc<RefCell<McpControl>>, event: Event) {
    let (abort, wake, socket_events) = {
        let mut ctrl = control.borrow_mut();
        let cfg = ctrl.cfg;
        if matches!(event, Event::CameOnline | Event::BeginTokenFetch | Event::SocketInitialized) {
            ctrl.last_activity = ClockSample::now();
        }
        match step(&mut ctrl.state, event, cfg) {
            Effect::None => (None, None, None),
            Effect::Interrupt => (ctrl.active_abort.take(), ctrl.wake.take(), ctrl.socket_events.as_ref().and_then(Weak::upgrade)),
        }
    };
    if let Some(abort) = abort {
        abort.abort();
    }
    if let Some(wake) = wake {
        wake.call0(&JsValue::NULL).ok();
    }
    if let Some(events) = socket_events {
        let sock_wake = events.borrow_mut().wake.take();
        if let Some(sock_wake) = sock_wake {
            sock_wake.call0(&JsValue::NULL).ok();
        }
    }
}

/// RAII listener guard attaching `online`, `offline`, and `visibilitychange` events and removing
/// them cleanly when the worker task exits.
struct PageListeners {
    window: web_sys::Window,
    on_online: Closure<dyn FnMut()>,
    on_offline: Closure<dyn FnMut()>,
    doc: Option<(web_sys::Document, Closure<dyn FnMut()>)>,
}

impl PageListeners {
    fn attach(control: &Rc<RefCell<McpControl>>) -> Option<Self> {
        let window = web_sys::window()?;
        let loopback = control.borrow().loopback;
        let on_online = {
            let c = Rc::clone(control);
            Closure::<dyn FnMut()>::new(move || apply_event(&c, Event::CameOnline))
        };
        let on_offline = {
            let c = Rc::clone(control);
            Closure::<dyn FnMut()>::new(move || if !loopback { apply_event(&c, Event::WentOffline); })
        };
        window.add_event_listener_with_callback("online", on_online.as_ref().unchecked_ref()).ok();
        window.add_event_listener_with_callback("offline", on_offline.as_ref().unchecked_ref()).ok();

        let doc = window.document().map(|document| {
            let (c, win, d) = (Rc::clone(control), window.clone(), document.clone());
            let on_visibility = Closure::<dyn FnMut()>::new(move || {
                let now = ClockSample::now();
                if d.hidden() {
                    let mut ctrl = c.borrow_mut();
                    if matches!(ctrl.visibility, PageVisibility::Visible) {
                        ctrl.visibility = PageVisibility::Hidden { since: now };
                    }
                    return;
                }
                let slept_past_threshold = {
                    let mut ctrl = c.borrow_mut();
                    let since = match ctrl.visibility {
                        PageVisibility::Hidden { since } => since,
                        PageVisibility::Visible => ctrl.last_activity,
                    };
                    ctrl.visibility = PageVisibility::Visible;
                    now.elapsed_ms_since(since) >= RESUME_IDLE_MS
                };
                apply_event(&c, Event::BecameVisible { online: is_window_online(&win, loopback), slept_past_threshold });
            });
            document.add_event_listener_with_callback("visibilitychange", on_visibility.as_ref().unchecked_ref()).ok();
            (document, on_visibility)
        });
        Some(Self { window, on_online, on_offline, doc })
    }
}

impl Drop for PageListeners {
    fn drop(&mut self) {
        self.window.remove_event_listener_with_callback("online", self.on_online.as_ref().unchecked_ref()).ok();
        self.window.remove_event_listener_with_callback("offline", self.on_offline.as_ref().unchecked_ref()).ok();
        if let Some((document, on_visibility)) = &self.doc {
            document.remove_event_listener_with_callback("visibilitychange", on_visibility.as_ref().unchecked_ref()).ok();
        }
    }
}

/// WebSocket lifecycle from the page's event listeners (`onopen`, `onclose`, `onerror`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SocketState {
    #[default]
    Connecting,
    Open,
    Failed,
    Closed,
}

enum SocketEvent { Open, Close, Message(String) }

#[derive(Default)]
struct Events {
    state: SocketState,
    frames: VecDeque<String>,
    wake: Option<js_sys::Function>,
}

impl Events {
    fn step(&mut self, event: SocketEvent) -> Option<js_sys::Function> {
        match event {
            SocketEvent::Open if self.state == SocketState::Connecting => self.state = SocketState::Open,
            SocketEvent::Open => {}
            SocketEvent::Close => {
                self.state = match self.state {
                    SocketState::Connecting | SocketState::Failed => SocketState::Failed,
                    SocketState::Open | SocketState::Closed => SocketState::Closed,
                };
            }
            SocketEvent::Message(frame) => self.frames.push_back(frame),
        }
        self.wake.take()
    }
}

fn dispatch(events: &Rc<RefCell<Events>>, event: SocketEvent) {
    let wake = events.borrow_mut().step(event);
    if let Some(wake) = wake {
        wake.call0(&JsValue::NULL).ok();
    }
}

thread_local! {
    /// Each open socket's events, by its outbox's bell: a reply, a changed tool list or a close
    /// from the app wakes the task, which otherwise sleeps until the socket hands it something.
    static BELLS: RefCell<rune_core::HashMap<u64, Weak<RefCell<Events>>>> = RefCell::default();
    static NEXT_BELL: Cell<u64> = const { Cell::new(0) };
}

/// Wakes the task serving the socket behind `bell`, if it's waiting.
pub(super) fn ring(bell: u64) {
    let Some(events) = BELLS.with(|b| b.borrow().get(&bell).and_then(Weak::upgrade)) else { return };
    let wake = events.borrow_mut().wake.take();
    if let Some(wake) = wake {
        wake.call0(&JsValue::NULL).ok();
    }
}

/// RAII guard owning one browser `WebSocket`, its bell registration, and its DOM event closures.
/// Always detaches callbacks and closes `CONNECTING` or `OPEN` sockets on every exit path
/// (timeout, error, offline/visibility interrupt, or shutdown).
struct WsGuard {
    ws: web_sys::WebSocket,
    bell: u64,
    control: Rc<RefCell<McpControl>>,
    _on_open: Closure<dyn FnMut()>,
    _on_close: Closure<dyn FnMut()>,
    _on_message: Closure<dyn FnMut(web_sys::MessageEvent)>,
}

impl WsGuard {
    fn open(url: &str, events: &Rc<RefCell<Events>>, control: &Rc<RefCell<McpControl>>) -> Option<Self> {
        let ws = web_sys::WebSocket::new(url).ok()?;
        let on_open = { let e = Rc::clone(events); Closure::<dyn FnMut()>::new(move || dispatch(&e, SocketEvent::Open)) };
        let on_close = { let e = Rc::clone(events); Closure::<dyn FnMut()>::new(move || dispatch(&e, SocketEvent::Close)) };
        let on_message = {
            let e = Rc::clone(events);
            Closure::<dyn FnMut(web_sys::MessageEvent)>::new(move |m: web_sys::MessageEvent| {
                if let Some(text) = m.data().as_string() {
                    dispatch(&e, SocketEvent::Message(text));
                }
            })
        };
        ws.set_onopen(Some(on_open.as_ref().unchecked_ref()));
        ws.set_onclose(Some(on_close.as_ref().unchecked_ref()));
        ws.set_onerror(Some(on_close.as_ref().unchecked_ref()));
        ws.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
        let bell = NEXT_BELL.with(|n| n.replace(n.get() + 1));
        BELLS.with(|b| b.borrow_mut().insert(bell, Rc::downgrade(events)));
        control.borrow_mut().socket_events = Some(Rc::downgrade(events));
        Some(Self { ws, bell, control: Rc::clone(control), _on_open: on_open, _on_close: on_close, _on_message: on_message })
    }
}

impl Drop for WsGuard {
    fn drop(&mut self) {
        BELLS.with(|b| b.borrow_mut().remove(&self.bell));
        self.control.borrow_mut().socket_events = None;
        self.ws.set_onopen(None);
        self.ws.set_onclose(None);
        self.ws.set_onerror(None);
        self.ws.set_onmessage(None);
        if matches!(self.ws.ready_state(), web_sys::WebSocket::CONNECTING | web_sys::WebSocket::OPEN)
            && self.ws.close_with_code(1000).is_err()
        {
            self.ws.close().ok();
        }
    }
}

/// RAII guard for one `POST /api/experimental/client-mcp/token` `AbortController`: unregisters
/// from `McpControl` and aborts any unfinished fetch on timeout, interrupt, shutdown, or drop.
struct FetchAbortGuard {
    abort: web_sys::AbortController,
    control: Rc<RefCell<McpControl>>,
    finished: bool,
}

impl FetchAbortGuard {
    fn new(abort: web_sys::AbortController, control: &Rc<RefCell<McpControl>>) -> Self {
        control.borrow_mut().active_abort = Some(abort.clone());
        Self { abort, control: Rc::clone(control), finished: false }
    }
}

impl Drop for FetchAbortGuard {
    fn drop(&mut self) {
        self.control.borrow_mut().active_abort = None;
        if !self.finished {
            self.abort.abort();
        }
    }
}

enum Ticket { Got(String), Unsupported, Failed, Interrupted, Shutdown }

enum StepOutcome { Done, Interrupted, Shutdown }

/// Dials, serves and redials with backoff until the handle closes or the app stops taking calls.
pub(super) fn start(server: Server, options: ClientMcpOptions, calls: CallSink, waker: Waker, shared: Arc<Shared>) {
    wasm_bindgen_futures::spawn_local(async move {
        let cfg = BackoffConfig {
            reconnect_min: options.reconnect_min,
            reconnect_max: options.reconnect_max,
            unsupported_retry: options.unsupported_retry,
        };
        let control = McpControl::new(cfg, crate::client::http::loopback(&server.base));
        let _listeners = PageListeners::attach(&control);

        loop {
            if is_closed(&shared) {
                apply_event(&control, Event::Shutdown);
            }
            match lifecycle_state(&control) {
                State::Closed => {
                    lock(&shared.state).conn = Conn::Closed;
                    waker();
                    return;
                }
                State::Offline => {
                    if !wait_offline(&control, &shared, &waker).await {
                        apply_event(&control, Event::Shutdown);
                    }
                }
                State::DialReady { .. } => {
                    if !transition(&shared, |_| Some(Conn::Dialing), &waker) {
                        apply_event(&control, Event::Shutdown);
                        continue;
                    }
                    apply_event(&control, Event::BeginTokenFetch);
                }
                State::FetchingToken { .. } => match ticket(&server, &options, &control, &shared).await {
                    Ticket::Got(tok) => {
                        apply_event(&control, Event::TokenFetched);
                        if matches!(lifecycle_state(&control), State::Serving { .. }) {
                            let url = format!("{}&ticket={}", server.client_mcp_url(&options.directory, &options.name), encode_component(&tok));
                            match serve(&server, &url, &options, &calls, &waker, &shared, &control).await {
                                StepOutcome::Done => apply_event(&control, Event::SocketEnded),
                                StepOutcome::Interrupted => {}
                                StepOutcome::Shutdown => apply_event(&control, Event::Shutdown),
                            }
                        }
                    }
                    Ticket::Unsupported => apply_event(&control, Event::TokenUnsupported),
                    Ticket::Failed => apply_event(&control, Event::TokenFailed),
                    Ticket::Interrupted => {}
                    Ticket::Shutdown => apply_event(&control, Event::Shutdown),
                },
                State::Serving { .. } => apply_event(&control, Event::SocketEnded),
                State::Backoff { wait, unsupported, .. } => match wait_backoff(&control, &shared, wait, unsupported, &waker).await {
                    StepOutcome::Done => apply_event(&control, Event::BackoffElapsed),
                    StepOutcome::Interrupted => {}
                    StepOutcome::Shutdown => apply_event(&control, Event::Shutdown),
                },
            }
        }
    });
}

/// One socket's life: RAII `WsGuard` always detaches callbacks and closes `CONNECTING`/`OPEN`
/// sockets on timeout, error, lifecycle interrupt, or shutdown.
async fn serve(
    server: &Server,
    url: &str,
    options: &ClientMcpOptions,
    calls: &CallSink,
    waker: &Waker,
    shared: &Shared,
    control: &Rc<RefCell<McpControl>>,
) -> StepOutcome {
    let events = Rc::new(RefCell::new(Events::default()));
    let Some(guard) = WsGuard::open(url, &events, control) else { return StepOutcome::Done };
    let dialed = ClockSample::now();
    let connect_ms = super::CONNECT_TIMEOUT.as_millis().min(u64::MAX as u128) as u64;
    loop {
        if is_closed(shared) {
            return StepOutcome::Shutdown;
        }
        if !matches!(lifecycle_state(control), State::Serving { .. }) {
            return StepOutcome::Interrupted;
        }
        match socket_state(&events) {
            SocketState::Open | SocketState::Closed => break,
            SocketState::Failed => return StepOutcome::Done,
            SocketState::Connecting => {
                let elapsed = ClockSample::now().elapsed_ms_since(dialed);
                if elapsed >= connect_ms {
                    return StepOutcome::Done;
                }
                wait(&events, Some((connect_ms - elapsed).min(CLOSE_POLL_MS as u64) as i32)).await;
            }
        }
    }
    control.borrow_mut().last_activity = ClockSample::now();
    let (tx, out_rx) = channel();
    let out_tx = Outbox { tx, bell: guard.bell };
    let out = out_tx.clone();
    if !transition(shared, move |_| Some(Conn::Open { out, ready: None, list_changed: true }), waker) {
        return StepOutcome::Shutdown;
    }
    let mut in_flight = 0usize;
    loop {
        if is_closed(shared) {
            return StepOutcome::Shutdown;
        }
        if !matches!(lifecycle_state(control), State::Serving { .. }) {
            return StepOutcome::Interrupted;
        }
        while let Ok(reply) = out_rx.try_recv() {
            if guard.ws.send_with_str(&outbound_message(reply, &mut in_flight).to_string()).is_err() {
                return StepOutcome::Done;
            }
        }
        let frames: Vec<String> = events.borrow_mut().frames.drain(..).collect();
        if !frames.is_empty() {
            control.borrow_mut().last_activity = ClockSample::now();
        }
        for raw in frames {
            let mut send = |m: &Value| {
                if guard.ws.send_with_str(&m.to_string()).is_ok() { SendOutcome::Flushed } else { SendOutcome::Failed }
            };
            match handle_frame(server, &mut send, &raw, options, calls, waker, shared, &out_tx, &mut in_flight) {
                FrameAction::Initialized => apply_event(control, Event::SocketInitialized),
                FrameAction::ReceiverDropped => return StepOutcome::Shutdown,
                FrameAction::Continue | FrameAction::ToolsQueued(_) | FrameAction::ToolsFlushed => {}
            }
        }
        if matches!(socket_state(&events), SocketState::Closed | SocketState::Failed) {
            return StepOutcome::Done;
        }
        // Idle, nothing but the socket, outbox bell, or lifecycle interrupt wakes the task: no timer.
        wait(&events, None).await;
    }
}

/// Until the socket, outbox, or lifecycle interrupt wakes the task, or `ms` passes.
async fn wait(events: &Rc<RefCell<Events>>, ms: Option<i32>) {
    if !events.borrow().frames.is_empty() {
        return;
    }
    let mut handle = None;
    let promise = js_sys::Promise::new(&mut |resolve, _| {
        if let (Some(window), Some(ms)) = (web_sys::window(), ms) {
            handle = window.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms).ok();
        }
        if ms.is_some() && handle.is_none() {
            resolve.call0(&JsValue::NULL).ok();
        } else {
            events.borrow_mut().wake = Some(resolve);
        }
    });
    let clear = ClearTimeout(handle);
    JsFuture::from(promise).await.ok();
    events.borrow_mut().wake = None;
    drop(clear);
}

/// Parks while `Offline`, waking immediately on `online`/`visibilitychange` or noticing close.
async fn wait_offline(control: &Rc<RefCell<McpControl>>, shared: &Shared, waker: &Waker) -> bool {
    if !transition(shared, |_| Some(Conn::Waiting { unsupported: false }), waker) {
        return false;
    }
    while matches!(lifecycle_state(control), State::Offline) {
        if is_closed(shared) {
            return false;
        }
        wait_control_or_timeout(control, CLOSE_POLL_MS).await;
    }
    !is_closed(shared)
}

/// Waits out `delay` before the next dial; wakes immediately on `online`/`visibilitychange`.
async fn wait_backoff(control: &Rc<RefCell<McpControl>>, shared: &Shared, delay: Duration, unsupported: bool, waker: &Waker) -> StepOutcome {
    if !transition(shared, |_| Some(Conn::Waiting { unsupported }), waker) {
        return StepOutcome::Shutdown;
    }
    let started = ClockSample::now();
    let total_ms = delay.as_millis().min(u64::MAX as u128) as u64;
    loop {
        if is_closed(shared) {
            return StepOutcome::Shutdown;
        }
        if !matches!(lifecycle_state(control), State::Backoff { .. }) {
            return StepOutcome::Interrupted;
        }
        let elapsed = ClockSample::now().elapsed_ms_since(started);
        if elapsed >= total_ms {
            return StepOutcome::Done;
        }
        wait_control_or_timeout(control, (total_ms - elapsed).min(CLOSE_POLL_MS as u64) as i32).await;
    }
}

async fn wait_control_or_timeout(control: &Rc<RefCell<McpControl>>, ms: i32) {
    let mut handle = None;
    let promise = js_sys::Promise::new(&mut |resolve, _| {
        handle = web_sys::window().and_then(|w| w.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms).ok());
        if handle.is_none() {
            resolve.call0(&JsValue::NULL).ok();
        } else {
            control.borrow_mut().wake = Some(resolve);
        }
    });
    let clear = ClearTimeout(handle);
    JsFuture::from(promise).await.ok();
    control.borrow_mut().wake = None;
    drop(clear);
}

fn check_fetch_active(guard: &FetchAbortGuard, control: &Rc<RefCell<McpControl>>, shared: &Shared) -> Result<(), Ticket> {
    if is_closed(shared) {
        guard.abort.abort();
        return Err(Ticket::Shutdown);
    }
    if !matches!(lifecycle_state(control), State::FetchingToken { .. }) {
        guard.abort.abort();
        return Err(Ticket::Interrupted);
    }
    Ok(())
}

/// Awaits one fetch or body-read promise within `TOKEN_FETCH_TIMEOUT_MS`, aborting the
/// `AbortController` on timeout, lifecycle interrupt (`offline`/`online`/`visibilitychange`),
/// or handle shutdown.
async fn await_abortable(
    promise: js_sys::Promise,
    started: ClockSample,
    guard: &FetchAbortGuard,
    control: &Rc<RefCell<McpControl>>,
    shared: &Arc<Shared>,
) -> Result<JsValue, Ticket> {
    check_fetch_active(guard, control, shared)?;
    let remaining_ms = TOKEN_FETCH_TIMEOUT_MS.saturating_sub(ClockSample::now().elapsed_ms_since(started));
    if remaining_ms == 0 {
        guard.abort.abort();
        return Err(Ticket::Failed);
    }

    let timeout_sentinel: JsValue = js_sys::Object::new().into();
    let closed_sentinel: JsValue = js_sys::Object::new().into();
    let mut timeout_handle = None;
    let mut interval_guard = ClearInterval { handle: None, _cb: None };
    let cancel_promise = js_sys::Promise::new(&mut |resolve, _| {
        if let Some(window) = web_sys::window() {
            timeout_handle = window
                .set_timeout_with_callback_and_timeout_and_arguments_1(&resolve, remaining_ms.min(i32::MAX as u64) as i32, &timeout_sentinel)
                .ok();
            let (shared_poll, resolve_poll, closed_val) = (Arc::clone(shared), resolve.clone(), closed_sentinel.clone());
            let cb = Closure::<dyn FnMut()>::new(move || {
                if is_closed(&shared_poll) {
                    resolve_poll.call1(&JsValue::NULL, &closed_val).ok();
                }
            });
            let handle = window.set_interval_with_callback_and_timeout_and_arguments_0(cb.as_ref().unchecked_ref(), CLOSE_POLL_MS).ok();
            interval_guard = ClearInterval { handle, _cb: Some(cb) };
        }
        if timeout_handle.is_none() {
            resolve.call1(&JsValue::NULL, &timeout_sentinel).ok();
        } else {
            control.borrow_mut().wake = Some(resolve);
        }
    });
    let timeout_guard = ClearTimeout(timeout_handle);
    let answer = JsFuture::from(js_sys::Promise::race(&js_sys::Array::of2(&promise, &cancel_promise))).await;
    control.borrow_mut().wake = None;
    drop(timeout_guard);
    drop(interval_guard);

    check_fetch_active(guard, control, shared)?;
    match answer {
        Ok(val) if js_sys::Object::is(&val, &timeout_sentinel) => { guard.abort.abort(); Err(Ticket::Failed) }
        Ok(val) if js_sys::Object::is(&val, &closed_sentinel) => { guard.abort.abort(); Err(Ticket::Shutdown) }
        Ok(val) => Ok(val),
        Err(_) => { guard.abort.abort(); Err(Ticket::Failed) }
    }
}

/// A one-use ticket for the socket, from `POST /api/experimental/client-mcp/token`, bounded by
/// `TOKEN_FETCH_TIMEOUT_MS` and aborted on timeout, offline/lifecycle interrupt, or shutdown.
async fn ticket(server: &Server, options: &ClientMcpOptions, control: &Rc<RefCell<McpControl>>, shared: &Arc<Shared>) -> Ticket {
    match fetch_ticket(server, options, control, shared).await {
        Ok(tok) => Ticket::Got(tok),
        Err(ticket) => ticket,
    }
}

async fn fetch_ticket(server: &Server, options: &ClientMcpOptions, control: &Rc<RefCell<McpControl>>, shared: &Arc<Shared>) -> Result<String, Ticket> {
    let window = web_sys::window().ok_or(Ticket::Failed)?;
    let abort = web_sys::AbortController::new().map_err(|_| Ticket::Failed)?;
    let mut guard = FetchAbortGuard::new(abort, control);
    let started = ClockSample::now();

    let (base, query) = server.base.split_once('?').unwrap_or((server.base.as_str(), ""));
    let mut params: Vec<String> = Vec::new();
    if !query.is_empty() {
        params.push(query.to_owned());
    }
    if !options.directory.is_empty() {
        params.push(format!("location%5Bdirectory%5D={}", encode_component(&options.directory)));
    }
    params.push(format!("name={}", encode_component(&options.name)));
    let init = web_sys::RequestInit::new();
    init.set_method("POST");
    init.set_signal(Some(&guard.abort.signal()));
    let headers = web_sys::Headers::new().map_err(|_| Ticket::Failed)?;
    headers.set("x-opencode-ticket", "1").ok();
    if let Some(auth) = &server.auth {
        headers.set("Authorization", auth).ok();
    }
    init.set_headers(&headers);
    let url = format!("{}/api/experimental/client-mcp/token?{}", base.trim_end_matches('/'), params.join("&"));
    let request = web_sys::Request::new_with_str_and_init(&url, &init).map_err(|_| Ticket::Failed)?;
    let response = await_abortable(window.fetch_with_request(&request), started, &guard, control, shared).await?;
    let response = response.dyn_into::<web_sys::Response>().map_err(|_| Ticket::Failed)?;
    let status = response.status();
    if matches!(status, 404 | 405 | 501) {
        if status == 404
            && let Ok(text_promise) = response.text()
        {
            let text = await_abortable(text_promise, started, &guard, control, shared).await?;
            if let Some(body) = text.as_string().and_then(|t| serde_json::from_str::<Value>(&t).ok())
                && body["_tag"].as_str() == Some("LocationNotFoundError")
            {
                guard.finished = true;
                return Err(Ticket::Failed);
            }
        }
        guard.finished = true;
        return Err(Ticket::Unsupported);
    }
    if !response.ok() {
        guard.finished = true;
        return Err(Ticket::Failed);
    }
    let text_promise = response.text().map_err(|_| Ticket::Failed)?;
    let text = await_abortable(text_promise, started, &guard, control, shared).await?;
    guard.finished = true;
    let body: Value = text.as_string().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    body["data"]["ticket"].as_str().or_else(|| body["ticket"].as_str()).map(str::to_owned).ok_or(Ticket::Failed)
}
