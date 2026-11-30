//! Plugin audio playback and cross-platform OS text-to-speech synthesis (`Audio` service).
//!
//! Both TTS speech (`SpeechState`) and clip playback (`PlaybackState`) run as explicit state
//! machines with pure transitions (`step_speech`, `step_playback`), supervised cancellation on
//! `StopSpeaking` / `Stop` / plugin reload / dispose, and zero unsafe code.

use std::path::PathBuf;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Arc, Mutex};

use rune::Waker;
use rune_luau::{Completer, Data};

/// Maximum TTS text length accepted from a plugin (32 KiB).
const MAX_SPEAK_BYTES: usize = 32 * 1024;

/// Resolved source for `Audio:PlayFileAsync`.
pub enum AudioSource {
    Url(String),
    File(PathBuf),
    #[cfg(not(target_arch = "wasm32"))]
    AuthServer { server: opencode_kit::client::Server, path: String, ext: String },
    Invalid(String),
}

/// Shared cancellation handle for a supervised native subprocess (TTS or Linux audio player).
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Default)]
pub struct ProcCancel {
    cancelled: Arc<AtomicBool>,
    child: Arc<Mutex<Option<std::process::Child>>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl ProcCancel {
    fn new() -> Self {
        Self::default()
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    fn attach(&self, child: std::process::Child) -> bool {
        let mut guard = self.child.lock().unwrap_or_else(|e| e.into_inner());
        if self.cancelled.load(Ordering::Acquire) {
            let mut child = child;
            let _ = child.kill();
            let _ = child.wait();
            return false;
        }
        *guard = Some(child);
        true
    }

    fn wait(&self) -> bool {
        let child = self.child.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(mut child) = child else { return false };
        match child.wait() {
            Ok(status) => status.success() && !self.is_cancelled(),
            Err(_) => false,
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(mut child) = self.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Explicit state machine for TTS speech synthesis.
#[derive(Default)]
enum SpeechState {
    #[default]
    Idle,
    #[cfg(not(target_arch = "wasm32"))]
    Speaking {
        id: u64,
        plugin: String,
        vm: Option<u64>,
        cancel: ProcCancel,
    },
}

enum SpeechEvent {
    #[cfg(not(target_arch = "wasm32"))]
    Start { id: u64, plugin: String, vm: Option<u64>, cancel: ProcCancel },
    Stop,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    StopPlugin { plugin: String, keep_vm: Option<u64> },
    #[cfg(not(target_arch = "wasm32"))]
    Finished { id: u64 },
}

enum SpeechEffect {
    None,
    #[cfg(not(target_arch = "wasm32"))]
    Cancel(ProcCancel),
}

fn step_speech(state: &mut SpeechState, event: SpeechEvent) -> SpeechEffect {
    match (std::mem::take(state), event) {
        #[cfg(not(target_arch = "wasm32"))]
        (SpeechState::Speaking { cancel: prev, .. }, SpeechEvent::Start { id, plugin, vm, cancel }) => {
            *state = SpeechState::Speaking { id, plugin, vm, cancel };
            SpeechEffect::Cancel(prev)
        }
        #[cfg(not(target_arch = "wasm32"))]
        (SpeechState::Idle, SpeechEvent::Start { id, plugin, vm, cancel }) => {
            *state = SpeechState::Speaking { id, plugin, vm, cancel };
            SpeechEffect::None
        }
        #[cfg(not(target_arch = "wasm32"))]
        (SpeechState::Speaking { cancel, .. }, SpeechEvent::Stop) => {
            *state = SpeechState::Idle;
            SpeechEffect::Cancel(cancel)
        }
        #[cfg(not(target_arch = "wasm32"))]
        (SpeechState::Speaking { id, plugin, vm, cancel }, SpeechEvent::StopPlugin { plugin: target, keep_vm }) => {
            if plugin == target && vm != keep_vm {
                *state = SpeechState::Idle;
                SpeechEffect::Cancel(cancel)
            } else {
                *state = SpeechState::Speaking { id, plugin, vm, cancel };
                SpeechEffect::None
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        (SpeechState::Speaking { id, plugin, vm, cancel }, SpeechEvent::Finished { id: done_id }) => {
            if id == done_id {
                *state = SpeechState::Idle;
            } else {
                *state = SpeechState::Speaking { id, plugin, vm, cancel };
            }
            SpeechEffect::None
        }
        (prev, _) => {
            *state = prev;
            SpeechEffect::None
        }
    }
}

/// Active audio clip backend.
#[cfg(any(target_os = "macos", target_os = "windows"))]
enum ActiveClip {
    Downloading {
        volume: f32,
        done: Option<Completer>,
    },
    Player {
        player: rune::Player,
        done: Option<Completer>,
        _temp: Option<opencode_kit::client::TempMediaFile>,
    },
}

#[cfg(all(not(target_arch = "wasm32"), not(any(target_os = "macos", target_os = "windows"))))]
enum ActiveClip {
    Subprocess { cancel: ProcCancel },
}

/// Explicit state machine for audio clip playback.
#[derive(Default)]
enum PlaybackState {
    #[default]
    Idle,
    #[cfg(not(target_arch = "wasm32"))]
    Playing {
        id: u64,
        plugin: String,
        vm: Option<u64>,
        clip: ActiveClip,
    },
}

enum PlaybackEvent {
    #[cfg(not(target_arch = "wasm32"))]
    Start { id: u64, plugin: String, vm: Option<u64>, clip: ActiveClip },
    Stop,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    StopPlugin { plugin: String, keep_vm: Option<u64> },
    #[cfg(not(target_arch = "wasm32"))]
    Finished { id: u64 },
}

enum PlaybackEffect {
    None,
    #[cfg(not(target_arch = "wasm32"))]
    CancelClip(ActiveClip),
}

fn step_playback(state: &mut PlaybackState, event: PlaybackEvent) -> PlaybackEffect {
    match (std::mem::take(state), event) {
        #[cfg(not(target_arch = "wasm32"))]
        (PlaybackState::Playing { clip: prev, .. }, PlaybackEvent::Start { id, plugin, vm, clip }) => {
            *state = PlaybackState::Playing { id, plugin, vm, clip };
            PlaybackEffect::CancelClip(prev)
        }
        #[cfg(not(target_arch = "wasm32"))]
        (PlaybackState::Idle, PlaybackEvent::Start { id, plugin, vm, clip }) => {
            *state = PlaybackState::Playing { id, plugin, vm, clip };
            PlaybackEffect::None
        }
        #[cfg(not(target_arch = "wasm32"))]
        (PlaybackState::Playing { clip, .. }, PlaybackEvent::Stop) => {
            *state = PlaybackState::Idle;
            PlaybackEffect::CancelClip(clip)
        }
        #[cfg(not(target_arch = "wasm32"))]
        (PlaybackState::Playing { id, plugin, vm, clip }, PlaybackEvent::StopPlugin { plugin: target, keep_vm }) => {
            if plugin == target && vm != keep_vm {
                *state = PlaybackState::Idle;
                PlaybackEffect::CancelClip(clip)
            } else {
                *state = PlaybackState::Playing { id, plugin, vm, clip };
                PlaybackEffect::None
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        (PlaybackState::Playing { id, plugin, vm, clip }, PlaybackEvent::Finished { id: done_id }) => {
            if id == done_id {
                *state = PlaybackState::Idle;
            } else {
                *state = PlaybackState::Playing { id, plugin, vm, clip };
            }
            PlaybackEffect::None
        }
        (prev, _) => {
            *state = prev;
            PlaybackEffect::None
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn cancel_clip(clip: ActiveClip) {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    match clip {
        ActiveClip::Downloading { done, .. } => {
            if let Some(done) = done {
                done.complete(Data::Bool(false));
            }
        }
        ActiveClip::Player { player, done, .. } => {
            player.pause();
            if let Some(done) = done {
                done.complete(Data::Bool(false));
            }
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    match clip {
        ActiveClip::Subprocess { cancel } => cancel.cancel(),
    }
}

/// Window-scoped audio clip and TTS controller shared by plugins.
#[derive(Default)]
pub struct Audio {
    waker: Option<Waker>,
    #[cfg(not(target_arch = "wasm32"))]
    next_id: u64,
    speech: SpeechState,
    playback: PlaybackState,
    #[cfg(not(target_arch = "wasm32"))]
    done_speech: Arc<Mutex<Vec<u64>>>,
    #[cfg(not(target_arch = "wasm32"))]
    done_playback: Arc<Mutex<Vec<u64>>>,
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    downloads: Arc<Mutex<Vec<(u64, Result<opencode_kit::client::TempMediaFile, String>)>>>,
}

impl Audio {
    pub fn start(&mut self, waker: Waker) {
        self.waker = Some(waker);
    }

    /// Speaks `text` via the platform's speech synthesizer, resolving `done` with `true` when
    /// finished or `false` when cancelled / unsupported.
    pub fn speak(
        &mut self,
        plugin: &str,
        vm: Option<u64>,
        text: String,
        voice: Option<String>,
        rate: Option<f64>,
        done: Completer,
    ) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            done.complete(Data::Bool(true));
            return;
        }
        if trimmed.len() > MAX_SPEAK_BYTES {
            done.complete(Data::Bool(false));
            return;
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (plugin, vm, voice, rate);
            done.complete(Data::Bool(false));
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.next_id += 1;
            let id = self.next_id;
            let cancel = ProcCancel::new();
            let eff = step_speech(
                &mut self.speech,
                SpeechEvent::Start { id, plugin: plugin.to_owned(), vm, cancel: cancel.clone() },
            );
            if let SpeechEffect::Cancel(prev) = eff {
                prev.cancel();
            }
            let finished = self.done_speech.clone();
            let waker = self.waker.clone();
            let text = trimmed.to_owned();
            let done_slot = Arc::new(Mutex::new(Some(done)));
            let worker_done = done_slot.clone();
            if rune::task::spawn("plugin-audio-tts", move || {
                let ok = run_os_tts(&text, voice.as_deref(), rate, &cancel);
                if let Some(c) = worker_done.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    c.complete(Data::Bool(ok));
                }
                finished.lock().unwrap_or_else(|e| e.into_inner()).push(id);
                if let Some(w) = waker {
                    w();
                }
            })
            .is_err()
            {
                let _ = step_speech(&mut self.speech, SpeechEvent::Finished { id });
                if let Some(c) = done_slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    c.complete(Data::Bool(false));
                }
            }
        }
    }

    pub fn stop_speaking(&mut self) {
        let eff = step_speech(&mut self.speech, SpeechEvent::Stop);
        match eff {
            #[cfg(not(target_arch = "wasm32"))]
            SpeechEffect::Cancel(cancel) => cancel.cancel(),
            SpeechEffect::None => {}
        }
    }

    /// Plays an audio clip from `source`, resolving `done` with `true` when playback finishes.
    pub fn play_file(&mut self, plugin: &str, vm: Option<u64>, source: AudioSource, volume: f32, done: Completer) {
        let volume = if volume.is_finite() { volume.clamp(0.0, 1.0) } else { 1.0 };
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (plugin, vm, source, volume);
            done.complete(Data::Bool(false));
        }
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            self.next_id += 1;
            let id = self.next_id;
            let clip = match source {
                AudioSource::Url(url) => {
                    let player = rune::Player::audio(rune::MediaSource::Url(url));
                    self.start_player(&player, volume);
                    ActiveClip::Player { player, done: Some(done), _temp: None }
                }
                AudioSource::File(path) => {
                    let player = rune::Player::audio(rune::MediaSource::File(path));
                    self.start_player(&player, volume);
                    ActiveClip::Player { player, done: Some(done), _temp: None }
                }
                AudioSource::AuthServer { server, path, ext } => {
                    let downloads = self.downloads.clone();
                    let waker = self.waker.clone();
                    if rune::task::spawn("plugin-audio-download", move || {
                        let res = server.download_media_temp(&path, &ext);
                        downloads.lock().unwrap_or_else(|e| e.into_inner()).push((id, res));
                        if let Some(w) = waker {
                            w();
                        }
                    })
                    .is_err()
                    {
                        done.complete(Data::Bool(false));
                        return;
                    }
                    ActiveClip::Downloading { volume, done: Some(done) }
                }
                AudioSource::Invalid(_) => {
                    done.complete(Data::Bool(false));
                    return;
                }
            };
            let eff = step_playback(
                &mut self.playback,
                PlaybackEvent::Start { id, plugin: plugin.to_owned(), vm, clip },
            );
            if let PlaybackEffect::CancelClip(prev) = eff {
                cancel_clip(prev);
            }
        }
        #[cfg(all(not(target_arch = "wasm32"), not(any(target_os = "macos", target_os = "windows"))))]
        {
            self.next_id += 1;
            let id = self.next_id;
            let cancel = ProcCancel::new();
            let eff = step_playback(
                &mut self.playback,
                PlaybackEvent::Start {
                    id,
                    plugin: plugin.to_owned(),
                    vm,
                    clip: ActiveClip::Subprocess { cancel: cancel.clone() },
                },
            );
            if let PlaybackEffect::CancelClip(prev) = eff {
                cancel_clip(prev);
            }
            let finished = self.done_playback.clone();
            let waker = self.waker.clone();
            let done_slot = Arc::new(Mutex::new(Some(done)));
            let worker_done = done_slot.clone();
            if rune::task::spawn("plugin-audio-play", move || {
                let ok = run_linux_audio(source, volume, &cancel);
                if let Some(c) = worker_done.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    c.complete(Data::Bool(ok));
                }
                finished.lock().unwrap_or_else(|e| e.into_inner()).push(id);
                if let Some(w) = waker {
                    w();
                }
            })
            .is_err()
            {
                let _ = step_playback(&mut self.playback, PlaybackEvent::Finished { id });
                if let Some(c) = done_slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    c.complete(Data::Bool(false));
                }
            }
        }
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn start_player(&self, player: &rune::Player, volume: f32) {
        if let Some(w) = self.waker.clone() {
            player.set_waker(w);
        }
        player.set_muted(false);
        player.set_looping(false);
        player.set_volume(volume);
        player.play();
    }

    pub fn stop(&mut self) {
        match step_playback(&mut self.playback, PlaybackEvent::Stop) {
            #[cfg(not(target_arch = "wasm32"))]
            PlaybackEffect::CancelClip(clip) => cancel_clip(clip),
            PlaybackEffect::None => {}
        }
    }

    pub fn reap_vm(&mut self, plugin: &str, keep_vm: Option<u64>) {
        match step_speech(&mut self.speech, SpeechEvent::StopPlugin { plugin: plugin.to_owned(), keep_vm }) {
            #[cfg(not(target_arch = "wasm32"))]
            SpeechEffect::Cancel(cancel) => cancel.cancel(),
            SpeechEffect::None => {}
        }
        match step_playback(&mut self.playback, PlaybackEvent::StopPlugin { plugin: plugin.to_owned(), keep_vm }) {
            #[cfg(not(target_arch = "wasm32"))]
            PlaybackEffect::CancelClip(clip) => cancel_clip(clip),
            PlaybackEffect::None => {}
        }
    }

    pub fn forget(&mut self, plugin: &str) {
        self.reap_vm(plugin, None);
    }

    /// Polls active audio playback and drains finished worker markers.
    pub fn poll(&mut self) -> bool {
        #[cfg_attr(target_arch = "wasm32", allow(unused_mut))]
        let mut changed = false;
        #[cfg(not(target_arch = "wasm32"))]
        {
            for id in std::mem::take(&mut *self.done_speech.lock().unwrap_or_else(|e| e.into_inner())) {
                let _ = step_speech(&mut self.speech, SpeechEvent::Finished { id });
                changed = true;
            }
            for id in std::mem::take(&mut *self.done_playback.lock().unwrap_or_else(|e| e.into_inner())) {
                let _ = step_playback(&mut self.playback, PlaybackEvent::Finished { id });
                changed = true;
            }
        }
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            let landed = std::mem::take(&mut *self.downloads.lock().unwrap_or_else(|e| e.into_inner()));
            for (done_id, result) in landed {
                let waker = self.waker.clone();
                if let PlaybackState::Playing { id, clip, .. } = &mut self.playback
                    && *id == done_id
                    && let ActiveClip::Downloading { volume, done } = clip
                {
                    let vol = *volume;
                    let completer = done.take();
                    match result.ok().and_then(|t| t.path_str().map(str::to_owned).map(|p| (t, p))) {
                        Some((temp, path)) => {
                            let player = rune::Player::audio(rune::MediaSource::File(PathBuf::from(path)));
                            if let Some(w) = waker {
                                player.set_waker(w);
                            }
                            player.set_muted(false);
                            player.set_looping(false);
                            player.set_volume(vol);
                            player.play();
                            *clip = ActiveClip::Player { player, done: completer, _temp: Some(temp) };
                            changed = true;
                        }
                        None => {
                            if let Some(c) = completer {
                                c.complete(Data::Bool(false));
                            }
                            self.playback = PlaybackState::Idle;
                            changed = true;
                        }
                    }
                }
            }
            let settled = if let PlaybackState::Playing { id, clip: ActiveClip::Player { player, .. }, .. } = &self.playback {
                match player.state() {
                    rune::PlayerState::Ended => Some((*id, true)),
                    rune::PlayerState::Failed(_) => Some((*id, false)),
                    _ => None,
                }
            } else {
                None
            };
            if let Some((done_id, ok)) = settled {
                if let PlaybackState::Playing { clip: ActiveClip::Player { done, .. }, .. } = &mut self.playback
                    && let Some(c) = done.take()
                {
                    c.complete(Data::Bool(ok));
                }
                let _ = step_playback(&mut self.playback, PlaybackEvent::Finished { id: done_id });
                changed = true;
            }
        }
        changed
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn spawn_with_stdin(mut cmd: std::process::Command, input: &str, cancel: &ProcCancel) -> bool {
    use std::io::Write as _;
    use std::process::Stdio;
    cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let Ok(mut child) = cmd.spawn() else { return false };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
    }
    if !cancel.attach(child) {
        return false;
    }
    cancel.wait()
}

#[cfg(target_os = "macos")]
fn run_os_tts(text: &str, voice: Option<&str>, rate: Option<f64>, cancel: &ProcCancel) -> bool {
    let mut cmd = std::process::Command::new("say");
    if let Some(v) = voice.filter(|v| !v.trim().is_empty()) {
        cmd.arg("-v").arg(v.trim());
    }
    if let Some(r) = rate.filter(|r| r.is_finite() && *r > 0.0) {
        let wpm = (r * 180.0).clamp(80.0, 450.0).round() as u32;
        cmd.arg("-r").arg(wpm.to_string());
    }
    cmd.arg("-f").arg("-");
    spawn_with_stdin(cmd, text, cancel)
}

#[cfg(target_os = "windows")]
fn run_os_tts(text: &str, voice: Option<&str>, rate: Option<f64>, cancel: &ProcCancel) -> bool {
    let mut cmd = std::process::Command::new("powershell.exe");
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-WindowStyle",
        "Hidden",
        "-Command",
        "Add-Type -AssemblyName System.Speech;          $s = New-Object System.Speech.Synthesis.SpeechSynthesizer;          if ($env:OPENCODE_TTS_VOICE) { try { $s.SelectVoice($env:OPENCODE_TTS_VOICE) } catch {} };          if ($env:OPENCODE_TTS_RATE) { $s.Rate = [int]$env:OPENCODE_TTS_RATE };          $t = [Console]::In.ReadToEnd();          if ($t) { $s.Speak($t) }",
    ]);
    if let Some(v) = voice.filter(|v| !v.trim().is_empty()) {
        cmd.env("OPENCODE_TTS_VOICE", v.trim());
    } else {
        cmd.env_remove("OPENCODE_TTS_VOICE");
    }
    if let Some(r) = rate.filter(|r| r.is_finite() && *r > 0.0) {
        let win_rate = ((r - 1.0) * 10.0).clamp(-10.0, 10.0).round() as i32;
        cmd.env("OPENCODE_TTS_RATE", win_rate.to_string());
    } else {
        cmd.env_remove("OPENCODE_TTS_RATE");
    }
    spawn_with_stdin(cmd, text, cancel)
}

#[cfg(all(not(target_arch = "wasm32"), not(any(target_os = "macos", target_os = "windows"))))]
fn run_os_tts(text: &str, voice: Option<&str>, rate: Option<f64>, cancel: &ProcCancel) -> bool {
    let mut spd = std::process::Command::new("spd-say");
    spd.arg("-w").arg("-e");
    if let Some(v) = voice.filter(|v| !v.trim().is_empty()) {
        spd.arg("-y").arg(v.trim());
    }
    if let Some(r) = rate.filter(|r| r.is_finite() && *r > 0.0) {
        let pct = ((r - 1.0) * 100.0).clamp(-100.0, 100.0).round() as i32;
        spd.arg("-r").arg(pct.to_string());
    }
    if spawn_with_stdin(spd, text, cancel) {
        return true;
    }
    if cancel.is_cancelled() {
        return false;
    }
    for bin in ["espeak-ng", "espeak"] {
        let mut cmd = std::process::Command::new(bin);
        if let Some(v) = voice.filter(|v| !v.trim().is_empty()) {
            cmd.arg("-v").arg(v.trim());
        }
        if let Some(r) = rate.filter(|r| r.is_finite() && *r > 0.0) {
            let wpm = (r * 175.0).clamp(80.0, 450.0).round() as u32;
            cmd.arg("-s").arg(wpm.to_string());
        }
        cmd.arg("--stdin");
        if spawn_with_stdin(cmd, text, cancel) {
            return true;
        }
        if cancel.is_cancelled() {
            return false;
        }
    }
    false
}

#[cfg(all(not(target_arch = "wasm32"), not(any(target_os = "macos", target_os = "windows"))))]
fn run_linux_audio(source: AudioSource, volume: f32, cancel: &ProcCancel) -> bool {
    use std::process::Stdio;
    let _temp;
    let target: String = match source {
        AudioSource::Url(u) => {
            _temp = None;
            u
        }
        AudioSource::File(p) => {
            _temp = None;
            p.to_string_lossy().into_owned()
        }
        AudioSource::AuthServer { server, path, ext } => match server.download_media_temp(&path, &ext) {
            Ok(t) => {
                let Some(s) = t.path_str().map(str::to_owned) else { return false };
                _temp = Some(t);
                s
            }
            Err(_) => return false,
        },
        AudioSource::Invalid(_) => return false,
    };
    let is_url = target.starts_with("http://") || target.starts_with("https://");
    let vol_pct = (volume.clamp(0.0, 1.0) * 100.0).round() as u32;
    let candidates: Vec<(&str, Vec<String>)> = if is_url {
        vec![(
            "ffplay",
            vec!["-nodisp".into(), "-autoexit".into(), "-loglevel".into(), "quiet".into(), "-volume".into(), vol_pct.to_string(), target.clone()],
        )]
    } else {
        vec![
            ("pw-play", vec!["--volume".into(), format!("{:.2}", volume.clamp(0.0, 1.0)), target.clone()]),
            ("paplay", vec!["--volume".into(), ((volume.clamp(0.0, 1.0) * 65536.0).round() as u32).to_string(), target.clone()]),
            ("ffplay", vec!["-nodisp".into(), "-autoexit".into(), "-loglevel".into(), "quiet".into(), "-volume".into(), vol_pct.to_string(), target.clone()]),
            ("aplay", vec!["-q".into(), target.clone()]),
        ]
    };
    for (bin, args) in candidates {
        if cancel.is_cancelled() {
            return false;
        }
        let mut cmd = std::process::Command::new(bin);
        cmd.args(&args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        if let Ok(child) = cmd.spawn() {
            if !cancel.attach(child) {
                return false;
            }
            return cancel.wait();
        }
    }
    false
}
