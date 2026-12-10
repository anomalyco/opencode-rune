//! Anonymized structured diagnostic JSON builders for `Export Logs`.
//!
//! Captures lightweight, owned, `Send + 'static` JSON snapshots on the UI thread in `< 1 ms`
//! without touching disk or starting background samplers. Worker-thread finalization adds
//! disk-backed fallback metadata (`browser.json` installed version, `crash.json` `last-exit.bin`
//! fallback) and runs every JSON document through [`super::redact::Redactor::redact_json`].

use std::path::Path;

use browser_pane::{
    BrowserHost, Distrust, ENGINE_REVISION, EngineStatus, Fault, Net, PauseReason, TabResidency,
};
use opencode_feature_settings::{CODE_FONTS, Settings, TERMINAL_FONTS, UI_FONTS};
use opencode_plugin_spec::ConsoleLevel;
use opencode_servers::ServerConn;
use opencode_servers::health::{Health, ProbeResult};
use rune::Tracked;
use serde_json::{Map, Value, json};

use super::archive::{arch, platform};
use super::perf_export::pacing_str;
use super::perf_v1::build_perf_pair;
use super::redact::Redactor;
use crate::App;
use crate::launch::last_exit::{
    self, FLAG_HEAP_ALLOC, FLAG_OS_EXCEPTION, FLAG_PANIC, Previous, RECORD_BYTES, Reason,
};
use crate::plugin_host::{Life, Tier};

const MAX_PLUGIN_CONSOLE_ERRORS: usize = 200;

/// Owned diagnostic payloads captured on the UI thread and finalized off-thread.
pub(super) struct DiagnosticBundle {
    pub(super) perf: Value,
    pub(super) perf_v1: Value,
    pub(super) system: Value,
    pub(super) settings: Value,
    pub(super) plugins: Value,
    pub(super) servers: Value,
    pub(super) browser: Value,
    pub(super) previous_exit: Option<Previous>,
}

/// Captures all structured diagnostic snapshots synchronously on the UI thread (zero disk I/O).
pub(super) fn capture(app: &App, iso: &str) -> DiagnosticBundle {
    let (perf, perf_v1) = build_perf_pair(app, iso);
    DiagnosticBundle {
        perf,
        perf_v1,
        system: build_system_json(app),
        settings: build_settings_json(&app.settings),
        plugins: build_plugins_json(app),
        servers: build_servers_json(app),
        browser: build_browser_json(app),
        previous_exit: last_exit::peek_previous(),
    }
}

