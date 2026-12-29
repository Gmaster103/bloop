//! In-memory synthesized PCM sound cues played asynchronously via WinMM.
//!
//! Zero external `.wav` assets are shipped. Playback uses a dedicated single
//! daemon thread calling `PlaySoundW(..., SND_MEMORY | SND_SYNC | SND_NODEFAULT)`
//! so callers never block and the heap WAV buffer stays alive for the exact
//! duration of playback (avoiding `SND_ASYNC` use-after-free).

use std::f32::consts::PI;
use std::sync::{mpsc, OnceLock};
use std::thread;

use windows::core::PCWSTR;
use windows::Win32::Media::Audio::{PlaySoundW, SND_MEMORY, SND_NODEFAULT, SND_SYNC};

const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: u16 = 1;
const BITS_PER_SAMPLE: u16 = 16;

/// Subtle synthesized feedback cues for capture events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoundCue {
    SaveClip,
    RecordingStart,
    RecordingStop,
    Screenshot,
    MicMute,
    MicUnmute,
}

impl SoundCue {
    /// Parse a cue identifier from IPC strings.
    pub fn from_id(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "recording_start" | "rec_start" => SoundCue::RecordingStart,
            "recording_stop" | "rec_stop" => SoundCue::RecordingStop,
            "screenshot" | "shot" => SoundCue::Screenshot,
            "mic_mute" | "mute" => SoundCue::MicMute,
            "mic_unmute" | "unmute" => SoundCue::MicUnmute,
            _ => SoundCue::SaveClip,
        }
    }
}

/// Synthesize a 48 kHz mono 16-bit PCM RIFF/WAVE cue scaled by `volume` (`0.0..=1.0`).
pub fn synthesize_cue_wav(cue: SoundCue, volume: f32) -> Vec<u8> {
    let gain = if volume.is_finite() {
        volume.clamp(0.0, 1.0)
    } else {
        0.0
    };

    let samples: Vec<i16> = match cue {
        SoundCue::SaveClip => render_save_clip(gain),
        SoundCue::RecordingStart => render_recording_start(gain),
        SoundCue::RecordingStop => render_recording_stop(gain),
        SoundCue::Screenshot => render_screenshot(gain),
        SoundCue::MicMute => render_mic_mute(gain),
        SoundCue::MicUnmute => render_mic_unmute(gain),
    };

    encode_wav_pcm16(&samples, SAMPLE_RATE, CHANNELS)
}

/// Play a synthesized cue asynchronously on the shared daemon player thread.
/// Non-blocking: drops the cue silently if playback is already saturated.
pub fn play_sound_cue(cue: SoundCue, volume: f32) {
    if !volume.is_finite() || volume <= 0.0 {
        return;
    }
    let wav = synthesize_cue_wav(cue, volume);
    let _ = player_tx().try_send(wav);
}

fn player_tx() -> &'static mpsc::SyncSender<Vec<u8>> {
    static TX: OnceLock<mpsc::SyncSender<Vec<u8>>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(4);
        let _ = thread::Builder::new()
            .name("bloop-sound-cue".to_string())
            .spawn(move || {
                while let Ok(wav) = rx.recv() {
                    // SAFETY: `wav` remains alive and immutable for the entire synchronous
                    // `PlaySoundW` call with `SND_MEMORY | SND_SYNC | SND_NODEFAULT`.
                    unsafe {
                        let _ = PlaySoundW(
                            PCWSTR(wav.as_ptr().cast::<u16>()),
                            None,
                            SND_MEMORY | SND_SYNC | SND_NODEFAULT,
                        );
                    }
                }
            });
        tx
    })
}

fn render_save_clip(gain: f32) -> Vec<i16> {
    // Pleasant short double-bloop rising chime (~190 ms total).
    let mut out = Vec::with_capacity((SAMPLE_RATE as usize * 190) / 1000);
    append_tone(&mut out, 587.33, 68, 0.006, 0.025, 0.42 * gain); // D5
    append_silence(&mut out, 22);
    append_tone(&mut out, 880.0, 100, 0.006, 0.045, 0.46 * gain); // A5
    out
}

