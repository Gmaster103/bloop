//! End-to-end M0 spike test: launch the `bloop` binary headless, buffer
//! live display frames, trigger a save, and verify the resulting MKV clip
//! decodes cleanly with the display's colour transfer tags intact.

use std::path::{Path, PathBuf};
use std::process::Command;

use bloop_platform::list_displays;

#[test]
fn ten_seconds_of_capture_yields_a_playable_hdr_clip() {
    let out = temp_dir("e2e");
    let status = Command::new(env!("CARGO_BIN_EXE_bloop"))
        .args(["--headless", "--display", "0", "--replay", "10", "--out"])
        .arg(&out)
        .args([
            "--simulate-save-after",
            "12",
            "--seconds",
            "15",
            "--fps",
            "30",
        ])
        .status()
        .expect("bloop runs");
    assert!(status.success(), "bloop exited with {status}");

    let clips: Vec<PathBuf> = std::fs::read_dir(&out)
        .expect("read output directory")
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("mkv"))
        .collect();
    assert_eq!(
        clips.len(),
        1,
        "expected exactly one .mkv in {}, found {clips:?}",
        out.display()
    );

    let (duration, color_transfer) = probe_clip(&clips[0]);
    assert!(
        (9.9..=11.1).contains(&duration),
        "clip is {duration}s, wanted 10 s plus at most one keyframe interval"
    );

    let display_is_hdr = list_displays()
        .iter()
        .any(|display| display.id == 0 && display.color.is_hdr());
    let expected_trc = if display_is_hdr { "smpte2084" } else { "bt709" };
    assert_eq!(color_transfer, expected_trc);

    let decode = Command::new(ffmpeg_tool("ffmpeg"))
        .args(["-v", "error", "-i"])
        .arg(&clips[0])
        .args(["-fps_mode", "passthrough", "-enc_time_base", "-1", "-f", "null", "-"])
        .output()
        .expect("run ffmpeg decode check");
    assert_eq!(decode.status.code(), Some(0));
    assert!(
        decode.stderr.is_empty(),
        "decode errors: {}",
        String::from_utf8_lossy(&decode.stderr)
    );
}

fn ffmpeg_tool(name: &str) -> PathBuf {
    let env_key = if name == "ffprobe" {
        "FFPROBE_PATH"
    } else {
        "FFMPEG_PATH"
    };
    if let Ok(explicit) = std::env::var(env_key) {
        return PathBuf::from(explicit);
    }
    if let Ok(dir) = std::env::var("FFMPEG_DIR") {
        let candidate = PathBuf::from(dir).join("bin").join(format!("{name}.exe"));
        if candidate.exists() {
            return candidate;
        }
    }
    PathBuf::from(name)
}

fn probe_clip(path: &Path) -> (f64, String) {
    let output = Command::new(ffmpeg_tool("ffprobe"))
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "format=duration:stream=color_transfer",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(path)
        .output()
        .expect("run ffprobe");
    assert!(
        output.status.success(),
        "ffprobe failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let text = String::from_utf8_lossy(&output.stdout);
    let mut duration = None;
    let mut color_transfer = None;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("duration=") {
            duration = value.trim().parse::<f64>().ok();
        } else if let Some(value) = line.strip_prefix("color_transfer=") {
            color_transfer = Some(value.trim().to_string());
        }
    }

    (
        duration.unwrap_or_else(|| panic!("missing duration in ffprobe output:\n{text}")),
        color_transfer
            .unwrap_or_else(|| panic!("missing color_transfer in ffprobe output:\n{text}")),
    )
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("bloop-cli-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the output directory");
    dir
}
