//! Hardware qualification for the NVENC/CUDA backend. Every test needs an
//! NVIDIA GPU with NVENC and is ignored by default. Decoding uses the system
//! `ffmpeg`/`ffprobe` with software decoders. Run them serially:
//!
//! ```text
//! cargo test -p amaterasu-encode --features linux-nvenc-cuda nvenc_cuda_gpu -- --ignored --test-threads=1
//! ```
//!
//! The DMA-BUF test allocates on `AMATERASU_TEST_RENDER_NODE` (default
//! `/dev/dri/renderD128`), which must be the NVIDIA GPU's render node.
use super::{
    codec::Codec,
    runtime::{
        Encoder, TestBuffer, amaterasu_nvcuda_test_allocate_gbm, amaterasu_nvcuda_test_cuda_frame,
        amaterasu_nvcuda_test_release_cuda_frame, amaterasu_nvcuda_test_release_gbm,
    },
};
use crate::{
    input::GpuInput,
    layout,
    model::{Configuration, EncoderDescription, Packet},
    sessions::Sessions,
};
use amaterasu_abi::{STATUS_OK, Status};
use amaterasu_media::*;
use serde_json::Value;
use std::{
    ffi::{CString, c_void},
    path::PathBuf,
    process::Command,
    time::{Duration, Instant},
};

const WIDTH: u32 = 640;
const HEIGHT: u32 = 360;
const FRAMES: u64 = 30;
const SECOND_IDR: u64 = 15;
/// Top and bottom halves of every synthetic frame, as 0x00RRGGBB.
const TOP_XRGB: u32 = 0x00c0_4020;
const BOTTOM_XRGB: u32 = 0x0020_80e0;

#[test]
#[ignore = "requires NVIDIA NVENC; measures an isolated synthetic frame, not a live stream"]
fn nvenc_cuda_gpu_reports_measured_session_timing_through_sdk() {
    use amaterasu_abi::{AbiHeader, BorrowedBytes, NativeInterface, NativeInterfaceQuery};
    use std::sync::{Arc, Mutex};
    let description = published().into_iter().next().unwrap();
    let codec = Codec::from_clsid(&description.identity.clsid).unwrap();
    let mut sessions = Sessions::new(true);
    let opened = sessions
        .open(
            "timing-test",
            description.identity,
            configuration(codec, ColorMode::Bt709Limited),
            None,
            true,
        )
        .unwrap();
    let id = opened["session_id"].as_u64().unwrap();
    let shared = Arc::new(Mutex::new(sessions));
    let registration = crate::native::Registration::new(shared.clone());
    let query = NativeInterfaceQuery {
        header: AbiHeader::of::<NativeInterfaceQuery>(),
        interface_major: 1,
        min_minor: ENCODER_TIMING_INTERFACE_MINOR,
        min_size: std::mem::size_of::<EncoderApiV1_3>() as u32,
    };
    let mut pointer: *const NativeInterface = std::ptr::null();
    // SAFETY: this factory implements the encoder contract; descriptor, pixels,
    // and sink storage remain live through each synchronous call until release.
    unsafe {
        assert_eq!(
            registration.factory.bind.unwrap()(
                registration.factory.context,
                BorrowedBytes::new(b"timing-test"),
                &query,
                &mut pointer
            ),
            STATUS_OK
        );
        let api = &*pointer.cast::<EncoderApi>();
        assert_eq!(
            amaterasu_module_sdk::media::encoder_timing(api, id)
                .unwrap()
                .unwrap()
                .completed_frames,
            0
        );
        let mut bytes = vec![16u8; (WIDTH * HEIGHT) as usize];
        bytes.resize((WIDTH * HEIGHT * 3 / 2) as usize, 128);
        let frame = CpuFrame {
            width: WIDTH,
            height: HEIGHT,
            format: PIXEL_NV12,
            stride: WIDTH,
            data: bytes.as_ptr(),
            len: bytes.len(),
            timestamp_us: 1000,
            sequence: 1,
        };
        assert_eq!((api.submit)(api.base.context, id, &frame, 1), STATUS_OK);
        let mut packets: Vec<(u32, Vec<u8>)> = Vec::new();
        let sink = PacketSink {
            context: (&mut packets as *mut Vec<(u32, Vec<u8>)>).cast(),
            write: collect_packet,
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let status = (api.receive)(api.base.context, id, sink);
            if status == STATUS_OK {
                break;
            }
            assert!(
                matches!(status, MEDIA_PENDING | MEDIA_BUSY),
                "receive {status}"
            );
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        let timing = amaterasu_module_sdk::media::encoder_timing(api, id)
            .unwrap()
            .unwrap();
        assert_eq!(timing.completed_frames, 1);
        timing.validate().unwrap();
        assert!(!packets[0].1.is_empty());
        eprintln!(
            "real NVENC timing: {}",
            serde_json::to_string(&timing).unwrap()
        );
        api.base.release.unwrap()(api.base.context);
    }
    shared.lock().unwrap().close("timing-test", id).unwrap();
}

fn published() -> Vec<EncoderDescription> {
    let published = super::descriptions();
    assert!(!published.is_empty(), "no NVENC/CUDA encoder was published");
    published
}

fn configuration(codec: Codec, color_mode: ColorMode) -> Configuration {
    let codec = match codec {
        Codec::H264 => VideoCodec::H264,
        Codec::Hevc => VideoCodec::Hevc,
        Codec::Av1 => VideoCodec::Av1,
    };
    let mut configuration: Configuration = serde_json::from_value(serde_json::json!({
        "width": WIDTH, "height": HEIGHT, "fps": 30, "bitrate": 4_000_000,
        "max_reference_frames": 1
    }))
    .unwrap();
    configuration.codec = codec;
    configuration.color_mode = color_mode;
    configuration
}

fn bgra_frame() -> Vec<u8> {
    let mut bytes = Vec::with_capacity((WIDTH * HEIGHT * 4) as usize);
    for row in 0..HEIGHT {
        let xrgb = if row < HEIGHT / 2 {
            TOP_XRGB
        } else {
            BOTTOM_XRGB
        };
        for _ in 0..WIDTH {
            bytes.extend_from_slice(&xrgb.to_le_bytes());
        }
    }
    bytes
}

/// CPU reference Y, Cb, Cr for one solid colour.
fn expected_yuv(xrgb: u32, mode: ColorMode) -> [u8; 3] {
    let block: Vec<u8> = (0..4).flat_map(|_| xrgb.to_le_bytes()).collect();
    let nv12 = layout::bgra(&block, 2, 2, 8, mode).unwrap();
    [nv12[0], nv12[4], nv12[5]]
}

fn encode_cpu_frames(codec: Codec, mode: ColorMode, nv12_input: bool) -> Vec<Packet> {
    encode_cpu_configuration(codec, mode, nv12_input, configuration(codec, mode))
}

fn encode_cpu_configuration(
    codec: Codec,
    mode: ColorMode,
    nv12_input: bool,
    configuration: Configuration,
) -> Vec<Packet> {
    let description = published()
        .into_iter()
        .find(|entry| entry.codec == codec.token())
        .unwrap_or_else(|| panic!("{} is not published", codec.token()));
    let mut encoder = Encoder::open(&description.identity, &configuration)
        .unwrap_or_else(|error| panic!("{error}: {:?}", super::last_open_failure()));
    let bgra = bgra_frame();
    let nv12 = layout::bgra(
        &bgra,
        WIDTH as usize,
        HEIGHT as usize,
        (WIDTH * 4) as usize,
        mode,
    )
    .unwrap();
    // Collect output between submissions, as the session worker does, so the
    // bounded packet queue never fills.
    let mut packets = Vec::new();
    for frame in 0..FRAMES {
        let timestamp = (frame * 333_333) as i64;
        let force = frame == 0 || frame == SECOND_IDR;
        if nv12_input {
            encoder.submit(nv12.clone(), timestamp, force).unwrap();
        } else {
            encoder
                .submit_gpu(GpuInput::Bgra(bgra.clone()), timestamp, force)
                .unwrap();
        }
        packets.extend(std::iter::from_fn(|| encoder.receive().unwrap()));
    }
    encoder.drain().unwrap();
    packets.extend(std::iter::from_fn(|| encoder.receive().unwrap()));
    packets
}

fn assert_packet_sequence(packets: &[Packet]) {
    assert_eq!(packets.len() as u64, FRAMES);
    for (index, packet) in packets.iter().enumerate() {
        let expected_key = index == 0 || index as u64 == SECOND_IDR;
        assert_eq!(packet.keyframe, expected_key, "packet {index}");
        assert_eq!(packet.timestamp_100ns, index as i64 * 333_333);
    }
}

fn stream_file(codec: Codec, label: &str, packets: impl IntoIterator<Item = Vec<u8>>) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "amaterasu-nvenc-cuda-{}-{label}-{}.bin",
        codec.token(),
        std::process::id()
    ));
    let bytes: Vec<u8> = packets.into_iter().flatten().collect();
    std::fs::write(&path, bytes).unwrap();
    path
}

