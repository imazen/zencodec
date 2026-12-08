//! Shared direct/image/lent mapping contract and default-refusing mux presentation admission.
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use zencodec::{
    CodecErrorExt, ErrorCategory, PixelRect as Rect,
    frame::{
        Frame, FrameGeometry, FrameInterpretation, FrameTiming, MapError, MappedPlanes, Picture,
        Presentation,
    },
    plane::{PlanarLayout, PlaneBuf, PlaneFormat, PlaneRole, PlaneView, SampleStride},
    sample::{ChromaSiting, ChromaSubsampling, SampleEncoding},
    time::{FrameDuration, TimeBase, Timestamp},
};
use zencodec_media::{
    container::{DynMuxer, MuxFinish, MuxHint, MuxTiming, Muxer, MuxerShim},
    frame::OwnedPlanes,
    output::{Forward, Output, PreparedOutput},
    packet::Packet,
    session::{SessionError, UnsupportedMedia},
    timeline::{EditRate, EditSegment, TrackTiming},
    track::{CodecId, TrackInfo, VideoTrackInfo},
};
use zenpixels::{AlphaMode, BitPacking, Cicp, ColorSpace, RenderingIntent, SampleType};

fn fmt_u16(bits: u8) -> PlaneFormat {
    let se = SampleEncoding::new(SampleType::U16, bits, 0).unwrap();
    PlaneFormat::new(PlaneRole::Y, SampleType::U16)
        .try_with_packing(se.to_bit_packing().unwrap())
        .unwrap()
}

fn interpretation() -> FrameInterpretation {
    FrameInterpretation::new(
        FrameGeometry::full(3, 1),
        PlanarLayout::new(
            &[fmt_u16(10)],
            ChromaSubsampling::Mono,
            ChromaSiting::Unknown,
        )
        .unwrap(),
    )
}

fn frame(picture: Arc<dyn Picture>, interpretation: FrameInterpretation) -> Frame {
    Frame::new(
        picture,
        Arc::new(interpretation),
        FrameTiming::default(),
        Presentation::default(),
    )
}

fn owned() -> Arc<dyn Picture> {
    Arc::new(OwnedPlanes::new(vec![
        PlaneBuf::from_samples(vec![0u16, 512, 1023], 3, 1, fmt_u16(10)).unwrap(),
    ]))
}

#[test]
fn context_and_alpha_lending_preserve_odd_coded_geometry_strides_and_payloads() {
    let y_fmt = PlaneFormat::new(PlaneRole::Y, SampleType::U16)
        .try_with_packing(BitPacking::msb(10).unwrap())
        .unwrap();
    let uv_fmt = PlaneFormat::new(PlaneRole::CrCb, SampleType::U16)
        .try_with_packing(BitPacking::msb(10).unwrap())
        .unwrap()
        .with_subsampling_420();
    let a_fmt = PlaneFormat::new(PlaneRole::Alpha, SampleType::U8);
    let layout = PlanarLayout::new(
        &[y_fmt, uv_fmt, a_fmt],
        ChromaSubsampling::Yuv420,
        ChromaSiting::Left,
    )
    .unwrap();
    let y = vec![0u16; 21];
    let y_pointer = y.as_ptr() as usize;
    let owner = Arc::new(OwnedPlanes::new(vec![
        PlaneBuf::from_samples_strided(y, 5, 3, SampleStride(7), y_fmt).unwrap(),
        PlaneBuf::from_samples_strided(vec![0u16; 16], 3, 2, SampleStride(8), uv_fmt).unwrap(),
        PlaneBuf::from_samples_strided(vec![255u8; 18], 5, 3, SampleStride(6), a_fmt).unwrap(),
    ]));
    let mut profile = vec![0u8; 132];
    profile[16..20].copy_from_slice(b"RGB ");
    profile[36..40].copy_from_slice(b"acsp");
    profile[64..87].copy_from_slice(b"private profile payload");
    let color_space = ColorSpace::Icc {
        profile: Arc::from(profile),
        color_channels: 3,
        alpha: AlphaMode::Straight,
        intent: RenderingIntent::RelativeColorimetric,
    };
    let mut geometry = FrameGeometry::full(5, 3);
    geometry.crop = Rect {
        x: 1,
        y: 1,
        width: 3,
        height: 2,
    };
    geometry.render = Some((9, 6));
    let signal = FrameInterpretation::new(geometry, layout)
        .with_color_space(color_space.clone())
        .with_alpha_mode(AlphaMode::Straight);
    assert!(!format!("{signal:?}").contains("private profile payload"));
    let f = frame(owner.clone(), signal);
    f.with_planar(None, |view| {
        assert_eq!((view.width(), view.height()), (5, 3));
        assert_eq!(view.effective_alpha(), Some(AlphaMode::Straight));
        assert_eq!(view.color(), Some(&color_space));
        assert_eq!(view.chroma_siting(), ChromaSiting::Left);
        let y_plane = view.planes()[0];
        assert_eq!(
            y_plane.row_as::<u16>(0).unwrap().as_ptr() as usize,
            y_pointer
        );
        assert_eq!(view.planes()[1].as_strided().unwrap().1, 16);
        assert_eq!(view.planes()[1].width(), 3);
    })
    .unwrap();
    assert_eq!(f.interpretation().geometry, geometry);
    zencodec_media_testkit::check_frame_interchange(&f).unwrap();
    assert_eq!(f.map().unwrap().plane_count(), 3);
    let replay = f.represent(FrameTiming::default(), Presentation::SHOW_EXISTING);
    assert!(f.shares_picture(&replay));
    assert!(Arc::ptr_eq(f.interpretation(), replay.interpretation()));
}

