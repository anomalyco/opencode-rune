//! Privacy-safe JSON trace export (`rune.perf.v1`) for `Diagnostics.PerfExportAsync()`.
//!
//! - Uses an explicit per-window [`ExportJobState`] machine (`Idle` / `Saving`) allowing at most
//!   one in-flight export per window.
//! - Rejects headless runs (`crate::headless()`) so `--snap` never touches `~/Downloads`; allows
//!   attended live and attended `--fixture` runs.
//! - Every string inside [`ExportMeta`] is a compile-time `&'static str`: zero paths, PIDs,
//!   session IDs, hostnames, prompts, URLs, or hashes ever enter exported JSON.
//! - Native builds capture the owned [`CaptureExport`] on the UI thread (`< 0.3 ms`) and stream
//!   JSON off-thread via [`std::io::BufWriter`] using collision-free `create_new(true)` filenames.
//! - `wasm32` builds serialize and trigger `opencode_kit::client::save_download` synchronously
//!   inside the click turn so Safari/Firefox preserve user-gesture download activation.

use std::sync::{Arc, Mutex};

use opencode_plugin_runtime::js::{Completer, Data, map};
use rune_perf_monitor::{CaptureExport, ExportMeta};

use crate::{App, Route};

use super::state::{CaptureLease, PerfState};
use super::{PERF, WindowPerf, process};

/// Explicit per-window export job state machine (at most one export in flight per window).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum ExportJobState {
    #[default]
    Idle,
    Saving,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExportEvent {
    Begin,
    Finish,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExportEffect {
    Start,
    RejectBusy,
    Completed,
}

fn step_export(state: &mut ExportJobState, event: ExportEvent) -> ExportEffect {
    match (*state, event) {
        (ExportJobState::Idle, ExportEvent::Begin) => {
            *state = ExportJobState::Saving;
            ExportEffect::Start
        }
        (ExportJobState::Saving, ExportEvent::Begin) => ExportEffect::RejectBusy,
        (_, ExportEvent::Finish) => {
            *state = ExportJobState::Idle;
            ExportEffect::Completed
        }
    }
}

/// Thread-safe handle to a single window's [`ExportJobState`] so off-thread native writers reset
/// to [`ExportJobState::Idle`] even if the window hides, closes, or errors.
#[derive(Clone, Default)]
pub(super) struct ExportGate {
    inner: Arc<Mutex<ExportJobState>>,
}

impl ExportGate {
    fn try_begin(&self) -> Option<ExportResetGuard> {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match step_export(&mut st, ExportEvent::Begin) {
            ExportEffect::Start => Some(ExportResetGuard { inner: Arc::clone(&self.inner) }),
            ExportEffect::RejectBusy | ExportEffect::Completed => None,
        }
    }
}

struct ExportResetGuard {
    inner: Arc<Mutex<ExportJobState>>,
}

impl Drop for ExportResetGuard {
    fn drop(&mut self) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let _ = step_export(&mut st, ExportEvent::Finish);
    }
}

fn err_map(msg: impl Into<String>) -> Data {
    map([("error", Data::String(msg.into()))])
}

fn result_map(res: Result<String, String>) -> Data {
    match res {
        Ok(filename) => map([("path", Data::String(filename))]),
        Err(msg) => err_map(msg),
    }
}

/// Pure integer UTC timestamp stem `opencode-perf-YYYYMMDD-HHMMSS` using Howard Hinnant's
/// civil-from-days algorithm (zero `localtime_r`, zero `SystemTime::now`).
fn filename_stem(now_ms: i64) -> String {
    let (days, rem) = (now_ms.div_euclid(86_400_000), now_ms.rem_euclid(86_400_000));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (yoe + era * 400 + i64::from(month <= 2)).clamp(0, 9999);
    let hour = rem / 3_600_000;
    let min = (rem / 60_000) % 60;
    let sec = (rem / 1_000) % 60;
    format!("opencode-perf-{year:04}{month:02}{day:02}-{hour:02}{min:02}{sec:02}")
}

