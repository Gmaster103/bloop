//! Background capture→encode→ring-buffer controller for `bloop-app`.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bloop_core::audio::{AudioSource, MicDspConfig, ProcessedMicSource};
use bloop_core::color::ColorInfo;
use bloop_core::encode::{
    probe_encoder_with_preference, D3d11Encoder, EncodeError, EncoderPreference, GpuFormat,
    SurfacePool, VideoEncoder,
};
use bloop_core::health::Health;
use bloop_core::mux::SegmentWriter;
use bloop_core::pipeline::{
    AudioEvent, FrameSourceError, Pipeline, PipelineConfig, PipelineError, PipelineNotice,
    PipelineParts, SaveSnapshot, SegmentFile, State, TickOutcome, DEFAULT_SEGMENT_NS,
};
use bloop_core::save::{save_clip, SaveRequest, SavedClip};
use bloop_core::screenshot::CapturedStill;
use bloop_export::ExportQueue;
use bloop_platform::{
    detect_active_app, elevate_capture_thread, free_disk_bytes, is_window_alive,
    list_capturable_windows, list_running_processes, local_now, power_source,
    supports_process_loopback, CaptureSource, D3d11SurfacePool, DetectedApp, DisplayInfo,
    ExcludeAppAudioSource, PowerSource, SoundCue, WasapiAudioSource, WindowInfo,
};

use crate::settings::{
    unique_media_stem, AudioMixerMode, CaptureTarget, CodecPreference, MicControlMode,
    StorageLayout,
};
use crate::state::{unix_now_s, CaptureStartConfigDto, CaptureStatusDto, LivePreviewFramePayload};

const NS_PER_SEC: i64 = 1_000_000_000;

pub type SaveContext = (StorageLayout, bool, BTreeMap<String, String>);
pub type OnSavedCallback = Arc<dyn Fn(&SavedClip, f32) + Send + Sync>;
pub type OnStatusCallback = Arc<dyn Fn(CaptureStatusDto) + Send + Sync>;
pub type OnNoticeCallback = Arc<dyn Fn(String, String, bool) + Send + Sync>;
pub type OnPreviewCallback = Arc<dyn Fn(LivePreviewFramePayload) + Send + Sync>;
pub type OnSoundCueCallback = Arc<dyn Fn(SoundCue) + Send + Sync>;
pub type ResolveSaveContextCallback = Arc<dyn Fn() -> SaveContext + Send + Sync>;

pub struct CaptureCallbacks {
    pub on_saved: OnSavedCallback,
    pub on_status: OnStatusCallback,
    pub on_notice: OnNoticeCallback,
    pub on_preview: OnPreviewCallback,
    pub on_sound_cue: OnSoundCueCallback,
    pub resolve_save_context: ResolveSaveContextCallback,
}

enum CaptureCmd {
    SaveClip,
    ToggleRecording,
    CaptureStill(mpsc::Sender<Result<CapturedStill, String>>),
    SetLivePreview(bool),
    PeekBuffer(mpsc::Sender<Result<SaveSnapshot, String>>),
    Stop,
}

pub struct CaptureController {
    cmd_tx: Option<mpsc::Sender<CaptureCmd>>,
    worker: Option<JoinHandle<()>>,
    status: Arc<Mutex<CaptureStatusDto>>,
    display_info: Arc<Mutex<Option<DisplayInfo>>>,
    mic_muted: Arc<AtomicBool>,
    mic_control_mode: MicControlMode,
}

impl CaptureController {
    pub fn new() -> Self {
        Self {
            cmd_tx: None,
            worker: None,
            status: Arc::new(Mutex::new(CaptureStatusDto::default())),
            display_info: Arc::new(Mutex::new(None)),
            mic_muted: Arc::new(AtomicBool::new(false)),
            mic_control_mode: MicControlMode::OpenMic,
        }
    }

    pub fn toggle_mic_mute(&self) -> Result<(CaptureStatusDto, bool), String> {
        if !self.is_active() {
            return Err("capture buffer is not running".to_string());
        }
        let next = !self.mic_muted.load(Ordering::Relaxed);
        self.mic_muted.store(next, Ordering::Relaxed);
        let mut status = self.status.lock().expect("capture status lock");
        status.mic_muted = next;
        Ok((status.clone(), next))
    }

    /// Drive mic mute state from the global `Action::MicControl` press/release event.
    /// Returns `Some((updated_status, new_muted))` only when state changed.
    pub fn handle_mic_hotkey(&self, pressed: bool) -> Option<(CaptureStatusDto, bool)> {
        if !self.is_active() {
            return None;
        }
        let current = self.mic_muted.load(Ordering::Relaxed);
        let next = match self.mic_control_mode {
            MicControlMode::OpenMic => {
                if !pressed {
                    return None;
                }
                !current
            }
            MicControlMode::PushToTalk => !pressed,
            MicControlMode::PushToMute => pressed,
        };
        if next == current {
            return None;
        }
        self.mic_muted.store(next, Ordering::Relaxed);
        let mut status = self.status.lock().expect("capture status lock");
        status.mic_muted = next;
        Some((status.clone(), next))
    }

    pub fn status(&self) -> CaptureStatusDto {
        self.status.lock().expect("capture status lock").clone()
    }

    pub fn display_info(&self) -> Option<DisplayInfo> {
        self.display_info
            .lock()
            .expect("capture display lock")
            .clone()
    }

    pub fn is_active(&self) -> bool {
        self.worker.as_ref().is_some_and(|w| !w.is_finished())
    }

