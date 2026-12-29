//! Headless `bloop` CLI: captures one display via WGC, encodes on the GPU with
//! NVENC into the ring buffer, listens for global hotkeys, and saves clips.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use bloop_core::audio::{AudioSource, StemKind};
use bloop_core::encode::{
    probe_encoder, D3d11Encoder, EncodeError, GpuFormat, SurfacePool, VideoEncoder,
};
use bloop_core::health::Health;
use bloop_core::mux::SegmentWriter;
use bloop_core::pipeline::{
    AudioEvent, FrameSource, Pipeline, PipelineConfig, PipelineParts, SaveSnapshot, SegmentFile,
    State, TickOutcome, DEFAULT_SEGMENT_NS,
};
use bloop_core::save::{save_clip, SaveRequest, SavedClip};
use bloop_core::screenshot::CropRect;
use bloop_export::fit::DEFAULT_AUDIO_BPS;
use bloop_export::{
    compute_fit, default_trimmed_path, export_clip_range, generate_proxy, probe_media,
    save_screenshot, trim_clip, AudioMixOptions, DiscordPlan, ExportPreset, TikTokReframe,
    TonemapConfig, TrimMode, TrimRange, UploadCapTable,
};
use bloop_hotkeys::{parse_bind, Action, ActionReceiver, HotkeyListener};
use bloop_platform::{
    capture_one_shot_still, copy_image_to_clipboard, list_displays, CaptureSource,
    D3d11SurfacePool, WasapiAudioSource,
};
use bloop_store::{
    dated_screenshot_dir, poster_path, ColorFilter, LibraryStore, ProxyStatus,
};

/// One second in nanoseconds.
const NS_PER_SEC: i64 = 1_000_000_000;
/// Default replay length in seconds, matching the design's §7.12.
const DEFAULT_REPLAY_S: u64 = 45;
/// Default video bitrate in bits per second for HDR/SDR masters.
const DEFAULT_BITRATE_BPS: u64 = 40_000_000;
/// Default keyframe spacing in seconds, matching the ring buffer's contract.
const DEFAULT_KEYFRAME_INTERVAL_S: u32 = 1;

/// Parsed command-line options for the headless recorder.
#[derive(Debug, PartialEq)]
struct Args {
    headless: bool,
    help: bool,
    display_id: u32,
    replay_s: u64,
    out: PathBuf,
    simulate_save_after_s: Option<u64>,
    seconds: Option<u64>,
    cap_fps: Option<u32>,
    audio_system: bool,
    audio_mic: bool,
    audio_apps: Vec<(u32, Option<String>)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExportPresetFlag {
    Discord,
    YouTube,
    TikTok,
    Proxy,
}

#[derive(Debug, PartialEq)]
struct ExportArgs {
    help: bool,
    input: PathBuf,
    output: Option<PathBuf>,
    preset: ExportPresetFlag,
    plan: DiscordPlan,
    reframe: TikTokReframe,
    sdr_white_nits: f32,
    start_s: Option<f64>,
    end_s: Option<f64>,
}

#[derive(Debug, PartialEq)]
struct TrimArgs {
    help: bool,
    input: PathBuf,
    output: Option<PathBuf>,
    start_s: f64,
    end_s: f64,
    mode: TrimMode,
}

#[derive(Debug, PartialEq)]
struct LibraryArgs {
    help: bool,
    out: PathBuf,
    filter: ColorFilter,
}

#[derive(Debug, PartialEq)]
struct ScreenshotArgs {
    help: bool,
    display_id: u32,
    out: PathBuf,
    region: Option<CropRect>,
    clipboard: bool,
    sdr_white_nits: Option<f32>,
}

fn main() -> ExitCode {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    match raw.first().map(String::as_str) {
        Some("export") => {
            let args = match parse_export_args(&raw[1..]) {
                Ok(args) => args,
                Err(message) => {
                    eprintln!("error: {message}");
                    eprintln!("run `bloop export --help` for usage");
                    return ExitCode::from(2);
                }
            };
            if args.help {
                print_export_help();
                return ExitCode::SUCCESS;
            }
            return match run_export(args) {
                Ok(()) => ExitCode::SUCCESS,
                Err(code) => code,
            };
        }
        Some("trim") => {
            let args = match parse_trim_args(&raw[1..]) {
                Ok(args) => args,
                Err(message) => {
                    eprintln!("error: {message}");
                    eprintln!("run `bloop trim --help` for usage");
                    return ExitCode::from(2);
                }
            };
            if args.help {
                print_trim_help();
                return ExitCode::SUCCESS;
            }
            return match run_trim(args) {
                Ok(()) => ExitCode::SUCCESS,
                Err(code) => code,
            };
        }
        Some("library") => {
            let args = match parse_library_args(&raw[1..], default_output_dir()) {
                Ok(args) => args,
                Err(message) => {
                    eprintln!("error: {message}");
                    eprintln!("run `bloop library --help` for usage");
                    return ExitCode::from(2);
                }
            };
            if args.help {
                print_library_help();
                return ExitCode::SUCCESS;
            }
            return match run_library(args) {
                Ok(()) => ExitCode::SUCCESS,
                Err(code) => code,
            };
        }
        Some("screenshot") => {
            let args = match parse_screenshot_args(&raw[1..], default_output_dir()) {
                Ok(args) => args,
                Err(message) => {
                    eprintln!("error: {message}");
                    eprintln!("run `bloop screenshot --help` for usage");
                    return ExitCode::from(2);
                }
            };
            if args.help {
                print_screenshot_help();
                return ExitCode::SUCCESS;
            }
            return match run_screenshot(args) {
                Ok(()) => ExitCode::SUCCESS,
                Err(code) => code,
            };
        }
        _ => {}
    }

    let args = match parse_args(&raw, default_output_dir()) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("error: {message}");
            eprintln!("run `bloop --help` for usage");
            return ExitCode::from(2);
        }
    };

    if args.help {
        print_help();
        return ExitCode::SUCCESS;
    }

    if let Err(code) = run(args) {
        return code;
    }
    ExitCode::SUCCESS
}