/// Finalizes disk-backed fields on the worker thread and scrubs every JSON document through
/// [`Redactor::redact_json`]. Returns `(zip_entry_name, pretty_json_bytes)` pairs.
pub(super) fn finalize(
    mut bundle: DiagnosticBundle,
    data_dir: Option<&Path>,
    logs_dir: Option<&Path>,
    redactor: &Redactor,
) -> Vec<(&'static str, Vec<u8>)> {
    if let Some(obj) = bundle.browser.as_object_mut() {
        obj.insert("installedVersion".into(), json!(installed_browser_version()));
    }
    let crash = build_crash_json(bundle.previous_exit, data_dir, logs_dir);

    let mut docs: [(&'static str, Value); 8] = [
        ("perf.json", bundle.perf),
        ("perf/rune-perf-v1.json", bundle.perf_v1),
        ("system.json", bundle.system),
        ("settings.json", bundle.settings),
        ("plugins.json", bundle.plugins),
        ("servers.json", bundle.servers),
        ("browser.json", bundle.browser),
        ("crash.json", crash),
    ];
    let mut out = Vec::with_capacity(docs.len());
    for (name, val) in &mut docs {
        redactor.redact_json(val);
        let bytes = serde_json::to_string_pretty(val).unwrap_or_default().into_bytes();
        out.push((*name, bytes));
    }
    out
}

fn build_system_json(app: &App) -> Value {
    let win_id = Tracked::untracked(&app.window).id.clone();
    let handle = crate::windows::handle(&win_id);
    let surface_pacing = handle.as_ref().map(|h| pacing_str(h.surface_stats().pacing));
    let displays: Vec<Value> = rune::displays()
        .into_iter()
        .map(|d| {
            // Never export `display.name` (EDID/custom monitor names), `id`, or global `position`.
            json!({
                "width": d.size.0,
                "height": d.size.1,
                "scale": d.scale,
                "primary": d.primary,
                "wideColor": d.wide_color(),
            })
        })
        .collect();
    let display_hz = app
        .kernel
        .slots
        .try_untracked(&crate::app::DISPLAY_HZ)
        .and_then(|d| d.0.get());
    let plugins = Tracked::untracked(&app.plugins);
    let notes = rune::marks::notes();
    let find_note = |key: &str| notes.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
    let logical_cpus = std::thread::available_parallelism().ok().map(std::num::NonZeroUsize::get);

    json!({
        "schema": "opencode.export.system.v1",
        "app": {
            "name": "OpenCode (Rune)",
            "version": crate::updater::build_version(),
            "channel": crate::updater::build_channel(),
            "commit": crate::updater::build_commit(),
            "packaged": !cfg!(debug_assertions),
            "cliVersion": crate::servers::sidecar::cached_cli_version(),
        },
        "os": {
            "platform": platform(),
            "os": std::env::consts::OS,
            "arch": arch(),
            "rustArch": std::env::consts::ARCH,
            "logicalCpus": logical_cpus,
        },
        "displays": displays,
        "activeDisplayHz": display_hz,
        "windowScale": crate::windows::view_scale(app),
        "windowCount": crate::windows::host_window_count(),
        "renderer": {
            "adapter": find_note("adapter"),
            "uber": find_note("uber"),
            "gpuWindowWhy": find_note("gpu.window.why"),
            "cpuFirstNeedsGpu": find_note("cpu_first.needs_gpu"),
            "videoDecoder": find_note("video.decoder"),
            "videoPictures": find_note("video.pictures"),
            "gpuReady": rune::gpu_ready_instant().is_some(),
            "surfacePacing": surface_pacing,
            "textRenderer": app.settings.text_renderer.name(),
        },
        "preferences": {
            "dark": plugins.dark.get(),
            "scheme": app.settings.scheme.name(),
            "reduceMotion": app.settings.reduce_motion.name(),
            "theme": app.settings.theme,
        },
        "env": allowlisted_env(),
    })
}

fn allowlisted_env() -> Value {
    const SAFE_VALUE_KEYS: &[&str] = &[
        "RUNE_CPU_FIRST",
        "RUNE_GPU_BACKEND",
        "WGPU_BACKEND",
        "WGPU_POWER_PREF",
        "OPENCODE_CLIENT",
        "OPENCODE_NO_LOCAL_SERVER",
        "OPENCODE_MOTION_LOG",
        "OPENCODE_BROWSER_DISABLE_DMABUF",
        "OPENCODE_BROWSER_TUNNEL_TRANSPORT",
        "XDG_SESSION_TYPE",
    ];
    let mut values = Map::new();
    for &key in SAFE_VALUE_KEYS {
        if let Some(val) = safe_env_value(key) {
            values.insert(key.to_owned(), Value::String(val));
        }
    }
    json!({
        "flags": values,
        "waylandDisplaySet": env_present("WAYLAND_DISPLAY"),
        "displaySet": env_present("DISPLAY"),
        "httpProxySet": env_present("HTTP_PROXY") || env_present("http_proxy"),
        "httpsProxySet": env_present("HTTPS_PROXY") || env_present("https_proxy"),
        "noProxySet": env_present("NO_PROXY") || env_present("no_proxy"),
    })
}

fn env_present(key: &str) -> bool {
    std::env::var_os(key).is_some_and(|v| !v.is_empty())
}

fn safe_env_value(key: &str) -> Option<String> {
    let raw = std::env::var_os(key)?.into_string().ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let clean: String = trimmed
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(64)
        .collect();
    (!clean.is_empty()).then_some(clean)
}

/// Builds a strictly sanitized copy of [`Settings`] for `settings.json`:
/// strips project IDs, remote server scopes, custom font strings, and free-form keybind maps.
fn build_settings_json(st: &Settings) -> Value {
    let mut v = st.to_json();
    if let Some(m) = v.as_object_mut() {
        m.insert("tabGroups".into(), json!(st.tab_groups()));
        m.insert("questionComposer".into(), json!(st.question_composer()));
        m.insert("sidebarSections".into(), json!(st.sidebar_sections()));
        m.insert("smoothTimelineV2".into(), json!(st.smooth_timeline()));
        m.insert("readability".into(), json!(st.readability()));
        m.insert("styledMenus".into(), json!(st.styled_menus()));
        m.insert("snoozeTabs".into(), json!(st.snooze_tabs()));
        m.insert("newCodeModeTimeline".into(), json!(st.new_code_mode_timeline()));
        m.insert("transcriptMedia".into(), json!(st.transcript_media()));
        m.insert("modelPresets".into(), json!(st.model_presets()));
        m.insert("modelPresetsList".into(), json!(st.model_presets_list()));
        m.insert("modelRoles".into(), json!(st.model_roles()));
        m.insert("timelineTiles".into(), json!(st.timeline_tiles()));

        if let Some(perms) = m.get_mut("permissions").and_then(Value::as_object_mut) {
            let count = st.project_auto_accept.len();
            perms.insert("projects".into(), json!({ "count": count }));
        }
        if let Some(ws) = m.get_mut("workspaces").and_then(Value::as_object_mut) {
            let count = st.last_used.len();
            ws.insert("lastUsed".into(), json!({ "count": count }));
        }
        m.insert("keybinds".into(), json!({ "count": st.keybinds.len() }));

        if !st.ui_font_name.is_empty()
            && !UI_FONTS.iter().any(|f| f.name.eq_ignore_ascii_case(&st.ui_font_name))
        {
            m.insert("uiFont".into(), Value::String("<custom>".into()));
        }
        if !st.code_font_name.is_empty()
            && !CODE_FONTS.iter().any(|f| f.name.eq_ignore_ascii_case(&st.code_font_name))
        {
            m.insert("codeFont".into(), Value::String("<custom>".into()));
        }
        if !st.terminal_font_name.is_empty()
            && !TERMINAL_FONTS
                .iter()
                .any(|f| f.eq_ignore_ascii_case(&st.terminal_font_name))
        {
            m.insert("terminalFontName".into(), Value::String("<custom>".into()));
        }
        if let Some(term) = m.get_mut("terminal").and_then(Value::as_object_mut)
            && st.terminal_leader_key().is_none()
        {
            term.insert("leaderKey".into(), Value::Null);
        }
    }
    json!({
        "schema": "opencode.export.settings.v1",
        "settings": v,
    })
}

fn build_plugins_json(app: &App) -> Value {
    let plugins = Tracked::untracked(&app.plugins);
    let installed: Vec<Value> = plugins
        .list
        .iter()
        .map(|p| {
            let tier = match p.tier {
                Tier::Dev => "dev",
                Tier::Override => "override",
                Tier::Bundled => "bundled",
                Tier::User => "installed",
            };
            let (status, enabled, error) = match &p.life {
                Life::Discovered => ("discovered", true, None),
                Life::Refused(why) => ("refused", false, Some(why.as_str())),
                Life::AwaitingTrust => ("awaiting_trust", false, None),
                Life::Disabled => ("disabled", false, None),
                Life::Dormant => ("dormant", true, None),
                Life::Loading => ("loading", true, None),
                Life::Running(_) => ("running", true, None),
                Life::Reloading(_) => ("reloading", true, None),
                Life::Errored { error, .. } => ("errored", true, Some(error.as_str())),
            };
            json!({
                "id": p.manifest.id,
                "version": p.manifest.version,
                "tier": tier,
                "enabled": enabled,
                "status": status,
                "failedSlotsCount": p.half.failed.borrow().len(),
                "memoryBytes": p.memory_bytes(),
                "redactedError": error,
            })
        })
        .collect();

    let all_lines = crate::plugin_host::console::lines(app);
    let filtered: Vec<_> = all_lines
        .into_iter()
        .filter(|l| matches!(l.level, ConsoleLevel::Error | ConsoleLevel::Warn))
        .collect();
    let tail_start = filtered.len().saturating_sub(MAX_PLUGIN_CONSOLE_ERRORS);
    let console_errors: Vec<Value> = filtered[tail_start..]
        .iter()
        .map(|l| {
            let level = match l.level {
                ConsoleLevel::Error => "error",
                ConsoleLevel::Warn => "warn",
                ConsoleLevel::Info => "info",
            };
            // Keep basename only (`init.js`); omit `href` completely so no local file paths leak.
            let file = l.file.as_deref().map(basename_only);
            json!({
                "plugin": l.plugin,
                "level": level,
                "count": l.count,
                "file": file,
                "line": l.line,
                "message": l.message,
            })
        })
        .collect();

    json!({
        "schema": "opencode.export.plugins.v1",
        "count": installed.len(),
        "installed": installed,
        "consoleErrorsCount": console_errors.len(),
        "consoleErrors": console_errors,
    })
}

fn basename_only(raw: &str) -> &str {
    raw.rsplit(['/', '\\']).next().unwrap_or(raw)
}

fn build_servers_json(app: &App) -> Value {
    let entries = crate::servers::registry::list(app);
    let listed = crate::servers::runtime::listed();
    let mut local_count = 0usize;
    let mut remote_count = 0usize;
    let mut plugin_server_count = 0usize;

    let servers: Vec<Value> = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let key = entry.key();
            let is_local = entry.conn.is_local_builtin();
            if is_local {
                local_count += 1;
            } else {
                remote_count += 1;
            }
            let (transport, plugin_id, managed) = match &entry.conn {
                ServerConn::Sidecar { .. } => ("sidecar", None, true),
                ServerConn::Http { .. } => ("http", None, false),
                ServerConn::Plugin { plugin, managed, .. } => {
                    plugin_server_count += 1;
                    ("plugin", Some(plugin.as_str()), *managed)
                }
            };
            let signed_out = listed.iter().any(|l| l.key == key && l.signed_out);
            let (status, server_version) = match crate::servers::health::get(&key) {
                Some(Health::Probe(ProbeResult::Healthy { version, .. })) => ("healthy", version),
                Some(Health::Probe(ProbeResult::Unauthorized)) => ("unauthorized", None),
                Some(Health::Probe(ProbeResult::Unreachable)) => ("unreachable", None),
                Some(Health::Checking { .. }) => ("checking", None),
                Some(Health::Incompatible) => ("incompatible", None),
                Some(Health::Starting) => ("starting", None),
                Some(Health::Auth) => ("auth", None),
                Some(Health::Stopped) => ("stopped", None),
                None => ("unknown", None),
            };
            json!({
                "index": index,
                "kind": if is_local { "local" } else { "remote" },
                "transport": transport,
                "pluginId": plugin_id,
                "managed": managed,
                "signedOut": signed_out,
                "status": status,
                "version": server_version,
            })
        })
        .collect();

    json!({
        "schema": "opencode.export.servers.v1",
        "localServerDisabled": crate::servers::local_server_disabled(),
        "sidecarManaged": crate::servers::sidecar::managed(),
        "total": servers.len(),
        "localCount": local_count,
        "remoteCount": remote_count,
        "pluginServerCount": plugin_server_count,
        "servers": servers,
    })
}

