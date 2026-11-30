//! The headless host: the runtime on the UI thread, stepped on the wall clock, answering the
//! endpoint's requests between frames.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use rune::{PointerButton, Runtime};
use serde_json::{Value, json};

use crate::capture::Pixels;
use crate::inspect::inspect;
use crate::manifest::Manifest;
use crate::protocol::{Button, Direction, MouseAction, Request};
use crate::server::{self, Msg};
use crate::keys;

/// Points a scroll step moves, as one wheel notch.
const SCROLL_STEP: f32 = 40.0;
/// Frames while something moves; otherwise the loop sleeps until a wake, a timer or a request.
const ANIMATION_FRAME: Duration = Duration::from_millis(33);
const IDLE_WAKE: Duration = Duration::from_secs(1);

/// A started endpoint, before its runtime runs.
pub struct Drive {
    manifest: Manifest,
    addr: SocketAddr,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    pending: Arc<AtomicBool>,
}

impl Drive {
    /// Listens on the manifest's UI endpoint; requests wait for [`Drive::run`]. `version` is the
    /// app version the handshake reports.
    pub fn start(manifest: Manifest, version: String) -> std::io::Result<Drive> {
        let (tx, rx) = mpsc::channel();
        let addr = server::listen(manifest.ui, tx.clone(), version)?;
        Ok(Drive { manifest, addr, tx, rx, pending: Arc::new(AtomicBool::new(false)) })
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// The endpoint's URL.
    pub fn url(&self) -> String {
        format!("ws://{}", self.addr)
    }

    /// The waker the app's threads call when data arrives (`AppSpec::setup`'s, and
    /// `Runtime::set_live_waker`).
    pub fn waker(&self) -> rune::Waker {
        server::waker(self.tx.clone(), self.pending.clone())
    }

    /// Runs `rt` until the process ends: its first frame, then `ready` (as a window's
    /// `App::on_ready`), then a frame for every wake, timer, animation step and request.
    pub fn run<S: 'static>(self, mut rt: Runtime<S>, ready: impl FnOnce(&mut Runtime<S>)) {
        let mut host = Host { size: self.manifest.size, scale: self.manifest.scale, pixels: None, last: Instant::now() };
        host.frame(&mut rt);
        ready(&mut rt);
        host.frame(&mut rt);
        loop {
            let mut next = match self.rx.recv_timeout(host.timeout(&rt)) {
                Ok(msg) => Some(msg),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            };
            self.pending.store(false, Ordering::Release);
            host.frame(&mut rt);
            while let Some(msg) = next.take() {
                if let Msg::Call(call) = msg {
                    let answer = host.answer(&mut rt, &call.request);
                    call.reply.send(answer).ok();
                }
                next = self.rx.try_recv().ok();
            }
        }
    }
}

struct Host {
    size: (f32, f32),
    scale: f32,
    pixels: Option<Pixels>,
    last: Instant,
}