fn render_recording_start(gain: f32) -> Vec<i16> {
    // Crisp rising two-step tone (~125 ms total).
    let mut out = Vec::with_capacity((SAMPLE_RATE as usize * 125) / 1000);
    append_glide(&mut out, 523.25, 698.46, 125, 0.008, 0.045, 0.40 * gain); // C5 -> F5
    out
}

fn render_recording_stop(gain: f32) -> Vec<i16> {
    // Crisp falling tone (~135 ms total).
    let mut out = Vec::with_capacity((SAMPLE_RATE as usize * 135) / 1000);
    append_glide(&mut out, 659.25, 440.0, 135, 0.008, 0.055, 0.40 * gain); // E5 -> A4
    out
}

fn render_mic_mute(gain: f32) -> Vec<i16> {
    // Subtle short descending pip (~70 ms).
    let mut out = Vec::with_capacity((SAMPLE_RATE as usize * 70) / 1000);
    append_glide(&mut out, 466.16, 329.63, 70, 0.005, 0.030, 0.30 * gain); // Bb4 -> E4
    out
}

fn render_mic_unmute(gain: f32) -> Vec<i16> {
    // Subtle short rising pip (~70 ms).
    let mut out = Vec::with_capacity((SAMPLE_RATE as usize * 70) / 1000);
    append_glide(&mut out, 392.00, 587.33, 70, 0.005, 0.030, 0.30 * gain); // G4 -> D5
    out
}

fn render_screenshot(gain: f32) -> Vec<i16> {
    // Quiet crisp camera shutter tick (~48 ms total).
    let total = (SAMPLE_RATE as usize * 48) / 1000;
    let mut out = Vec::with_capacity(total);
    let sr = SAMPLE_RATE as f32;
    let mut lfsr = 0xACE1_u32;
    for i in 0..total {
        let t = i as f32 / sr;
        // Deterministic pseudo-noise burst for mechanical click character.
        let bit = (lfsr ^ (lfsr >> 2) ^ (lfsr >> 3) ^ (lfsr >> 5)) & 1;
        lfsr = (lfsr >> 1) | (bit << 15);
        let noise = ((lfsr & 0xFF) as f32 / 127.5) - 1.0;

        let tick_env = (-t * 140.0).exp();
        let body = (2.0 * PI * 1850.0 * t).sin() * (-t * 110.0).exp();
        let click = noise * 0.25 * tick_env + body * 0.75;
        let sample = (click * 0.36 * gain).clamp(-1.0, 1.0);
        out.push((sample * i16::MAX as f32).round() as i16);
    }
    out
}

fn append_silence(out: &mut Vec<i16>, duration_ms: usize) {
    let count = (SAMPLE_RATE as usize * duration_ms) / 1000;
    out.extend(std::iter::repeat_n(0_i16, count));
}

fn append_tone(
    out: &mut Vec<i16>,
    freq_hz: f32,
    duration_ms: usize,
    attack_s: f32,
    release_s: f32,
    amp: f32,
) {
    let frames = (SAMPLE_RATE as usize * duration_ms) / 1000;
    let sr = SAMPLE_RATE as f32;
    let total_s = frames as f32 / sr;
    for i in 0..frames {
        let t = i as f32 / sr;
        let env = smooth_env(t, total_s, attack_s, release_s);
        let wave = (2.0 * PI * freq_hz * t).sin() + 0.14 * (4.0 * PI * freq_hz * t).sin();
        let sample = (wave * env * amp * 0.85).clamp(-1.0, 1.0);
        out.push((sample * i16::MAX as f32).round() as i16);
    }
}