/// Run the headless capture, encode, and hotkey loop.
fn run(args: Args) -> Result<(), ExitCode> {
    let _ = args.headless;
    bloop_platform::elevate_capture_thread();
    let source = CaptureSource::start(args.display_id, args.cap_fps).map_err(|error| {
        eprintln!("capture could not start: {error}");
        ExitCode::from(1)
    })?;
    let color = source.display_color();

    let kind = probe_encoder(&color);
    match kind {
        Some(kind) if kind.is_d3d11_hardware() => {}
        Some(kind) => {
            eprintln!("the D3D11 capture path requires a hardware encoder; this machine offered {kind:?}");
            return Err(ExitCode::from(1));
        }
        None => {
            eprintln!("no encoder can record this display; refusing to write an SDR clip");
            return Err(ExitCode::from(1));
        }
    }

    let device = source.device();
    let sdr_white_nits = list_displays()
        .into_iter()
        .find(|d| d.id == args.display_id)
        .and_then(|d| d.sdr_white_nits)
        .unwrap_or(203.0);
    let replay_ns = i64::try_from(args.replay_s)
        .ok()
        .and_then(|seconds| seconds.checked_mul(NS_PER_SEC))
        .ok_or_else(|| {
            eprintln!("replay length is too large");
            ExitCode::from(2)
        })?;

    let audio_sources = open_requested_audio(&args)?;

    let parts = PipelineParts {
        source: Box::new(source),
        audio_sources,
        encoder_factory: Box::new({
            let device = device.clone();
            move |cfg| {
                let kind = probe_encoder(&cfg.color).ok_or(EncodeError::NoEncoder)?;
                if !kind.is_d3d11_hardware() {
                    return Err(EncodeError::UnsupportedEncoder(kind));
                }
                let pool = D3d11SurfacePool::new(
                    &device,
                    cfg.width,
                    cfg.height,
                    GpuFormat::for_color(&cfg.color),
                )
                .map_err(|error| {
                    eprintln!("surface pool creation failed: {error}");
                    EncodeError::SurfacesExhausted
                })?;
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

    let mut pipeline = Pipeline::start(
        PipelineConfig {
            display_id: args.display_id,
            replay_ns,
            output_dir: args.out.clone(),
            sidecar_dir: None,
            buffer_dir: args.out.join("buffer"),
            keyframe_interval_s: DEFAULT_KEYFRAME_INTERVAL_S,
            bitrate_bps: DEFAULT_BITRATE_BPS,
            cap_fps: args.cap_fps,
            segment_ns: DEFAULT_SEGMENT_NS,
            record_preroll: false,
            merge_audio_tracks: false,
            audio_stem_gains: Vec::new(),
            encoder_load: bloop_core::encode::EncoderLoad::Balanced,
        },
        parts,
    )
    .map_err(|error| {
        eprintln!("pipeline could not start: {error}");
        ExitCode::from(1)
    })?;

    let hotkeys = start_hotkeys();
    let index_out = args.out.clone();
    let (save_tx, save_rx) = mpsc::channel::<(SaveSnapshot, Instant)>();
    let save_worker = std::thread::spawn(move || -> Result<(), ()> {
        let mut ok = true;
        while let Ok((snapshot, queued_at)) = save_rx.recv() {
            match save_clip(&snapshot.ring, snapshot.newest_ns, &snapshot.request) {
                Ok(saved) => {
                    print_saved(&saved, queued_at.elapsed());
                    index_saved_clip(&index_out, &saved, sdr_white_nits);
                }
                Err(error) => {
                    eprintln!("save failed: {error}");
                    ok = false;
                }
            }
        }
        if ok {
            Ok(())
        } else {
            Err(())
        }
    });

    let started = Instant::now();
    let mut last_status = started;
    let mut simulated_save_done = false;
    let mut loop_result: Result<(), ExitCode> = Ok(());

    loop {
        if let Some(seconds) = args.seconds {
            if started.elapsed() >= Duration::from_secs(seconds) {
                break;
            }
        }

        match pipeline.tick() {
            Ok(TickOutcome::Dropped) => pipeline.wait_for_frame(Duration::from_millis(15)),
            Ok(_) => {}
            Err(error) => {
                eprintln!("pipeline failed: {error}");
                loop_result = Err(ExitCode::from(1));
                break;
            }
        }

        if let Some((_, receiver)) = &hotkeys {
            while let Ok(action) = receiver.try_recv() {
                if let Err(code) = handle_action(
                    action,
                    &mut pipeline,
                    replay_ns,
                    &args.out,
                    started,
                    &save_tx,
                ) {
                    loop_result = Err(code);
                    break;
                }
            }
        }
        if loop_result.is_err() {
            break;
        }

        if !simulated_save_done {
            if let Some(after_s) = args.simulate_save_after_s {
                if started.elapsed() >= Duration::from_secs(after_s) {
                    simulated_save_done = true;
                    if let Err(code) = handle_action(
                        Action::SaveClip,
                        &mut pipeline,
                        replay_ns,
                        &args.out,
                        started,
                        &save_tx,
                    ) {
                        loop_result = Err(code);
                        break;
                    }
                }
            }
        }

        if last_status.elapsed() >= Duration::from_secs(1) {
            last_status = Instant::now();
            print_status(&pipeline);
        }

        for event in pipeline.take_audio_events() {
            print_audio_event(&event);
        }
    }

    drop(save_tx);
    let worker_ok = save_worker.join().is_ok_and(|res| res.is_ok());
    drop(pipeline);
    loop_result?;
    if !worker_ok {
        return Err(ExitCode::from(1));
    }

    Ok(())
}

/// Start the global hotkey listener with default M0/M5 bindings (`f13` save,
/// `f14` record, `f15` screenshot). A failure is non-fatal so `--simulate-save-after` still works.
fn start_hotkeys() -> Option<(HotkeyListener, ActionReceiver)> {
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
            parse_bind("f15").expect("default screenshot bind is valid"),
        ),
    ];

    match HotkeyListener::start(binds) {
        Ok(pair) => Some(pair),
        Err(error) => {
            eprintln!("warning: global hotkeys unavailable: {error}");
            None
        }
    }
}

/// Execute one triggered action against the running pipeline.
fn handle_action(
    action: Action,
    pipeline: &mut Pipeline,
    replay_ns: i64,
    out: &Path,
    started: Instant,
    save_tx: &mpsc::Sender<(SaveSnapshot, Instant)>,
) -> Result<(), ExitCode> {
    match action {
        Action::SaveClip => {
            let queued_at = Instant::now();
            let millis = started.elapsed().as_millis();
            let snapshot = pipeline
                .prepare_save(SaveRequest {
                    replay_ns,
                    dest_dir: out.to_path_buf(),
                    filename_stem: format!("clip-{millis}"),
                    sidecar_dir: None,
                    game: None,
                    exe_name: None,
                })
                .map_err(|error| {
                    eprintln!("save failed: {error}");
                    ExitCode::from(1)
                })?;
            save_tx.send((snapshot, queued_at)).map_err(|_| {
                eprintln!("save failed: save worker exited unexpectedly");
                ExitCode::from(1)
            })?;
        }
        Action::ToggleRecording => {
            if matches!(pipeline.state(), State::Recording) {
                let save_started = Instant::now();
                let saved = pipeline.finish_recording().map_err(|error| {
                    eprintln!("recording finish failed: {error}");
                    ExitCode::from(1)
                })?;
                print_saved(&saved, save_started.elapsed());
            } else {
                pipeline.set_recording(true).map_err(|error| {
                    eprintln!("recording start failed: {error}");
                    ExitCode::from(1)
                })?;
            }
        }
        Action::ScreenshotFull => {
            match pipeline.capture_still() {
                Ok(Some(still)) => {
                    let out_root = out.to_path_buf();
                    std::thread::spawn(move || {
                        let now_s = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
                            .unwrap_or(0);
                        let millis = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis())
                            .unwrap_or(0);
                        let dest_dir = dated_screenshot_dir(&out_root, now_s);
                        match save_screenshot(
                            &still,
                            &dest_dir,
                            &format!("shot-{millis}"),
                            None,
                            None,
                        ) {
                            Ok((saved, rendered)) => {
                                let clip_ok = copy_image_to_clipboard(
                                    rendered.width,
                                    rendered.height,
                                    &rendered.rgba,
                                    &rendered.png_bytes,
                                )
                                .is_ok();
                                index_saved_screenshot(&out_root, &saved.sdr_path);
                                println!(
                                    "screenshot={} hdr_master={} width={} height={} color={} clipboard={}",
                                    saved.sdr_path.display(),
                                    saved
                                        .hdr_master_path
                                        .as_ref()
                                        .map(|p| p.display().to_string())
                                        .unwrap_or_else(|| "none".to_string()),
                                    saved.width,
                                    saved.height,
                                    if saved.is_hdr { "hdr" } else { "sdr" },
                                    clip_ok
                                );
                            }
                            Err(err) => eprintln!("screenshot failed: {err}"),
                        }
                    });
                }
                Ok(None) => eprintln!("screenshot skipped: no frame buffered yet"),
                Err(err) => eprintln!("screenshot failed: {err}"),
            }
        }
        Action::ScreenshotRegion | Action::OpenLibrary | Action::MicControl => {}
    }
    Ok(())
}

/// Open the WASAPI audio stems requested on the command line.
fn open_requested_audio(args: &Args) -> Result<Vec<Box<dyn AudioSource>>, ExitCode> {
    let mut sources: Vec<Box<dyn AudioSource>> = Vec::new();
    if args.audio_system {
        let system = WasapiAudioSource::open_system().map_err(|error| {
            eprintln!("system loopback audio could not start: {error}");
            ExitCode::from(1)
        })?;
        sources.push(Box::new(system));
    }
    for (pid, name) in &args.audio_apps {
        let app = WasapiAudioSource::open_app(*pid, name.clone()).map_err(|error| {
            eprintln!("per-app audio loopback for pid {pid} could not start: {error}");
            ExitCode::from(1)
        })?;
        sources.push(Box::new(app));
    }
    if args.audio_mic {
        let mic = WasapiAudioSource::open_mic().map_err(|error| {
            eprintln!("microphone audio could not start: {error}");
            ExitCode::from(1)
        })?;
        sources.push(Box::new(mic));
    }
    Ok(sources)
}

/// Print an audio device-loss or recovery notice without stopping capture.
fn print_audio_event(event: &AudioEvent) {
    match event {
        AudioEvent::DeviceLost(kind) => {
            eprintln!(
                "audio stem `{}` lost its device; padding silence",
                stem_desc(kind)
            );
        }
        AudioEvent::Restored(kind) => {
            eprintln!("audio stem `{}` reconnected", stem_desc(kind));
        }
        AudioEvent::Unavailable(kind) => {
            eprintln!(
                "audio stem `{}` unavailable; padding silence",
                stem_desc(kind)
            );
        }
    }
}

fn stem_desc(kind: &StemKind) -> String {
    match kind {
        StemKind::System => "system".to_string(),
        StemKind::SystemExcludeApp { name } => format!("system (exclude {name})"),
        StemKind::Mic => "mic".to_string(),
        StemKind::App { pid, name } => format!("{name} (pid {pid})"),
    }
}

/// Print one per-second status line.
fn print_status(pipeline: &Pipeline) {
    let counters = pipeline.counters();
    println!(
        "state={} health={} captured={} delivered={} dropped_cap={} dropped_stall={}",
        state_label(pipeline.state()),
        health_label(pipeline.health()),
        counters.captured,
        counters.delivered,
        counters.dropped_cap,
        counters.dropped_stall
    );
}

/// Print one line describing a saved clip.
fn print_saved(saved: &SavedClip, elapsed: Duration) {
    let color = if saved.color.is_hdr() { "hdr" } else { "sdr" };
    println!(
        "saved={} duration_ns={} color={} truncated={} save_ms={}",
        saved.path.display(),
        saved.duration_ns,
        color,
        saved.truncated,
        elapsed.as_millis()
    );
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

/// Default clip output folder (`%USERPROFILE%\Videos\bloop`).
fn default_output_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("USERPROFILE") {
        return PathBuf::from(home).join("Videos").join("bloop");
    }
    PathBuf::from("bloop")
}

/// Parse CLI flags by hand without external crates.
fn parse_args(raw: &[String], default_out: PathBuf) -> Result<Args, String> {
    let mut args = Args {
        headless: false,
        help: false,
        display_id: 0,
        replay_s: DEFAULT_REPLAY_S,
        out: default_out,
        simulate_save_after_s: None,
        seconds: None,
        cap_fps: None,
        audio_system: false,
        audio_mic: false,
        audio_apps: Vec::new(),
    };

    let mut index = 0;
    while index < raw.len() {
        let flag = raw[index].as_str();
        match flag {
            "-h" | "--help" => {
                args.help = true;
                index += 1;
            }
            "--headless" => {
                args.headless = true;
                index += 1;
            }
            "--audio-system" => {
                args.audio_system = true;
                index += 1;
            }
            "--audio-mic" => {
                args.audio_mic = true;
                index += 1;
            }
            "--audio-app" => {
                let value = next_value(raw, &mut index, "--audio-app")?;
                let (pid_str, name) = match value.split_once(':') {
                    Some((pid_part, label)) => (pid_part, Some(label.to_string())),
                    None => (value, None),
                };
                let pid = pid_str
                    .parse::<u32>()
                    .map_err(|_| format!("invalid --audio-app pid `{value}`"))?;
                args.audio_apps.push((pid, name));
            }
            "--display" => {
                let value = next_value(raw, &mut index, "--display")?;
                args.display_id = value
                    .parse::<u32>()
                    .map_err(|_| format!("invalid --display value `{value}`"))?;
            }
            "--replay" => {
                let value = next_value(raw, &mut index, "--replay")?;
                args.replay_s = value
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --replay value `{value}`"))?;
            }
            "--out" => {
                let value = next_value(raw, &mut index, "--out")?;
                args.out = PathBuf::from(value);
            }
            "--simulate-save-after" => {
                let value = next_value(raw, &mut index, "--simulate-save-after")?;
                let secs = value
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --simulate-save-after value `{value}`"))?;
                args.simulate_save_after_s = Some(secs);
            }
            "--seconds" => {
                let value = next_value(raw, &mut index, "--seconds")?;
                let secs = value
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --seconds value `{value}`"))?;
                args.seconds = Some(secs);
            }
            "--fps" => {
                let value = next_value(raw, &mut index, "--fps")?;
                let fps = value
                    .parse::<u32>()
                    .map_err(|_| format!("invalid --fps value `{value}`"))?;
                args.cap_fps = (fps > 0).then_some(fps);
            }
            other => return Err(format!("unknown flag `{other}`")),
        }
    }

    if args.audio_system && !args.audio_apps.is_empty() {
        return Err(
            "--audio-system and --audio-app are mutually exclusive (system loopback already includes all apps)"
                .to_string(),
        );
    }

    Ok(args)
}

fn parse_screenshot_args(raw: &[String], default_out: PathBuf) -> Result<ScreenshotArgs, String> {
    let mut args = ScreenshotArgs {
        help: false,
        display_id: 0,
        out: default_out,
        region: None,
        clipboard: true,
        sdr_white_nits: None,
    };
    let mut index = 0;
    while index < raw.len() {
        match raw[index].as_str() {
            "-h" | "--help" => {
                args.help = true;
                index += 1;
            }
            "--display" => {
                let value = next_value(raw, &mut index, "--display")?;
                args.display_id = value
                    .parse::<u32>()
                    .map_err(|_| format!("invalid --display value `{value}`"))?;
            }
            "--out" => {
                args.out = PathBuf::from(next_value(raw, &mut index, "--out")?);
            }
            "--region" => {
                let value = next_value(raw, &mut index, "--region")?;
                let parts: Vec<&str> = value.split(',').collect();
                if parts.len() != 4 {
                    return Err(format!("invalid --region `{value}`, expected x,y,w,h"));
                }
                let parse_u32 = |s: &str| {
                    s.trim()
                        .parse::<u32>()
                        .map_err(|_| format!("invalid --region coordinate `{s}`"))
                };
                let rect = CropRect {
                    x: parse_u32(parts[0])?,
                    y: parse_u32(parts[1])?,
                    width: parse_u32(parts[2])?,
                    height: parse_u32(parts[3])?,
                };
                if rect.width == 0 || rect.height == 0 {
                    return Err("--region width and height must be positive".to_string());
                }
                args.region = Some(rect);
            }
            "--no-clipboard" => {
                args.clipboard = false;
                index += 1;
            }
            "--sdr-white" => {
                let value = next_value(raw, &mut index, "--sdr-white")?;
                let nits = value
                    .parse::<f32>()
                    .map_err(|_| format!("invalid --sdr-white value `{value}`"))?;
                args.sdr_white_nits = Some(nits);
            }
            other => return Err(format!("unknown flag `{other}`")),
        }
    }
    Ok(args)
}

fn next_value<'a>(raw: &'a [String], index: &mut usize, flag: &str) -> Result<&'a str, String> {
    let value = raw
        .get(*index + 1)
        .ok_or_else(|| format!("missing value after `{flag}`"))?;
    *index += 2;
    Ok(value.as_str())
}

