//! Background capture→encode→ring-buffer controller for `bloop-app`.

use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bloop_core::audio::AudioSource;
use bloop_core::encode::{
    probe_encoder, D3d11Encoder, EncodeError, GpuFormat, SurfacePool, VideoEncoder,
};
use bloop_core::health::Health;
use bloop_core::mux::SegmentWriter;
use bloop_core::pipeline::{
    FrameSource, Pipeline, PipelineConfig, PipelineParts, SaveSnapshot, SegmentFile, State,
    TickOutcome, DEFAULT_SEGMENT_NS,
};
use bloop_core::save::{save_clip, SaveRequest, SavedClip};
use bloop_core::screenshot::CapturedStill;
use bloop_export::ExportQueue;
use bloop_hotkeys::{parse_bind, Action, HotkeyListener};
use bloop_platform::{list_displays, CaptureSource, D3d11SurfacePool, WasapiAudioSource};

use crate::state::{unix_now_s, CaptureStartConfigDto, CaptureStatusDto};

const NS_PER_SEC: i64 = 1_000_000_000;
const DEFAULT_BITRATE_BPS: u64 = 40_000_000;
const DEFAULT_KEYFRAME_INTERVAL_S: u32 = 1;

type OnSavedCallback = Arc<dyn Fn(&SavedClip, f32) + Send + Sync>;
type OnStatusCallback = Arc<dyn Fn(CaptureStatusDto) + Send + Sync>;
type OnScreenshotCallback = Arc<dyn Fn(bool, CapturedStill, u32) + Send + Sync>;

enum CaptureCmd {
    SaveClip,
    ToggleRecording,
    CaptureStill(mpsc::Sender<Result<CapturedStill, String>>),
    Stop,
}

pub struct CaptureController {
    cmd_tx: Option<mpsc::Sender<CaptureCmd>>,
    worker: Option<JoinHandle<()>>,
    status: Arc<Mutex<CaptureStatusDto>>,
}

impl CaptureController {
    pub fn new() -> Self {
        Self {
            cmd_tx: None,
            worker: None,
            status: Arc::new(Mutex::new(CaptureStatusDto::default())),
        }
    }

    pub fn status(&self) -> CaptureStatusDto {
        self.status.lock().expect("capture status lock").clone()
    }

    pub fn is_active(&self) -> bool {
        self.worker.as_ref().is_some_and(|w| !w.is_finished())
    }