fn build_browser_json(app: &App) -> Value {
    let host = &app.workspace_panes.browser.host;
    let (mut active, mut hidden, mut frozen, mut hibernated, mut waking) = (0usize, 0, 0, 0, 0);
    for tab in host.tabs() {
        match tab.residency() {
            TabResidency::Active => active += 1,
            TabResidency::Hidden { .. } => hidden += 1,
            TabResidency::Frozen { .. } => frozen += 1,
            TabResidency::Hibernated { .. } => hibernated += 1,
            TabResidency::Waking => waking += 1,
        }
    }

    json!({
        "schema": "opencode.export.browser.v1",
        "engineConfigured": BrowserHost::engine_configured(),
        "expectedRevision": ENGINE_REVISION,
        "installedVersion": Value::Null,
        "status": engine_status_json(host.status()),
        "caps": {
            "known": host.engine_caps_known(),
            "downloads": host.engine_downloads(),
            "policy": host.engine_policy(),
            "preview": host.engine_preview(),
            "tabHibernation": host.engine_tab_hibernation(),
        },
        "liveSidecar": host.has_live_sidecar(),
        "socketOverride": host.has_socket_override(),
        "tabs": {
            "total": host.tabs().len(),
            "active": active,
            "hidden": hidden,
            "frozen": frozen,
            "hibernated": hibernated,
            "waking": waking,
        },
        "gpuFlags": {
            "disableDmabufEnv": safe_env_value("OPENCODE_BROWSER_DISABLE_DMABUF"),
        },
    })
}

