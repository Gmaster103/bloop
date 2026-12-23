//! The encoder is the last stage that can ruin the picture: a wrong profile or a
//! missing colour tag produces a file that plays, looks wrong, and cannot be
//! fixed downstream. These tests therefore check the bitstream that actually
//! comes out — its tags, its keyframes, and whether ffmpeg can decode it — not
//! just that packets were produced.

use std::path::{Path, PathBuf};
use std::process::Command;

use ffmpeg_next as ffmpeg;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, D3D11_BIND_RENDER_TARGET, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_P010, DXGI_SAMPLE_DESC};

use bloop_core::color::ColorInfo;
use bloop_core::encode::{
    probe_encoder, D3d11Encoder, EncodeError, EncoderConfig, EncoderKind, Frame, FrameHandle,
    GpuFormat, VideoEncoder,
};
use bloop_core::mux::{MuxConfig, SegmentWriter};
use bloop_platform::device::{share_texture, DeviceHandle};
use bloop_platform::surface::D3d11SurfacePool;

const WIDTH: u32 = 640;
const HEIGHT: u32 = 360;
/// Thirty frames a second, so frame 30 lands exactly on one second.
const FPS: u64 = 30;

/// The whole point of the encoder: a 10-bit HDR configuration must come out as a
/// Main 10, BT.2020/PQ-tagged bitstream that a decoder can read from beginning to
/// end. Any deviation here is a clip that looks washed out or over-saturated.
#[test]
fn sixty_frames_of_p010_produce_a_decodable_hdr_bitstream() {
    let color = ColorInfo::hdr_pq_2020(1000.0);
    let kind = probe_encoder(&color).expect("this machine has a 10-bit encoder");
    assert_eq!(
        kind,
        EncoderKind::HevcNvenc,
        "the plan is written for this machine's NVENC"
    );

    let device = DeviceHandle::get().expect("a device");
    let cfg = EncoderConfig {
        width: WIDTH,
        height: HEIGHT,
        color,
        bitrate_bps: 8_000_000,
        keyframe_interval_s: 1,
        cap_fps: Some(FPS as u32),
        source_fps: FPS as u32,
        load: bloop_core::encode::EncoderLoad::Balanced,
    };
    let mut encoder =
        D3d11Encoder::new(device.lease(), Box::new(pool(&device, &color)), kind, &cfg)
            .expect("the encoder opens");

    let params = encoder.stream_params();
    assert_eq!(params.id(), ffmpeg::codec::Id::HEVC);
    // SAFETY: the parameters own a live AVCodecParameters for `encoder`'s life.
    let raw = unsafe { &*params.as_ptr() };
    assert_eq!(
        raw.format,
        ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_P010LE as i32,
        "the muxer needs the software format, not AV_PIX_FMT_D3D11"
    );
    assert_eq!(
        raw.color_primaries,
        ffmpeg::ffi::AVColorPrimaries::AVCOL_PRI_BT2020
    );
    assert_eq!(
        raw.color_trc,
        ffmpeg::ffi::AVColorTransferCharacteristic::AVCOL_TRC_SMPTE2084
    );
    assert_eq!(
        raw.color_space,
        ffmpeg::ffi::AVColorSpace::AVCOL_SPC_BT2020_NCL
    );
    assert_eq!(raw.color_range, ffmpeg::ffi::AVColorRange::AVCOL_RANGE_MPEG);

    let mut packets = Vec::new();
    // A fresh texture per frame is deliberate: NVENC keeps only four texture
    // registrations, so without the surface pool this fails around frame three
    // with `EncodePicture failed: invalid param`.
    for i in 0..60u64 {
        let texture = p010_texture(&device, 0x3ff, 0x200);
        let frame = Frame {
            pts_ns: i as i64 * 1_000_000_000 / FPS as i64,
            handle: FrameHandle {
                raw: texture.as_raw(),
                device: device.pointer(),
                width: WIDTH,
                height: HEIGHT,
                format: GpuFormat::P010,
                owner: Some(share_texture(texture)),
            },
        };
        encoder.submit(&frame).expect("the frame is accepted");
        encoder
            .drain_into(&mut |packet| {
                packets.push(packet.clone());
                Ok(())
            })
            .expect("packets drain");
    }

    encoder.flush().expect("the encoder flushes");
    encoder
        .drain_into(&mut |packet| {
            packets.push(packet.clone());
            Ok(())
        })
        .expect("the tail drains");

    assert!(packets.len() >= 60, "only {} packets", packets.len());
    assert!(packets[0].is_key(), "the first packet must be a keyframe");
    assert!(
        packets.iter().filter(|packet| packet.is_key()).count() >= 2,
        "a one-second GOP must produce more than one keyframe over two seconds"
    );

    let path = segment_path("hdr");
    remux(&mut encoder, &color, &packets, &path);
    decode_with_ffmpeg(&path);
    let _ = std::fs::remove_file(&path);
}

