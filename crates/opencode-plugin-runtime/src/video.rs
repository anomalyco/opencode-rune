//! Managed video playback handles for plugins (`Video` service and `ui.video`).
//!
//! Each handle runs an explicit lifecycle state machine (`VideoPhase` -> `step_phase`), owns its
//! `rune::Player` (and any temporary authenticated download), and wakes the window when playback
//! state or metadata moves so `Video:State` and `Video.Changed` stay reactive with zero idle work.

use std::collections::HashMap;
use std::path::PathBuf;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Arc, Mutex};

use rune::{Player, PlayerState, Waker};

/// Maximum concurrent video handles one plugin may hold.
const MAX_PLUGIN_VIDEOS: usize = 32;

/// Resolved source handed to `Videos::open`.
pub enum VideoSource {
    Url(String),
    File(PathBuf),
    #[cfg(not(target_arch = "wasm32"))]
    AuthServer { server: opencode_kit::client::Server, path: String, ext: String },
    Invalid(String),
}

/// Caller's desired playback settings, applied immediately when active or once a download lands.
#[derive(Clone, Copy, Debug)]
pub struct VideoIntent {
    pub playing: bool,
    pub muted: bool,
    pub looping: bool,
    pub volume: f32,
    pub pending_seek: Option<f64>,
}

impl Default for VideoIntent {
    fn default() -> Self {
        Self { playing: false, muted: false, looping: false, volume: 1.0, pending_seek: None }
    }
}

impl VideoIntent {
    /// Legacy inline `ui.video({ src = ... })` defaults: playing, muted, looping.
    pub fn inline_defaults() -> Self {
        Self { playing: true, muted: true, looping: true, volume: 1.0, pending_seek: None }
    }
}

/// Public status mapped directly to contract `VideoStatus`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum VideoStatus {
    Loading,
    Ready,
    Playing,
    Ended,
    Failed(String),
}

impl VideoStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Loading => "loading",
            Self::Ready => "ready",
            Self::Playing => "playing",
            Self::Ended => "ended",
            Self::Failed(_) => "failed",
        }
    }

    pub fn error(&self) -> Option<&str> {
        match self {
            Self::Failed(err) => Some(err.as_str()),
            _ => None,
        }
    }

    fn from_player(state: PlayerState) -> Self {
        match state {
            PlayerState::Loading => Self::Loading,
            PlayerState::Ready => Self::Ready,
            PlayerState::Playing => Self::Playing,
            PlayerState::Ended => Self::Ended,
            PlayerState::Failed(err) => Self::Failed(err),
            _ => Self::Loading,
        }
    }
}

/// Explicit lifecycle state machine for one plugin video handle.
enum VideoPhase {
    #[cfg(not(target_arch = "wasm32"))]
    Downloading { attempt: u64 },
    Active {
        player: Player,
        status: VideoStatus,
        #[cfg(not(target_arch = "wasm32"))]
        _temp: Option<opencode_kit::client::TempMediaFile>,
    },
    Failed { error: String },
}

enum VideoEvent {
    #[cfg(not(target_arch = "wasm32"))]
    Downloaded {
        attempt: u64,
        result: Result<opencode_kit::client::TempMediaFile, String>,
        waker: Option<Waker>,
    },
    Polled(PlayerState),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VideoEffect {
    None,
    Changed,
    #[cfg(not(target_arch = "wasm32"))]
    ApplyIntentAndChanged,
}

fn step_phase(phase: VideoPhase, event: VideoEvent) -> (VideoPhase, VideoEffect) {
    match (phase, event) {
        #[cfg(not(target_arch = "wasm32"))]
        (VideoPhase::Downloading { attempt }, VideoEvent::Downloaded { attempt: a, result, waker }) if attempt == a => {
            match result {
                Ok(temp) => match temp.path_str() {
                    Some(path) => {
                        let player = Player::file(path);
                        if let Some(w) = waker {
                            player.set_waker(w);
                        }
                        let status = VideoStatus::from_player(player.state());
                        (
                            VideoPhase::Active { player, status, _temp: Some(temp) },
                            VideoEffect::ApplyIntentAndChanged,
                        )
                    }
                    None => (
                        VideoPhase::Failed { error: "invalid downloaded media path".into() },
                        VideoEffect::Changed,
                    ),
                },
                Err(error) => (VideoPhase::Failed { error }, VideoEffect::Changed),
            }
        }
        (
            VideoPhase::Active {
                player,
                status,
                #[cfg(not(target_arch = "wasm32"))]
                _temp,
            },
            VideoEvent::Polled(next_state),
        ) => {
            let next_status = VideoStatus::from_player(next_state);
            let eff = if next_status != status { VideoEffect::Changed } else { VideoEffect::None };
            (
                VideoPhase::Active {
                    player,
                    status: next_status,
                    #[cfg(not(target_arch = "wasm32"))]
                    _temp,
                },
                eff,
            )
        }
        (phase, _) => (phase, VideoEffect::None),
    }
}

/// Discrete presentation snapshot used for `Dep::VideoHandle` and `Video.Changed`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct VideoSnapshot {
    pub status: VideoStatus,
    pub playing: bool,
    pub muted: bool,
    pub looping: bool,
    pub volume_bits: u32,
    pub duration_bits: u64,
    pub size: (u32, u32),
    pub time_quarter: u64,
}