impl Host {
    fn timeout<S: 'static>(&self, rt: &Runtime<S>) -> Duration {
        if rt.animating {
            return ANIMATION_FRAME;
        }
        rt.wake_deadline()
            .map_or(IDLE_WAKE, |at| Duration::from_secs_f64((at - rt.clock).clamp(0.0, IDLE_WAKE.as_secs_f64())))
    }

    /// One frame at the wall clock's time since the last. What a window would open (links,
    /// paths) is not opened: the run is unattended.
    fn frame<S: 'static>(&mut self, rt: &mut Runtime<S>) {
        let now = Instant::now();
        let dt = now.duration_since(self.last).as_secs_f64();
        self.last = now;
        rt.frame(dt);
        for url in rt.take_url_requests() {
            eprintln!("rune-drive: not opening {url}");
        }
        drop(rt.take_url_scheme_requests());
        drop(rt.take_path_requests());
    }

    fn answer<S: 'static>(&mut self, rt: &mut Runtime<S>, request: &Request) -> Result<Value, String> {
        match request {
            Request::State => return Ok(inspect(&rt.elements()).state()),
            Request::Snapshot => return Ok(inspect(&rt.elements()).snapshot()),
            Request::Matches(text) => return Ok(json!(inspect(&rt.elements()).matches(text))),
            Request::Capture => return Ok(inspect(&rt.elements()).text_frame(self.size)),
            Request::CaptureImage => {
                self.settle(rt);
                return self.pixels.get_or_insert_with(Pixels::new).capture(rt, self.size, self.scale);
            }
            Request::FinishRecording => return Err("UI recording is not available".into()),
            Request::Handshake(_) => return Err("simulation.handshake is answered by the endpoint".into()),
            Request::Type(text) => text.chars().for_each(|c| rt.key(keys::text(c))),
            Request::Press(key, modifiers) => rt.key(keys::press(key, *modifiers)),
            Request::Enter => rt.key(keys::enter()),
            Request::Arrow(direction) => rt.key(keys::arrow(*direction)),
            Request::Focus(target) => {
                let rect = inspect(&rt.elements()).by_num(*target).map(|n| n.rect).ok_or_else(|| format!("ui.focus: no element {target}"))?;
                self.click(rt, rect[0] + rect[2] / 2.0, rect[1] + rect[3] / 2.0);
            }
            Request::Click { target, x, y, semantic } => {
                let inspected = inspect(&rt.elements());
                let node = match semantic {
                    Some(id) => inspected.by_id(id).ok_or_else(|| format!("ui.click: no semantic node {id:?}"))?,
                    None => inspected.by_num(*target).ok_or_else(|| format!("ui.click: no element {target}"))?,
                };
                let r = node.rect;
                // Drive sends 0, 0 for a semantic node that `ui.state` doesn't list: its centre.
                let (x, y) = if semantic.is_some() && *x == 0.0 && *y == 0.0 { (r[2] / 2.0, r[3] / 2.0) } else { (*x, *y) };
                self.click(rt, r[0] + x.clamp(0.0, r[2]), r[1] + y.clamp(0.0, r[3]));
            }
            Request::Mouse(mouse) => {
                let (x, y) = (mouse.x, mouse.y);
                if x >= self.size.0 || y >= self.size.1 {
                    return Err("mouse position must be within the viewport".into());
                }
                match mouse.action {
                    MouseAction::Move => rt.pointer_move(x, y),
                    MouseAction::Down(Button::Left) => rt.pointer_down(x, y),
                    MouseAction::Up(Button::Left) => rt.pointer_up(x, y),
                    MouseAction::Down(Button::Right) => rt.secondary_down(x, y),
                    MouseAction::Up(Button::Right) => rt.secondary_up(x, y),
                    MouseAction::Down(Button::Middle) => rt.button_down(x, y, PointerButton::Middle),
                    MouseAction::Up(Button::Middle) => rt.button_up(x, y, PointerButton::Middle),
                    MouseAction::Scroll(direction) => {
                        let (dx, dy) = match direction {
                            Direction::Up => (0.0, -SCROLL_STEP),
                            Direction::Down => (0.0, SCROLL_STEP),
                            Direction::Left => (-SCROLL_STEP, 0.0),
                            Direction::Right => (SCROLL_STEP, 0.0),
                        };
                        rt.pointer_move(x, y);
                        rt.wheel_xy(x, y, dx, dy);
                    }
                }
            }
            Request::Resize(width, height) => {
                if !(*width >= 1.0 && *height >= 1.0 && width.fract() == 0.0 && height.fract() == 0.0) {
                    return Err("resize cols and rows must be positive integers".into());
                }
                self.size = (*width, *height);
                rt.set_viewport(self.size, self.scale);
            }
        }
        // The input's handlers, then what they queued.
        self.frame(rt);
        self.frame(rt);
        Ok(inspect(&rt.elements()).state())
    }

    fn click<S: 'static>(&mut self, rt: &mut Runtime<S>, x: f32, y: f32) {
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        self.frame(rt);
        rt.pointer_up(x, y);
    }

    /// Lands what is moving, so a capture shows the state at rest rather than a transition's
    /// middle. Looping motion (spinners) keeps its phase.
    fn settle<S: 'static>(&mut self, rt: &mut Runtime<S>) {
        rt.settle_all();
        self.frame(rt);
        for _ in 0..8 {
            if !rt.animating {
                break;
            }
            rt.frame(0.05);
        }
    }
}