/// The ring buffer cuts clips at keyframes, so a requested keyframe that never
/// arrives would make every save start earlier than asked.
#[test]
fn a_requested_keyframe_becomes_an_idr() {
    let color = ColorInfo::hdr_pq_2020(1000.0);
    let kind = probe_encoder(&color).expect("this machine has a 10-bit encoder");
    let device = DeviceHandle::get().expect("a device");
    let cfg = EncoderConfig {
        width: WIDTH,
        height: HEIGHT,
        color,
        bitrate_bps: 8_000_000,
        // Long enough that no periodic keyframe can be mistaken for the forced one.
        keyframe_interval_s: 10,
        cap_fps: Some(FPS as u32),
        source_fps: FPS as u32,
        load: bloop_core::encode::EncoderLoad::Balanced,
    };
    let mut encoder =
        D3d11Encoder::new(device.lease(), Box::new(pool(&device, &color)), kind, &cfg)
            .expect("the encoder opens");

    let mut packets = Vec::new();
    let drain = |encoder: &mut D3d11Encoder, packets: &mut Vec<ffmpeg::Packet>| {
        encoder
            .drain_into(&mut |packet| {
                packets.push(packet.clone());
                Ok(())
            })
            .expect("packets drain");
    };

    for i in 0..5u64 {
        submit_blank(&device, &mut encoder, i);
        drain(&mut encoder, &mut packets);
    }
    encoder.request_keyframe();
    for i in 5..10u64 {
        submit_blank(&device, &mut encoder, i);
        drain(&mut encoder, &mut packets);
    }

    let sixth_pts = 5 * 1_000_000_000 / FPS as i64;
    encoder.flush().expect("the encoder flushes");
    drain(&mut encoder, &mut packets);
    let keys = packets
        .iter()
        .map(|packet| (packet.pts(), packet.is_key()))
        .collect::<Vec<_>>();
    let before = keys
        .iter()
        .filter(|(pts, key)| *key && pts.is_none_or(|pts| pts < sixth_pts))
        .count();
    let after = keys
        .iter()
        .filter(|(pts, key)| *key && pts.is_some_and(|pts| pts >= sixth_pts))
        .count();
    assert_eq!(
        after, 1,
        "exactly the requested frame must start a GOP; packets: {keys:?}"
    );
    assert_eq!(
        before, 1,
        "only the opening frame may be a keyframe; a long GOP must not add one; packets: {keys:?}"
    );
}

/// An 8-bit encoder cannot carry HDR: refusing is the only honest answer, and it
/// must be refused before anything is opened.
#[test]
fn an_hdr_config_is_refused_by_an_eight_bit_encoder() {
    let device = DeviceHandle::get().expect("a device");
    let cfg = EncoderConfig {
        width: WIDTH,
        height: HEIGHT,
        color: ColorInfo::hdr_pq_2020(1000.0),
        bitrate_bps: 8_000_000,
        keyframe_interval_s: 1,
        cap_fps: Some(30),
        source_fps: 30,
        load: bloop_core::encode::EncoderLoad::Balanced,
    };
    match D3d11Encoder::new(
        device.lease(),
        Box::new(pool(&device, &cfg.color)),
        EncoderKind::H264Nvenc,
        &cfg,
    ) {
        Err(EncodeError::HdrUnsupported(EncoderKind::H264Nvenc)) => {}
        other => panic!(
            "an 8-bit encoder must refuse HDR, got {:?}",
            other.err().map(|error| error.to_string())
        ),
    }
}