fn print_help() {
    println!(
        "\
bloop — headless HDR/SDR replay buffer

USAGE:
    bloop --headless [OPTIONS]
    bloop export --in <file.mkv> --preset <discord|youtube|tiktok|proxy> [OPTIONS]
    bloop trim --in <file.mkv> --start <secs> --end <secs> [--mode fast|exact] [--out <file.mkv>]
    bloop screenshot [--display <id>] [--out <dir>] [--region <x,y,w,h>] [--no-clipboard]
    bloop library [--out <dir>] [--filter <all|hdr|sdr>]

OPTIONS:
    --headless                     Run without a GUI
    --display <id>                 Display id to capture (default: 0)
    --replay <seconds>             Replay window in seconds, 10..=600 (default: 45)
    --out <dir>                    Directory for clips and buffer/ (default: Videos\\bloop)
    --fps <cap>                    Maximum frame rate; 0 or omitted is uncapped
    --audio-system                 Capture desktop render loopback audio stem
    --audio-mic                    Capture default microphone audio stem
    --audio-app <pid[:name]>       Capture per-process audio stem (Win 11 20348+); repeatable
    --seconds <seconds>            Stop automatically after <seconds>
    --simulate-save-after <secs>   Test-only: trigger one SaveClip after <secs>
    -h, --help                     Print this help message

NOTES:
    Default hotkeys: F13 saves the replay window; F14 toggles recording; F15 takes a screenshot.
    In status output, `captured` includes raw WGC deliveries dropped by the
    pre-conversion rate gate under `dropped_cap`."
    );
}