fn demuxer(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => "h264",
        Codec::Hevc => "hevc",
        Codec::Av1 => "obu",
    }
}

fn probe(codec: Codec, path: &PathBuf) -> Value {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_streams",
            "-of",
            "json",
            "-f",
            demuxer(codec),
        ])
        .arg(path)
        .output()
        .expect("ffprobe must be installed");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    report["streams"][0].clone()
}

fn assert_stream_signal(codec: Codec, mode: ColorMode, stream: &Value) {
    let (space, range) = match mode {
        ColorMode::Bt601Limited => ("smpte170m", "tv"),
        ColorMode::Bt601Full => ("smpte170m", "pc"),
        ColorMode::Bt709Limited => ("bt709", "tv"),
        ColorMode::Bt709Full => ("bt709", "pc"),
    };
    assert_eq!(stream["width"], WIDTH, "{stream}");
    assert_eq!(stream["height"], HEIGHT, "{stream}");
    // FFmpeg may report full-range 4:2:0 as the legacy yuvj420p format.
    assert!(
        matches!(stream["pix_fmt"].as_str(), Some("yuv420p" | "yuvj420p")),
        "{stream}"
    );
    assert_eq!(stream["color_space"], space, "{stream}");
    assert_eq!(stream["color_primaries"], space, "{stream}");
    assert_eq!(
        stream["color_transfer"],
        if space == "bt709" {
            "bt709"
        } else {
            "smpte170m"
        },
        "{stream}"
    );
    assert_eq!(stream["color_range"], range, "{stream}");
    let profile = stream["profile"].as_str().unwrap_or_default();
    match codec {
        Codec::H264 => {
            assert!(profile.contains("Baseline"), "{stream}");
            // FFprobe 9 no longer reports `refs`; older versions still do.
            if !stream["refs"].is_null() {
                assert_eq!(stream["refs"], 1, "{stream}");
            }
        }
        Codec::Hevc | Codec::Av1 => assert_eq!(profile, "Main", "{stream}"),
    }
    assert_eq!(stream["has_b_frames"].as_u64().unwrap_or(0), 0, "{stream}");
}

/// Reads `max_num_ref_frames` from every H.264 SPS with FFmpeg's
/// trace_headers bitstream filter, independent of ffprobe's stream fields.
fn h264_reference_frame_limits(path: &PathBuf) -> Vec<u64> {
    let output = Command::new("ffmpeg")
        .args(["-v", "trace", "-f", "h264", "-i"])
        .arg(path)
        .args(["-c", "copy", "-bsf:v", "trace_headers", "-f", "null", "-"])
        .output()
        .expect("ffmpeg must be installed");
    assert!(output.status.success());
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter(|line| line.contains(" max_num_ref_frames "))
        .filter_map(|line| line.rsplit("= ").next()?.trim().parse().ok())
        .collect()
}

/// Decodes with a software decoder and returns raw I420 frames.
fn decode(codec: Codec, path: &PathBuf) -> Vec<Vec<u8>> {
    let mut command = Command::new("ffmpeg");
    command.args(["-v", "error", "-f", demuxer(codec)]);
    if codec == Codec::Av1 {
        command.args(["-c:v", "libdav1d"]);
    }
    let output = command
        .arg("-i")
        .arg(path)
        .args(["-f", "rawvideo", "-pix_fmt", "yuv420p", "-"])
        .output()
        .expect("ffmpeg must be installed");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let frame_bytes = (WIDTH * HEIGHT * 3 / 2) as usize;
    assert_eq!(output.stdout.len() % frame_bytes, 0);
    output
        .stdout
        .chunks(frame_bytes)
        .map(<[u8]>::to_vec)
        .collect()
}

/// Mean Y, U, V over rows [first, last) of a decoded I420 frame.
fn region_mean(frame: &[u8], first_row: u32, last_row: u32) -> [f64; 3] {
    let (width, height) = (WIDTH as usize, HEIGHT as usize);
    let luma: Vec<u8> = (first_row as usize..last_row as usize)
        .flat_map(|row| frame[row * width..][..width].iter().copied())
        .collect();
    let chroma_rows = first_row as usize / 2..last_row as usize / 2;
    let plane = |offset: usize| -> Vec<u8> {
        chroma_rows
            .clone()
            .flat_map(|row| {
                frame[offset + row * width / 2..][..width / 2]
                    .iter()
                    .copied()
            })
            .collect()
    };
    let mean = |values: Vec<u8>| {
        values.iter().map(|value| f64::from(*value)).sum::<f64>() / values.len() as f64
    };
    [
        mean(luma),
        mean(plane(width * height)),
        mean(plane(width * height + width * height / 4)),
    ]
}

/// Compares the halves away from the boundary with the CPU reference.
fn assert_decoded_colours(frames: &[Vec<u8>], mode: ColorMode) {
    assert_decoded_frame_colours(frames, mode, FRAMES);
}

fn assert_decoded_frame_colours(frames: &[Vec<u8>], mode: ColorMode, expected: u64) {
    assert_eq!(frames.len() as u64, expected);
    let last = frames.last().unwrap();
    for (rows, xrgb) in [
        ((16, HEIGHT / 2 - 16), TOP_XRGB),
        ((HEIGHT / 2 + 16, HEIGHT - 16), BOTTOM_XRGB),
    ] {
        let measured = region_mean(last, rows.0, rows.1);
        let expected = expected_yuv(xrgb, mode);
        for (plane, (measured, expected)) in measured.iter().zip(expected).enumerate() {
            assert!(
                (measured - f64::from(expected)).abs() <= 4.0,
                "{mode:?} rows {rows:?} plane {plane}: decoded {measured:.1}, expected {expected}"
            );
        }
    }
}

#[test]
#[ignore = "requires an NVIDIA GPU with NVENC"]
fn nvenc_cuda_gpu_publishes_codecs_with_cpu_input() {
    for description in published() {
        eprintln!(
            "{} {} {:?} {:?}",
            description.identity.clsid,
            description
                .identity
                .hardware_url
                .as_deref()
                .unwrap_or_default(),
            description.capabilities.inputs,
            (
                description.capabilities.max_width,
                description.capabilities.max_height
            )
        );
        assert!(description.capabilities.inputs.contains(&"cpu"));
    }
}