    pub fn start(
        &mut self,
        config: CaptureStartConfigDto,
        layout: StorageLayout,
        queue: Arc<ExportQueue>,
        callbacks: CaptureCallbacks,
    ) -> Result<CaptureStatusDto, String> {
        self.stop();

        if !(10..=600).contains(&config.replay_s) {
            return Err("replay length must be between 10 and 600 seconds".to_string());
        }

        let (cmd_tx, cmd_rx) = mpsc::channel::<CaptureCmd>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<CaptureStatusDto, String>>();

        let initial_muted = matches!(config.mic_control_mode, MicControlMode::PushToTalk);
        self.mic_control_mode = config.mic_control_mode;
        self.mic_muted.store(initial_muted, Ordering::Relaxed);
        let mic_muted_arc = Arc::clone(&self.mic_muted);
        let status_arc = Arc::clone(&self.status);
        let display_info_arc = Arc::clone(&self.display_info);

        let handle = thread::Builder::new()
            .name("bloop-capture-loop".to_string())
            .spawn(move || {
                run_capture_thread(
                    config,
                    layout,
                    queue,
                    cmd_rx,
                    ready_tx,
                    status_arc,
                    display_info_arc,
                    mic_muted_arc,
                    callbacks,
                );
            })
            .map_err(|e| format!("failed to spawn capture thread: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok(initial_status)) => {
                self.cmd_tx = Some(cmd_tx);
                self.worker = Some(handle);
                Ok(initial_status)
            }
            Ok(Err(err)) => {
                tracing::error!("capture failed to start: {err}");
                if handle.join().is_err() {
                    tracing::error!("capture thread panicked during startup");
                }
                Err(err)
            }
            Err(_) => {
                tracing::error!("capture thread exited during startup");
                if handle.join().is_err() {
                    tracing::error!("capture thread panicked during startup");
                }
                Err("capture thread exited during startup".to_string())
            }
        }
    }

    pub fn stop(&mut self) {
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.send(CaptureCmd::Stop);
        }
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                tracing::error!("capture worker thread panicked");
            }
        }
        {
            let mut slot = self.display_info.lock().expect("capture display lock");
            *slot = None;
        }
        let mut status = self.status.lock().expect("capture status lock");
        if status.state != "failed" {
            status.state = "idle".to_string();
            status.health = "ok".to_string();
            status.color_label = "Idle".to_string();
            status.encoder = None;
            status.captured = 0;
            status.delivered = 0;
            status.dropped_cap = 0;
            status.dropped_stall = 0;
        }
    }

    pub fn save_clip(&self) -> Result<(), String> {
        let Some(tx) = &self.cmd_tx else {
            return Err("capture buffer is not running".to_string());
        };
        tx.send(CaptureCmd::SaveClip)
            .map_err(|_| "capture worker stopped".to_string())
    }

    pub fn toggle_recording(&self) -> Result<(), String> {
        let Some(tx) = &self.cmd_tx else {
            return Err("capture buffer is not running".to_string());
        };
        tx.send(CaptureCmd::ToggleRecording)
            .map_err(|_| "capture worker stopped".to_string())
    }

    pub fn capture_still(&self) -> Result<CapturedStill, String> {
        let Some(tx) = &self.cmd_tx else {
            return Err("capture buffer is not running".to_string());
        };
        let (reply_tx, reply_rx) = mpsc::channel();
        tx.send(CaptureCmd::CaptureStill(reply_tx))
            .map_err(|_| "capture worker stopped".to_string())?;
        reply_rx
            .recv_timeout(Duration::from_secs(2))
            .map_err(|_| "capture still timed out".to_string())?
    }

    pub fn set_live_preview(&self, enabled: bool) -> Result<(), String> {
        let Some(tx) = &self.cmd_tx else {
            return Err("capture buffer is not running".to_string());
        };
        tx.send(CaptureCmd::SetLivePreview(enabled))
            .map_err(|_| "capture worker stopped".to_string())
    }

    pub fn peek_snapshot(&self) -> Result<SaveSnapshot, String> {
        let Some(tx) = &self.cmd_tx else {
            return Err("capture buffer is not running".to_string());
        };
        let (reply_tx, reply_rx) = mpsc::channel();
        tx.send(CaptureCmd::PeekBuffer(reply_tx))
            .map_err(|_| "capture worker stopped".to_string())?;
        reply_rx
            .recv_timeout(Duration::from_secs(2))
            .map_err(|_| "buffer peek timed out".to_string())?
    }
}

fn to_encoder_preference(pref: CodecPreference) -> EncoderPreference {
    match pref {
        CodecPreference::Auto => EncoderPreference::Auto,
        CodecPreference::Hevc => EncoderPreference::Hevc,
        CodecPreference::Av1 => EncoderPreference::Av1,
        CodecPreference::H264 => EncoderPreference::H264,
    }
}

fn resolve_target_window(
    exe_name: &str,
    title_hint: Option<&str>,
    preferred_hwnd: Option<isize>,
) -> Option<WindowInfo> {
    let windows = list_capturable_windows();
    if let Some(hwnd) = preferred_hwnd.filter(|h| is_window_alive(*h)) {
        if let Some(found) = windows
            .iter()
            .find(|w| w.hwnd == hwnd && w.exe_name.eq_ignore_ascii_case(exe_name))
        {
            return Some(found.clone());
        }
    }
    if let Some(hint) = title_hint.map(str::trim).filter(|s| !s.is_empty()) {
        let hint_lc = hint.to_ascii_lowercase();
        if let Some(found) = windows.iter().find(|w| {
            w.exe_name.eq_ignore_ascii_case(exe_name)
                && w.title.to_ascii_lowercase().contains(&hint_lc)
        }) {
            return Some(found.clone());
        }
    }
    windows
        .into_iter()
        .find(|w| w.exe_name.eq_ignore_ascii_case(exe_name))
}

fn waiting_status_dto(config: &CaptureStartConfigDto, exe_name: &str) -> CaptureStatusDto {
    CaptureStatusDto {
        state: "waiting_for_window".to_string(),
        health: "ok".to_string(),
        display_id: config.display_id,
        color_label: format!("Waiting for {exe_name}…"),
        is_hdr: false,
        peak_nits: None,
        sdr_white_nits: 203.0,
        encoder: None,
        captured: 0,
        delivered: 0,
        dropped_cap: 0,
        dropped_stall: 0,
        replay_s: config.replay_s,
        audio_system: config.audio_system,
        audio_mic: config.audio_mic,
        mic_muted: matches!(config.mic_control_mode, MicControlMode::PushToTalk),
        mic_control_mode: config.mic_control_mode.as_str().to_string(),
        waiting_exe: Some(exe_name.to_string()),
        target_label: Some(exe_name.to_string()),
        error: None,
    }
}

enum SessionOutcome {
    Stopped,
    WindowClosed { exe_name: String },
    Failed(String),
}