fn print_screenshot_help() {
    println!(
        "\
bloop screenshot — capture a colour-accurate SDR + HDR PNG screenshot

USAGE:
    bloop screenshot [OPTIONS]

OPTIONS:
    --display <id>                 Display id to capture (default: 0)
    --out <dir>                    Library root directory (default: Videos\\bloop)
    --region <x,y,w,h>             Optional pixel crop rectangle
    --no-clipboard                 Do not copy the 8-bit sRGB image to the clipboard
    --sdr-white <nits>             Override desktop SDR white level in nits
    -h, --help                     Print this help message"
    );
}

fn print_export_help() {
    println!(
        "\
bloop export — convert an MKV master for sharing or preview

USAGE:
    bloop export --in <file.mkv> --preset <discord|youtube|tiktok|proxy> [OPTIONS]

OPTIONS:
    --in <file.mkv>                Input MKV master path
    --preset <discord|youtube|tiktok|proxy>
                                   Export preset (default: discord)
    --plan <free|nitro-basic|nitro>
                                   Discord upload plan (default: free)
    --reframe <centre-crop|blurred-bars>
                                   TikTok 9:16 reframe policy (default: centre-crop)
    --out <file.mp4>               Destination MP4 path (default: sibling file)
    --start <secs>                 Optional start timestamp in seconds
    --end <secs>                   Optional end timestamp in seconds
    --sdr-white <nits>             Desktop SDR white level in nits (default: 203)
    -h, --help                     Print this help message"
    );
}