#[test]
#[ignore = "requires NVIDIA GPU with NVENC CUDA stream support"]
fn nvenc_cuda_gpu_enables_ordered_conversion_stream() {
    let description = published().into_iter().next().unwrap();
    let codec = Codec::from_clsid(&description.identity.clsid).unwrap();
    let encoder = Encoder::open(
        &description.identity,
        &configuration(codec, ColorMode::Bt709Limited),
    )
    .expect("NVENC open failed");
    assert!(
        encoder.stream_ordering_enabled(),
        "driver did not accept the CUDA IO stream"
    );
}

#[test]
#[ignore = "requires an NVIDIA GPU with NVENC"]
fn nvenc_cuda_gpu_encodes_synthetic_frames_that_ffmpeg_decodes() {
    let published = published();
    for codec in Codec::ALL {
        if !published.iter().any(|entry| entry.codec == codec.token()) {
            eprintln!("skipping {}: not supported by this GPU", codec.token());
            continue;
        }
        let cases = [
            (ColorMode::Bt709Limited, false),
            (ColorMode::Bt709Full, false),
            (ColorMode::Bt601Limited, false),
            (ColorMode::Bt601Full, false),
            (ColorMode::Bt709Limited, true),
        ];
        for (mode, nv12_input) in cases {
            let label = format!("{mode:?}-{}", if nv12_input { "nv12" } else { "bgra" });
            let packets = encode_cpu_frames(codec, mode, nv12_input);
            assert_packet_sequence(&packets);
            let path = stream_file(
                codec,
                &label,
                packets.into_iter().map(|packet| packet.bytes),
            );
            assert_stream_signal(codec, mode, &probe(codec, &path));
            if codec == Codec::H264 {
                let limits = h264_reference_frame_limits(&path);
                assert!(!limits.is_empty() && limits.iter().all(|limit| *limit == 1));
            }
            assert_decoded_colours(&decode(codec, &path), mode);
            std::fs::remove_file(path).unwrap();
        }
    }
}

struct GbmBuffer(TestBuffer);

impl GbmBuffer {
    fn allocate() -> Self {
        Self::allocate_size(WIDTH, HEIGHT)
    }

    fn allocate_size(width: u32, height: u32) -> Self {
        Self::allocate_rgb(
            width,
            height,
            TOP_XRGB,
            BOTTOM_XRGB,
            u32::from_le_bytes(*b"XR24"),
        )
    }

    fn allocate_rgb(width: u32, height: u32, top: u32, bottom: u32, fourcc: u32) -> Self {
        let node = std::env::var("AMATERASU_TEST_RENDER_NODE")
            .unwrap_or_else(|_| "/dev/dri/renderD128".into());
        let node = CString::new(node).unwrap();
        let mut buffer = TestBuffer {
            device: std::ptr::null_mut(),
            buffer: std::ptr::null_mut(),
            render_fd: -1,
            dmabuf_fd: -1,
            pitch: 0,
            offset: 0,
            modifier: 0,
        };
        // SAFETY: test-only allocation into a live record released by Drop.
        let result = unsafe {
            amaterasu_nvcuda_test_allocate_gbm(
                node.as_ptr(),
                width,
                height,
                top,
                bottom,
                fourcc,
                &mut buffer,
            )
        };
        assert_eq!(result, 0, "GBM allocation failed");
        Self(buffer)
    }

    fn frame(&self, sequence: u64) -> DmaBufFrame {
        let mut planes = [DmaBufPlane::UNUSED; DMABUF_MAX_PLANES];
        planes[0] = DmaBufPlane {
            fd: self.0.dmabuf_fd,
            acquire_fence_fd: -1,
            offset: self.0.offset,
            pitch: self.0.pitch,
        };
        DmaBufFrame {
            width: WIDTH,
            height: HEIGHT,
            fourcc: u32::from_le_bytes(*b"XR24"),
            plane_count: 1,
            modifier: self.0.modifier,
            planes,
            color: DMABUF_COLOR_SRGB,
            reserved: 0,
            timestamp_us: sequence * 33_333,
            sequence,
        }
    }
}

impl Drop for GbmBuffer {
    fn drop(&mut self) {
        // SAFETY: releases the record allocated in `allocate` exactly once.
        unsafe { amaterasu_nvcuda_test_release_gbm(&mut self.0) };
    }
}