#[allow(clippy::too_many_arguments)]
fn run_capture_thread(
    config: CaptureStartConfigDto,
    layout: StorageLayout,
    queue: Arc<ExportQueue>,
    cmd_rx: mpsc::Receiver<CaptureCmd>,
    ready_tx: mpsc::Sender<Result<CaptureStatusDto, String>>,
    status_arc: Arc<Mutex<CaptureStatusDto>>,
    display_info_arc: Arc<Mutex<Option<DisplayInfo>>>,
    mic_muted: Arc<AtomicBool>,
    callbacks: CaptureCallbacks,
) {
    elevate_capture_thread();

    let mut ready_tx = Some(ready_tx);
    let target = config
        .capture_target
        .clone()
        .unwrap_or(CaptureTarget::Display {
            display_id: config.display_id,
        });

    let mut preferred_hwnd = match &target {
        CaptureTarget::Window { hwnd, .. } => *hwnd,
        CaptureTarget::Display { .. } => None,
    };

    'session: loop {
        let (source, target_label, window_exe) = match &target {
            CaptureTarget::Display { display_id } => {
                match CaptureSource::start_with_scale(
                    *display_id,
                    config.cap_fps,
                    config.resolution_scale,
                ) {
                    Ok(src) => (src, format!("Display {display_id}"), None),
                    Err(err) => {
                        let msg = format!("capture could not start: {err}");
                        if let Some(tx) = ready_tx.take() {
                            let _ = tx.send(Err(msg));
                        } else {
                            let mut slot = status_arc.lock().expect("status lock");
                            slot.state = "failed".to_string();
                            slot.error = Some(msg.clone());
                            (callbacks.on_status)(slot.clone());
                        }
                        return;
                    }
                }
            }
            CaptureTarget::Window {
                exe_name,
                title_hint,
                ..
            } => {
                let mut waiting_emitted = false;
                loop {
                    if let Some(win) =
                        resolve_target_window(exe_name, title_hint.as_deref(), preferred_hwnd)
                    {
                        preferred_hwnd = Some(win.hwnd);
                        match CaptureSource::start_window(
                            win.hwnd,
                            config.cap_fps,
                            config.resolution_scale,
                        ) {
                            Ok(src) => {
                                let label = format!("{} ({})", win.exe_name, win.title);
                                break (src, label, Some(win.exe_name));
                            }
                            Err(err) => {
                                tracing::warn!(
                                    exe = %exe_name,
                                    "window capture start failed ({err}); staying in standby"
                                );
                            }
                        }
                    }

                    queue.set_buffer_active(false);
                    if !waiting_emitted {
                        let waiting = waiting_status_dto(&config, exe_name);
                        {
                            let mut slot = status_arc.lock().expect("status lock");
                            *slot = waiting.clone();
                        }
                        if let Some(tx) = ready_tx.take() {
                            let _ = tx.send(Ok(waiting.clone()));
                        }
                        (callbacks.on_status)(waiting);
                        waiting_emitted = true;
                    }

                    for _ in 0..15 {
                        match cmd_rx.try_recv() {
                            Ok(CaptureCmd::Stop) => {
                                let end = CaptureStatusDto {
                                    replay_s: config.replay_s,
                                    audio_system: config.audio_system,
                                    audio_mic: config.audio_mic,
                                    ..CaptureStatusDto::default()
                                };
                                {
                                    let mut slot = status_arc.lock().expect("status lock");
                                    *slot = end.clone();
                                }
                                (callbacks.on_status)(end);
                                return;
                            }
                            Ok(CaptureCmd::CaptureStill(reply)) => {
                                let _ = reply.send(Err("waiting for window to open".to_string()));
                            }
                            Ok(CaptureCmd::PeekBuffer(reply)) => {
                                let _ = reply.send(Err("waiting for window to open".to_string()));
                            }
                            Ok(_) | Err(mpsc::TryRecvError::Empty) => {}
                            Err(mpsc::TryRecvError::Disconnected) => return,
                        }
                        thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        };

        let outcome = run_active_capture_session(
            source,
            target_label,
            window_exe,
            &config,
            &layout,
            &queue,
            &cmd_rx,
            &mut ready_tx,
            &status_arc,
            &display_info_arc,
            &mic_muted,
            &callbacks,
        );

        match outcome {
            SessionOutcome::Stopped => return,
            SessionOutcome::WindowClosed { exe_name } => {
                preferred_hwnd = None;
                {
                    let mut slot = display_info_arc.lock().expect("capture display lock");
                    *slot = None;
                }
                (callbacks.on_notice)(
                    "Window closed".to_string(),
                    format!("Waiting for {exe_name} to reopen…"),
                    false,
                );
                continue 'session;
            }
            SessionOutcome::Failed(err) => {
                tracing::error!("capture session ended with error: {err}");
                return;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_active_capture_session(
    source: CaptureSource,
    target_label: String,
    window_exe: Option<String>,
    config: &CaptureStartConfigDto,
    layout: &StorageLayout,
    queue: &Arc<ExportQueue>,
    cmd_rx: &mpsc::Receiver<CaptureCmd>,
    ready_tx: &mut Option<mpsc::Sender<Result<CaptureStatusDto, String>>>,
    status_arc: &Arc<Mutex<CaptureStatusDto>>,
    display_info_arc: &Arc<Mutex<Option<DisplayInfo>>>,
    mic_muted: &Arc<AtomicBool>,
    callbacks: &CaptureCallbacks,
) -> SessionOutcome {
    let display = source.display_info();
    {
        let mut slot = display_info_arc.lock().expect("capture display lock");
        *slot = Some(display.clone());
    }
    let color = display.color;
    let enc_pref = to_encoder_preference(config.codec_preference);
    let kind = match probe_encoder_with_preference(&color, enc_pref) {
        Some(k) if k.is_d3d11_hardware() => k,
        Some(k) => {
            let msg = format!(
                "D3D11 capture path requires a hardware encoder; machine offered {k:?}"
            );
            if let Some(tx) = ready_tx.take() {
                let _ = tx.send(Err(msg.clone()));
            }
            return SessionOutcome::Failed(msg);
        }
        None => {
            let msg = "no hardware encoder supports this display colour mode".to_string();
            if let Some(tx) = ready_tx.take() {
                let _ = tx.send(Err(msg.clone()));
            }
            return SessionOutcome::Failed(msg);
        }
    };

    let device = source.device();
    let sdr_white_nits = display.sdr_white_nits.unwrap_or(203.0);

    let mut audio_sources: Vec<Box<dyn AudioSource>> = Vec::new();
    let mut audio_stem_gains: Vec<f32> = Vec::new();
    let mut deferred_notices: Vec<(String, String, bool)> = Vec::new();

    match config.audio_mode {
        AudioMixerMode::Simple => {
            if config.audio_system {
                match open_system_with_fallback(
                    config.system_device_id.as_deref(),
                    &mut deferred_notices,
                ) {
                    Ok(sys) => {
                        audio_sources.push(Box::new(sys));
                        audio_stem_gains.push(config.system_gain.clamp(0.0, 2.0));
                    }
                    Err(err) => {
                        let msg = format!("system loopback audio failed: {err}");
                        if let Some(tx) = ready_tx.take() {
                            let _ = tx.send(Err(msg.clone()));
                        }
                        return SessionOutcome::Failed(msg);
                    }
                }
            }
        }
        AudioMixerMode::ExcludeApp => {
            if !supports_process_loopback() {
                deferred_notices.push((
                    "Exclude-app audio unavailable".to_string(),
                    "Windows 11 (build 20348+) is required for Exclude 1 App mode; falling back to System loopback."
                        .to_string(),
                    false,
                ));
                if let Ok(sys) = WasapiAudioSource::open_system_device(None) {
                    audio_sources.push(Box::new(sys));
                    audio_stem_gains.push(config.system_gain.clamp(0.0, 2.0));
                }
            } else if let Some(target_exe) = config
                .excluded_audio_app
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                match ExcludeAppAudioSource::open(target_exe) {
                    Ok(src) => {
                        tracing::info!(
                            excluded_app = target_exe,
                            "opened dynamic Exclude 1 App system loopback"
                        );
                        audio_sources.push(Box::new(src));
                        audio_stem_gains.push(config.system_gain.clamp(0.0, 2.0));
                    }
                    Err(err) => {
                        tracing::warn!(
                            excluded_app = target_exe,
                            "failed to open Exclude 1 App loopback ({err}); falling back to System loopback"
                        );
                        deferred_notices.push((
                            "Exclude-app audio fallback".to_string(),
                            format!(
                                "Could not start Exclude mode for {target_exe}; using standard System loopback."
                            ),
                            false,
                        ));
                        match WasapiAudioSource::open_system_device(None) {
                            Ok(sys) => {
                                audio_sources.push(Box::new(sys));
                                audio_stem_gains.push(config.system_gain.clamp(0.0, 2.0));
                            }
                            Err(sys_err) => {
                                let msg = format!("system loopback audio failed: {sys_err}");
                                if let Some(tx) = ready_tx.take() {
                                    let _ = tx.send(Err(msg.clone()));
                                }
                                return SessionOutcome::Failed(msg);
                            }
                        }
                    }
                }
            } else {
                deferred_notices.push((
                    "Exclude-app audio".to_string(),
                    "No excluded app configured; capturing standard System loopback.".to_string(),
                    false,
                ));
                match WasapiAudioSource::open_system_device(None) {
                    Ok(sys) => {
                        audio_sources.push(Box::new(sys));
                        audio_stem_gains.push(config.system_gain.clamp(0.0, 2.0));
                    }
                    Err(err) => {
                        let msg = format!("system loopback audio failed: {err}");
                        if let Some(tx) = ready_tx.take() {
                            let _ = tx.send(Err(msg.clone()));
                        }
                        return SessionOutcome::Failed(msg);
                    }
                }
            }
        }
        AudioMixerMode::Advanced => {
            if !supports_process_loopback() {
                deferred_notices.push((
                    "Per-app audio unavailable".to_string(),
                    "Windows 11 (build 20348+) is required for per-app audio; falling back to System loopback."
                        .to_string(),
                    false,
                ));
                if config.audio_system {
                    if let Ok(sys) = WasapiAudioSource::open_system_device(None) {
                        audio_sources.push(Box::new(sys));
                        audio_stem_gains.push(config.system_gain.clamp(0.0, 2.0));
                    }
                }
            } else if config.audio_apps.is_empty() {
                deferred_notices.push((
                    "Per-app audio".to_string(),
                    "Advanced per-app mode enabled with no apps configured; capturing mic only (if enabled)."
                        .to_string(),
                    false,
                ));
            } else {
                let running = list_running_processes();
                let mut opened_pids = Vec::new();
                let mut missing = Vec::new();
                for want in &config.audio_apps {
                    let want_lc = want.to_ascii_lowercase();
                    let found = running
                        .iter()
                        .find(|p| {
                            p.name.eq_ignore_ascii_case(want) && !opened_pids.contains(&p.pid)
                        })
                        .or_else(|| {
                            running.iter().find(|p| {
                                p.name.to_ascii_lowercase().contains(&want_lc)
                                    && !opened_pids.contains(&p.pid)
                            })
                        });
                    match found {
                        Some(proc) => {
                            match WasapiAudioSource::open_app(proc.pid, Some(proc.name.clone())) {
                                Ok(src) => {
                                    opened_pids.push(proc.pid);
                                    audio_sources.push(Box::new(src));
                                    audio_stem_gains.push(1.0);
                                }
                                Err(_) => missing.push(format!("{} (open failed)", proc.name)),
                            }
                        }
                        None => missing.push(format!("{want} (not running)")),
                    }
                }
                if !missing.is_empty() {
                    for item in &missing {
                        tracing::warn!(app = %item, "skipped unavailable per-app audio stem");
                    }
                    deferred_notices.push((
                        "Per-app audio stems".to_string(),
                        format!("Skipped unavailable apps: {}", missing.join(", ")),
                        false,
                    ));
                }
            }
        }
    }

    if config.audio_mic {
        match open_mic_with_fallback(config.mic_device_id.as_deref(), &mut deferred_notices) {
            Ok(mic) => {
                let dsp = MicDspConfig {
                    high_pass_enabled: config.mic_high_pass,
                    high_pass_hz: 80.0,
                    noise_gate_enabled: config.mic_noise_gate_enabled,
                    open_threshold_db: config.mic_gate_threshold_db.clamp(-70.0, -10.0),
                    hysteresis_db: 6.0,
                    attack_ms: 5.0,
                    hold_ms: config.mic_gate_hold_ms.clamp(20, 1_000) as f32,
                    release_ms: config.mic_gate_release_ms.clamp(20, 1_000) as f32,
                };
                audio_sources.push(Box::new(ProcessedMicSource::new(
                    Box::new(mic),
                    dsp,
                    Arc::clone(mic_muted),
                )));
                audio_stem_gains.push(config.mic_gain.clamp(0.0, 2.0));
            }
            Err(err) => {
                let msg = format!("microphone audio failed: {err}");
                if let Some(tx) = ready_tx.take() {
                    let _ = tx.send(Err(msg.clone()));
                }
                return SessionOutcome::Failed(msg);
            }
        }
    }

    let replay_ns = (config.replay_s as i64) * NS_PER_SEC;
    let parts = PipelineParts {
        source: Box::new(source),
        audio_sources,
        encoder_factory: Box::new({
            let device = device.clone();
            move |cfg| {
                let kind = probe_encoder_with_preference(&cfg.color, enc_pref)
                    .ok_or(EncodeError::NoEncoder)?;
                if !kind.is_d3d11_hardware() {
                    return Err(EncodeError::UnsupportedEncoder(kind));
                }
                let pool = D3d11SurfacePool::new(
                    &device,
                    cfg.width,
                    cfg.height,
                    GpuFormat::for_color(&cfg.color),
                )
                .map_err(|_| EncodeError::SurfacesExhausted)?;
                Ok(Box::new(D3d11Encoder::new(
                    device.lease(),
                    Box::new(pool) as Box<dyn SurfacePool>,
                    kind,
                    cfg,
                )?) as Box<dyn VideoEncoder>)
            }
        }),
        segment_factory: Box::new(|path, cfg| {
            Ok(
                Box::new(SegmentWriter::create(path.to_path_buf(), cfg.clone())?)
                    as Box<dyn SegmentFile>,
            )
        }),
        saver: Box::new(save_clip),
    };

    let keyframe_interval_s = config.keyframe_interval_s.clamp(1, 5);
    let bitrate_bps = u64::from(config.bitrate_mbps.clamp(10, 120)) * 1_000_000;

    let mut pipeline = match Pipeline::start(
        PipelineConfig {
            display_id: config.display_id,
            replay_ns,
            output_dir: layout.recording_save_dir(),
            sidecar_dir: layout.sidecar_dir.clone(),
            buffer_dir: layout.buffer_dir.clone(),
            keyframe_interval_s,
            bitrate_bps,
            cap_fps: config.cap_fps,
            segment_ns: DEFAULT_SEGMENT_NS,
            record_preroll: config.record_preroll,
            merge_audio_tracks: config.merge_audio_tracks,
            audio_stem_gains,
            encoder_load: config.encoder_load.into_core(),
        },
        parts,
    ) {
        Ok(p) => p,
        Err(err) => {
            let msg = format!("pipeline could not start: {err}");
            if let Some(tx) = ready_tx.take() {
                let _ = tx.send(Err(msg.clone()));
            }
            return SessionOutcome::Failed(msg);
        }
    };

    let color_label = format_color_label(&color);
    let display_width = display.width;
    let display_height = display.height;
    let display_hz = display.refresh_hz;
    let gpu_priority_elevated = device.gpu_priority_elevated();

    tracing::info!(
        display_id = config.display_id,
        width = display_width,
        height = display_height,
        display_hz,
        cap_fps = ?config.cap_fps,
        gpu_priority_elevated,
        encoder = kind.codec_name(),
        %color_label,
        replay_s = config.replay_s,
        bitrate_mbps = config.bitrate_mbps,
        audio_system = config.audio_system,
        audio_mic = config.audio_mic,
        merge_audio_tracks = config.merge_audio_tracks,
        "capture pipeline started"
    );
    if !gpu_priority_elevated {
        tracing::warn!(
            "DXGI GPU thread priority elevation denied (non-admin); if recording stutters at 99% GPU load in HDR, try running bloop as Administrator"
        );
    }

    let initial_status = CaptureStatusDto {
        state: "buffering".to_string(),
        health: "ok".to_string(),
        display_id: config.display_id,
        color_label: color_label.clone(),
        is_hdr: color.is_hdr(),
        peak_nits: color.peak_nits,
        sdr_white_nits,
        encoder: Some(kind.codec_name().to_string()),
        captured: 0,
        delivered: 0,
        dropped_cap: 0,
        dropped_stall: 0,
        replay_s: config.replay_s,
        audio_system: config.audio_system,
        audio_mic: config.audio_mic,
        mic_muted: mic_muted.load(Ordering::Relaxed),
        mic_control_mode: config.mic_control_mode.as_str().to_string(),
        waiting_exe: None,
        target_label: Some(target_label.clone()),
        error: None,
    };

    {
        let mut slot = status_arc.lock().expect("status lock");
        *slot = initial_status.clone();
    }
    queue.set_buffer_active(true);
    if let Some(tx) = ready_tx.take() {
        let _ = tx.send(Ok(initial_status.clone()));
    }
    (callbacks.on_status)(initial_status);
    for (title, msg, is_error) in deferred_notices {
        (callbacks.on_notice)(title, msg, is_error);
    }

    let (save_tx, save_rx) = mpsc::channel::<SaveSnapshot>();
    let on_saved_worker = Arc::clone(&callbacks.on_saved);
    let save_worker = match thread::Builder::new()
        .name("bloop-app-save-worker".to_string())
        .spawn(move || {
            while let Ok(snapshot) = save_rx.recv() {
                match save_clip(&snapshot.ring, snapshot.newest_ns, &snapshot.request) {
                    Ok(saved) => {
                        tracing::info!(path = ?saved.path, bytes = saved.bytes, "saved replay clip");
                        on_saved_worker(&saved, sdr_white_nits);
                    }
                    Err(err) => {
                        tracing::error!("save clip failed: {err}");
                    }
                }
            }
        }) {
        Ok(handle) => Some(handle),
        Err(err) => {
            tracing::error!("failed to spawn save worker thread: {err}");
            None
        }
    };

    let (preview_tx, preview_rx) =
        mpsc::sync_channel::<(u32, u32, Vec<u8>, std::path::PathBuf, u64)>(1);
    let on_preview_worker = Arc::clone(&callbacks.on_preview);
    let preview_worker = match thread::Builder::new()
        .name("bloop-preview-worker".to_string())
        .spawn(move || {
            while let Ok((w, h, bgra, out_path, seq)) = preview_rx.recv() {
                if write_live_preview_png(&out_path, w, h, &bgra).is_ok() {
                    on_preview_worker(LivePreviewFramePayload {
                        path: out_path.to_string_lossy().into_owned(),
                        width: w,
                        height: h,
                        seq,
                    });
                }
            }
        }) {
        Ok(handle) => Some(handle),
        Err(err) => {
            tracing::error!("failed to spawn preview worker thread: {err}");
            None
        }
    };

    let mut last_emit = Instant::now();
    let mut last_guard_check = Instant::now();
    let mut last_preview = Instant::now();
    let mut preview_seq: u64 = 0;
    let mut live_preview_on = config.live_preview;
    let preview_interval =
        Duration::from_millis(1000 / u64::from(config.live_preview_fps.clamp(1, 10)));
    let mut last_state = String::from("buffering");
    let mut last_health = String::from("ok");
    let mut final_error: Option<String> = None;
    let mut window_closed_exit = false;
    let mut recording_detected: Option<DetectedApp> = None;

    let mut stats_window_start = Instant::now();
    let mut stats_prev_counters = pipeline.counters();
    let mut stats_slow_ticks: u64 = 0;
    let mut stats_max_tick_ms: f64 = 0.0;

    'capture: loop {
        let tick_started = Instant::now();
        let tick_outcome = match pipeline.tick() {
            Ok(outcome) => outcome,
            Err(PipelineError::Source(FrameSourceError::WindowClosed))
                if window_exe.is_some() =>
            {
                window_closed_exit = true;
                break 'capture;
            }
            Err(err) => {
                final_error = Some(err.to_string());
                (callbacks.on_notice)("Capture stopped".to_string(), err.to_string(), true);
                break 'capture;
            }
        };
        let tick_ms = tick_started.elapsed().as_secs_f64() * 1000.0;
        if tick_ms > stats_max_tick_ms {
            stats_max_tick_ms = tick_ms;
        }
        if tick_ms > 33.0 {
            stats_slow_ticks += 1;
        }
        if matches!(tick_outcome, TickOutcome::Dropped) {
            pipeline.wait_for_frame(Duration::from_millis(15));
        }

        for ev in pipeline.take_audio_events() {
            let (title, msg, is_err) = match ev {
                AudioEvent::DeviceLost(stem) => (
                    "Audio device lost".to_string(),
                    format!("Audio stem '{}' lost — padding silence", stem.label()),
                    true,
                ),
                AudioEvent::Restored(stem) => (
                    "Audio device restored".to_string(),
                    format!("Audio stem '{}' reconnected cleanly", stem.label()),
                    false,
                ),
                AudioEvent::Unavailable(stem) => (
                    "Audio unavailable".to_string(),
                    format!(
                        "Audio stem '{}' unavailable — padding silence",
                        stem.label()
                    ),
                    true,
                ),
            };
            (callbacks.on_notice)(title, msg, is_err);
        }

        for notice in pipeline.take_notices() {
            match notice {
                PipelineNotice::EncoderRestarted(msg) => {
                    (callbacks.on_notice)("Encoder recovered".to_string(), msg, false);
                }
                PipelineNotice::Suspended => {
                    (callbacks.on_notice)(
                        "Capture resumed".to_string(),
                        "Sleep/lock gap detected — buffer restarted cleanly.".to_string(),
                        false,
                    );
                }
            }
        }

        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                CaptureCmd::Stop => break 'capture,
                CaptureCmd::SaveClip => {
                    let (cur_layout, detect_enabled, aliases) = (callbacks.resolve_save_context)();
                    trigger_save(
                        &mut pipeline,
                        replay_ns,
                        &cur_layout,
                        config.display_id,
                        detect_enabled,
                        &aliases,
                        &save_tx,
                        &callbacks.on_sound_cue,
                        &mut final_error,
                    );
                }
                CaptureCmd::ToggleRecording => {
                    let (cur_layout, detect_enabled, aliases) = (callbacks.resolve_save_context)();
                    trigger_toggle_recording(
                        &mut pipeline,
                        &cur_layout,
                        config.display_id,
                        detect_enabled,
                        &aliases,
                        &mut recording_detected,
                        &callbacks.on_saved,
                        &callbacks.on_sound_cue,
                        config.record_preroll,
                        sdr_white_nits,
                        &mut final_error,
                    );
                }
                CaptureCmd::CaptureStill(reply_tx) => {
                    let res = match pipeline.capture_still() {
                        Ok(Some(still)) => Ok(still),
                        Ok(None) => Err("no frame captured yet".to_string()),
                        Err(err) => Err(format!("screenshot readback failed: {err}")),
                    };
                    let _ = reply_tx.send(res);
                }
                CaptureCmd::SetLivePreview(enabled) => {
                    live_preview_on = enabled;
                }
                CaptureCmd::PeekBuffer(reply_tx) => {
                    let millis = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis())
                        .unwrap_or(0);
                    let res = pipeline
                        .snapshot_buffer_readonly(
                            layout.cache_dir.clone(),
                            format!("peek-{millis}"),
                        )
                        .map_err(|e| format!("buffer peek unavailable: {e}"));
                    let _ = reply_tx.send(res);
                }
            }
        }

        if live_preview_on && last_preview.elapsed() >= preview_interval {
            last_preview = Instant::now();
            if let Some((w, h, bgra)) = pipeline.preview_frame() {
                preview_seq = preview_seq.wrapping_add(1);
                let out_path = layout
                    .cache_dir
                    .join(format!("live-preview-{}.png", preview_seq % 2));
                let _ = preview_tx.try_send((w, h, bgra, out_path, preview_seq));
            }
        }

        if stats_window_start.elapsed() >= Duration::from_secs(10) {
            let elapsed_s = stats_window_start.elapsed().as_secs_f64().max(0.001);
            let now_counters = pipeline.counters();
            let delivered = now_counters
                .delivered
                .saturating_sub(stats_prev_counters.delivered);
            let dropped_cap = now_counters
                .dropped_cap
                .saturating_sub(stats_prev_counters.dropped_cap);
            let dropped_stall = now_counters
                .dropped_stall
                .saturating_sub(stats_prev_counters.dropped_stall);
            let queue_dropped = pipeline.take_queue_dropped();
            tracing::info!(
                delivered,
                dropped_cap,
                dropped_stall,
                queue_dropped,
                actual_fps = format_args!("{:.1}", delivered as f64 / elapsed_s),
                slow_ticks = stats_slow_ticks,
                max_tick_ms = format_args!("{:.2}", stats_max_tick_ms),
                display_hz,
                cap_fps = ?config.cap_fps,
                "capture pacing"
            );
            stats_window_start = Instant::now();
            stats_prev_counters = now_counters;
            stats_slow_ticks = 0;
            stats_max_tick_ms = 0.0;
        }

        if last_guard_check.elapsed() >= Duration::from_secs(2) {
            last_guard_check = Instant::now();
            if config.pause_on_battery && power_source() == PowerSource::Battery {
                let msg = "Buffering paused on battery power".to_string();
                (callbacks.on_notice)("Battery power".to_string(), msg.clone(), false);
                final_error = Some(msg);
                break 'capture;
            }
            if config.free_space_floor_gib > 0 {
                let floor_bytes = u64::from(config.free_space_floor_gib) * 1024 * 1024 * 1024;
                let free_buf = free_disk_bytes(&layout.buffer_dir).ok();
                let free_clips = if layout.clips_root != layout.buffer_dir {
                    free_disk_bytes(&layout.clips_root).ok()
                } else {
                    None
                };
                let min_free = match (free_buf, free_clips) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) | (None, Some(a)) => Some(a),
                    (None, None) => None,
                };
                if let Some(free) = min_free {
                    if free < floor_bytes {
                        let msg = format!(
                            "Free space below {} GiB floor — buffering stopped",
                            config.free_space_floor_gib
                        );
                        (callbacks.on_notice)("Low disk space".to_string(), msg.clone(), true);
                        final_error = Some(msg);
                        break 'capture;
                    }
                }
            }
        }

        let state_str = state_label(pipeline.state()).to_string();
        let health_str = if config.health_warnings {
            health_label(pipeline.health()).to_string()
        } else {
            "ok".to_string()
        };
        if last_emit.elapsed() >= Duration::from_millis(500)
            || state_str != last_state
            || health_str != last_health
        {
            last_emit = Instant::now();
            last_state = state_str.clone();
            last_health = health_str.clone();
            let counters = pipeline.counters();
            let live_color = pipeline.active_color();
            let updated = CaptureStatusDto {
                state: state_str,
                health: health_str,
                display_id: config.display_id,
                color_label: format_color_label(&live_color),
                is_hdr: live_color.is_hdr(),
                peak_nits: live_color.peak_nits,
                sdr_white_nits,
                encoder: Some(kind.codec_name().to_string()),
                captured: counters.captured,
                delivered: counters.delivered,
                dropped_cap: counters.dropped_cap,
                dropped_stall: counters.dropped_stall,
                replay_s: config.replay_s,
                audio_system: config.audio_system,
                audio_mic: config.audio_mic,
                mic_muted: mic_muted.load(Ordering::Relaxed),
                mic_control_mode: config.mic_control_mode.as_str().to_string(),
                waiting_exe: None,
                target_label: Some(target_label.clone()),
                error: final_error.clone(),
            };
            {
                let mut slot = status_arc.lock().expect("status lock");
                *slot = updated.clone();
            }
            (callbacks.on_status)(updated);
        }
    }

    let stop_counters = pipeline.counters();
    let stop_elapsed_s = stats_window_start.elapsed().as_secs_f64();
    if stop_elapsed_s >= 0.5 {
        let delivered = stop_counters
            .delivered
            .saturating_sub(stats_prev_counters.delivered);
        let dropped_cap = stop_counters
            .dropped_cap
            .saturating_sub(stats_prev_counters.dropped_cap);
        let dropped_stall = stop_counters
            .dropped_stall
            .saturating_sub(stats_prev_counters.dropped_stall);
        let queue_dropped = pipeline.take_queue_dropped();
        tracing::info!(
            delivered,
            dropped_cap,
            dropped_stall,
            queue_dropped,
            actual_fps = format_args!("{:.1}", delivered as f64 / stop_elapsed_s),
            slow_ticks = stats_slow_ticks,
            max_tick_ms = format_args!("{:.2}", stats_max_tick_ms),
            display_hz,
            cap_fps = ?config.cap_fps,
            "capture pacing final"
        );
    }

    drop(preview_tx);
    if let Some(worker) = preview_worker {
        let _ = worker.join();
    }
    drop(save_tx);
    if let Some(worker) = save_worker {
        let _ = worker.join();
    }
    drop(pipeline);
    queue.set_buffer_active(false);

    if window_closed_exit {
        if let Some(exe_name) = window_exe {
            return SessionOutcome::WindowClosed { exe_name };
        }
    }

    if let Some(ref err) = final_error {
        tracing::error!("capture stopped with error: {err}");
    } else {
        tracing::info!("capture stopped");
    }

    let end_status = CaptureStatusDto {
        state: if final_error.is_some() {
            "failed".to_string()
        } else {
            "idle".to_string()
        },
        health: "ok".to_string(),
        display_id: config.display_id,
        color_label: if final_error.is_some() {
            "Error".to_string()
        } else {
            "Idle".to_string()
        },
        is_hdr: false,
        peak_nits: None,
        sdr_white_nits,
        encoder: None,
        captured: 0,
        delivered: 0,
        dropped_cap: 0,
        dropped_stall: 0,
        replay_s: config.replay_s,
        audio_system: config.audio_system,
        audio_mic: config.audio_mic,
        mic_muted: mic_muted.load(Ordering::Relaxed),
        mic_control_mode: config.mic_control_mode.as_str().to_string(),
        waiting_exe: None,
        target_label: None,
        error: final_error.clone(),
    };
    {
        let mut slot = status_arc.lock().expect("status lock");
        *slot = end_status.clone();
    }
    (callbacks.on_status)(end_status);
    match final_error {
        Some(err) => SessionOutcome::Failed(err),
        None => SessionOutcome::Stopped,
    }
}