fn installed_browser_version() -> Option<String> {
    #[cfg(any(feature = "browser", target_os = "macos", target_os = "linux", target_os = "windows"))]
    {
        browser_pane::installer::installed()
            .and_then(|i| i.version)
            .map(|v| v.to_string())
    }
    #[cfg(not(any(feature = "browser", target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        None
    }
}

fn engine_status_json(status: EngineStatus) -> Value {
    match status {
        EngineStatus::Unsupported => json!({ "state": "unsupported" }),
        EngineStatus::Unchecked => json!({ "state": "unchecked" }),
        EngineStatus::NotInstalled => json!({ "state": "not_installed" }),
        EngineStatus::Downloading { downloaded_bytes, total_bytes } => json!({
            "state": "downloading",
            "downloadedBytes": downloaded_bytes,
            "totalBytes": total_bytes,
        }),
        EngineStatus::Verifying => json!({ "state": "verifying" }),
        EngineStatus::Paused(reason) => json!({
            "state": "paused",
            "reason": match reason {
                PauseReason::Metered => "metered",
                PauseReason::OnBattery => "on_battery",
                PauseReason::BatterySaver => "battery_saver",
            },
        }),
        EngineStatus::Installed => json!({ "state": "installed" }),
        EngineStatus::Connecting => json!({ "state": "connecting" }),
        EngineStatus::Ready => json!({ "state": "ready" }),
        EngineStatus::Failed(failure) => json!({
            "state": "failed",
            "fault": fault_json(&failure.fault),
        }),
    }
}

