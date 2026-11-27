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
use bloop_hotkeys::{parse_bind, Action, ActionReceiver, HotkeyListener};
use bloop_platform::{CaptureSource, D3d11SurfacePool, WasapiAudioSource};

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

fn main() -> ExitCode {
    let raw: Vec<String> = std::env::args().skip(1).collect();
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
    let source = CaptureSource::start(args.display_id, args.cap_fps).map_err(|error| {
        eprintln!("capture could not start: {error}");
        ExitCode::from(1)
    })?;
    let color = source.display_color();

    let kind = probe_encoder(&color);
    match kind {
        Some(kind) if kind.is_nvenc() => {}
        Some(kind) => {
            eprintln!("the D3D11 capture path supports NVENC only; this machine offered {kind:?}");
            return Err(ExitCode::from(1));
        }
        None => {
            eprintln!("no encoder can record this display; refusing to write an SDR clip");
            return Err(ExitCode::from(1));
        }
    }

    let device = source.device();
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
                if !kind.is_nvenc() {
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
            buffer_dir: args.out.join("buffer"),
            keyframe_interval_s: DEFAULT_KEYFRAME_INTERVAL_S,
            bitrate_bps: DEFAULT_BITRATE_BPS,
            cap_fps: args.cap_fps,
            segment_ns: DEFAULT_SEGMENT_NS,
        },
        parts,
    )
    .map_err(|error| {
        eprintln!("pipeline could not start: {error}");
        ExitCode::from(1)
    })?;

    let hotkeys = start_hotkeys();
    let (save_tx, save_rx) = mpsc::channel::<(SaveSnapshot, Instant)>();
    let save_worker = std::thread::spawn(move || -> Result<(), ()> {
        let mut ok = true;
        while let Ok((snapshot, queued_at)) = save_rx.recv() {
            match save_clip(&snapshot.ring, snapshot.newest_ns, &snapshot.request) {
                Ok(saved) => print_saved(&saved, queued_at.elapsed()),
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
            Ok(TickOutcome::Dropped) => std::thread::sleep(Duration::from_millis(1)),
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

/// Start the global hotkey listener with default M0 bindings (`f13` save,
/// `f14` record). A failure is non-fatal so `--simulate-save-after` still works.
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
        Action::ScreenshotFull | Action::ScreenshotRegion | Action::OpenLibrary => {}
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
    Default hotkeys: F13 saves the replay window; F14 toggles recording.
    In status output, `captured` includes raw WGC deliveries dropped by the
    pre-conversion rate gate under `dropped_cap`."
    );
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
}
