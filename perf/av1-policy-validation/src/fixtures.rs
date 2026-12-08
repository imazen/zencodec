//! Native frame and IVF helpers adapted from zenavif ea055f7d's
//! tests/media_session.rs and examples/media_ivf.rs. Test artifacts only.
use std::{path::Path, process::Command, sync::Arc};
use zenavif::media::{Av1EncodeSettings, Av1VideoEncoder};
use zencodec::how_far::NoPulse;
use zencodec::plane::{PlanarLayout, PlaneBuf, PlaneFormat, PlaneRole, PlaneView, SampleStride};
use zencodec::sample::{ChromaSiting, ChromaSubsampling, SampleEncoding};
use zencodec::time::{TimeBase, Timestamp};
use zencodec_media::{
    frame::{Frame, FrameGeometry, FrameInterpretation, FrameTiming, OwnedPlanes, Presentation},
    packet::Packet,
    session::{CodecConfig, Receive, SendStatus, SessionError, VideoDecoder, VideoEncoder},
};
use zenpixels::{BitPacking, Cicp, SampleType};

pub const TB: TimeBase = TimeBase::MILLIS;

pub fn settings(bits: u8, sub: ChromaSubsampling, identity: bool) -> Av1EncodeSettings {
    Av1EncodeSettings::new(17, 13)
        .with_bit_depth(bits)
        .with_subsampling(sub)
        .with_color(Cicp::new(1, 13, u8::from(!identity), true))
        .with_quantizer(0)
        .with_speed(10)
        .with_key_frame_interval(4)
        .with_threads(1)
}

pub fn plane_format(
    role: PlaneRole,
    sub: ChromaSubsampling,
    encoding: SampleEncoding,
) -> PlaneFormat {
    let storage = encoding.storage();
    let packing = if encoding.bit_shift() == 0 && encoding.code_bits() == storage.bits() {
        BitPacking::Full
    } else if encoding.bit_shift() == 0 {
        BitPacking::lsb(encoding.code_bits()).unwrap()
    } else if encoding.code_bits() + encoding.bit_shift() == storage.bits() {
        BitPacking::msb(encoding.code_bits()).unwrap()
    } else {
        BitPacking::shifted(encoding.code_bits(), encoding.bit_shift()).unwrap()
    };
    let fmt = PlaneFormat::new(role, storage)
        .try_with_packing(packing)
        .unwrap();
    if role.is_chroma() {
        match sub {
            ChromaSubsampling::Yuv420 => fmt.with_subsampling_420(),
            ChromaSubsampling::Yuv422 => fmt.with_subsampling_422(),
            ChromaSubsampling::Yuv444 | ChromaSubsampling::Mono => fmt,
            other => panic!("unsupported subsampling {other:?}"),
        }
    } else {
        fmt
    }
}

/// One integer encoding across `roles`, checked by the shared layout.
pub fn uniform_layout(
    roles: &[PlaneRole],
    sub: ChromaSubsampling,
    siting: ChromaSiting,
    encoding: SampleEncoding,
) -> PlanarLayout {
    let planes: Vec<_> = roles
        .iter()
        .map(|&role| plane_format(role, sub, encoding))
        .collect();
    PlanarLayout::new(&planes, sub, siting).unwrap()
}

/// Integer encoding the held layout gives plane `index`.
pub fn code_encoding(info: &FrameInterpretation, index: usize) -> SampleEncoding {
    info.layout.planes()[index]
        .sample_encoding()
        .unwrap_or_else(|| panic!("AV1 plane {index} is not integer coded"))
}

/// Borrowed storage bytes and byte stride, for the byte-level model comparison.
pub fn strided_bytes(plane: PlaneView<'_>) -> (&[u8], usize) {
    plane.as_strided().expect("contiguous plane")
}