fn fault_json(fault: &Fault) -> Value {
    match fault {
        Fault::NotPublished => json!({ "kind": "not_published" }),
        Fault::Incompatible { expected, served } => json!({
            "kind": "incompatible",
            "expectedRevision": expected,
            "servedVersion": served.to_string(),
        }),
        Fault::Unreachable { why, .. } => json!({
            "kind": "unreachable",
            "net": match why {
                Net::NotFound => "not_found",
                Net::Refused => "refused",
                Net::TimedOut => "timed_out",
                Net::Secure => "secure",
                Net::Proxy => "proxy",
                Net::Other => "other",
            },
        }),
        Fault::Blocked { status, .. } => json!({ "kind": "blocked", "httpStatus": status }),
        Fault::Server { status, .. } => json!({ "kind": "server", "httpStatus": status }),
        Fault::Unexpected { .. } => json!({ "kind": "unexpected" }),
        Fault::Interrupted { have, total } => {
            json!({ "kind": "interrupted", "haveBytes": have, "totalBytes": total })
        }
        Fault::Corrupt => json!({ "kind": "corrupt" }),
        Fault::Untrusted(d) => json!({
            "kind": "untrusted",
            "reason": match d {
                Distrust::Signer { .. } => "signer",
                Distrust::Unsigned { .. } => "unsigned",
                Distrust::Rule => "rule",
            },
        }),
        Fault::NoSpace { need, free } => {
            json!({ "kind": "no_space", "needBytes": need, "freeBytes": free })
        }
        Fault::DiskFull => json!({ "kind": "disk_full" }),
        Fault::NoMemory => json!({ "kind": "no_memory" }),
        Fault::Write(msg) => json!({ "kind": "write", "detail": msg }),
        Fault::Dirs(what) => json!({ "kind": "dirs", "what": what }),
        Fault::Busy => json!({ "kind": "busy" }),
        Fault::Launch(msg) => json!({ "kind": "launch", "detail": msg }),
        Fault::Prevented(msg) => json!({ "kind": "prevented", "detail": msg }),
        Fault::Damaged(code) => json!({ "kind": "damaged", "code": code }),
        Fault::Exited(code) => json!({ "kind": "exited", "code": code }),
        Fault::Stopped { ended, stderr } => json!({
            "kind": "stopped",
            "ended": ended.map(|e| e.to_string()),
            "stderr": stderr,
        }),
        Fault::OutOfMemory => json!({ "kind": "out_of_memory" }),
        Fault::Hung => json!({ "kind": "hung" }),
    }
}