fn format_color_label(color: &ColorInfo) -> String {
    if color.is_hdr() {
        match color.peak_nits {
            Some(nits) => format!("HDR · PQ · BT.2020 · {nits:.0} nits"),
            None => "HDR · PQ · BT.2020".to_string(),
        }
    } else {
        "SDR · sRGB · BT.709".to_string()
    }
}

fn write_live_preview_png(path: &Path, width: u32, height: u32, bgra: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut rgba = Vec::with_capacity(bgra.len());
    for px in bgra.as_chunks::<4>().0 {
        rgba.extend_from_slice(&[px[2], px[1], px[0], 255]);
    }
    let mut buf = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut buf, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder
            .write_header()
            .map_err(|e| format!("preview PNG header failed: {e}"))?;
        writer
            .write_image_data(&rgba)
            .map_err(|e| format!("preview PNG encode failed: {e}"))?;
    }
    std::fs::write(path, buf).map_err(|e| format!("preview PNG write failed: {e}"))
}

fn open_system_with_fallback(
    device_id: Option<&str>,
    deferred_notices: &mut Vec<(String, String, bool)>,
) -> Result<WasapiAudioSource, bloop_core::audio::AudioSourceError> {
    let explicit = device_id.map(str::trim).filter(|s| !s.is_empty());
    match WasapiAudioSource::open_system_device(explicit) {
        Ok(src) => Ok(src),
        Err(_err) if explicit.is_some() => {
            tracing::warn!(
                device_id = ?explicit,
                "configured output device unavailable; falling back to Windows default"
            );
            deferred_notices.push((
                "Output device fallback".to_string(),
                "Selected output device is unavailable — using Default Windows output.".to_string(),
                false,
            ));
            WasapiAudioSource::open_system_device(None)
        }
        Err(err) => Err(err),
    }
}