fn build_meta(app: &App, slot: &WindowPerf) -> ExportMeta {
    let channel = match crate::updater::build_channel() {
        "stable" | "prod" | "latest" => "prod",
        "beta" => "beta",
        "dev" => "dev",
        _ => "local",
    };
    let route_kind = if app.window.is_settings() || app.settings_open() {
        "settings"
    } else {
        match *rune::Tracked::untracked(&app.route) {
            Route::Home => "home",
            Route::Draft(_) => "draft",
            Route::Session { .. } => "session",
            Route::Automations => "automations",
        }
    };
    let window_kind = match app.window.kind {
        crate::windows::Kind::Main => "main",
        crate::windows::Kind::Settings => "settings",
    };
    let plugins = rune::Tracked::untracked(&app.plugins);
    let theme = if plugins.dark.get() { "dark" } else { "light" };
    let now_ms = *rune::Tracked::untracked(&app.now_ms);
    let display_hz = app
        .kernel
        .slots
        .try_untracked(&crate::app::DISPLAY_HZ)
        .and_then(|d| d.0.get())
        .map(|hz| hz as f32);
    let scale_factor = crate::windows::view_scale(app);
    let viewport = slot.viewport.get();
    let window_count = u16::try_from(crate::windows::host_window_count()).unwrap_or(u16::MAX);
    let tab_count = u16::try_from(rune::Tracked::untracked(&app.tabs).len()).unwrap_or(u16::MAX);
    let running_plugin_count = u16::try_from(plugins.running().count()).unwrap_or(u16::MAX);
    let server_count =
        u16::try_from(crate::servers::runtime::listed().len().max(1)).unwrap_or(u16::MAX);

    ExportMeta {
        app: "opencode-rune",
        app_version: env!("CARGO_PKG_VERSION"),
        channel,
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        route_kind,
        window_kind,
        theme,
        exported_at_ms: u64::try_from(now_ms).ok(),
        display_hz,
        scale_factor,
        viewport,
        window_count,
        tab_count,
        running_plugin_count,
        server_count,
    }
}

fn capture_snapshot(slot: &WindowPerf, meta: ExportMeta) -> CaptureExport {
    let now = rune::time::now();
    let core = slot.handle.core.borrow();
    let frozen_history = match &slot.state {
        PerfState::Visible {
            capture_lease: CaptureLease::Frozen { retained_history, .. },
            ..
        }
        | PerfState::Hidden { retained_history, .. } => retained_history.as_ref(),
        _ => None,
    };
    if let Some(hist) = frozen_history {
        let status = if cfg!(target_arch = "wasm32") {
            "unsupported"
        } else if hist.export_sample_count() == 0 && hist.samples().next().is_none() {
            "waiting"
        } else {
            "available"
        };
        return core.monitor.capture_export_at(now, meta, Some(hist), status);
    }
    process::with_history(|hist, status| core.monitor.capture_export_at(now, meta, hist, status))
}

/// Starts a per-window JSON trace export and resolves `done` with `SaveResult`.
pub fn start_export(app: &App, done: Completer) {
    if crate::headless() {
        done.complete(err_map("Export is unavailable in headless mode"));
        return;
    }
    let Some(slot) = app.kernel.slots.try_untracked(&PERF) else {
        done.complete(err_map("Performance monitor is unavailable"));
        return;
    };
    let Some(guard) = slot.export_gate.try_begin() else {
        done.complete(err_map("Export already in progress"));
        return;
    };
    let now_ms = *rune::Tracked::untracked(&app.now_ms);
    let stem = filename_stem(now_ms);
    let meta = build_meta(app, slot);
    let capture = capture_snapshot(slot, meta);

    #[cfg(target_arch = "wasm32")]
    {
        let filename = format!("{stem}.json");
        let json = capture.to_json_string();
        let saved = opencode_kit::client::save_download(&filename, &json);
        drop(guard);
        done.complete(result_map(saved));
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let Some(downloads) = crate::dirs::downloads() else {
            drop(guard);
            done.complete(err_map("There is no downloads folder"));
            return;
        };
        crate::plugin_host::tasks::run(move || {
            let saved = write_capture_unique(&downloads, &stem, &capture);
            drop(guard);
            done.complete(result_map(saved));
        });
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn write_capture_unique(
    dir: &std::path::Path,
    stem: &str,
    capture: &CaptureExport,
) -> Result<String, String> {
    use std::fs::OpenOptions;
    use std::io::{BufWriter, ErrorKind, Write as _};

    std::fs::create_dir_all(dir)
        .map_err(|e| format!("Failed to prepare downloads folder: {e}"))?;

    for n in 1u8..=99 {
        let filename = if n == 1 {
            format!("{stem}.json")
        } else {
            format!("{stem}-{n}.json")
        };
        let candidate = dir.join(&filename);
        match OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(file) => {
                let write_res = (|| {
                    let mut writer = BufWriter::new(file);
                    capture.write_json(&mut writer)?;
                    writer.flush()
                })();
                match write_res {
                    Ok(()) => return Ok(filename),
                    Err(e) => {
                        let _ = std::fs::remove_file(&candidate);
                        return Err(format!("Failed to write {filename}: {e}"));
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Failed to create {filename}: {e}")),
        }
    }
    Err("Too many performance exports with the same timestamp".to_owned())
}