/// The encoder is built for one layout; an NV12 surface handed to a P010 encoder
/// would be read as garbage, so the mismatch has to be an error.
#[test]
fn a_frame_in_the_wrong_layout_is_refused() {
    let color = ColorInfo::hdr_pq_2020(1000.0);
    let kind = probe_encoder(&color).expect("this machine has a 10-bit encoder");
    let device = DeviceHandle::get().expect("a device");
    let cfg = EncoderConfig {
        width: WIDTH,
        height: HEIGHT,
        color,
        bitrate_bps: 8_000_000,
        keyframe_interval_s: 1,
        cap_fps: Some(FPS as u32),
        source_fps: FPS as u32,
        load: bloop_core::encode::EncoderLoad::Balanced,
    };
    let mut encoder =
        D3d11Encoder::new(device.lease(), Box::new(pool(&device, &color)), kind, &cfg)
            .expect("the encoder opens");

    let texture = p010_texture(&device, 0x3ff, 0x200);
    let frame = Frame {
        pts_ns: 0,
        handle: FrameHandle {
            raw: texture.as_raw(),
            device: device.pointer(),
            width: WIDTH,
            height: HEIGHT,
            format: GpuFormat::Nv12,
            owner: Some(share_texture(texture)),
        },
    };
    match encoder.submit(&frame) {
        Err(EncodeError::FrameFormat {
            expected: GpuFormat::P010,
            got: GpuFormat::Nv12,
        }) => {}
        other => panic!("a mismatched layout must be refused, got {other:?}"),
    }
}

// --- helpers --------------------------------------------------------------

/// The surfaces the encoder copies frames into.
fn pool(device: &DeviceHandle, color: &ColorInfo) -> D3d11SurfacePool {
    D3d11SurfacePool::new(device, WIDTH, HEIGHT, GpuFormat::for_color(color))
        .expect("a surface pool")
}

fn submit_blank(device: &DeviceHandle, encoder: &mut D3d11Encoder, index: u64) {
    let texture = p010_texture(device, 0x200, 0x200);
    let frame = Frame {
        pts_ns: index as i64 * 1_000_000_000 / FPS as i64,
        handle: FrameHandle {
            raw: texture.as_raw(),
            device: device.pointer(),
            width: WIDTH,
            height: HEIGHT,
            format: GpuFormat::P010,
            owner: Some(share_texture(texture)),
        },
    };
    encoder.submit(&frame).expect("the frame is accepted");
}

/// A solid P010 surface. NVENC will only take a texture it can render into, which
/// is why the bind flag is not optional here.
fn p010_texture(device: &DeviceHandle, y_code: u16, uv_code: u16) -> ID3D11Texture2D {
    let luma_row: Vec<u8> = std::iter::repeat_n(y_code << 6, WIDTH as usize)
        .flat_map(|word| word.to_le_bytes())
        .collect();
    let mut bytes = Vec::with_capacity((WIDTH * HEIGHT * 3 / 2) as usize);
    for _ in 0..HEIGHT {
        bytes.extend_from_slice(&luma_row);
    }
    let chroma_row: Vec<u8> =
        std::iter::repeat_n([uv_code << 6, uv_code << 6], (WIDTH / 2) as usize)
            .flatten()
            .flat_map(|word| word.to_le_bytes())
            .collect();
    for _ in 0..HEIGHT / 2 {
        bytes.extend_from_slice(&chroma_row);
    }

    let desc = D3D11_TEXTURE2D_DESC {
        Width: WIDTH,
        Height: HEIGHT,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_P010,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let initial = D3D11_SUBRESOURCE_DATA {
        pSysMem: bytes.as_ptr().cast(),
        SysMemPitch: WIDTH * 2,
        SysMemSlicePitch: 0,
    };

    let mut texture: Option<ID3D11Texture2D> = None;
    // SAFETY: the description and the initial data describe the same buffer,
    // which outlives the call.
    unsafe {
        device
            .d3d_device()
            .CreateTexture2D(&desc, Some(&initial), Some(&mut texture))
            .expect("create a P010 texture");
    }
    texture.expect("a P010 texture")
}

fn segment_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("bloop-{name}-{}.mkv", std::process::id()))
}

/// Write the packets out through the real segment writer, so the file also
/// proves the encoder's parameters satisfy the muxer's colour check.
fn remux(encoder: &mut D3d11Encoder, color: &ColorInfo, packets: &[ffmpeg::Packet], path: &Path) {
    let cfg = MuxConfig {
        color: *color,
        params: encoder.stream_params().clone(),
        time_base: ffmpeg::Rational(1, 1_000_000_000),
        audio: Vec::new(),
    };
    let mut writer = SegmentWriter::create(path.to_path_buf(), cfg).expect("the segment opens");
    for packet in packets {
        writer.write_packet(packet).expect("the packet is written");
    }
    writer.finalize().expect("the segment finalizes");
}

/// Let the FFmpeg CLI decode the whole file. Empty stderr means no warnings about
/// colour, timestamps or bit depth either, which is the strictest reading.
fn decode_with_ffmpeg(path: &Path) {
    let output = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-f", "null", "-"])
        .output()
        .expect("ffmpeg is on PATH");
    assert!(
        output.status.success(),
        "ffmpeg could not decode {}: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "ffmpeg complained about the file: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