#[test]
#[ignore = "requires NVIDIA NVENC and a ten-bit GBM render target"]
fn nvenc_cuda_gpu_tone_maps_leased_pq_frames_for_sdr_clients() {
    let codec = Codec::Hevc;
    let mode = ColorMode::Bt709Limited;
    let description = published()
        .into_iter()
        .find(|entry| entry.codec == codec.token())
        .expect("no NVENC HEVC encoder");
    let mut sessions = Sessions::new(true);
    let opened = sessions
        .open(
            "gpu-test",
            description.identity,
            configuration(codec, mode),
            None,
            false,
        )
        .unwrap();
    let id = opened["session_id"].as_u64().unwrap();
    let fourcc = u32::from_le_bytes(*b"AR30");
    // Full-range PQ code 594 is approximately 203 nits (HDR reference white).
    let white = (594 << 20) | (594 << 10) | 594;
    let buffer = GbmBuffer::allocate_rgb(WIDTH, HEIGHT, 0, white, fourcc);
    let mut frame = buffer.frame(1);
    frame.fourcc = fourcc;
    frame.color = DMABUF_COLOR_BT2020_PQ;
    let counted = CountedLease {
        references: std::cell::Cell::new(0),
        peak: std::cell::Cell::new(0),
    };
    let lease = DmaBufFrameLease {
        frame,
        context: std::ptr::from_ref(&counted).cast_mut().cast(),
        retain: Some(counted_retain),
        release: Some(counted_release),
    };
    // SAFETY: the owned GBM allocation and callback state outlive encoding.
    assert_eq!(
        unsafe { sessions.submit_dmabuf_leased("gpu-test", id, &lease, 1) },
        STATUS_OK
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while sessions.drain("gpu-test", id) == MEDIA_BUSY {
        assert!(Instant::now() < deadline);
    }
    let mut packets: Vec<(u32, Vec<u8>)> = Vec::new();
    let sink = PacketSink {
        context: (&mut packets as *mut Vec<(u32, Vec<u8>)>).cast(),
        write: collect_packet,
    };
    while !packets
        .iter()
        .any(|(flags, _)| flags & FLAG_END_OF_STREAM != 0)
    {
        // SAFETY: the sink and callback state are live through this call.
        let status = unsafe { sessions.receive("gpu-test", id, sink) };
        assert!(
            matches!(status, STATUS_OK | MEDIA_PENDING),
            "receive {status}"
        );
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert_eq!(counted.peak.get(), 1);
    assert_eq!(counted.references.get(), 0);
    let path = stream_file(
        codec,
        "pq-to-sdr",
        packets
            .into_iter()
            .filter_map(|(flags, bytes)| (flags & FLAG_END_OF_STREAM == 0).then_some(bytes)),
    );
    assert_stream_signal(codec, mode, &probe(codec, &path));
    let decoded = decode(codec, &path);
    assert_eq!(decoded.len(), 1);
    std::fs::remove_file(path).unwrap();
    let black = region_mean(&decoded[0], 32, 128);
    let white = region_mean(&decoded[0], HEIGHT - 128, HEIGHT - 32);
    assert!((14.0..=18.0).contains(&black[0]), "{black:?}");
    assert!((219.0..=229.0).contains(&white[0]), "{white:?}");
    for chroma in black[1..].iter().chain(&white[1..]) {
        assert!((126.0..=130.0).contains(chroma), "{black:?}, {white:?}");
    }
}

unsafe extern "C" fn collect_packet(context: *mut c_void, packet: *const EncodedPacket) -> Status {
    // SAFETY: the test passes a live Vec as context and the session passes a
    // packet valid for this call; the bytes are copied before returning.
    let (packets, packet) = unsafe { (&mut *context.cast::<Vec<(u32, Vec<u8>)>>(), &*packet) };
    let bytes = if packet.len == 0 {
        Vec::new()
    } else {
        // SAFETY: data/len describe the borrowed packet for this call.
        unsafe { std::slice::from_raw_parts(packet.data, packet.len) }.to_vec()
    };
    packets.push((packet.flags, bytes));
    STATUS_OK
}

#[test]
#[ignore = "requires an NVIDIA GPU with NVENC and a GBM render node on it"]
fn nvenc_cuda_gpu_imports_a_gbm_dmabuf_through_the_native_session() {
    encode_shared_sdr_source(1);
}

#[test]
#[ignore = "requires an NVIDIA GPU with NVENC and a GBM render node on it"]
fn nvenc_cuda_gpu_scales_shared_sdr_capture_without_cpu_readback() {
    encode_shared_sdr_source(2);
}

fn encode_shared_sdr_source(scale: u32) {
    let description = published()
        .into_iter()
        .find(|entry| entry.capabilities.inputs.contains(&"dmabuf"))
        .expect("no NVENC/CUDA encoder advertises DMA-BUF input");
    let codec = Codec::from_clsid(&description.identity.clsid).unwrap();
    let mode = ColorMode::Bt709Limited;
    let mut sessions = Sessions::new(true);
    let reply = sessions
        .open(
            "gpu-test",
            description.identity.clone(),
            configuration(codec, mode),
            None,
            false,
        )
        .unwrap();
    let id = reply["session_id"].as_u64().unwrap();
    let buffer = GbmBuffer::allocate_size(WIDTH * scale, HEIGHT * scale);
    let mut packets: Vec<(u32, Vec<u8>)> = Vec::new();
    let sink = PacketSink {
        context: (&mut packets as *mut Vec<(u32, Vec<u8>)>).cast(),
        write: collect_packet,
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    for sequence in 1..=FRAMES {
        let mut frame = buffer.frame(sequence);
        frame.width *= scale;
        frame.height *= scale;
        let force = u32::from(sequence == 1);
        loop {
            // SAFETY: the GBM descriptor stays open for the call.
            let status = unsafe { sessions.submit_dmabuf("gpu-test", id, &frame, force) };
            if status == STATUS_OK {
                break;
            }
            assert_eq!(status, MEDIA_BUSY, "submit_dmabuf failed");
            // SAFETY: the sink context outlives the call.
            let _ = unsafe { sessions.receive("gpu-test", id, sink) };
            assert!(Instant::now() < deadline);
        }
    }
    while sessions.drain("gpu-test", id) == MEDIA_BUSY {
        assert!(Instant::now() < deadline);
    }
    while !packets
        .iter()
        .any(|(flags, _)| flags & FLAG_END_OF_STREAM != 0)
    {
        // SAFETY: the sink context outlives the call.
        let status = unsafe { sessions.receive("gpu-test", id, sink) };
        assert!(
            matches!(status, STATUS_OK | MEDIA_PENDING),
            "receive {status}"
        );
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    let encoded: Vec<Vec<u8>> = packets
        .into_iter()
        .filter(|(flags, _)| flags & FLAG_END_OF_STREAM == 0)
        .map(|(_, bytes)| bytes)
        .collect();
    assert_eq!(encoded.len() as u64, FRAMES);
    let path = stream_file(codec, "dmabuf", encoded);
    assert_stream_signal(codec, mode, &probe(codec, &path));
    assert_decoded_colours(&decode(codec, &path), mode);
    std::fs::remove_file(path).unwrap();
}

/// Counts provider references held by the encoder. A leased source is read
/// by a queued GPU conversion, so it must stay referenced until its output.
struct CountedLease {
    references: std::cell::Cell<u32>,
    peak: std::cell::Cell<u32>,
}
unsafe extern "C" fn counted_retain(context: *mut c_void) -> Status {
    // SAFETY: the test lends a live CountedLease for every lease it builds.
    let lease = unsafe { &*context.cast::<CountedLease>() };
    lease.references.set(lease.references.get() + 1);
    lease.peak.set(lease.peak.get().max(lease.references.get()));
    STATUS_OK
}
unsafe extern "C" fn counted_release(context: *mut c_void, fence: i32) {
    assert_eq!(fence, -1, "encoded output certifies completion");
    // SAFETY: as in `counted_retain`.
    let lease = unsafe { &*context.cast::<CountedLease>() };
    lease.references.set(lease.references.get() - 1);
}

#[test]
#[ignore = "requires an NVIDIA GPU with NVENC and a GBM render node on it"]
fn nvenc_cuda_gpu_retained_dmabuf_queues_conversion_until_encoded_output() {
    let description = published()
        .into_iter()
        .find(|entry| entry.capabilities.inputs.contains(&"dmabuf"))
        .expect("no NVENC/CUDA encoder advertises DMA-BUF input");
    let codec = Codec::from_clsid(&description.identity.clsid).unwrap();
    let mode = ColorMode::Bt709Limited;
    let mut sessions = Sessions::new(true);
    let reply = sessions
        .open(
            "gpu-test",
            description.identity.clone(),
            configuration(codec, mode),
            None,
            false,
        )
        .unwrap();
    let id = reply["session_id"].as_u64().unwrap();
    let buffer = GbmBuffer::allocate();
    let counted = CountedLease {
        references: std::cell::Cell::new(0),
        peak: std::cell::Cell::new(0),
    };
    let mut packets: Vec<(u32, Vec<u8>)> = Vec::new();
    let sink = PacketSink {
        context: (&mut packets as *mut Vec<(u32, Vec<u8>)>).cast(),
        write: collect_packet,
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    for sequence in 1..=FRAMES {
        let lease = DmaBufFrameLease {
            frame: buffer.frame(sequence),
            context: std::ptr::from_ref(&counted).cast_mut().cast(),
            retain: Some(counted_retain),
            release: Some(counted_release),
        };
        let force = u32::from(sequence == 1);
        loop {
            // SAFETY: the GBM buffer and counter outlive every reference.
            let status = unsafe { sessions.submit_dmabuf_leased("gpu-test", id, &lease, force) };
            if status == STATUS_OK {
                break;
            }
            assert_eq!(status, MEDIA_BUSY, "submit_dmabuf_leased failed");
            // SAFETY: the sink context outlives the call.
            let _ = unsafe { sessions.receive("gpu-test", id, sink) };
            assert!(Instant::now() < deadline);
        }
    }
    while sessions.drain("gpu-test", id) == MEDIA_BUSY {
        assert!(Instant::now() < deadline);
    }
    while !packets
        .iter()
        .any(|(flags, _)| flags & FLAG_END_OF_STREAM != 0)
    {
        // SAFETY: the sink context outlives the call.
        let status = unsafe { sessions.receive("gpu-test", id, sink) };
        assert!(
            matches!(status, STATUS_OK | MEDIA_PENDING),
            "receive {status}"
        );
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert!(counted.peak.get() >= 1, "sources were retained in flight");
    assert_eq!(counted.references.get(), 0, "every source released");
    // Imported frames report GPU-clock stages for live diagnosis. Pipelined
    // frames finish after their submission, so the last two may be pending.
    let status = sessions.status("gpu-test", id).unwrap();
    let stages = &status["encoder_timing"]["native_stage_totals"];
    let timed = stages["gpu_timed_samples"].as_u64().unwrap();
    assert!(
        timed + 2 >= FRAMES && timed <= FRAMES,
        "GPU timing: {stages}"
    );
    assert!(stages["gpu_convert_us"].as_u64().unwrap() > 0);
    eprintln!("leased GPU stages: {stages}");
    let encoded: Vec<Vec<u8>> = packets
        .into_iter()
        .filter(|(flags, _)| flags & FLAG_END_OF_STREAM == 0)
        .map(|(_, bytes)| bytes)
        .collect();
    assert_eq!(encoded.len() as u64, FRAMES);
    let path = stream_file(codec, "dmabuf-leased", encoded);
    assert_stream_signal(codec, mode, &probe(codec, &path));
    assert_decoded_colours(&decode(codec, &path), mode);
    std::fs::remove_file(path).unwrap();
}

#[test]
#[ignore = "requires an NVIDIA GPU with NVENC and a GBM render node on it"]
fn nvenc_cuda_gpu_accepts_a_second_frame_while_the_first_encodes() {
    let description = published()
        .into_iter()
        .find(|entry| entry.capabilities.inputs.contains(&"dmabuf"))
        .expect("no NVENC/CUDA encoder advertises DMA-BUF input");
    let codec = Codec::from_clsid(&description.identity.clsid).unwrap();
    let mode = ColorMode::Bt709Limited;
    let mut sessions = Sessions::new(true);
    let reply = sessions
        .open(
            "gpu-test",
            description.identity.clone(),
            configuration(codec, mode),
            None,
            false,
        )
        .unwrap();
    let id = reply["session_id"].as_u64().unwrap();
    let buffer = GbmBuffer::allocate();
    let counted = CountedLease {
        references: std::cell::Cell::new(0),
        peak: std::cell::Cell::new(0),
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    // Submit two frames without receiving any output in between. The second
    // is accepted once the first has been handed to NVENC, while its
    // bitstream may still be pending: two frames are then in flight.
    for sequence in 1..=2 {
        let lease = DmaBufFrameLease {
            frame: buffer.frame(sequence),
            context: std::ptr::from_ref(&counted).cast_mut().cast(),
            retain: Some(counted_retain),
            release: Some(counted_release),
        };
        loop {
            // SAFETY: the GBM buffer and counter outlive every reference.
            let status = unsafe {
                sessions.submit_dmabuf_leased("gpu-test", id, &lease, u32::from(sequence == 1))
            };
            if status == STATUS_OK {
                break;
            }
            assert_eq!(status, MEDIA_BUSY, "submit_dmabuf_leased failed");
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
    }
    assert_eq!(
        counted.references.get(),
        2,
        "both sources retained in flight"
    );
    let mut packets: Vec<(u32, Vec<u8>)> = Vec::new();
    let sink = PacketSink {
        context: (&mut packets as *mut Vec<(u32, Vec<u8>)>).cast(),
        write: collect_packet,
    };
    while sessions.drain("gpu-test", id) == MEDIA_BUSY {
        assert!(Instant::now() < deadline);
    }
    while !packets
        .iter()
        .any(|(flags, _)| flags & FLAG_END_OF_STREAM != 0)
    {
        // SAFETY: the sink context outlives the call.
        let status = unsafe { sessions.receive("gpu-test", id, sink) };
        assert!(
            matches!(status, STATUS_OK | MEDIA_PENDING),
            "receive {status}"
        );
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert_eq!(counted.references.get(), 0, "every source released");
    let encoded: Vec<Vec<u8>> = packets
        .into_iter()
        .filter(|(flags, _)| flags & FLAG_END_OF_STREAM == 0)
        .map(|(_, bytes)| bytes)
        .collect();
    assert_eq!(encoded.len(), 2);
    let path = stream_file(codec, "dmabuf-pipelined", encoded);
    assert_decoded_frame_colours(&decode(codec, &path), mode, 2);
    std::fs::remove_file(path).unwrap();
}

#[test]
#[ignore = "requires NVIDIA NVENC with ten-bit HEVC and AV1"]
fn nvenc_cuda_gpu_encodes_ten_bit_sdr_cpu_input() {
    for codec in [Codec::Hevc, Codec::Av1] {
        for mode in [ColorMode::Bt709Limited, ColorMode::Bt709Full] {
            let mut config = configuration(codec, mode);
            config.video_stream_format = amaterasu_module_sdk::VideoStreamFormat {
                codec: if codec == Codec::Hevc {
                    amaterasu_module_sdk::VideoCodec::Hevc
                } else {
                    amaterasu_module_sdk::VideoCodec::Av1
                },
                bit_depth: 10,
                chroma_sampling: Default::default(),
                dynamic_range: amaterasu_module_sdk::DynamicRange::Sdr,
            };
            let packets = encode_cpu_configuration(codec, mode, false, config);
            let path = stream_file(
                codec,
                "cpu-sdr10",
                packets.into_iter().map(|packet| packet.bytes),
            );
            let info = probe(codec, &path);
            assert_eq!(info["pix_fmt"], "yuv420p10le");
            assert_eq!(info["color_transfer"], "bt709");
            assert_eq!(info["color_primaries"], "bt709");
            assert_eq!(
                info["color_range"],
                if mode == ColorMode::Bt709Full {
                    "pc"
                } else {
                    "tv"
                }
            );
            assert_decoded_colours(&decode(codec, &path), mode);
            std::fs::remove_file(path).unwrap();
        }
    }
}

#[test]
#[ignore = "requires idle NVIDIA NVENC plus ffmpeg/ffprobe; encodes isolated P010 black through public CPU submission"]
fn nvenc_cuda_gpu_p010_cpu_black_preserves_sdr_and_hdr_signal() {
    for codec in [Codec::Hevc, Codec::Av1] {
        for dynamic_range in [
            amaterasu_module_sdk::DynamicRange::Sdr,
            amaterasu_module_sdk::DynamicRange::Hdr,
        ] {
            let hdr = dynamic_range == amaterasu_module_sdk::DynamicRange::Hdr;
            let description = published()
                .into_iter()
                .find(|entry| entry.codec == codec.token())
                .unwrap();
            let mut configuration = configuration(codec, ColorMode::Bt709Limited);
            configuration.video_stream_format = amaterasu_module_sdk::VideoStreamFormat {
                codec: match codec {
                    Codec::Hevc => amaterasu_module_sdk::VideoCodec::Hevc,
                    Codec::Av1 => amaterasu_module_sdk::VideoCodec::Av1,
                    Codec::H264 => unreachable!(),
                },
                bit_depth: 10,
                chroma_sampling: Default::default(),
                dynamic_range,
            };
            let mut sessions = Sessions::new(true);
            let opened = sessions
                .open(
                    "p010-black",
                    description.identity,
                    configuration,
                    None,
                    true,
                )
                .unwrap();
            let id = opened["session_id"].as_u64().unwrap();
            let pixels = (WIDTH * HEIGHT) as usize;
            let bytes: Vec<u8> = [(pixels, 64u16), (pixels / 2, 512u16)]
                .into_iter()
                .flat_map(|(samples, code)| {
                    std::iter::repeat_n((code << 6).to_le_bytes(), samples).flatten()
                })
                .collect();
            for sequence in 1..=3 {
                let frame = CpuFrame {
                    width: WIDTH,
                    height: HEIGHT,
                    format: PIXEL_P010,
                    stride: WIDTH * 2,
                    data: bytes.as_ptr(),
                    len: bytes.len(),
                    timestamp_us: sequence * 33_333,
                    sequence,
                };
                // SAFETY: complete initialized P010 pixels remain immutable throughout submission.
                assert_eq!(
                    unsafe { sessions.submit("p010-black", id, &frame, u32::from(sequence == 1)) },
                    STATUS_OK
                );
            }
            let deadline = Instant::now() + Duration::from_secs(20);
            while sessions.drain("p010-black", id) == MEDIA_BUSY {
                assert!(Instant::now() < deadline, "P010 drain timed out");
                std::thread::sleep(Duration::from_millis(1));
            }
            let mut packets = Vec::<(u32, Vec<u8>)>::new();
            let sink = PacketSink {
                context: (&mut packets as *mut Vec<(u32, Vec<u8>)>).cast(),
                write: collect_packet,
            };
            loop {
                // SAFETY: packet storage and the synchronous sink remain live.
                let status = unsafe { sessions.receive("p010-black", id, sink) };
                assert!(
                    matches!(status, STATUS_OK | MEDIA_PENDING | MEDIA_BUSY),
                    "P010 receive {status}"
                );
                if packets
                    .last()
                    .is_some_and(|(flags, _)| flags & FLAG_END_OF_STREAM != 0)
                {
                    break;
                }
                assert!(Instant::now() < deadline, "P010 output timed out");
                std::thread::sleep(Duration::from_millis(1));
            }
            sessions.close("p010-black", id).unwrap();
            let path = stream_file(
                codec,
                if hdr { "cpu-p010-hdr" } else { "cpu-p010-sdr" },
                packets
                    .into_iter()
                    .filter(|(_, bytes)| !bytes.is_empty())
                    .map(|(_, bytes)| bytes),
            );
            let stream = probe(codec, &path);
            assert_eq!(stream["pix_fmt"], "yuv420p10le", "{stream}");
            assert_eq!(
                stream["color_primaries"],
                if hdr { "bt2020" } else { "bt709" },
                "{stream}"
            );
            assert_eq!(
                stream["color_transfer"],
                if hdr { "smpte2084" } else { "bt709" },
                "{stream}"
            );
            let decoded = Command::new("ffmpeg")
                .args(["-v", "error", "-f", demuxer(codec), "-i"])
                .arg(&path)
                .args([
                    "-frames:v",
                    "1",
                    "-f",
                    "rawvideo",
                    "-pix_fmt",
                    "yuv420p10le",
                    "-",
                ])
                .output()
                .unwrap();
            assert!(
                decoded.status.success(),
                "{}",
                String::from_utf8_lossy(&decoded.stderr)
            );
            assert_eq!(decoded.stdout.len(), pixels * 3);
            assert!(
                decoded.stdout[..pixels * 2]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .all(|sample| (62..=66).contains(&u16::from_le_bytes([sample[0], sample[1]])))
            );
            assert!(decoded.stdout[pixels*2..].as_chunks::<2>().0.iter().all(|sample|(510..=514).contains(&u16::from_le_bytes([sample[0],sample[1]]))));
            std::fs::remove_file(path).unwrap();
        }
    }
}

#[test]
#[ignore = "requires NVIDIA NVENC and a ten-bit GBM render target"]
fn nvenc_cuda_gpu_ten_bit_preserves_precision_and_signaling() {
    let top = (719 << 20) | (321 << 10) | 183;
    let bottom = (201 << 20) | (553 << 10) | 877;
    let node = CString::new(
        std::env::var("AMATERASU_TEST_RENDER_NODE")
            .unwrap_or_else(|_| "/dev/dri/renderD128".into()),
    )
    .unwrap();
    let mut raw = TestBuffer {
        device: std::ptr::null_mut(),
        buffer: std::ptr::null_mut(),
        render_fd: -1,
        dmabuf_fd: -1,
        pitch: 0,
        offset: 0,
        modifier: 0,
    };
    // SAFETY: the test retains this owned allocation through all synchronous reads.
    let result = unsafe {
        amaterasu_nvcuda_test_allocate_gbm(
            node.as_ptr(),
            WIDTH,
            HEIGHT,
            top,
            bottom,
            u32::from_le_bytes(*b"AR30"),
            &mut raw,
        )
    };
    assert_eq!(result, 0, "RGB10 allocation failed");
    let buffer = GbmBuffer(raw);
    for (codec, dynamic_range, color_mode) in
        [Codec::Hevc, Codec::Av1].into_iter().flat_map(|codec| {
            [
                amaterasu_module_sdk::DynamicRange::Sdr,
                amaterasu_module_sdk::DynamicRange::Hdr,
            ]
            .into_iter()
            .flat_map(move |range| {
                [ColorMode::Bt709Limited, ColorMode::Bt709Full]
                    .into_iter()
                    .map(move |color_mode| (codec, range, color_mode))
            })
        })
    {
        let hdr = dynamic_range == amaterasu_module_sdk::DynamicRange::Hdr;
        let description = published()
            .into_iter()
            .find(|entry| entry.codec == codec.token())
            .unwrap();
        let mut config = configuration(codec, color_mode);
        config.video_stream_format = amaterasu_module_sdk::VideoStreamFormat {
            codec: if codec == Codec::Hevc {
                amaterasu_module_sdk::VideoCodec::Hevc
            } else {
                amaterasu_module_sdk::VideoCodec::Av1
            },
            bit_depth: 10,
            chroma_sampling: Default::default(),
            dynamic_range,
        };
        let probe_result = crate::probe::run(
            &crate::factory::NativeFactory,
            description.identity.clone(),
            config.clone(),
        )
        .unwrap();
        assert_eq!(probe_result["usable"], true, "{probe_result}");
        let mut encoder = Encoder::open(&description.identity, &config)
            .unwrap_or_else(|error| panic!("{error}: {:?}", super::last_open_failure()));
        let mut packets = Vec::new();
        for sequence in 1..=FRAMES {
            let mut frame = buffer.frame(sequence);
            frame.fourcc = u32::from_le_bytes(*b"AR30");
            frame.color = if hdr {
                DMABUF_COLOR_BT2020_PQ
            } else {
                DMABUF_COLOR_SRGB
            };
            // SAFETY: allocation and descriptors outlive this synchronous duplication.
            let owned = unsafe { crate::input::DmaBufInput::duplicate(&frame) }.unwrap();
            encoder
                .submit_gpu(
                    GpuInput::DmaBuf(owned),
                    (sequence * 333_333) as i64,
                    sequence == 1,
                )
                .unwrap();
            packets.extend(std::iter::from_fn(|| encoder.receive().unwrap()));
        }
        encoder.drain().unwrap();
        packets.extend(std::iter::from_fn(|| encoder.receive().unwrap()));
        assert_eq!(packets.len() as u64, FRAMES);
        let path = stream_file(
            codec,
            if hdr { "hdr10" } else { "sdr10" },
            packets.into_iter().map(|packet| packet.bytes),
        );
        let info = probe(codec, &path);
        let stream = &info;
        assert_eq!(stream["pix_fmt"], "yuv420p10le", "{stream}");
        assert_eq!(
            stream["color_range"],
            if color_mode == ColorMode::Bt709Full {
                "pc"
            } else {
                "tv"
            },
            "{stream}"
        );
        if codec == Codec::Hevc {
            assert_eq!(stream["profile"], "Main 10", "{stream}");
        }
        assert_eq!(
            stream["color_primaries"],
            if hdr { "bt2020" } else { "bt709" },
            "{stream}"
        );
        assert_eq!(
            stream["color_transfer"],
            if hdr { "smpte2084" } else { "bt709" },
            "{stream}"
        );
        assert_eq!(
            stream["color_space"],
            if hdr { "bt2020nc" } else { "bt709" },
            "{stream}"
        );
        let decoded = Command::new("ffmpeg")
            .args(["-v", "error", "-threads", "2", "-f", demuxer(codec), "-i"])
            .arg(&path)
            .args([
                "-frames:v",
                "1",
                "-pix_fmt",
                "yuv420p10le",
                "-f",
                "rawvideo",
                "-",
            ])
            .output()
            .unwrap();
        assert!(
            decoded.status.success(),
            "{}",
            String::from_utf8_lossy(&decoded.stderr)
        );
        let pixels: Vec<u16> = decoded
            .stdout
            .as_chunks::<2>()
            .0
            .iter()
            .map(|v| u16::from_le_bytes([v[0], v[1]]))
            .collect();
        assert_eq!(pixels.len(), (WIDTH * HEIGHT * 3 / 2) as usize);
        let rows = if hdr {
            super::color::hdr_conversion_rows(color_mode)
        } else {
            super::color::sdr_ten_bit_conversion_rows(color_mode)
        };
        for (color, y) in [(top, HEIGHT / 4), (bottom, HEIGHT * 3 / 4)] {
            let rgb = [
                ((color >> 20) & 1023) as f32 / 1023.0,
                ((color >> 10) & 1023) as f32 / 1023.0,
                (color & 1023) as f32 / 1023.0,
            ];
            let expected = |row: [f32; 4]| {
                ((row[0] * rgb[0] + row[1] * rgb[1] + row[2] * rgb[2] + row[3]) * 1023.0).round()
                    as u16
            };
            let at = (y * WIDTH + WIDTH / 2) as usize;
            let chroma_at = ((y / 2) * (WIDTH / 2) + WIDTH / 4) as usize;
            for (actual, want) in [
                (pixels[at], expected(rows.luma)),
                (
                    pixels[(WIDTH * HEIGHT) as usize + chroma_at],
                    expected(rows.cb),
                ),
                (
                    pixels[(WIDTH * HEIGHT * 5 / 4) as usize + chroma_at],
                    expected(rows.cr),
                ),
            ] {
                assert!(
                    actual.abs_diff(want) <= 8,
                    "{codec:?} sample {actual}, expected {want}"
                );
            }
        }
        if let Some(directory) = std::env::var_os("AMATERASU_HDR_TEST_OUTPUT") {
            let directory = PathBuf::from(directory);
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::copy(
                &path,
                directory.join(format!(
                    "{}10-{}.bin",
                    if hdr { "hdr" } else { "sdr" },
                    codec.token()
                )),
            )
            .unwrap();
            std::fs::write(
                directory.join(format!(
                    "{}10-{}.json",
                    if hdr { "hdr" } else { "sdr" },
                    codec.token()
                )),
                serde_json::to_vec_pretty(&probe(codec, &path)).unwrap(),
            )
            .unwrap();
        }
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
#[ignore = "requires NVIDIA NVENC and a ten-bit GBM render target"]
fn nvenc_cuda_gpu_cuda_input_encodes_identically_to_the_dmabuf_path() {
    compare_cuda_and_dmabuf(WIDTH, HEIGHT, false);
}

#[test]
#[ignore = "requires NVIDIA NVENC and a ten-bit GBM render target"]
fn nvenc_cuda_gpu_fits_shared_sources_to_independent_client_sizes() {
    compare_cuda_and_dmabuf(WIDTH * 2, HEIGHT * 2, false);
    compare_cuda_and_dmabuf(WIDTH * 2, HEIGHT * 4, false);
}

fn compare_cuda_and_dmabuf(source_width: u32, source_height: u32, yuv444: bool) {
    // Same picture in both inputs: AR30 orders blue in the low bits, the CUDA
    // schema red; channel values are identical.
    let (red, green, blue) = (719u32, 321u32, 183u32);
    let (red2, green2, blue2) = (201u32, 553u32, 877u32);
    let ar30_top = (red << 20) | (green << 10) | blue;
    let ar30_bottom = (red2 << 20) | (green2 << 10) | blue2;
    let cuda_top = red | (green << 10) | (blue << 20);
    let cuda_bottom = red2 | (green2 << 10) | (blue2 << 20);
    let node = CString::new(
        std::env::var("AMATERASU_TEST_RENDER_NODE")
            .unwrap_or_else(|_| "/dev/dri/renderD128".into()),
    )
    .unwrap();
    let mut raw = TestBuffer {
        device: std::ptr::null_mut(),
        buffer: std::ptr::null_mut(),
        render_fd: -1,
        dmabuf_fd: -1,
        pitch: 0,
        offset: 0,
        modifier: 0,
    };
    // SAFETY: the test retains this owned allocation through all reads.
    let result = unsafe {
        amaterasu_nvcuda_test_allocate_gbm(
            node.as_ptr(),
            source_width,
            source_height,
            ar30_top,
            ar30_bottom,
            u32::from_le_bytes(*b"AR30"),
            &mut raw,
        )
    };
    assert_eq!(result, 0, "RGB10 allocation failed");
    let buffer = GbmBuffer(raw);
    let (mut pointer, mut pitch, mut event) = (0u64, 0u32, std::ptr::null_mut());
    // SAFETY: test-only CUDA allocation released at the end of this test.
    let result = unsafe {
        amaterasu_nvcuda_test_cuda_frame(
            source_width,
            source_height,
            cuda_top,
            cuda_bottom,
            &mut pointer,
            &mut pitch,
            &mut event,
        )
    };
    assert_eq!(result, 0, "CUDA frame allocation failed");
    let mut tested = 0;
    for (codec, color_mode, range) in [Codec::Hevc, Codec::Av1]
        .into_iter()
        .flat_map(|codec| {
            [ColorMode::Bt709Limited, ColorMode::Bt709Full].map(move |mode| (codec, mode))
        })
        .flat_map(|(codec, mode)| {
            [
                amaterasu_module_sdk::DynamicRange::Sdr,
                amaterasu_module_sdk::DynamicRange::Hdr,
            ]
            .into_iter()
            .filter(move |range| yuv444 || *range == amaterasu_module_sdk::DynamicRange::Hdr)
            .map(move |range| (codec, mode, range))
        })
    {
        let description = published()
            .into_iter()
            .find(|entry| entry.codec == codec.token())
            .unwrap();
        if yuv444 && !description.capabilities.yuv444_10bit {
            continue;
        }
        let mut config = configuration(codec, color_mode);
        config.video_stream_format = amaterasu_module_sdk::VideoStreamFormat {
            codec: if codec == Codec::Hevc {
                amaterasu_module_sdk::VideoCodec::Hevc
            } else {
                amaterasu_module_sdk::VideoCodec::Av1
            },
            bit_depth: 10,
            chroma_sampling: if yuv444 {
                amaterasu_module_sdk::ChromaSampling::Yuv444
            } else {
                Default::default()
            },
            dynamic_range: range,
        };
        let encode = |cuda: bool| -> Vec<Vec<u8>> {
            let mut encoder = Encoder::open(&description.identity, &config)
                .unwrap_or_else(|error| panic!("{error}: {:?}", super::last_open_failure()));
            assert!(
                encoder.input_support().cuda_device.is_some(),
                "HDR sessions offer CUDA input"
            );
            let mut packets = Vec::new();
            for sequence in 1..=FRAMES {
                let input = if cuda {
                    GpuInput::Cuda(crate::input::CudaInput {
                        pointer,
                        pitch,
                        width: source_width,
                        height: source_height,
                        ready: event as usize,
                    })
                } else {
                    let mut frame = buffer.frame(sequence);
                    frame.width = source_width;
                    frame.height = source_height;
                    frame.fourcc = u32::from_le_bytes(*b"AR30");
                    frame.color = if range == amaterasu_module_sdk::DynamicRange::Hdr {
                        DMABUF_COLOR_BT2020_PQ
                    } else {
                        DMABUF_COLOR_SRGB
                    };
                    // SAFETY: allocation and descriptors outlive this duplication.
                    GpuInput::DmaBuf(
                        unsafe { crate::input::DmaBufInput::duplicate(&frame) }.unwrap(),
                    )
                };
                encoder
                    .submit_gpu(input, (sequence * 333_333) as i64, sequence == 1)
                    .unwrap_or_else(|error| panic!("cuda={cuda} frame {sequence}: {error}"));
                packets.extend(std::iter::from_fn(|| encoder.receive().unwrap()));
            }
            encoder.drain().unwrap();
            packets.extend(std::iter::from_fn(|| encoder.receive().unwrap()));
            packets.into_iter().map(|packet| packet.bytes).collect()
        };
        let probe_result = crate::probe::run(
            &crate::factory::NativeFactory,
            description.identity.clone(),
            config.clone(),
        )
        .unwrap();
        assert_eq!(probe_result["usable"], true, "{probe_result}");
        let through_gl = encode(false);
        let through_cuda = encode(true);
        assert_eq!(through_gl.len() as u64, FRAMES);
        if yuv444 {
            let path = stream_file(codec, "444-ten-bit", through_gl.clone());
            let info = probe(codec, &path);
            assert_eq!(info["pix_fmt"], "yuv444p10le", "{info}");
            assert_eq!(
                info["color_primaries"],
                if range == amaterasu_module_sdk::DynamicRange::Hdr {
                    "bt2020"
                } else {
                    "bt709"
                }
            );
            assert_eq!(
                info["color_transfer"],
                if range == amaterasu_module_sdk::DynamicRange::Hdr {
                    "smpte2084"
                } else {
                    "bt709"
                }
            );
            std::fs::remove_file(path).unwrap();
        }
        // Identical P010 input makes NVENC's output byte-identical.
        if (source_width, source_height) == (WIDTH, HEIGHT) {
            assert!(
                through_gl == through_cuda,
                "{codec:?} {color_mode:?}: CUDA input changed the encoded stream"
            );
        } else {
            let mut decoded = Vec::new();
            for (name, packets) in [("scaled-dmabuf", through_gl), ("scaled-cuda", through_cuda)] {
                let path = stream_file(codec, name, packets);
                let signal = probe(codec, &path);
                assert_eq!(signal["width"], WIDTH);
                assert_eq!(signal["height"], HEIGHT);
                let frames = decode(codec, &path);
                assert_eq!(frames.len() as u64, FRAMES);
                if source_height == HEIGHT * 4 {
                    let black = if color_mode == ColorMode::Bt709Full {
                        0
                    } else {
                        16
                    };
                    for row in frames[0][..(WIDTH * HEIGHT) as usize].chunks(WIDTH as usize) {
                        for pixel in row[..150].iter().chain(&row[490..]) {
                            assert!(
                                pixel.abs_diff(black) <= 2,
                                "{name}: fitted image lost its black borders"
                            );
                        }
                        assert!(
                            row[WIDTH as usize / 2] > black + 20,
                            "{name}: missing center content"
                        );
                    }
                }
                decoded.push(frames);
                std::fs::remove_file(path).unwrap();
            }
            for (gl, cuda) in decoded[0].iter().zip(&decoded[1]) {
                assert!(
                    gl.iter().zip(cuda).all(|(a, b)| a.abs_diff(*b) <= 3),
                    "{codec:?} {color_mode:?}: scaling paths disagree"
                );
            }
        }
        tested += 1;
    }
    assert!(tested > 0, "no matching ten-bit encoder tested");
    // SAFETY: every encoder using the frame has been closed.
    unsafe { amaterasu_nvcuda_test_release_cuda_frame(pointer, event) };
}

#[test]
#[ignore = "requires idle NVIDIA NVENC with 4:4:4, ffmpeg and ffprobe"]
fn nvenc_cuda_gpu_encodes_yuv444_without_subsampling() {
    let descriptions = published();
    let mut tested = 0;
    for codec in [Codec::H264, Codec::Hevc, Codec::Av1] {
        let Some(description) = descriptions
            .iter()
            .find(|entry| entry.codec == codec.token())
        else {
            continue;
        };
        if !description.capabilities.yuv444 {
            continue;
        }
        let mut config = configuration(codec, ColorMode::Bt709Limited);
        config.video_stream_format.codec = match codec {
            Codec::H264 => amaterasu_module_sdk::VideoCodec::H264,
            Codec::Hevc => amaterasu_module_sdk::VideoCodec::Hevc,
            Codec::Av1 => amaterasu_module_sdk::VideoCodec::Av1,
        };
        config.video_stream_format.chroma_sampling = amaterasu_module_sdk::ChromaSampling::Yuv444;
        let probe_result = crate::probe::run(
            &crate::factory::NativeFactory,
            description.identity.clone(),
            config.clone(),
        )
        .unwrap();
        assert_eq!(probe_result["usable"], true, "{probe_result}");
        let packets = encode_cpu_configuration(codec, ColorMode::Bt709Limited, false, config);
        let path = stream_file(codec, "444", packets.into_iter().map(|packet| packet.bytes));
        let info = probe(codec, &path);
        assert_eq!(info["pix_fmt"], "yuv444p", "{info}");
        assert_decoded_colours(&decode(codec, &path), ColorMode::Bt709Limited);
        std::fs::remove_file(path).unwrap();
        tested += 1;
    }
    assert!(tested > 0, "no 4:4:4 encoder advertised");
}

#[test]
#[ignore = "requires NVIDIA NVENC 10-bit 4:4:4 and a ten-bit GBM render target"]
fn nvenc_cuda_gpu_yuv444_cuda_input_matches_dmabuf() {
    compare_cuda_and_dmabuf(WIDTH, HEIGHT, true);
}

#[test]
#[ignore = "requires NVIDIA NVENC 4:4:4 and ffmpeg"]
fn nvenc_cuda_gpu_yuv444_retains_single_pixel_chroma_edges() {
    let description = published()
        .into_iter()
        .find(|entry| entry.codec == "hevc" && entry.capabilities.yuv444)
        .expect("HEVC 4:4:4");
    let mut config = configuration(Codec::Hevc, ColorMode::Bt709Limited);
    config.video_stream_format.codec = amaterasu_module_sdk::VideoCodec::Hevc;
    config.video_stream_format.chroma_sampling = amaterasu_module_sdk::ChromaSampling::Yuv444;
    let mut encoder = Encoder::open(&description.identity, &config).unwrap();
    let pixels: Vec<u8> = (0..WIDTH * HEIGHT)
        .flat_map(|index| {
            if index % 2 == 0 {
                [0, 0, 255, 255]
            } else {
                [255, 0, 0, 255]
            }
        })
        .collect();
    encoder.submit_gpu(GpuInput::Bgra(pixels), 0, true).unwrap();
    encoder.drain().unwrap();
    let packets: Vec<_> = std::iter::from_fn(|| encoder.receive().unwrap()).collect();
    let path = stream_file(
        Codec::Hevc,
        "444-chroma-edges",
        packets.into_iter().map(|packet| packet.bytes),
    );
    let output = Command::new("ffmpeg")
        .args(["-v", "error", "-f", "hevc", "-i"])
        .arg(&path)
        .args([
            "-frames:v",
            "1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "yuv444p",
            "-",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let chroma = &output.stdout[(WIDTH * HEIGHT) as usize..];
    assert!(
        chroma[100].abs_diff(chroma[101]) > 60,
        "adjacent chroma samples were averaged"
    );
    std::fs::remove_file(path).unwrap();
}