fn open_mic_with_fallback(
    device_id: Option<&str>,
    deferred_notices: &mut Vec<(String, String, bool)>,
) -> Result<WasapiAudioSource, bloop_core::audio::AudioSourceError> {
    let explicit = device_id.map(str::trim).filter(|s| !s.is_empty());
    match WasapiAudioSource::open_mic_device(explicit) {
        Ok(src) => Ok(src),
        Err(_err) if explicit.is_some() => {
            tracing::warn!(
                device_id = ?explicit,
                "configured microphone unavailable; falling back to Windows default"
            );
            deferred_notices.push((
                "Microphone fallback".to_string(),
                "Selected microphone is unavailable — using Default Windows microphone.".to_string(),
                false,
            ));
            WasapiAudioSource::open_mic_device(None)
        }
        Err(err) => Err(err),
    }
}

#[allow(clippy::too_many_arguments)]
fn trigger_save(
    pipeline: &mut Pipeline,
    replay_ns: i64,
    layout: &StorageLayout,
    display_id: u32,
    detect_enabled: bool,
    aliases: &BTreeMap<String, String>,
    save_tx: &mpsc::Sender<SaveSnapshot>,
    on_sound_cue: &OnSoundCueCallback,
    error_slot: &mut Option<String>,
) {
    let now_s = unix_now_s();
    let detected = if detect_enabled {
        Some(detect_active_app(Some(display_id), aliases))
    } else {
        None
    };
    let game_ref = detected.as_ref().map(|d| d.game.as_str());
    let dest_dir = layout.clip_save_dir_for_game(now_s, game_ref);
    let filename_stem = unique_media_stem(&dest_dir, "mkv", game_ref, "clip", &local_now());
    match pipeline.prepare_save(SaveRequest {
        replay_ns,
        dest_dir,
        filename_stem,
        sidecar_dir: layout.sidecar_dir.clone(),
        game: detected.as_ref().map(|d| d.game.clone()),
        exe_name: detected.and_then(|d| d.exe_name),
    }) {
        Ok(snapshot) => {
            // Replay boundary is already frozen, so the cue is absent from the saved clip.
            on_sound_cue(SoundCue::SaveClip);
            if save_tx.send(snapshot).is_err() {
                tracing::error!("save worker exited unexpectedly");
                *error_slot = Some("save worker exited unexpectedly".to_string());
            }
        }
        Err(err) => {
            tracing::error!("save failed: {err}");
            *error_slot = Some(format!("save failed: {err}"));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn trigger_toggle_recording(
    pipeline: &mut Pipeline,
    layout: &StorageLayout,
    display_id: u32,
    detect_enabled: bool,
    aliases: &BTreeMap<String, String>,
    recording_detected: &mut Option<DetectedApp>,
    on_saved: &OnSavedCallback,
    on_sound_cue: &OnSoundCueCallback,
    record_preroll: bool,
    sdr_white_nits: f32,
    error_slot: &mut Option<String>,
) {
    if matches!(pipeline.state(), State::Recording) {
        let should_redetect = detect_enabled
            && recording_detected
                .as_ref()
                .is_none_or(|d| d.game == "Desktop");
        if should_redetect {
            *recording_detected = Some(detect_active_app(Some(display_id), aliases));
        }
        let detected = recording_detected.take();
        let game_ref = detected.as_ref().map(|d| d.game.as_str());
        let dest_dir = layout.recording_save_dir_for_game(game_ref);
        let filename_stem =
            unique_media_stem(&dest_dir, "mkv", game_ref, "recording", &local_now());
        let game = detected.as_ref().map(|d| d.game.clone());
        let exe_name = detected.and_then(|d| d.exe_name);
        match pipeline.finish_recording_into(dest_dir, filename_stem, game, exe_name) {
            Ok(saved) => {
                on_sound_cue(SoundCue::RecordingStop);
                on_saved(&saved, sdr_white_nits);
            }
            Err(err) => {
                tracing::error!("finish recording failed: {err}");
                *error_slot = Some(format!("finish recording failed: {err}"));
            }
        }
    } else {
        *recording_detected = if detect_enabled {
            Some(detect_active_app(Some(display_id), aliases))
        } else {
            None
        };
        if !record_preroll {
            on_sound_cue(SoundCue::RecordingStart);
        }
        match pipeline.set_recording(true) {
            Ok(()) => {
                if record_preroll {
                    on_sound_cue(SoundCue::RecordingStart);
                }
            }
            Err(err) => {
                *recording_detected = None;
                tracing::error!("start recording failed: {err}");
                *error_slot = Some(format!("start recording failed: {err}"));
            }
        }
    }
}

fn state_label(state: &State) -> &'static str {
    match state {
        State::Idle => "idle",
        State::Buffering => "buffering",
        State::Recording => "recording",
        State::Failed(_) => "failed",
    }
}

fn health_label(health: Health) -> &'static str {
    match health {
        Health::Ok => "ok",
        Health::AllBlack => "all_black",
        Health::Frozen => "frozen",
    }
}