/// Read-only view returned to `Video:State`.
pub struct VideoInfo {
    pub status: VideoStatus,
    pub playing: bool,
    pub muted: bool,
    pub looping: bool,
    pub volume: f32,
    pub time: f64,
    pub duration: f64,
    pub width: u32,
    pub height: u32,
}

struct Entry {
    plugin: String,
    vm: Option<u64>,
    inline_key: Option<String>,
    intent: VideoIntent,
    phase: VideoPhase,
    last_snapshot: VideoSnapshot,
}

impl Entry {
    fn snapshot(&self) -> VideoSnapshot {
        match &self.phase {
            #[cfg(not(target_arch = "wasm32"))]
            VideoPhase::Downloading { .. } => VideoSnapshot {
                status: VideoStatus::Loading,
                playing: self.intent.playing,
                muted: self.intent.muted,
                looping: self.intent.looping,
                volume_bits: self.intent.volume.to_bits(),
                duration_bits: 0.0_f64.to_bits(),
                size: (0, 0),
                time_quarter: 0,
            },
            VideoPhase::Failed { error } => VideoSnapshot {
                status: VideoStatus::Failed(error.clone()),
                playing: false,
                muted: self.intent.muted,
                looping: self.intent.looping,
                volume_bits: self.intent.volume.to_bits(),
                duration_bits: 0.0_f64.to_bits(),
                size: (0, 0),
                time_quarter: 0,
            },
            VideoPhase::Active { player, status, .. } => {
                let time = player.time();
                let time_q = if time.is_finite() && time >= 0.0 { (time * 4.0) as u64 } else { 0 };
                let duration = player.duration().filter(|d| d.is_finite() && *d >= 0.0).unwrap_or(0.0);
                VideoSnapshot {
                    status: status.clone(),
                    playing: player.is_playing(),
                    muted: player.muted(),
                    looping: player.looping(),
                    volume_bits: player.volume().to_bits(),
                    duration_bits: duration.to_bits(),
                    size: player.natural_size().unwrap_or((0, 0)),
                    time_quarter: time_q,
                }
            }
        }
    }

    fn info(&self) -> VideoInfo {
        match &self.phase {
            #[cfg(not(target_arch = "wasm32"))]
            VideoPhase::Downloading { .. } => VideoInfo {
                status: VideoStatus::Loading,
                playing: self.intent.playing,
                muted: self.intent.muted,
                looping: self.intent.looping,
                volume: self.intent.volume,
                time: 0.0,
                duration: 0.0,
                width: 0,
                height: 0,
            },
            VideoPhase::Failed { error } => VideoInfo {
                status: VideoStatus::Failed(error.clone()),
                playing: false,
                muted: self.intent.muted,
                looping: self.intent.looping,
                volume: self.intent.volume,
                time: 0.0,
                duration: 0.0,
                width: 0,
                height: 0,
            },
            VideoPhase::Active { player, status, .. } => {
                let (width, height) = player.natural_size().unwrap_or((0, 0));
                let time = player.time();
                let duration = player.duration().filter(|d| d.is_finite() && *d >= 0.0).unwrap_or(0.0);
                VideoInfo {
                    status: status.clone(),
                    playing: player.is_playing(),
                    muted: player.muted(),
                    looping: player.looping(),
                    volume: player.volume(),
                    time: if time.is_finite() && time >= 0.0 { time } else { 0.0 },
                    duration,
                    width,
                    height,
                }
            }
        }
    }