    pub fn start<F, S, H>(
        &mut self,
        config: CaptureStartConfigDto,
        library_root: PathBuf,
        queue: Arc<ExportQueue>,
        on_saved: F,
        on_status: S,
        on_screenshot: H,
    ) -> Result<CaptureStatusDto, String>
    where
        F: Fn(&SavedClip, f32) + Send + Sync + 'static,
        S: Fn(CaptureStatusDto) + Send + Sync + 'static,
        H: Fn(bool, CapturedStill, u32) + Send + Sync + 'static,
    {
        self.stop();

        if !(10..=600).contains(&config.replay_s) {
            return Err("replay length must be between 10 and 600 seconds".to_string());
        }

        let (cmd_tx, cmd_rx) = mpsc::channel::<CaptureCmd>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<CaptureStatusDto, String>>();

        let status_arc = Arc::clone(&self.status);
        let on_saved = Arc::new(on_saved);
        let on_status = Arc::new(on_status);
        let on_screenshot = Arc::new(on_screenshot);

        let handle = thread::Builder::new()
            .name("bloop-capture-loop".to_string())
            .spawn(move || {
                run_capture_thread(
                    config,
                    library_root,
                    queue,
                    cmd_rx,
                    ready_tx,
                    status_arc,
                    on_saved,
                    on_status,
                    on_screenshot,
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
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = handle.join();
                Err("capture thread exited during startup".to_string())
            }
        }
    }

    pub fn stop(&mut self) {
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.send(CaptureCmd::Stop);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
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
}

#[allow(clippy::too_many_arguments)]
fn run_capture_thread(
    config: CaptureStartConfigDto,
    library_root: PathBuf,
    queue: Arc<ExportQueue>,
    cmd_rx: mpsc::Receiver<CaptureCmd>,
    ready_tx: mpsc::Sender<Result<CaptureStatusDto, String>>,
    status_arc: Arc<Mutex<CaptureStatusDto>>,
    on_saved: OnSavedCallback,
    on_status: OnStatusCallback,
    on_screenshot: OnScreenshotCallback,
) {
    let source = match CaptureSource::start(config.display_id, config.cap_fps) {
        Ok(src) => src,
        Err(err) => {
            let msg = format!("capture could not start: {err}");
            let _ = ready_tx.send(Err(msg));
            return;
        }
    };
    let color = source.display_color();
    let kind = match probe_encoder(&color) {
        Some(k) if k.is_nvenc() => k,
        Some(k) => {
            let _ = ready_tx.send(Err(format!(
                "D3D11 capture path supports NVENC only; machine offered {k:?}"
            )));
            return;
        }
        None => {
            let _ = ready_tx.send(Err(
                "no hardware encoder supports this display colour mode".to_string(),
            ));
            return;
        }
    };

    let device = source.device();
    let sdr_white_nits = list_displays()
        .into_iter()
        .find(|d| d.id == config.display_id)
        .and_then(|d| d.sdr_white_nits)
        .unwrap_or(203.0);

    let mut audio_sources: Vec<Box<dyn AudioSource>> = Vec::new();
    if config.audio_system {
        match WasapiAudioSource::open_system() {
            Ok(sys) => audio_sources.push(Box::new(sys)),
            Err(err) => {
                let _ = ready_tx.send(Err(format!("system loopback audio failed: {err}")));
                return;
            }
        }
    }
    if config.audio_mic {
        match WasapiAudioSource::open_mic() {
            Ok(mic) => audio_sources.push(Box::new(mic)),
            Err(err) => {
                let _ = ready_tx.send(Err(format!("microphone audio failed: {err}")));
                return;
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
                let kind = probe_encoder(&cfg.color).ok_or(EncodeError::NoEncoder)?;
                if !kind.is_nvenc() {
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

    let mut pipeline = match Pipeline::start(
        PipelineConfig {
            display_id: config.display_id,
            replay_ns,
            output_dir: library_root.clone(),
            buffer_dir: library_root.join("buffer"),
            keyframe_interval_s: DEFAULT_KEYFRAME_INTERVAL_S,
            bitrate_bps: DEFAULT_BITRATE_BPS,
            cap_fps: config.cap_fps,
            segment_ns: DEFAULT_SEGMENT_NS,
        },
        parts,
    ) {
        Ok(p) => p,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("pipeline could not start: {err}")));
            return;
        }
    };

    let color_label = if color.is_hdr() {
        match color.peak_nits {
            Some(nits) => format!("HDR · PQ · BT.2020 · {nits:.0} nits"),
            None => "HDR · PQ · BT.2020".to_string(),
        }
    } else {
        "SDR · sRGB · BT.709".to_string()
    };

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
        error: None,
    };

    {
        let mut slot = status_arc.lock().expect("status lock");
        *slot = initial_status.clone();
    }
    queue.set_buffer_active(true);
    let _ = ready_tx.send(Ok(initial_status.clone()));
    on_status(initial_status);

    let hotkeys = start_hotkeys();
    let (save_tx, save_rx) = mpsc::channel::<SaveSnapshot>();
    let on_saved_worker = Arc::clone(&on_saved);
    let save_worker = thread::Builder::new()
        .name("bloop-app-save-worker".to_string())
        .spawn(move || {
            while let Ok(snapshot) = save_rx.recv() {
                if let Ok(saved) = save_clip(&snapshot.ring, snapshot.newest_ns, &snapshot.request)
                {
                    on_saved_worker(&saved, sdr_white_nits);
                }
            }
        })
        .ok();

    let mut last_emit = Instant::now();
    let mut last_state = String::from("buffering");
    let mut last_health = String::from("ok");
    let mut final_error: Option<String> = None;

    'capture: loop {
        match pipeline.tick() {
            Ok(TickOutcome::Dropped) => thread::sleep(Duration::from_millis(2)),
            Ok(_) => {}
            Err(err) => {
                final_error = Some(err.to_string());
                break 'capture;
            }
        }

        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                CaptureCmd::Stop => break 'capture,
                CaptureCmd::SaveClip => {
                    trigger_save(&mut pipeline, replay_ns, &library_root, &save_tx, &mut final_error);
                }
                CaptureCmd::ToggleRecording => {
                    trigger_toggle_recording(&mut pipeline, &on_saved, sdr_white_nits, &mut final_error);
                }
                CaptureCmd::CaptureStill(reply_tx) => {
                    let res = match pipeline.capture_still() {
                        Ok(Some(still)) => Ok(still),
                        Ok(None) => Err("no frame captured yet".to_string()),
                        Err(err) => Err(format!("screenshot readback failed: {err}")),
                    };
                    let _ = reply_tx.send(res);
                }
            }
        }