fn print_trim_help() {
    println!(
        "\
bloop trim — cut an MKV master into a new MKV clip without modifying the original

USAGE:
    bloop trim --in <file.mkv> --start <secs> --end <secs> [OPTIONS]

OPTIONS:
    --in <file.mkv>                Input MKV master path
    --start <secs>                 Window start timestamp in seconds
    --end <secs>                   Window end timestamp in seconds
    --mode <fast|exact>            fast = keyframe-snapped stream copy (default); exact = re-encode
    --out <file.mkv>               Destination MKV path (default: sibling .trim.mkv)
    -h, --help                     Print this help message"
    );
}

fn print_library_help() {
    println!(
        "\
bloop library — scan and list clips indexed in SQLite

USAGE:
    bloop library [OPTIONS]

OPTIONS:
    --out <dir>                    Library root directory (default: Videos\\bloop)
    --filter <all|hdr|sdr>         Filter clips by colour mode (default: all)
    -h, --help                     Print this help message"
    );
}

/// Index a newly saved MKV clip into `<out>/library.db` and extract its poster thumbnail.
fn index_saved_clip(out_dir: &Path, saved: &SavedClip, sdr_white_nits: f32) {
    let db_path = out_dir.join("library.db");
    let store = match LibraryStore::open(&db_path) {
        Ok(store) => store,
        Err(error) => {
            eprintln!("warning: could not open library index: {error}");
            return;
        }
    };
    let record = match store.ingest_clip(&saved.path) {
        Ok(record) => record,
        Err(error) => {
            eprintln!("warning: could not index clip: {error}");
            return;
        }
    };
    let poster = poster_path(&out_dir.join(".cache"), record.id);
    let tonemap = TonemapConfig {
        peak_nits: record.peak_nits.unwrap_or(1000.0),
        sdr_white_nits,
        ..TonemapConfig::default()
    };
    if let Err(error) = bloop_export::extract_poster(&saved.path, &poster, record.is_hdr, &tonemap)
    {
        eprintln!("warning: poster extraction failed: {error}");
        return;
    }
    if let Err(error) = store.set_poster(record.id, &poster) {
        eprintln!("warning: could not store poster path: {error}");
    }
}

fn index_saved_screenshot(out_dir: &Path, png_path: &Path) {
    let db_path = out_dir.join("library.db");
    let store = match LibraryStore::open(&db_path) {
        Ok(store) => store,
        Err(error) => {
            eprintln!("warning: could not open library index: {error}");
            return;
        }
    };
    if let Err(error) = store.ingest_screenshot(png_path) {
        eprintln!("warning: could not index screenshot: {error}");
    }
}

