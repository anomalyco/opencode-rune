//! Always-on frame diagnostics for live windowed runs, through Rune's `rune-perf`: one writer
//! thread keeps `perf.json` (a two-second snapshot), capped logs and incident files in
//! `<data dir>/rune-opencode/perf/`. The UI thread only sends a fixed-size record per frame
//! report; it never formats, writes or asks for a frame, so an idle window still draws nothing.
//!
//! Timing is Rune's own (`FrameEncoded::update_ms`, `encode_ms`), so no compositor is attached
//! and the window keeps skipping unchanged timer frames. Input latency runs from the newest input
//! the window dispatched since the last drawn frame (`rune::last_input`) to this frame's encode:
//! a lower bound when several inputs land between frames.

#[cfg(target_arch = "wasm32")]
mod web {
    use rune::{FrameEncoded, Runtime};

    use crate::App;

    /// Frame diagnostics are native-only (`rune-perf` writes to local log files); on `wasm32`
    /// this handle is a zero-sized no-op.
    #[derive(Clone, Default)]
    pub struct Diagnostics;

    impl Diagnostics {
        pub fn drawn(&self, _: &Runtime<App>) {}
        pub fn encoded(&self, _: &FrameEncoded) {}
    }
}

#[cfg(target_arch = "wasm32")]
pub use web::Diagnostics;

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::io::Write;
    use std::path::PathBuf;
    use std::{cell::RefCell, rc::Rc};

    use rune::time::Instant;
    use rune::{FrameEncoded, FrameOutcome, Runtime};
    use rune_perf::{Config, Frame, Outcome, Recorder};

    use crate::App;

    /// Per-frame record buffered in memory when `OPENCODE_PERF_FRAMES` / `--perf-frames` is set,
    /// flushed once at shutdown so measurement never formats or writes during a frame.
    struct FrameRow {
        seq: u64,
        outcome: Outcome,
        update_ms: Option<f64>,
        encode_ms: Option<f64>,
        input_to_frame_ms: Option<f64>,
        allocated_bytes: Option<u64>,
        work: session_view::timeline::work_counters::TimelineWork,
    }

    /// Shared by the window's encoded and drawn hooks, and by `main` to shut the writer down.
    #[derive(Clone, Default)]
    pub struct Diagnostics(Rc<RefCell<State>>);

    #[derive(Default)]
    enum State {
        #[default]
        Unstarted,
        /// Recording could not start (unavailable or failed), or has been shut down.
        Inactive,
        Recording {
            recorder: Recorder,
            last_drawn: Option<Instant>,
        },
        Frames {
            path: PathBuf,
            rows: Vec<FrameRow>,
            last_drawn: Option<Instant>,
        },
    }

    enum Event {
        Drawn { live: bool, headless: bool },
        Started(Option<Recorder>),
        StartedFrames(PathBuf),
        Encoded {
            seq: u64,
            outcome: FrameOutcome,
            at: Instant,
            input: Option<Instant>,
            update_ms: Option<f64>,
            encode_ms: Option<f64>,
            allocated_bytes: Option<u64>,
            work: session_view::timeline::work_counters::TimelineWork,
        },
        Shutdown,
    }

    enum Effect {
        StartLive,
        StartFrames(PathBuf),
        ResetFrameAllocBaseline,
        Record(Frame),
        Shutdown(Recorder),
        WriteFrames { path: PathBuf, rows: Vec<FrameRow> },
    }

    fn outcome_of(outcome: FrameOutcome) -> Outcome {
        match outcome {
            FrameOutcome::Drawn => Outcome::Drawn,
            FrameOutcome::Unchanged => Outcome::Unchanged,
            _ => Outcome::Skipped,
        }
    }

    fn input_latency_ms(
        outcome: Outcome,
        at: Instant,
        input: Option<Instant>,
        last_drawn: &mut Option<Instant>,
    ) -> Option<f64> {
        if outcome != Outcome::Drawn {
            return None;
        }
        let ms = input
            .filter(|t| last_drawn.is_none_or(|d| *t > d))
            .and_then(|t| at.checked_duration_since(t))
            .map(|d| d.as_secs_f64() * 1000.0);
        *last_drawn = Some(at);
        ms
    }

    fn step(state: &mut State, event: Event) -> Option<Effect> {
        match (state, event) {
            (State::Unstarted, Event::Drawn { live, headless }) => {
                if let Some(path) = perf_frames_path() {
                    Some(Effect::StartFrames(path))
                } else if live && !headless {
                    Some(Effect::StartLive)
                } else {
                    None
                }
            }
            (state @ State::Unstarted, Event::Started(recorder)) => {
                *state = match recorder {
                    Some(recorder) => State::Recording { recorder, last_drawn: None },
                    None => State::Inactive,
                };
                None
            }
            (state @ State::Unstarted, Event::StartedFrames(path)) => {
                *state = State::Frames { path, rows: Vec::with_capacity(1024), last_drawn: None };
                None
            }
            (State::Frames { .. }, Event::Drawn { .. }) => Some(Effect::ResetFrameAllocBaseline),
            (
                State::Recording { last_drawn, .. },
                Event::Encoded { seq, outcome, at, input, update_ms, encode_ms, allocated_bytes, .. },
            ) => {
                let outcome = outcome_of(outcome);
                let input_ms = input_latency_ms(outcome, at, input, last_drawn);
                Some(Effect::Record(
                    Frame::new(0, seq, outcome)
                        .update_ms(update_ms)
                        .render_ms(encode_ms)
                        .input_to_frame_ms(input_ms)
                        .allocated_bytes(allocated_bytes),
                ))
            }
            (
                State::Frames { rows, last_drawn, .. },
                Event::Encoded { seq, outcome, at, input, update_ms, encode_ms, allocated_bytes, work },
            ) => {
                let outcome = outcome_of(outcome);
                let input_to_frame_ms = input_latency_ms(outcome, at, input, last_drawn);
                rows.push(FrameRow { seq, outcome, update_ms, encode_ms, input_to_frame_ms, allocated_bytes, work });
                None
            }
            (state, Event::Shutdown) => match std::mem::replace(state, State::Inactive) {
                State::Recording { recorder, .. } => Some(Effect::Shutdown(recorder)),
                State::Frames { path, rows, .. } => Some(Effect::WriteFrames { path, rows }),
                State::Unstarted | State::Inactive => None,
            },
            _ => None,
        }
    }

    impl Diagnostics {
        /// `App::on_frame_drawn`: starts recording on the first drawn frame of a live session (or
        /// any session when `OPENCODE_PERF_FRAMES` / `--perf-frames` asks for per-frame metrics).
        pub fn drawn(&self, rt: &Runtime<App>) {
            let effect = {
                let mut s = self.0.borrow_mut();
                step(&mut s, Event::Drawn { live: rt.state.live(), headless: crate::headless() })
            };
            match effect {
                Some(Effect::StartLive) => {
                    let recorder = start();
                    step(&mut self.0.borrow_mut(), Event::Started(recorder));
                }
                Some(Effect::StartFrames(path)) => {
                    rune_perf::take_allocated_bytes();
                    session_view::timeline::work_counters::take();
                    step(&mut self.0.borrow_mut(), Event::StartedFrames(path));
                }
                Some(Effect::ResetFrameAllocBaseline) => {
                    // Exclude off-frame headless trace/profile formatting between `encoded` and `drawn`.
                    rune_perf::take_allocated_bytes();
                    session_view::timeline::work_counters::take();
                }
                _ => {}
            }
        }

        /// `App::on_frame_encoded`.
        pub fn encoded(&self, f: &FrameEncoded) {
            self.record(f.seq(), f.outcome(), f.at(), f.update_ms(), f.encode_ms());
        }

        fn record(&self, seq: u64, outcome: FrameOutcome, at: Instant, update_ms: Option<f64>, encode_ms: Option<f64>) {
            let mut s = self.0.borrow_mut();
            if matches!(*s, State::Unstarted)
                && let Some(path) = perf_frames_path()
            {
                step(&mut s, Event::StartedFrames(path));
            }
            if !matches!(*s, State::Recording { .. } | State::Frames { .. }) {
                return;
            }
            let event = Event::Encoded {
                seq,
                outcome,
                at,
                input: rune::last_input(),
                update_ms,
                encode_ms,
                allocated_bytes: rune_perf::take_allocated_bytes(),
                work: session_view::timeline::work_counters::take(),
            };
            if let Some(Effect::Record(frame)) = step(&mut s, event)
                && let State::Recording { recorder, .. } = &*s
            {
                recorder.record(frame);
            }
        }

        /// After `run`: drains what's queued. The window is gone, so nothing waits on it.
        pub fn shutdown(&self) {
            let effect = step(&mut self.0.borrow_mut(), Event::Shutdown);
            match effect {
                Some(Effect::Shutdown(r)) => {
                    r.shutdown().ok();
                }
                Some(Effect::WriteFrames { path, rows }) => write_frames(&path, &rows),
                _ => {}
            }
        }
    }

    fn perf_frames_path() -> Option<PathBuf> {
        crate::arg("--perf-frames")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("OPENCODE_PERF_FRAMES").filter(|v| !v.is_empty()).map(PathBuf::from))
    }

    fn write_frames(path: &std::path::Path, rows: &[FrameRow]) {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).ok();
        }
        let Ok(file) = std::fs::File::create(path) else { return };
        let mut out = std::io::BufWriter::new(file);
        for r in rows {
            let outcome = match r.outcome {
                Outcome::Drawn => "drawn",
                Outcome::Unchanged => "unchanged",
                Outcome::Skipped => "skipped",
            };
            let line = serde_json::json!({
                "seq": r.seq,
                "outcome": outcome,
                "update_ms": r.update_ms,
                "encode_ms": r.encode_ms,
                "input_to_frame_ms": r.input_to_frame_ms,
                "allocated_bytes": r.allocated_bytes,
                "row_builds": r.work.row_builds,
                "projected_msgs": r.work.projected_msgs,
                "hashed_msgs": r.work.hashed_msgs,
                "cloned_rows": r.work.cloned_rows,
                "full_turn_folds": r.work.full_turn_folds,
                "capsule_scans": r.work.capsule_scans,
                "timeline_misses": r.work.timeline_misses,
                "sidebar_misses": r.work.sidebar_misses,
            });
            if writeln!(out, "{line}").is_err() {
                break;
            }
        }
        out.flush().ok();
    }

    fn start() -> Option<Recorder> {
        let dir = crate::dirs::logs()?.join("perf");
        let config = Config::new(dir, "OpenCode (Rune)").build(env!("CARGO_PKG_VERSION"));
        match Recorder::start(config) {
            Ok(r) => {
                // The first call only sets this thread's baseline.
                rune_perf::take_allocated_bytes();
                Some(r)
            }
            Err(e) => {
                eprintln!("opencode-rune: frame diagnostics unavailable: {e}");
                None
            }
        }
    }
}
#[cfg(not(target_arch = "wasm32"))]
pub use native::Diagnostics;