        if let Some((_, rx)) = &hotkeys {
            while let Ok(action) = rx.try_recv() {
                match action {
                    Action::SaveClip => {
                        trigger_save(
                            &mut pipeline,
                            replay_ns,
                            &library_root,
                            &save_tx,
                            &mut final_error,
                        );
                    }
                    Action::ToggleRecording => {
                        trigger_toggle_recording(
                            &mut pipeline,
                            &on_saved,
                            sdr_white_nits,
                            &mut final_error,
                        );
                    }
                    Action::ScreenshotFull => {
                        if let Ok(Some(still)) = pipeline.capture_still() {
                            on_screenshot(false, still, config.display_id);
                        }
                    }
                    Action::ScreenshotRegion => {
                        if let Ok(Some(still)) = pipeline.capture_still() {
                            on_screenshot(true, still, config.display_id);
                        }
                    }
                    _ => {}
                }
            }
        }

        let state_str = state_label(pipeline.state()).to_string();
        let health_str = health_label(pipeline.health()).to_string();
        if last_emit.elapsed() >= Duration::from_millis(500)
            || state_str != last_state
            || health_str != last_health
        {
            last_emit = Instant::now();
            last_state = state_str.clone();
            last_health = health_str.clone();
            let counters = pipeline.counters();
            let updated = CaptureStatusDto {
                state: state_str,
                health: health_str,
                display_id: config.display_id,
                color_label: color_label.clone(),
                is_hdr: color.is_hdr(),
                peak_nits: color.peak_nits,
                sdr_white_nits,
                encoder: Some(kind.codec_name().to_string()),
                captured: counters.captured,
                delivered: counters.delivered,
                dropped_cap: counters.dropped_cap,
                dropped_stall: counters.dropped_stall,
                replay_s: config.replay_s,
                audio_system: config.audio_system,
                audio_mic: config.audio_mic,
                error: final_error.clone(),
            };
            {
                let mut slot = status_arc.lock().expect("status lock");
                *slot = updated.clone();
            }
            on_status(updated);
        }
    }

    drop(hotkeys);
    drop(save_tx);
    if let Some(worker) = save_worker {
        let _ = worker.join();
    }
    drop(pipeline);
    queue.set_buffer_active(false);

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
        error: final_error,
    };
    {
        let mut slot = status_arc.lock().expect("status lock");
        *slot = end_status.clone();
    }
    on_status(end_status);
}

fn trigger_save(
    pipeline: &mut Pipeline,
    replay_ns: i64,
    library_root: &Path,
    save_tx: &mpsc::Sender<SaveSnapshot>,
    error_slot: &mut Option<String>,
) {
    let now_s = unix_now_s();
    let dest_dir = bloop_store::dated_clip_dir(library_root, now_s);
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    match pipeline.prepare_save(SaveRequest {
        replay_ns,
        dest_dir,
        filename_stem: format!("clip-{millis}"),
    }) {
        Ok(snapshot) => {
            if save_tx.send(snapshot).is_err() {
                *error_slot = Some("save worker exited unexpectedly".to_string());
            }
        }
        Err(err) => {
            *error_slot = Some(format!("save failed: {err}"));
        }
    }
}

fn trigger_toggle_recording(
    pipeline: &mut Pipeline,
    on_saved: &OnSavedCallback,
    sdr_white_nits: f32,
    error_slot: &mut Option<String>,
) {
    if matches!(pipeline.state(), State::Recording) {
        match pipeline.finish_recording() {
            Ok(saved) => on_saved(&saved, sdr_white_nits),
            Err(err) => *error_slot = Some(format!("finish recording failed: {err}")),
        }
    } else if let Err(err) = pipeline.set_recording(true) {
        *error_slot = Some(format!("start recording failed: {err}"));
    }
}

fn start_hotkeys() -> Option<(HotkeyListener, bloop_hotkeys::ActionReceiver)> {
    let binds = vec![
        (
            Action::SaveClip,
            parse_bind("f13").expect("default save bind is valid"),
        ),
        (
            Action::ToggleRecording,
            parse_bind("f14").expect("default record bind is valid"),
        ),
        (
            Action::ScreenshotFull,
            parse_bind("f15").expect("default screenshot full bind is valid"),
        ),
        (
            Action::ScreenshotRegion,
            parse_bind("f16").expect("default screenshot region bind is valid"),
        ),
    ];
    HotkeyListener::start(binds).ok()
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