fn parse_export_args(raw: &[String]) -> Result<ExportArgs, String> {
    let mut help = false;
    let mut input: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;
    let mut preset = ExportPresetFlag::Discord;
    let mut plan = DiscordPlan::Free;
    let mut reframe = TikTokReframe::CentreCrop;
    let mut sdr_white_nits = 203.0_f32;
    let mut start_s: Option<f64> = None;
    let mut end_s: Option<f64> = None;

    let mut index = 0;
    while index < raw.len() {
        match raw[index].as_str() {
            "-h" | "--help" => {
                help = true;
                index += 1;
            }
            "--in" => {
                input = Some(PathBuf::from(next_value(raw, &mut index, "--in")?));
            }
            "--out" => {
                output = Some(PathBuf::from(next_value(raw, &mut index, "--out")?));
            }
            "--preset" => {
                let value = next_value(raw, &mut index, "--preset")?;
                preset = match value {
                    "discord" => ExportPresetFlag::Discord,
                    "youtube" => ExportPresetFlag::YouTube,
                    "tiktok" => ExportPresetFlag::TikTok,
                    "proxy" => ExportPresetFlag::Proxy,
                    other => return Err(format!("unknown --preset `{other}`")),
                };
            }
            "--plan" => {
                let value = next_value(raw, &mut index, "--plan")?;
                plan = match value {
                    "free" => DiscordPlan::Free,
                    "nitro-basic" => DiscordPlan::NitroBasic,
                    "nitro" => DiscordPlan::Nitro,
                    other => return Err(format!("unknown --plan `{other}`")),
                };
            }
            "--reframe" => {
                let value = next_value(raw, &mut index, "--reframe")?;
                reframe = match value {
                    "centre-crop" | "center-crop" => TikTokReframe::CentreCrop,
                    "blurred-bars" => TikTokReframe::BlurredBars,
                    other => return Err(format!("unknown --reframe `{other}`")),
                };
            }
            "--sdr-white" => {
                let value = next_value(raw, &mut index, "--sdr-white")?;
                sdr_white_nits = value
                    .parse::<f32>()
                    .map_err(|_| format!("invalid --sdr-white value `{value}`"))?;
            }
            "--start" => {
                let value = next_value(raw, &mut index, "--start")?;
                start_s = Some(
                    value
                        .parse::<f64>()
                        .map_err(|_| format!("invalid --start value `{value}`"))?,
                );
            }
            "--end" => {
                let value = next_value(raw, &mut index, "--end")?;
                end_s = Some(
                    value
                        .parse::<f64>()
                        .map_err(|_| format!("invalid --end value `{value}`"))?,
                );
            }
            other => return Err(format!("unknown flag `{other}`")),
        }
    }

    if help {
        return Ok(ExportArgs {
            help: true,
            input: PathBuf::new(),
            output: None,
            preset,
            plan,
            reframe,
            sdr_white_nits,
            start_s,
            end_s,
        });
    }

    let input = input.ok_or_else(|| "missing required `--in <file.mkv>`".to_string())?;
    Ok(ExportArgs {
        help: false,
        input,
        output,
        preset,
        plan,
        reframe,
        sdr_white_nits,
        start_s,
        end_s,
    })
}

fn parse_trim_args(raw: &[String]) -> Result<TrimArgs, String> {
    let mut help = false;
    let mut input: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;
    let mut start_s: Option<f64> = None;
    let mut end_s: Option<f64> = None;
    let mut mode = TrimMode::Fast;

    let mut index = 0;
    while index < raw.len() {
        match raw[index].as_str() {
            "-h" | "--help" => {
                help = true;
                index += 1;
            }
            "--in" => {
                input = Some(PathBuf::from(next_value(raw, &mut index, "--in")?));
            }
            "--out" => {
                output = Some(PathBuf::from(next_value(raw, &mut index, "--out")?));
            }
            "--start" => {
                let value = next_value(raw, &mut index, "--start")?;
                start_s = Some(
                    value
                        .parse::<f64>()
                        .map_err(|_| format!("invalid --start value `{value}`"))?,
                );
            }
            "--end" => {
                let value = next_value(raw, &mut index, "--end")?;
                end_s = Some(
                    value
                        .parse::<f64>()
                        .map_err(|_| format!("invalid --end value `{value}`"))?,
                );
            }
            "--mode" => {
                let value = next_value(raw, &mut index, "--mode")?;
                mode = match value {
                    "fast" => TrimMode::Fast,
                    "exact" => TrimMode::Exact,
                    other => return Err(format!("unknown --mode `{other}`")),
                };
            }
            other => return Err(format!("unknown flag `{other}`")),
        }
    }

    if help {
        return Ok(TrimArgs {
            help: true,
            input: PathBuf::new(),
            output: None,
            start_s: 0.0,
            end_s: 0.0,
            mode,
        });
    }

    let input = input.ok_or_else(|| "missing required `--in <file.mkv>`".to_string())?;
    let start_s = start_s.ok_or_else(|| "missing required `--start <secs>`".to_string())?;
    let end_s = end_s.ok_or_else(|| "missing required `--end <secs>`".to_string())?;
    Ok(TrimArgs {
        help: false,
        input,
        output,
        start_s,
        end_s,
        mode,
    })
}

fn parse_library_args(raw: &[String], default_out: PathBuf) -> Result<LibraryArgs, String> {
    let mut args = LibraryArgs {
        help: false,
        out: default_out,
        filter: ColorFilter::All,
    };
    let mut index = 0;
    while index < raw.len() {
        match raw[index].as_str() {
            "-h" | "--help" => {
                args.help = true;
                index += 1;
            }
            "--out" => {
                args.out = PathBuf::from(next_value(raw, &mut index, "--out")?);
            }
            "--filter" => {
                let value = next_value(raw, &mut index, "--filter")?;
                args.filter = match value {
                    "all" => ColorFilter::All,
                    "hdr" => ColorFilter::Hdr,
                    "sdr" => ColorFilter::Sdr,
                    other => return Err(format!("unknown --filter `{other}`")),
                };
            }
            other => return Err(format!("unknown flag `{other}`")),
        }
    }
    Ok(args)
}