#[test]
fn unknown_context_is_not_invented_from_source_claims() {
    let f = frame(
        owned(),
        interpretation().with_color(zencodec::frame::ColorClaim::new(
            Some(Cicp::SRGB),
            None,
            Some(Cicp::SRGB),
        )),
    );
    f.with_planar(None, |view| {
        assert_eq!(view.color(), None);
    })
    .unwrap();
}

struct Native {
    format: PlaneFormat,
    calls: Arc<AtomicUsize>,
    stopped: Arc<AtomicBool>,
    fail: bool,
}
static NATIVE_SAMPLES: [u16; 3] = [0, 512, 1023];
struct Loan<'a>(&'a Native);
impl MappedPlanes for Loan<'_> {
    fn plane_count(&self) -> usize {
        1
    }
    fn plane(&self, index: usize) -> Option<PlaneView<'_>> {
        (index == 0).then(|| PlaneView::from_samples(&NATIVE_SAMPLES, 3, 1, self.0.format).unwrap())
    }
}
#[derive(Debug)]
struct NativeFailure;
impl std::fmt::Display for NativeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("native payload")
    }
}
impl std::error::Error for NativeFailure {}
impl Picture for Native {
    fn map(&self) -> Result<Box<dyn MappedPlanes + '_>, MapError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.stopped.store(true, Ordering::SeqCst);
        if self.fail {
            Err(MapError::Backend(Box::new(zencodec::At::wrap(
                NativeFailure,
            ))))
        } else {
            Ok(Box::new(Loan(self)))
        }
    }
}

#[test]
fn contradictory_format_refuses_before_any_consumer_callback() {
    let actual = fmt_u16(12);
    let f = frame(
        Arc::new(Native {
            format: actual,
            calls: Arc::new(AtomicUsize::new(0)),
            stopped: Arc::new(AtomicBool::new(false)),
            fail: false,
        }),
        interpretation(),
    );
    assert!(matches!(
        f.with_planar(None, |_| panic!("must not lend")),
        Err(MapError::Component {
            index: 0,
            actual_format,
            ..
        }) if actual_format == actual
    ));
    assert!(f.map().is_err());
}