fn build_crash_json(
    previous_in_memory: Option<Previous>,
    data_dir: Option<&Path>,
    logs_dir: Option<&Path>,
) -> Value {
    let from_disk = || -> Option<Previous> {
        let path = data_dir?.join("last-exit.bin");
        let bytes = std::fs::read(path).ok()?;
        let arr: [u8; RECORD_BYTES] = bytes.as_slice().try_into().ok()?;
        last_exit::decode_record(&arr, false).map(|(p, _)| p)
    };
    let (source, previous) = match previous_in_memory {
        Some(prev) => ("in_memory", Some(prev)),
        None => ("disk_fallback", from_disk()),
    };
    let last_fault_present = logs_dir.is_some_and(|d| d.join("last-fault.txt").is_file());
    let record = match previous {
        None => json!({ "status": "none" }),
        Some(Previous::Clean) => json!({ "status": "clean" }),
        Some(Previous::Interrupted { seq, .. }) => json!({
            "status": "interrupted",
            "seq": seq,
        }),
        Some(Previous::Ended {
            reason,
            flags,
            code,
            requested_bytes,
            avail_commit_bytes,
            seq,
            consecutive,
            opened_home,
            ..
        }) => {
            let reason_str = match reason {
                Reason::OutOfMemory => "out_of_memory",
                Reason::StackOverflow => "stack_overflow",
                Reason::Fatal => "fatal",
            };
            let flag_kind = match flags {
                FLAG_HEAP_ALLOC => "heap_alloc",
                FLAG_OS_EXCEPTION => "os_exception",
                FLAG_PANIC => "panic",
                _ => "unknown",
            };
            json!({
                "status": "ended",
                "reason": reason_str,
                "flagKind": flag_kind,
                "code": code,
                "requestedBytes": requested_bytes,
                "availCommitBytes": (avail_commit_bytes != u64::MAX).then_some(avail_commit_bytes),
                "seq": seq,
                "consecutive": consecutive,
                "openedHome": opened_home,
            })
        }
    };
    json!({
        "schema": "opencode.export.crash.v1",
        "source": source,
        "lastFaultLogPresent": last_fault_present,
        "previousExit": record,
    })
}