fn run_export(args: ExportArgs) -> Result<(), ExitCode> {
    let probe = probe_media(&args.input).map_err(|error| {
        eprintln!("export failed: {error}");
        ExitCode::from(1)
    })?;
    let suffix = match args.preset {
        ExportPresetFlag::Discord => "discord",
        ExportPresetFlag::YouTube => "youtube",
        ExportPresetFlag::TikTok => "tiktok",
        ExportPresetFlag::Proxy => "proxy",
    };
    let out_path = args.output.unwrap_or_else(|| {
        let stem = args
            .input
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("clip");
        args.input.with_file_name(format!("{stem}.{suffix}.mp4"))
    });
    let tonemap = TonemapConfig {
        sdr_white_nits: args.sdr_white_nits,
        ..TonemapConfig::default()
    };

    let range = if args.start_s.is_some() || args.end_s.is_some() {
        let start = args.start_s.unwrap_or(0.0);
        let end = args.end_s.unwrap_or(probe.duration_s);
        let parsed = TrimRange::new(start, end)
            .and_then(|r| r.clamped_to(probe.duration_s))
            .map_err(|error| {
                eprintln!("export failed: {error}");
                ExitCode::from(2)
            })?;
        Some(parsed)
    } else {
        None
    };
    let effective_duration_s = range.map_or(probe.duration_s, |r| r.duration_s());

    match args.preset {
        ExportPresetFlag::Proxy => {
            generate_proxy(&args.input, &out_path, probe.is_hdr, &tonemap).map_err(|error| {
                eprintln!("proxy generation failed: {error}");
                ExitCode::from(1)
            })?;
            let bytes = std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
            println!(
                "exported={} bytes={} duration_s={:.3}",
                out_path.display(),
                bytes,
                probe.duration_s
            );
        }
        ExportPresetFlag::Discord => {
            let caps = UploadCapTable::default();
            let audio_bps = if probe.audio_streams == 0 {
                0
            } else {
                DEFAULT_AUDIO_BPS
            };
            let fit = compute_fit(effective_duration_s, caps.cap_for(&args.plan), audio_bps);
            println!(
                "fit usable_bytes={} native_fit_s={:.1} step_down_fit_s={:.1} floor_fit_s={:.1} fits={}",
                fit.usable_bytes,
                fit.native_fit_s,
                fit.step_down_fit_s,
                fit.floor_fit_s,
                fit.fits_whole_clip
            );
            let res = export_clip_range(
                &args.input,
                &out_path,
                &ExportPreset::Discord {
                    plan: args.plan,
                    caps,
                    tonemap,
                    audio: AudioMixOptions::default(),
                },
                range,
            )
            .map_err(|error| {
                eprintln!("export failed: {error}");
                ExitCode::from(1)
            })?;
            println!(
                "exported={} bytes={} duration_s={:.3}",
                res.path.display(),
                res.bytes,
                res.duration_s
            );
        }
        ExportPresetFlag::YouTube => {
            let res = export_clip_range(
                &args.input,
                &out_path,
                &ExportPreset::YouTube {
                    passthrough_hdr: true,
                    tonemap,
                    audio: AudioMixOptions::default(),
                },
                range,
            )
            .map_err(|error| {
                eprintln!("export failed: {error}");
                ExitCode::from(1)
            })?;
            println!(
                "exported={} bytes={} duration_s={:.3}",
                res.path.display(),
                res.bytes,
                res.duration_s
            );
        }
        ExportPresetFlag::TikTok => {
            let res = export_clip_range(
                &args.input,
                &out_path,
                &ExportPreset::TikTok {
                    reframe: args.reframe,
                    tonemap,
                    audio: AudioMixOptions::default(),
                },
                range,
            )
            .map_err(|error| {
                eprintln!("export failed: {error}");
                ExitCode::from(1)
            })?;
            println!(
                "exported={} bytes={} duration_s={:.3}",
                res.path.display(),
                res.bytes,
                res.duration_s
            );
        }
    }
    Ok(())
}

fn run_trim(args: TrimArgs) -> Result<(), ExitCode> {
    let range = TrimRange::new(args.start_s, args.end_s).map_err(|error| {
        eprintln!("trim failed: {error}");
        ExitCode::from(2)
    })?;
    let out_path = args
        .output
        .unwrap_or_else(|| default_trimmed_path(&args.input));
    let res = trim_clip(&args.input, &out_path, range, args.mode).map_err(|error| {
        eprintln!("trim failed: {error}");
        ExitCode::from(1)
    })?;
    println!(
        "trimmed={} mode={} start_s={:.3} duration_s={:.3} bytes={}",
        res.path.display(),
        res.mode.as_str(),
        res.actual_start_s,
        res.duration_s,
        res.bytes
    );
    Ok(())
}

fn run_library(args: LibraryArgs) -> Result<(), ExitCode> {
    let db_path = args.out.join("library.db");
    let store = LibraryStore::open(&db_path).map_err(|error| {
        eprintln!("library failed: {error}");
        ExitCode::from(1)
    })?;
    let report = store.scan_dir(&args.out).map_err(|error| {
        eprintln!("scan failed: {error}");
        ExitCode::from(1)
    })?;
    println!("scan added={} removed={}", report.added, report.removed);

    let clips = store.list_clips(args.filter).map_err(|error| {
        eprintln!("list failed: {error}");
        ExitCode::from(1)
    })?;
    for clip in clips {
        let color = if clip.is_hdr { "hdr" } else { "sdr" };
        let proxy = match clip.proxy_status {
            ProxyStatus::Pending => "pending",
            ProxyStatus::Ready => "ready",
            ProxyStatus::Failed => "failed",
        };
        let duration_s = clip.duration_ns as f64 / 1_000_000_000.0;
        println!(
            "id={} color={} duration_s={:.3} proxy={} path={}",
            clip.id,
            color,
            duration_s,
            proxy,
            clip.path.display()
        );
    }
    Ok(())
}