    fn apply_intent(&mut self) {
        let VideoPhase::Active { player, .. } = &self.phase else { return };
        player.set_muted(self.intent.muted);
        player.set_looping(self.intent.looping);
        player.set_volume(self.intent.volume.clamp(0.0, 1.0));
        if let Some(secs) = self.intent.pending_seek.take() {
            player.seek(secs.max(0.0));
        }
        if self.intent.playing {
            player.play();
        } else {
            player.preload();
            player.pause();
        }
    }

    fn player(&self) -> Option<&Player> {
        match &self.phase {
            VideoPhase::Active { player, .. } => Some(player),
            _ => None,
        }
    }

    fn failed(&self) -> bool {
        match &self.phase {
            VideoPhase::Failed { .. } => true,
            VideoPhase::Active { player, .. } => matches!(player.state(), PlayerState::Failed(_)),
            #[cfg(not(target_arch = "wasm32"))]
            VideoPhase::Downloading { .. } => false,
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
type DownloadDone = (u32, u64, Result<opencode_kit::client::TempMediaFile, String>);

/// Window-scoped store for all plugin video handles.
#[derive(Default)]
pub struct Videos {
    waker: Option<Waker>,
    next: u32,
    #[cfg(not(target_arch = "wasm32"))]
    next_attempt: u64,
    map: HashMap<u32, Entry>,
    by_src: HashMap<(String, String), u32>,
    changed: Vec<(String, u32)>,
    #[cfg(not(target_arch = "wasm32"))]
    downloads: Arc<Mutex<Vec<DownloadDone>>>,
}

impl Videos {
    pub fn start(&mut self, waker: Waker) {
        self.waker = Some(waker);
    }

    fn wake(&self) {
        if let Some(w) = &self.waker {
            w();
        }
    }

    fn plugin_count(&self, plugin: &str) -> usize {
        self.map.values().filter(|e| e.plugin == plugin).count()
    }

    /// Opens a new managed video handle for `plugin`. Returns 0 if per-plugin cap is exceeded.
    pub fn open(&mut self, plugin: &str, vm: Option<u64>, source: VideoSource, intent: VideoIntent) -> u32 {
        self.open_inner(plugin, vm, None, source, intent)
    }

    /// Reuses or opens an inline `ui.video({ src = ... })` handle keyed by `(plugin, src_key)`.
    pub fn open_inline(
        &mut self,
        plugin: &str,
        vm: Option<u64>,
        src_key: &str,
        make_source: impl FnOnce() -> VideoSource,
        intent: VideoIntent,
    ) -> u32 {
        if let Some(&id) = self.by_src.get(&(plugin.to_owned(), src_key.to_owned()))
            && self.map.contains_key(&id)
        {
            return id;
        }
        let id = self.open_inner(plugin, vm, Some(src_key.to_owned()), make_source(), intent);
        if id != 0 {
            self.by_src.insert((plugin.to_owned(), src_key.to_owned()), id);
        }
        id
    }

    fn open_inner(
        &mut self,
        plugin: &str,
        vm: Option<u64>,
        inline_key: Option<String>,
        source: VideoSource,
        mut intent: VideoIntent,
    ) -> u32 {
        if self.plugin_count(plugin) >= MAX_PLUGIN_VIDEOS {
            return 0;
        }
        intent.volume = intent.volume.clamp(0.0, 1.0);
        self.next = self.next.wrapping_add(1).max(1);
        let id = self.next;

        let phase = match source {
            VideoSource::Url(url) => {
                let player = Player::url(url);
                if let Some(w) = self.waker.clone() {
                    player.set_waker(w);
                }
                let status = VideoStatus::from_player(player.state());
                VideoPhase::Active {
                    player,
                    status,
                    #[cfg(not(target_arch = "wasm32"))]
                    _temp: None,
                }
            }
            VideoSource::File(path) => {
                let player = Player::file(path);
                if let Some(w) = self.waker.clone() {
                    player.set_waker(w);
                }
                let status = VideoStatus::from_player(player.state());
                VideoPhase::Active {
                    player,
                    status,
                    #[cfg(not(target_arch = "wasm32"))]
                    _temp: None,
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            VideoSource::AuthServer { server, path, ext } => {
                self.next_attempt += 1;
                let attempt = self.next_attempt;
                let downloads = self.downloads.clone();
                let waker = self.waker.clone();
                let spawned = rune::task::spawn("plugin-video-download", move || {
                    let result = server.download_media_temp(&path, &ext);
                    downloads.lock().unwrap_or_else(|e| e.into_inner()).push((id, attempt, result));
                    if let Some(w) = waker {
                        w();
                    }
                });
                if spawned.is_ok() {
                    VideoPhase::Downloading { attempt }
                } else {
                    VideoPhase::Failed { error: "failed to spawn video download worker".into() }
                }
            }
            VideoSource::Invalid(error) => VideoPhase::Failed { error },
        };

        let mut entry = Entry {
            plugin: plugin.to_owned(),
            vm,
            inline_key,
            intent,
            phase,
            last_snapshot: VideoSnapshot {
                status: VideoStatus::Loading,
                playing: false,
                muted: false,
                looping: false,
                volume_bits: 0,
                duration_bits: 0,
                size: (0, 0),
                time_quarter: 0,
            },
        };
        entry.apply_intent();
        entry.last_snapshot = entry.snapshot();
        self.map.insert(id, entry);
        id
    }

    pub fn play(&mut self, plugin: &str, id: u32) {
        let Some(entry) = self.map.get_mut(&id).filter(|e| e.plugin == plugin) else { return };
        entry.intent.playing = true;
        if let Some(p) = entry.player() {
            p.play();
        }
        self.record_if_changed(id);
        self.wake();
    }

    pub fn pause(&mut self, plugin: &str, id: u32) {
        let Some(entry) = self.map.get_mut(&id).filter(|e| e.plugin == plugin) else { return };
        entry.intent.playing = false;
        if let Some(p) = entry.player() {
            p.pause();
        }
        self.record_if_changed(id);
        self.wake();
    }

    pub fn seek(&mut self, plugin: &str, id: u32, seconds: f64) {
        if !seconds.is_finite() {
            return;
        }
        let secs = seconds.max(0.0);
        let Some(entry) = self.map.get_mut(&id).filter(|e| e.plugin == plugin) else { return };
        if let Some(p) = entry.player() {
            p.seek(secs);
        } else {
            entry.intent.pending_seek = Some(secs);
        }
        self.record_if_changed(id);
        self.wake();
    }

    pub fn seek_fast(&mut self, plugin: &str, id: u32, seconds: f64) {
        if !seconds.is_finite() {
            return;
        }
        let secs = seconds.max(0.0);
        let Some(entry) = self.map.get_mut(&id).filter(|e| e.plugin == plugin) else { return };
        if let Some(p) = entry.player() {
            p.seek_fast(secs);
        } else {
            entry.intent.pending_seek = Some(secs);
        }
        self.wake();
    }

    pub fn set_muted(&mut self, plugin: &str, id: u32, muted: bool) {
        let Some(entry) = self.map.get_mut(&id).filter(|e| e.plugin == plugin) else { return };
        entry.intent.muted = muted;
        if let Some(p) = entry.player() {
            p.set_muted(muted);
        }
        self.record_if_changed(id);
        self.wake();
    }

    pub fn set_volume(&mut self, plugin: &str, id: u32, volume: f32) {
        if !volume.is_finite() {
            return;
        }
        let vol = volume.clamp(0.0, 1.0);
        let Some(entry) = self.map.get_mut(&id).filter(|e| e.plugin == plugin) else { return };
        entry.intent.volume = vol;
        if let Some(p) = entry.player() {
            p.set_volume(vol);
        }
        self.record_if_changed(id);
        self.wake();
    }

    pub fn set_loop(&mut self, plugin: &str, id: u32, looping: bool) {
        let Some(entry) = self.map.get_mut(&id).filter(|e| e.plugin == plugin) else { return };
        entry.intent.looping = looping;
        if let Some(p) = entry.player() {
            p.set_looping(looping);
        }
        self.record_if_changed(id);
        self.wake();
    }

    /// Synchronizes optional declarative props from `ui.video` onto a handle without restarting
    /// playback unnecessarily.
    pub fn sync_props(
        &mut self,
        plugin: &str,
        id: u32,
        playing: Option<bool>,
        muted: Option<bool>,
        looping: Option<bool>,
        volume: Option<f32>,
    ) {
        let Some(entry) = self.map.get_mut(&id).filter(|e| e.plugin == plugin) else { return };
        if let Some(m) = muted
            && entry.intent.muted != m
        {
            entry.intent.muted = m;
            if let Some(p) = entry.player() {
                p.set_muted(m);
            }
        }
        if let Some(l) = looping
            && entry.intent.looping != l
        {
            entry.intent.looping = l;
            if let Some(p) = entry.player() {
                p.set_looping(l);
            }
        }
        if let Some(v) = volume.filter(|v| v.is_finite()) {
            let v = v.clamp(0.0, 1.0);
            if (entry.intent.volume - v).abs() > 1e-4 {
                entry.intent.volume = v;
                if let Some(p) = entry.player() {
                    p.set_volume(v);
                }
            }
        }
        if let Some(play) = playing
            && entry.intent.playing != play
        {
            entry.intent.playing = play;
            if let Some(p) = entry.player() {
                if play { p.play() } else { p.pause() }
            }
        }
    }

    pub fn player(&self, plugin: &str, id: u32) -> Option<Player> {
        self.map.get(&id).filter(|e| e.plugin == plugin).and_then(Entry::player).cloned()
    }

    pub fn info(&self, plugin: &str, id: u32) -> Option<VideoInfo> {
        self.map.get(&id).filter(|e| e.plugin == plugin).map(Entry::info)
    }

    pub fn snapshot(&self, plugin: &str, id: u32) -> Option<VideoSnapshot> {
        self.map.get(&id).filter(|e| e.plugin == plugin).map(Entry::snapshot)
    }

    pub fn is_failed(&self, plugin: &str, id: u32) -> bool {
        self.map.get(&id).is_some_and(|e| e.plugin == plugin && e.failed())
    }

    pub fn inline_failed(&self, plugin: &str, src_key: &str) -> bool {
        self.by_src
            .get(&(plugin.to_owned(), src_key.to_owned()))
            .is_some_and(|&id| self.is_failed(plugin, id))
    }

    pub fn release(&mut self, plugin: &str, id: u32) {
        if self.map.get(&id).is_some_and(|e| e.plugin == plugin)
            && let Some(removed) = self.map.remove(&id)
        {
            if let Some(p) = removed.player() {
                p.pause();
            }
            if let Some(key) = removed.inline_key {
                self.by_src.remove(&(removed.plugin, key));
            }
        }
    }

    /// Releases handles created by older VMs of `plugin` (hot reload cleanup).
    pub fn reap_vm(&mut self, plugin: &str, keep_vm: Option<u64>) {
        let gone: Vec<u32> = self
            .map
            .iter()
            .filter(|(_, e)| e.plugin == plugin && e.vm != keep_vm)
            .map(|(&id, _)| id)
            .collect();
        for id in gone {
            self.release(plugin, id);
        }
    }

    /// Stops and forgets every video handle owned by `plugin` (plugin stopped/disabled).
    pub fn forget(&mut self, plugin: &str) {
        let gone: Vec<u32> = self.map.iter().filter(|(_, e)| e.plugin == plugin).map(|(&id, _)| id).collect();
        for id in gone {
            self.release(plugin, id);
        }
        self.changed.retain(|(p, _)| p != plugin);
    }

    fn record_if_changed(&mut self, id: u32) -> bool {
        let Some(entry) = self.map.get_mut(&id) else { return false };
        let next = entry.snapshot();
        if next != entry.last_snapshot {
            entry.last_snapshot = next;
            self.changed.push((entry.plugin.clone(), id));
            true
        } else {
            false
        }
    }

    /// Steps completed downloads and polls active players for state/metadata changes.
    /// Returns true when any handle changed so dependent plugin surfaces redraw.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        #[cfg(not(target_arch = "wasm32"))]
        {
            let landed = std::mem::take(&mut *self.downloads.lock().unwrap_or_else(|e| e.into_inner()));
            for (id, attempt, result) in landed {
                let waker = self.waker.clone();
                if let Some(entry) = self.map.get_mut(&id) {
                    let prev = std::mem::replace(&mut entry.phase, VideoPhase::Failed { error: String::new() });
                    let (next, effect) = step_phase(prev, VideoEvent::Downloaded { attempt, result, waker });
                    entry.phase = next;
                    if effect == VideoEffect::ApplyIntentAndChanged {
                        entry.apply_intent();
                    }
                    if effect != VideoEffect::None {
                        changed |= self.record_if_changed(id);
                    }
                }
            }
        }
        let ids: Vec<u32> = self.map.keys().copied().collect();
        for id in ids {
            let polled = self.map.get(&id).and_then(|e| e.player().map(Player::state));
            if let Some(state) = polled
                && let Some(entry) = self.map.get_mut(&id)
            {
                let prev = std::mem::replace(&mut entry.phase, VideoPhase::Failed { error: String::new() });
                let (next, _) = step_phase(prev, VideoEvent::Polled(state));
                entry.phase = next;
            }
            changed |= self.record_if_changed(id);
        }
        changed
    }

    /// Drains `(plugin, handle_id)` pairs whose state changed since the last drain.
    pub fn take_changed(&mut self) -> Vec<(String, u32)> {
        std::mem::take(&mut self.changed)
    }
}