pub fn frame(s: &Av1EncodeSettings, index: usize) -> Frame {
    let (w, h) = (s.width as usize, s.height as usize);
    let dims = match s.subsampling {
        ChromaSubsampling::Mono => vec![(w, h)],
        ChromaSubsampling::Yuv420 => vec![
            (w, h),
            (w.div_ceil(2), h.div_ceil(2)),
            (w.div_ceil(2), h.div_ceil(2)),
        ],
        ChromaSubsampling::Yuv422 => vec![(w, h), (w.div_ceil(2), h), (w.div_ceil(2), h)],
        ChromaSubsampling::Yuv444 => vec![(w, h); 3],
        other => panic!("unsupported test layout {other:?}"),
    };
    let encoding = SampleEncoding::new(
        if s.bit_depth == 8 {
            SampleType::U8
        } else {
            SampleType::U16
        },
        s.bit_depth,
        0,
    )
    .unwrap();
    let roles = if s.subsampling == ChromaSubsampling::Mono {
        vec![PlaneRole::Y]
    } else if s.color.matrix_coefficients == 0 {
        vec![PlaneRole::G, PlaneRole::B, PlaneRole::R]
    } else {
        vec![PlaneRole::Y, PlaneRole::Cb, PlaneRole::Cr]
    };
    let mask = (1u32 << s.bit_depth) - 1;
    let planes = dims
        .into_iter()
        .enumerate()
        .map(|(c, (width, height))| {
            let stride = width + 3;
            let mut words = vec![mask as u16; stride * height];
            for y in 0..height {
                for x in 0..width {
                    let seed = (17 * x + 29 * y + 43 * index + 71 * c) as u32;
                    words[y * stride + x] = ((seed.wrapping_mul(997) ^ (seed >> 2)) & mask) as u16;
                }
            }
            let fmt = plane_format(roles[c], s.subsampling, encoding);
            if s.bit_depth == 8 {
                let words: Vec<u8> = words.into_iter().map(|v| v as u8).collect();
                PlaneBuf::from_samples_strided(
                    words,
                    width as u32,
                    height as u32,
                    SampleStride(stride),
                    fmt,
                )
                .unwrap()
            } else {
                PlaneBuf::from_samples_strided(
                    words,
                    width as u32,
                    height as u32,
                    SampleStride(stride),
                    fmt,
                )
                .unwrap()
            }
        })
        .collect();
    let mut interpretation = FrameInterpretation::new(
        FrameGeometry::full(s.width, s.height),
        uniform_layout(&roles, s.subsampling, s.siting, encoding),
    );
    interpretation.color = zencodec::frame::ColorClaim::new(None, None, Some(s.color));
    Frame::new(
        Arc::new(OwnedPlanes::new(planes)),
        Arc::new(interpretation),
        FrameTiming::at(Timestamp::new(index as i64 * 40, TB)).with_duration_ticks(40),
        Presentation::default(),
    )
}

pub fn encode(settings: Av1EncodeSettings, frames: &[Frame]) -> (CodecConfig, Vec<Packet>) {
    let mut encoder = Av1VideoEncoder::new(settings, TB).unwrap();
    let config = encoder.output_config().unwrap().clone();
    let mut packets = Vec::new();
    for frame in frames {
        while encoder.send(frame, Some(&NoPulse)).unwrap() != SendStatus::Accepted {
            let Receive::Ready(packet) = encoder.receive(Some(&NoPulse)).unwrap() else {
                panic!("encoder stalled")
            };
            packets.push(packet);
        }
        while let Receive::Ready(packet) = encoder.receive(Some(&NoPulse)).unwrap() {
            packets.push(packet);
        }
    }
    encoder.end_input(Some(&NoPulse)).unwrap();
    loop {
        match encoder.receive(Some(&NoPulse)).unwrap() {
            Receive::Ready(packet) => packets.push(packet),
            Receive::EndOfStream => break,
            other => panic!("encoder did not drain: {other:?}"),
        }
    }
    (config, packets)
}

pub fn decode<D: VideoDecoder>(
    decoder: &mut D,
    config: &CodecConfig,
    packets: &[Packet],
    stop: Option<&dyn zencodec::Pulse>,
) -> Result<Vec<Frame>, SessionError<D::Error>> {
    decoder.configure(config, stop)?;
    let mut outputs = Vec::new();
    for packet in packets {
        let mut packet = packet.clone();
        while decoder.send(&mut packet, stop)? != SendStatus::Accepted {
            let Receive::Ready(frame) = decoder.receive(stop)? else {
                panic!("decoder stalled")
            };
            outputs.push(frame);
        }
        while let Receive::Ready(frame) = decoder.receive(stop)? {
            outputs.push(frame);
        }
    }
    decoder.end_input(stop)?;
    loop {
        match decoder.receive(stop)? {
            Receive::Ready(frame) => outputs.push(frame),
            Receive::EndOfStream => break,
            other => panic!("decoder did not drain: {other:?}"),
        }
    }
    Ok(outputs)
}