fn run_screenshot(args: ScreenshotArgs) -> Result<(), ExitCode> {
    let still = capture_one_shot_still(args.display_id).map_err(|error| {
        eprintln!("screenshot capture failed: {error}");
        ExitCode::from(1)
    })?;
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0);
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let dest_dir = dated_screenshot_dir(&args.out, now_s);
    let tonemap_override = args.sdr_white_nits.map(|sdr_white_nits| TonemapConfig {
        peak_nits: still.color.peak_nits.unwrap_or(1000.0),
        sdr_white_nits,
        ..TonemapConfig::default()
    });
    let (saved, rendered) = save_screenshot(
        &still,
        &dest_dir,
        &format!("shot-{millis}"),
        args.region,
        tonemap_override,
    )
    .map_err(|error| {
        eprintln!("screenshot save failed: {error}");
        ExitCode::from(1)
    })?;

    let mut copied = false;
    if args.clipboard {
        match copy_image_to_clipboard(
            rendered.width,
            rendered.height,
            &rendered.rgba,
            &rendered.png_bytes,
        ) {
            Ok(()) => copied = true,
            Err(error) => eprintln!("warning: clipboard copy failed: {error}"),
        }
    }

    index_saved_screenshot(&args.out, &saved.sdr_path);

    println!(
        "screenshot={} hdr_master={} width={} height={} color={} clipboard={}",
        saved.sdr_path.display(),
        saved
            .hdr_master_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "none".to_string()),
        saved.width,
        saved.height,
        if saved.is_hdr { "hdr" } else { "sdr" },
        copied
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn parses_headless_flags() {
        let parsed = parse_args(
            &strings(&[
                "--headless",
                "--display",
                "1",
                "--replay",
                "30",
                "--out",
                "C:\\clips",
                "--simulate-save-after",
                "12",
                "--seconds",
                "15",
                "--fps",
                "60",
            ]),
            PathBuf::from("fallback"),
        )
        .expect("valid flags parse");

        assert!(parsed.headless);
        assert!(!parsed.help);
        assert_eq!(parsed.display_id, 1);
        assert_eq!(parsed.replay_s, 30);
        assert_eq!(parsed.out, PathBuf::from("C:\\clips"));
        assert_eq!(parsed.simulate_save_after_s, Some(12));
        assert_eq!(parsed.seconds, Some(15));
        assert_eq!(parsed.cap_fps, Some(60));
    }

    #[test]
    fn rejects_unknown_and_incomplete_flags() {
        assert!(parse_args(&strings(&["--nope"]), PathBuf::from("out")).is_err());
        assert!(parse_args(&strings(&["--display"]), PathBuf::from("out")).is_err());
        assert!(parse_args(&strings(&["--fps", "abc"]), PathBuf::from("out")).is_err());
    }

    #[test]
    fn zero_fps_is_uncapped() {
        let parsed =
            parse_args(&strings(&["--fps", "0"]), PathBuf::from("out")).expect("parses fps=0");
        assert_eq!(parsed.cap_fps, None);
    }

    #[test]
    fn parses_audio_flags_and_enforces_mutual_exclusion() {
        let simple = parse_args(
            &strings(&["--audio-system", "--audio-mic"]),
            PathBuf::from("out"),
        )
        .expect("simple audio mode parses");
        assert!(simple.audio_system);
        assert!(simple.audio_mic);
        assert!(simple.audio_apps.is_empty());

        let advanced = parse_args(
            &strings(&[
                "--audio-app",
                "1234:Discord",
                "--audio-app",
                "5678",
                "--audio-mic",
            ]),
            PathBuf::from("out"),
        )
        .expect("advanced per-app mode parses");
        assert!(!advanced.audio_system);
        assert!(advanced.audio_mic);
        assert_eq!(
            advanced.audio_apps,
            vec![(1234, Some("Discord".to_string())), (5678, None)]
        );

        let conflict = parse_args(
            &strings(&["--audio-system", "--audio-app", "1234"]),
            PathBuf::from("out"),
        );
        assert!(
            conflict.is_err(),
            "system loopback and per-app stems must be mutually exclusive"
        );
    }

    #[test]
    fn parses_export_and_library_subcommands() {
        let exp = parse_export_args(&strings(&[
            "--in",
            "D:\\clips\\test.mkv",
            "--preset",
            "discord",
            "--plan",
            "nitro-basic",
            "--sdr-white",
            "240",
            "--start",
            "1.5",
            "--end",
            "11.5",
        ]))
        .expect("export subcommand parses");
        assert_eq!(exp.input, PathBuf::from("D:\\clips\\test.mkv"));
        assert_eq!(exp.preset, ExportPresetFlag::Discord);
        assert_eq!(exp.plan, DiscordPlan::NitroBasic);
        assert!((exp.sdr_white_nits - 240.0).abs() < 1e-4);
        assert_eq!(exp.start_s, Some(1.5));
        assert_eq!(exp.end_s, Some(11.5));

        let trim = parse_trim_args(&strings(&[
            "--in",
            "D:\\clips\\test.mkv",
            "--start",
            "2.0",
            "--end",
            "9.5",
            "--mode",
            "exact",
        ]))
        .expect("trim subcommand parses");
        assert_eq!(trim.input, PathBuf::from("D:\\clips\\test.mkv"));
        assert_eq!(trim.start_s, 2.0);
        assert_eq!(trim.end_s, 9.5);
        assert_eq!(trim.mode, TrimMode::Exact);

        let lib = parse_library_args(
            &strings(&["--out", "D:\\clips", "--filter", "hdr"]),
            PathBuf::from("fallback"),
        )
        .expect("library subcommand parses");
        assert_eq!(lib.out, PathBuf::from("D:\\clips"));
        assert_eq!(lib.filter, ColorFilter::Hdr);

        let shot = parse_screenshot_args(
            &strings(&[
                "--display",
                "1",
                "--out",
                "D:\\shots",
                "--region",
                "100,200,800,600",
                "--no-clipboard",
                "--sdr-white",
                "240",
            ]),
            PathBuf::from("fallback"),
        )
        .expect("screenshot subcommand parses");
        assert_eq!(shot.display_id, 1);
        assert_eq!(shot.out, PathBuf::from("D:\\shots"));
        assert_eq!(
            shot.region,
            Some(CropRect {
                x: 100,
                y: 200,
                width: 800,
                height: 600,
            })
        );
        assert!(!shot.clipboard);
        assert_eq!(shot.sdr_white_nits, Some(240.0));

        let tt = parse_export_args(&strings(&[
            "--in",
            "D:\\clips\\test.mkv",
            "--preset",
            "tiktok",
            "--reframe",
            "blurred-bars",
        ]))
        .expect("tiktok export subcommand parses");
        assert_eq!(tt.preset, ExportPresetFlag::TikTok);
        assert_eq!(tt.reframe, TikTokReframe::BlurredBars);
        assert!(parse_export_args(&strings(&[
            "--in",
            "D:\\clips\\test.mkv",
            "--preset",
            "tiktok",
            "--reframe",
            "stretch",
        ]))
        .is_err());

        assert!(parse_screenshot_args(&strings(&["--region", "1,2,3"]), PathBuf::from("x")).is_err());
        assert!(
            parse_screenshot_args(&strings(&["--region", "1,2,0,10"]), PathBuf::from("x")).is_err()
        );
    }
}