#[test]
fn invalid_alpha_and_geometry_refuse_before_mapping() {
    for mode in 0..3 {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut signal = interpretation();
        if mode == 0 {
            signal.alpha_mode = Some(AlphaMode::Undefined);
        }
        if mode == 1 {
            signal.alpha_mode = Some(AlphaMode::Straight);
        }
        if mode == 2 {
            signal.geometry.crop.x = u32::MAX;
        }
        let f = frame(
            Arc::new(Native {
                format: fmt_u16(10),
                calls: calls.clone(),
                stopped: Arc::new(AtomicBool::new(false)),
                fail: false,
            }),
            signal,
        );
        assert!(matches!(
            f.map(),
            Err(MapError::AlphaInterpretation | MapError::InvalidGeometry)
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
}

struct Control(Arc<AtomicBool>);
impl enough::Stop for Control {
    fn check(&self) -> Result<(), enough::StopReason> {
        if self.0.load(Ordering::SeqCst) {
            Err(enough::StopReason::TimedOut)
        } else {
            Ok(())
        }
    }
}

#[test]
fn post_mapping_timeout_preserves_reason_and_native_failure_priority() {
    for fail in [false, true] {
        let stopped = Arc::new(AtomicBool::new(false));
        let control = zencodec::how_far::StopOnly::new(Control(stopped.clone()));
        let f = frame(
            Arc::new(Native {
                format: fmt_u16(10),
                calls: Arc::new(AtomicUsize::new(0)),
                stopped,
                fail,
            }),
            interpretation(),
        );
        let error = f
            .with_planar(Some(&control), |_| panic!("stopped mapping must not lend"))
            .unwrap_err();
        if fail {
            assert!(zencodec::find_cause::<NativeFailure>(&error).is_some());
        } else {
            assert_eq!(
                error.error_category(),
                Some(ErrorCategory::Stopped(enough::StopReason::TimedOut))
            );
        }
        assert!(!format!("{error:?}").contains("native payload"));
    }
}

#[test]
fn shared_interchange_checks_float_payload_bits_and_unshifted_12bit_codes() {
    for floating in [false, true] {
        let (plane, fmt) = if floating {
            let fmt = PlaneFormat::new(PlaneRole::Y, SampleType::F32);
            (
                PlaneBuf::from_samples_strided(
                    vec![
                        f32::from_bits(0x7fc00077),
                        -0.0,
                        -2.0,
                        1000.0,
                        77.0,
                        0.5,
                        1.0,
                        2.0,
                        3.0,
                        0.0,
                    ],
                    4,
                    2,
                    SampleStride(5),
                    fmt,
                )
                .unwrap(),
                fmt,
            )
        } else {
            let fmt = fmt_u16(12);
            (
                PlaneBuf::from_samples_strided(
                    vec![0u16, 1, 2048, 4095, 0xffff, 57, 234, 577, 1023, 0],
                    4,
                    2,
                    SampleStride(5),
                    fmt,
                )
                .unwrap(),
                fmt,
            )
        };
        let owner = Arc::new(OwnedPlanes::new(vec![plane]));
        let signal = FrameInterpretation::new(
            FrameGeometry::full(4, 2),
            PlanarLayout::new(&[fmt], ChromaSubsampling::Mono, ChromaSiting::Unknown).unwrap(),
        );
        zencodec_media_testkit::check_frame_interchange(&frame(owner, signal)).unwrap();
    }
}

#[derive(Debug)]
struct StubMuxError;
impl std::fmt::Display for StubMuxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("stub mux error")
    }
}
impl std::error::Error for StubMuxError {}

struct RecordingMux {
    allow_presentation: bool,
    pending: Vec<u8>,
    began_presentation: bool,
}

impl Muxer for RecordingMux {
    type Error = StubMuxError;

    fn begin(
        &mut self,
        _tracks: &[TrackInfo],
        _hint: MuxHint,
    ) -> Result<MuxTiming, SessionError<Self::Error>> {
        self.pending.extend_from_slice(b"HDR");
        Ok(MuxTiming::streaming())
    }

    fn begin_exact_timing(
        &mut self,
        _tracks: &[TrackInfo],
        _hint: MuxHint,
    ) -> Result<MuxTiming, SessionError<Self::Error>> {
        self.pending.extend_from_slice(b"EXACT");
        Ok(MuxTiming::streaming())
    }

    fn begin_exact_presentation(
        &mut self,
        _tracks: &[TrackInfo],
        _hint: MuxHint,
    ) -> Result<MuxTiming, SessionError<Self::Error>> {
        if !self.allow_presentation {
            return Err(SessionError::Unsupported(
                UnsupportedMedia::PresentationTimeline,
            ));
        }
        self.began_presentation = true;
        self.pending.extend_from_slice(b"PRES");
        Ok(MuxTiming::streaming())
    }

    fn write_packet(
        &mut self,
        _packet: Packet,
        _pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), SessionError<Self::Error>> {
        Ok(())
    }

    fn pending_output(&self) -> &[u8] {
        &self.pending
    }

    fn consume_output(&mut self, n: usize) {
        let n = n.min(self.pending.len());
        self.pending.drain(..n);
    }

    fn take_output(&mut self, into: &mut Vec<u8>) {
        into.append(&mut self.pending);
    }

    fn finish(
        mut self,
        _pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<MuxFinish, SessionError<Self::Error>> {
        Ok(MuxFinish::new(
            core::mem::take(&mut self.pending),
            Vec::new(),
        ))
    }
}

#[test]
fn mux_presentation_admission_defaults_to_refusal_and_forwards_through_dyn() {
    let tb = TimeBase::new(1, 30).unwrap();
    let edited_track = TrackInfo::video(0, CodecId::Av1, tb, VideoTrackInfo::new(16, 16))
        .with_timing(
            TrackTiming::empty().with_edits(Arc::from([EditSegment::Media {
                start: Timestamp::new(0, tb),
                duration: FrameDuration::new(10, 30).unwrap(),
                rate: EditRate::UNIT,
            }])),
        )
        .build()
        .unwrap();
    let legacy_edit_track = TrackInfo::video(0, CodecId::Av1, tb, VideoTrackInfo::new(16, 16))
        .with_edit_delay_ticks(4)
        .build()
        .unwrap();

    // Default Muxer refuses edited tracks before writing any bytes.
    let mut out_buf = Vec::new();
    let err = Output::new(
        RecordingMux {
            allow_presentation: false,
            pending: Vec::new(),
            began_presentation: false,
        },
        Forward(&mut out_buf),
        std::slice::from_ref(&edited_track),
        None,
    )
    .err()
    .expect("edited track must refuse without presentation admission");
    assert_eq!(err.emitted, 0);
    assert!(out_buf.is_empty());

    // Container-timing route also refuses edited tracks instead of silently dropping edits.
    let mut out_buf2 = Vec::new();
    let err = Output::with_container_timing(
        RecordingMux {
            allow_presentation: true,
            pending: Vec::new(),
            began_presentation: false,
        },
        Forward(&mut out_buf2),
        std::slice::from_ref(&edited_track),
        None,
    )
    .err()
    .expect("container timing must refuse edited tracks");
    assert_eq!(err.emitted, 0);
    assert!(out_buf2.is_empty());

    // Incomplete legacy scalar edit refuses even when the muxer opts in.
    let mut out_buf3 = Vec::new();
    let err = PreparedOutput::preserving_presentation(
        RecordingMux {
            allow_presentation: true,
            pending: Vec::new(),
            began_presentation: false,
        },
        Forward(&mut out_buf3),
        std::slice::from_ref(&legacy_edit_track),
        None,
    )
    .err()
    .expect("incomplete legacy scalar edit must refuse");
    assert_eq!(err.emitted, 0);
    assert!(out_buf3.is_empty());

    // Opt-in muxer admits complete presentation and sets DestinationFacts::exact_presentation.
    let mut out_buf4 = Vec::new();
    let prepared = PreparedOutput::preserving_presentation(
        RecordingMux {
            allow_presentation: true,
            pending: Vec::new(),
            began_presentation: false,
        },
        Forward(&mut out_buf4),
        std::slice::from_ref(&edited_track),
        None,
    )
    .expect("opt-in muxer accepts complete presentation");
    assert!(prepared.facts().exact_presentation);
    assert!(prepared.facts().exact_timing);
    let output = prepared.publish(None).unwrap();
    let stats = output.finish(None).unwrap();
    assert_eq!(stats.emitted, 4);
    assert_eq!(out_buf4, b"PRES");

    // DynMuxer / MuxerShim forwards begin_exact_presentation.
    let mut dyn_mux = MuxerShim(RecordingMux {
        allow_presentation: true,
        pending: Vec::new(),
        began_presentation: false,
    });
    assert!(
        dyn_mux
            .begin_exact_presentation(std::slice::from_ref(&edited_track), MuxHint::forward_only())
            .is_ok()
    );
}

#[test]
fn owned_planes_from_planar_and_with_planar_zero_box_fast_path() {
    let y_fmt = PlaneFormat::new(PlaneRole::Y, SampleType::U8);
    let cb_fmt = PlaneFormat::new(PlaneRole::Cb, SampleType::U8).with_subsampling_420();
    let cr_fmt = PlaneFormat::new(PlaneRole::Cr, SampleType::U8).with_subsampling_420();
    let planar = zenpixels::PlanarBuf::new(
        4,
        4,
        vec![
            PlaneBuf::from_samples((0u8..16).collect(), 4, 4, y_fmt).unwrap(),
            PlaneBuf::from_samples(vec![128u8; 4], 2, 2, cb_fmt).unwrap(),
            PlaneBuf::from_samples(vec![132u8; 4], 2, 2, cr_fmt).unwrap(),
        ],
    )
    .unwrap();
    let y_ptr = planar.planes()[0].row(0).as_ptr() as usize;
    let owner = Arc::new(OwnedPlanes::from_planar(planar));
    assert_eq!(owner.direct_plane_count(), Some(3));
    assert_eq!(owner.plane_view(0).unwrap().row(0).as_ptr() as usize, y_ptr);

    let layout = PlanarLayout::new(
        &[y_fmt, cb_fmt, cr_fmt],
        ChromaSubsampling::Yuv420,
        ChromaSiting::Center,
    )
    .unwrap();
    let f = frame(
        owner,
        FrameInterpretation::new(FrameGeometry::full(4, 4), layout),
    );
    f.with_planar(None, |view| {
        assert_eq!(view.planes().len(), 3);
        assert_eq!(view.planes()[0].row(0).as_ptr() as usize, y_ptr);
        assert_eq!(view.planes()[0].row(0), &[0, 1, 2, 3]);
    })
    .unwrap();
    zencodec_media_testkit::check_frame_interchange(&f).unwrap();
}