pub fn samples(frame: &Frame) -> Vec<u8> {
    let mapping = frame.map().unwrap();
    let mut bytes = Vec::new();
    for c in 0..mapping.plane_count() {
        let plane = mapping.plane(c).unwrap();
        match plane.format().sample() {
            SampleType::U8 => {
                for y in 0..plane.height() {
                    bytes.extend_from_slice(plane.row(y));
                }
            }
            SampleType::U16 => {
                for y in 0..plane.height() {
                    for word in plane.row_as::<u16>(y).unwrap() {
                        bytes.extend_from_slice(&word.to_le_bytes());
                    }
                }
            }
            other => panic!("unexpected AV1 storage {other:?}"),
        }
    }
    bytes
}

/// The independent decoder inspects actual packets emitted after policy.
/// No third-party image generation or conversion supplies expected samples.
pub fn oracle(
    root: &Path,
    name: &str,
    s: &Av1EncodeSettings,
    packets: &[Packet],
    frames: &[Frame],
) {
    oracle_on_clock(root, name, s, packets, frames, TB)
}

pub fn ivf_header(width: u32, height: u32, clock: TimeBase, frames: u32) -> Vec<u8> {
    let mut ivf = Vec::new();
    ivf.extend_from_slice(b"DKIF\0\0\x20\0AV01");
    ivf.extend_from_slice(&u16::try_from(width).unwrap().to_le_bytes());
    ivf.extend_from_slice(&u16::try_from(height).unwrap().to_le_bytes());
    ivf.extend_from_slice(&clock.denominator().to_le_bytes());
    ivf.extend_from_slice(&clock.numerator().to_le_bytes());
    ivf.extend_from_slice(&frames.to_le_bytes());
    ivf.extend_from_slice(&0u32.to_le_bytes());
    ivf
}

pub fn oracle_on_clock(
    root: &Path,
    name: &str,
    s: &Av1EncodeSettings,
    packets: &[Packet],
    frames: &[Frame],
    clock: TimeBase,
) {
    let mut ivf = ivf_header(s.width, s.height, clock, frames.len() as u32);
    for packet in packets {
        ivf.extend_from_slice(&(packet.bytes().len() as u32).to_le_bytes());
        ivf.extend_from_slice(&(packet.pts().unwrap().ticks() as u64).to_le_bytes());
        ivf.extend_from_slice(packet.bytes());
    }
    oracle_container(root, name, "ivf", s, &ivf, frames);
}

pub fn oracle_container(
    root: &Path,
    name: &str,
    extension: &str,
    s: &Av1EncodeSettings,
    bytes: &[u8],
    frames: &[Frame],
) {
    let dir = root.join(name);
    std::fs::create_dir(&dir)
        .expect("use a fresh artifact directory; previous evidence is retained");
    let encoded = dir.join(format!("approved.{extension}"));
    let decoded = dir.join("dav1d.raw");
    std::fs::write(&encoded, bytes).unwrap();
    let base = match (s.subsampling, s.color.matrix_coefficients) {
        (ChromaSubsampling::Mono, _) => "gray",
        (ChromaSubsampling::Yuv420, _) => "yuv420p",
        (ChromaSubsampling::Yuv422, _) => "yuv422p",
        (ChromaSubsampling::Yuv444, 0) => "gbrp",
        (ChromaSubsampling::Yuv444, _) => "yuv444p",
        _ => panic!("unsupported oracle layout"),
    };
    let fmt = if s.bit_depth == 8 {
        base.to_owned()
    } else {
        format!("{base}{}le", s.bit_depth)
    };
    let result = Command::new("timeout")
        .args([
            "--kill-after=5s",
            "30s",
            "ffmpeg",
            "-v",
            "error",
            "-nostdin",
            "-y",
            "-threads",
            "1",
            "-c:v",
            "libdav1d",
            "-i",
        ])
        .arg(&encoded)
        .args([
            "-f",
            "rawvideo",
            "-pix_fmt",
            &fmt,
            "-fps_mode",
            "passthrough",
        ])
        .arg(&decoded)
        .output()
        .expect("FFmpeg is a required oracle");
    std::fs::write(dir.join("ffmpeg.stderr"), &result.stderr).unwrap();
    assert!(
        result.status.success(),
        "{name}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let expected: Vec<u8> = frames.iter().flat_map(samples).collect();
    std::fs::write(dir.join("expected.raw"), &expected).unwrap();
    assert_eq!(
        std::fs::read(decoded).unwrap(),
        expected,
        "{name}: independent decoded samples"
    );
}