fn append_glide(
    out: &mut Vec<i16>,
    start_hz: f32,
    end_hz: f32,
    duration_ms: usize,
    attack_s: f32,
    release_s: f32,
    amp: f32,
) {
    let frames = (SAMPLE_RATE as usize * duration_ms) / 1000;
    let sr = SAMPLE_RATE as f32;
    let total_s = frames as f32 / sr;
    let mut phase = 0.0_f32;
    for i in 0..frames {
        let t = i as f32 / sr;
        let frac = (t / total_s).clamp(0.0, 1.0);
        let freq = start_hz + (end_hz - start_hz) * frac;
        phase += 2.0 * PI * freq / sr;
        let env = smooth_env(t, total_s, attack_s, release_s);
        let wave = phase.sin();
        let sample = (wave * env * amp).clamp(-1.0, 1.0);
        out.push((sample * i16::MAX as f32).round() as i16);
    }
}

fn smooth_env(t: f32, total_s: f32, attack_s: f32, release_s: f32) -> f32 {
    let atk = if attack_s > 0.0 && t < attack_s {
        0.5 * (1.0 - (PI * (t / attack_s)).cos())
    } else {
        1.0
    };
    let rem = total_s - t;
    let rel = if release_s > 0.0 && rem < release_s {
        0.5 * (1.0 - (PI * (rem.max(0.0) / release_s)).cos())
    } else {
        1.0
    };
    atk * rel
}

fn encode_wav_pcm16(samples: &[i16], sample_rate: u32, channels: u16) -> Vec<u8> {
    let byte_rate = sample_rate * u32::from(channels) * u32::from(BITS_PER_SAMPLE / 8);
    let block_align = channels * (BITS_PER_SAMPLE / 8);
    let data_bytes = (samples.len() * 2) as u32;
    let riff_size = 36u32.saturating_add(data_bytes);

    let mut wav = Vec::with_capacity(44 + samples.len() * 2);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_size.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&channels.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&block_align.to_le_bytes());
    wav.extend_from_slice(&BITS_PER_SAMPLE.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());
    for &sample in samples {
        wav.extend_from_slice(&sample.to_le_bytes());
    }
    wav
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm_samples(wav: &[u8]) -> Vec<i16> {
        wav[44..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| i16::from_le_bytes(*c))
            .collect()
    }

    #[test]
    fn synthesizes_valid_wav_headers_and_distinct_waveforms() {
        let cues = [
            SoundCue::SaveClip,
            SoundCue::RecordingStart,
            SoundCue::RecordingStop,
            SoundCue::Screenshot,
            SoundCue::MicMute,
            SoundCue::MicUnmute,
        ];
        let mut payloads = Vec::new();
        for cue in cues {
            let wav = synthesize_cue_wav(cue, 0.4);
            assert!(wav.len() > 44);
            assert_eq!(&wav[0..4], b"RIFF");
            assert_eq!(&wav[8..12], b"WAVE");
            assert_eq!(&wav[36..40], b"data");
            let data_len = u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize;
            assert_eq!(data_len, wav.len() - 44);
            let samples = pcm_samples(&wav);
            let max_abs = samples
                .iter()
                .map(|s| s.unsigned_abs())
                .max()
                .unwrap_or(0);
            assert!(max_abs > 500, "cue {cue:?} should be audible at 0.4 volume");
            assert!(max_abs <= i16::MAX as u16);
            payloads.push(wav);
        }

        // All four cues must differ from each other.
        for i in 0..payloads.len() {
            for j in (i + 1)..payloads.len() {
                assert_ne!(payloads[i], payloads[j], "cues {i} and {j} must be distinct");
            }
        }
    }

    #[test]
    fn volume_zero_produces_exact_silence_and_scales_monotonically() {
        let silent = synthesize_cue_wav(SoundCue::SaveClip, 0.0);
        assert!(pcm_samples(&silent).iter().all(|&s| s == 0));

        let quiet = pcm_samples(&synthesize_cue_wav(SoundCue::SaveClip, 0.2))
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap();
        let loud = pcm_samples(&synthesize_cue_wav(SoundCue::SaveClip, 0.8))
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap();
        assert!(loud > quiet, "expected loud ({loud}) > quiet ({quiet})");
    }
}
