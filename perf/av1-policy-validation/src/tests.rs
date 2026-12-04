use std::{
    convert::Infallible,
    error::Error,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
};
use zenpixels::sample::ChromaSubsampling;

use enough::{Stop, StopReason};
use zenavif::media::{Av1SessionError, Av1VideoDecoder};
use zencodec::how_far::NoPulse;
use zencodec::{
    At,
    operation::{Decision, DecisionCode, Decline, FrameSummary, PolicySet, Question},
    time::{TimeBase, Timestamp},
};
use zencodec_media::{
    frame::{Frame, Picture},
    packet::Packet,
    policy::{Stage, VideoPolicyDecoder},
    session::{CodecConfig, Receive, SendStatus, SessionError, VideoDecoder, VideoStreamInfo},
    track::{CodecId, VideoTrackInfo},
};
use zenpixels::Cicp;

use crate::fixtures::*;

#[derive(Default)]
struct Observed {
    pictures: Mutex<Vec<Weak<dyn Picture>>>,
    dropped: AtomicBool,
}
/// Observes the actual native result without replacing its storage or facts.
struct Watched {
    decoder: Av1VideoDecoder,
    observed: Arc<Observed>,
}
impl Drop for Watched {
    fn drop(&mut self) {
        self.observed.dropped.store(true, Ordering::SeqCst);
    }
}
impl VideoDecoder for Watched {
    type Error = Av1SessionError;
    fn configure(
        &mut self,
        config: &CodecConfig,
        stop: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), SessionError<Self::Error>> {
        self.decoder.configure(config, stop)
    }
    fn send(
        &mut self,
        packet: &mut Packet,
        stop: Option<&dyn zencodec::Pulse>,
    ) -> Result<SendStatus, SessionError<Self::Error>> {
        self.decoder.send(packet, stop)
    }
    fn receive(
        &mut self,
        stop: Option<&dyn zencodec::Pulse>,
    ) -> Result<Receive<Frame>, SessionError<Self::Error>> {
        let output = self.decoder.receive(stop)?;
        if let Receive::Ready(frame) = &output {
            self.observed
                .pictures
                .lock()
                .unwrap()
                .push(Arc::downgrade(frame.picture()));
        }
        Ok(output)
    }
    fn end_input(
        &mut self,
        stop: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), SessionError<Self::Error>> {
        self.decoder.end_input(stop)
    }
    fn reset(
        &mut self,
        stop: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), SessionError<Self::Error>> {
        self.decoder.reset(stop)
    }
    fn stream_info(&self) -> Option<&VideoStreamInfo> {
        self.decoder.stream_info()
    }
}
fn watched(threads: u32) -> (Watched, Arc<Observed>) {
    watched_with_limit(threads, None)
}
fn watched_with_limit(threads: u32, picture_bytes: Option<usize>) -> (Watched, Arc<Observed>) {
    let observed = Arc::new(Observed::default());
    let mut settings = rav1d_safe::Settings::default();
    settings.threads = threads;
    settings.max_frame_delay = 4;
    settings.max_picture_bytes = picture_bytes;
    (
        Watched {
            decoder: Av1VideoDecoder::with_settings(settings).unwrap(),
            observed: Arc::clone(&observed),
        },
        observed,
    )
}

#[test]
fn approved_native_frames_reencode_exactly_under_independent_decoder() {
    let root = std::env::var_os("AV1_POLICY_ARTIFACTS")
        .expect("AV1_POLICY_ARTIFACTS must name a fresh persistent artifact directory");
    let root = std::path::Path::new(&root);
    std::fs::create_dir_all(root).unwrap();
    for bits in [8, 10, 12] {
        for (sub, identity) in [
            (ChromaSubsampling::Mono, false),
            (ChromaSubsampling::Yuv420, false),
            (ChromaSubsampling::Yuv422, false),
            (ChromaSubsampling::Yuv444, false),
            (ChromaSubsampling::Yuv444, true),
        ] {
            let s = settings(bits, sub, identity);
            let inputs: Vec<_> = (0..3).map(|i| frame(&s, i)).collect();
            let (config, packets) = encode(s.clone(), &inputs);
            for picture_bytes in [None, Some(1024 * 1024)] {
                let (native, observed) = watched_with_limit(4, picture_bytes);
                let mut seen = Vec::new();
                let mut decoder = VideoPolicyDecoder::new(
                    native,
                    |question: Question<'_>| -> Result<Decision, At<Infallible>> {
                        let Question::Frame {
                            interpretation,
                            timing,
                            choices,
                        } = question
                        else {
                            panic!("expected frame decision")
                        };
                        assert_eq!(
                            interpretation.uniform_code_encoding().unwrap().code_bits(),
                            bits
                        );
                        assert_eq!(interpretation.layout.subsampling(), sub);
                        let input = inputs[0].interpretation();
                        assert!(
                            interpretation
                                .layout
                                .planes()
                                .iter()
                                .map(|p| p.role())
                                .eq(input.layout.planes().iter().map(|p| p.role()))
                        );
                        assert_eq!(interpretation.color.bitstream, Some(s.color));
                        seen.push(FrameSummary::new(interpretation, timing));
                        Ok(Decision::choose(choices.first().unwrap()))
                    },
                );
                let outputs = decode(&mut decoder, &config, &packets, Some(&NoPulse)).unwrap();
                assert_eq!(outputs.len(), inputs.len());
                assert_eq!(decoder.report().decisions().count(), inputs.len());
                for ((output, input), owner) in outputs
                    .iter()
                    .zip(&inputs)
                    .zip(observed.pictures.lock().unwrap().iter())
                {
                    assert!(Arc::ptr_eq(output.picture(), &owner.upgrade().unwrap()));
                    assert_eq!(samples(output), samples(input));
                    assert_eq!(output.timing().pts, input.timing().pts);
                }
                decoder.reset(Some(&NoPulse)).unwrap();
                drop(decoder);
                assert!(observed.dropped.load(Ordering::SeqCst));
                assert_eq!(seen.len(), inputs.len());
                // Re-encode the original native owners, after their decoder is gone.
                let (_, approved) = encode(s.clone(), &outputs);
                oracle(
                    root,
                    &format!(
                        "{bits}-{sub:?}-identity-{identity}-bounded-{}",
                        picture_bytes.is_some()
                    ),
                    &s,
                    &approved,
                    &inputs,
                );
                drop(outputs);
                assert!(
                    observed
                        .pictures
                        .lock()
                        .unwrap()
                        .iter()
                        .all(|p| p.upgrade().is_none())
                );
            }
        }
    }
}

#[test]
fn queued_native_epochs_present_original_facts_to_policy() {
    let s = settings(10, ChromaSubsampling::Yuv420, false).with_color(Cicp::new(2, 2, 2, true));
    let inputs: Vec<_> = (0..7).map(|i| frame(&s, i)).collect();
    let (base, packets) = encode(s.clone(), &inputs);
    assert_eq!(packets.len(), inputs.len());
    let clocks = [TB, TimeBase::hz(90_000).unwrap()];
    let colors = [Cicp::new(1, 13, 1, true), Cicp::new(9, 16, 9, true)];
    for threads in [1, 4] {
        let (native, _) = watched(threads);
        let mut seen = Vec::new();
        let mut decoder = VideoPolicyDecoder::new(
            native,
            |question: Question<'_>| -> Result<Decision, At<Infallible>> {
                let Question::Frame {
                    interpretation,
                    timing,
                    ..
                } = question
                else {
                    panic!("expected frame decision")
                };
                seen.push(FrameSummary::new(interpretation, timing));
                Ok(Decision::UsePreset)
            },
        );
        let mut outputs = Vec::new();
        for (i, packet) in packets.iter().enumerate() {
            let mut config = base.clone().with_epoch(i as u32);
            config.time_base = clocks[i % 2];
            config.video = Some(VideoTrackInfo::new(s.width, s.height).with_color(colors[i % 2]));
            decoder.configure(&config, Some(&NoPulse)).unwrap();
            let mut packet = packet
                .clone()
                .with_pts(Timestamp::new(i as i64 * 40, config.time_base))
                .with_config_epoch(config.epoch)
                .with_ordinal(7)
                .with_input_offset(1000 + i as u64);
            while decoder.send(&mut packet, Some(&NoPulse)).unwrap() != SendStatus::Accepted {
                let Receive::Ready(frame) = decoder.receive(Some(&NoPulse)).unwrap() else {
                    panic!("decoder stalled")
                };
                outputs.push(frame);
            }
        }
        decoder
            .configure(&base.clone().with_epoch(99), Some(&NoPulse))
            .unwrap();
        decoder.end_input(Some(&NoPulse)).unwrap();
        loop {
            match decoder.receive(Some(&NoPulse)).unwrap() {
                Receive::Ready(frame) => outputs.push(frame),
                Receive::EndOfStream => break,
                other => panic!("drain stalled: {other:?}"),
            }
        }
        drop(decoder);
        assert_eq!(seen.len(), inputs.len());
        for (i, ((facts, output), input)) in seen.iter().zip(&outputs).zip(&inputs).enumerate() {
            assert_eq!(facts.config_epoch, i as u32);
            assert_eq!(facts.color.bitstream, Some(s.color));
            assert_eq!(facts.color.container, Some(colors[i % 2]));
            assert_eq!(facts.color.resolved, Some(colors[i % 2]));
            assert_eq!(
                facts.timing.pts,
                Some(Timestamp::new(i as i64 * 40, clocks[i % 2]))
            );
            assert_eq!(facts.timing.packet_ordinal, Some(7));
            assert_eq!(facts.timing.input_offset, Some(1000 + i as u64));
            assert_eq!(samples(output), samples(input));
        }
    }
}

#[test]
fn one_native_packet_with_multiple_presentations_asks_for_each() {
    let s = settings(8, ChromaSubsampling::Yuv420, false);
    let inputs: Vec<_> = (0..3).map(|i| frame(&s, i)).collect();
    let (config, packets) = encode(s, &inputs);
    let combined = Packet::from_vec(packets.iter().flat_map(|p| p.bytes()).copied().collect())
        .unwrap()
        .with_ordinal(7)
        .with_input_offset(1234);
    let mut seen = 0;
    let (native, _) = watched(4);
    let mut decoder = VideoPolicyDecoder::new(
        native,
        |question: Question<'_>| -> Result<Decision, At<Infallible>> {
            let Question::Frame { timing, .. } = question else {
                panic!("expected frame decision")
            };
            assert_eq!(timing.packet_ordinal, Some(7));
            assert_eq!(timing.input_offset, Some(1234));
            seen += 1;
            Ok(Decision::UsePreset)
        },
    );
    let outputs = decode(&mut decoder, &config, &[combined], Some(&NoPulse)).unwrap();
    drop(decoder);
    assert_eq!(seen, 3);
    assert_eq!(
        outputs.iter().map(samples).collect::<Vec<_>>(),
        inputs.iter().map(samples).collect::<Vec<_>>()
    );
}

#[derive(Debug)]
struct TenantError;
impl std::fmt::Display for TenantError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("private tenant rule")
    }
}
impl Error for TenantError {}
struct Cancel(AtomicBool);
impl Stop for Cancel {
    fn check(&self) -> Result<(), StopReason> {
        if self.0.load(Ordering::SeqCst) {
            Err(StopReason::Cancelled)
        } else {
            Ok(())
        }
    }
}
fn cause<'a, E: Error + 'static>(mut error: &'a (dyn Error + 'static)) -> &'a E {
    loop {
        if let Some(found) = error.downcast_ref::<E>() {
            return found;
        }
        error = error
            .source()
            .expect("original cause must remain inspectable");
    }
}

#[test]
fn native_refusal_stale_choice_error_cancel_and_unwind_release_held_picture() {
    let s = settings(10, ChromaSubsampling::Yuv420, false);
    let inputs: Vec<_> = (0..3).map(|i| frame(&s, i)).collect();
    let (config, packets) = encode(s, &inputs);
    for mode in 0..5 {
        let (native, observed) = watched(4);
        let stop = Cancel(AtomicBool::new(false));
        let mut token = None;
        let mut decoder = VideoPolicyDecoder::new(
            native,
            |question: Question<'_>| -> Result<Decision, At<TenantError>> {
                let Question::Frame { choices, .. } = question else {
                    panic!("expected frame decision")
                };
                let Some(first) = token else {
                    token = Some(choices.first().unwrap().id());
                    return Ok(Decision::UsePreset);
                };
                match mode {
                    0 => Ok(Decision::decline(Decline::ApplicationRule)),
                    1 => Ok(Decision::Choose(first)),
                    2 => Err(At::wrap(TenantError).at_named("private-policy-location")),
                    3 => {
                        stop.0.store(true, Ordering::SeqCst);
                        Ok(Decision::UsePreset)
                    }
                    _ => panic!("caught application callback panic"),
                }
            },
        );
        decoder
            .configure(&config, Some(&zencodec::how_far::StopOnly::borrowed(&stop)))
            .unwrap();
        for packet in &packets {
            assert_eq!(
                decoder
                    .send(
                        &mut packet.clone(),
                        Some(&zencodec::how_far::StopOnly::borrowed(&stop))
                    )
                    .unwrap(),
                SendStatus::Accepted
            );
        }
        decoder.end_input(Some(&NoPulse)).unwrap();
        let Receive::Ready(old) = decoder
            .receive(Some(&zencodec::how_far::StopOnly::borrowed(&stop)))
            .unwrap()
        else {
            panic!("first presentation missing")
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            decoder.receive(Some(&zencodec::how_far::StopOnly::borrowed(&stop)))
        }));
        if mode == 4 {
            assert!(result.is_err());
        } else {
            let SessionError::Codec(error) = result.unwrap().unwrap_err() else {
                panic!("missing policy error")
            };
            assert_eq!(error.stage(), Stage::Policy);
            assert_eq!(
                error.report().decisions().last().unwrap().code,
                [
                    DecisionCode::Declined,
                    DecisionCode::InvalidChoice,
                    DecisionCode::CallbackFailed,
                    DecisionCode::Stopped
                ][mode]
            );
            assert!(!format!("{error:?} {error}").contains("private"));
            if mode == 2 {
                assert!(cause::<At<TenantError>>(&error).frame_count() > 0);
            }
        }
        assert!(decoder.is_failed());
        assert!(observed.dropped.load(Ordering::SeqCst));
        assert!(matches!(
            decoder.receive(Some(&NoPulse)),
            Err(SessionError::Finished)
        ));
        assert!(matches!(
            decoder.reset(Some(&NoPulse)),
            Err(SessionError::Finished)
        ));
        let pictures = observed.pictures.lock().unwrap();
        assert_eq!(pictures.len(), 2);
        assert!(Arc::ptr_eq(old.picture(), &pictures[0].upgrade().unwrap()));
        assert!(
            pictures[1].upgrade().is_none(),
            "unpublished native frame leaked"
        );
        assert_eq!(samples(&old), samples(&inputs[0]));
        drop(old);
        assert!(pictures[0].upgrade().is_none());
    }
}

#[test]
fn native_error_keeps_rav1d_whereat_trace_through_policy_and_erasure() {
    fn check<D: VideoDecoder + ?Sized>(decoder: &mut D, observed: &Observed) {
        decoder
            .configure(&CodecConfig::new(CodecId::Av1, TB), Some(&NoPulse))
            .unwrap();
        let error = decoder
            .send(&mut Packet::from_vec(vec![0xff]).unwrap(), Some(&NoPulse))
            .unwrap_err();
        let trace = cause::<At<rav1d_safe::Error>>(&error);
        assert_eq!(trace.error(), &rav1d_safe::Error::InvalidData);
        assert!(trace.frame_count() > 0);
        assert!(observed.dropped.load(Ordering::SeqCst));
        assert!(matches!(
            decoder.receive(Some(&NoPulse)),
            Err(SessionError::Finished)
        ));
    }
    let (native, observed) = watched(1);
    check(
        &mut VideoPolicyDecoder::new(native, PolicySet::new()),
        &observed,
    );
    let (native, observed) = watched(1);
    let mut erased = zencodec_media::session::erase_video_decoder(VideoPolicyDecoder::new(
        native,
        PolicySet::new(),
    ));
    check(&mut *erased, &observed);
}

#[test]
fn guide_default_and_midstream_preview_rule_execute_on_native_frames() {
    let s = settings(10, ChromaSubsampling::Yuv420, false).with_color(Cicp::new(2, 2, 2, true));
    let inputs: Vec<_> = (0..2).map(|i| frame(&s, i)).collect();
    let (config, packets) = encode(s, &inputs);
    let mut ordinary = crate::checked_video::open_video().unwrap();
    let frames = decode(&mut ordinary, &config, &packets, Some(&NoPulse)).unwrap();
    assert_eq!(
        frames.iter().map(samples).collect::<Vec<_>>(),
        inputs.iter().map(samples).collect::<Vec<_>>()
    );
    let mut preview = crate::checked_video::open_preview().unwrap();
    let colors = [Cicp::new(1, 13, 1, true), Cicp::new(9, 16, 9, true)];
    for (i, (packet, color)) in packets.iter().zip(colors).enumerate() {
        let config = config
            .clone()
            .with_epoch(i as u32)
            .with_video(VideoTrackInfo::new(17, 13).with_color(color));
        preview.configure(&config, Some(&NoPulse)).unwrap();
        let mut packet = packet.clone().with_config_epoch(config.epoch);
        assert_eq!(
            preview.send(&mut packet, Some(&NoPulse)).unwrap(),
            SendStatus::Accepted
        );
        if i == 0 {
            let Receive::Ready(frame) = preview.receive(Some(&NoPulse)).unwrap() else {
                panic!("accepted preview frame missing")
            };
            assert_eq!(samples(&frame), samples(&inputs[0]));
        }
    }
    preview.end_input(Some(&NoPulse)).unwrap();
    let error = preview.receive(Some(&NoPulse)).unwrap_err();
    assert!(cause::<At<crate::checked_video::PreviewTransfer>>(&error).frame_count() > 0);
    assert!(preview.is_failed());
    let record = preview.report().decisions().last().unwrap();
    let zencodec::operation::DecisionContext::Frame(facts) = record.context else {
        panic!("missing frame facts")
    };
    assert_eq!(facts.config_epoch, 1);
    assert_eq!(facts.color.resolved, Some(colors[1]));
}

#[test]
fn guide_native_storage_refusal_precedes_publication_and_keeps_native_cause() {
    let s = settings(10, ChromaSubsampling::Yuv420, false);
    let inputs: Vec<_> = (0..3).map(|i| frame(&s, i)).collect();
    let (config, packets) = encode(s, &inputs);
    let mut decoder = crate::checked_video::open_video_with_picture_limit(0).unwrap();
    let error = decode(&mut decoder, &config, &packets, Some(&NoPulse)).unwrap_err();
    let trace = cause::<At<rav1d_safe::Error>>(&error);
    assert!(matches!(trace.error(), rav1d_safe::Error::Other(message)
        if message == "native picture storage limit exceeded"));
    assert!(trace.frame_count() > 0);
    let error = cause::<zencodec_media::policy::Error>(&error);
    assert_eq!(error.stage(), Stage::Decode);
    assert_eq!(error.report().decisions().count(), 0);
    assert_eq!(decoder.report().decisions().count(), 0);
    assert!(decoder.is_failed());

    let mut decoder = crate::checked_video::open_video_with_picture_limit(1024 * 1024).unwrap();
    let frames = decode(&mut decoder, &config, &packets, Some(&NoPulse)).unwrap();
    assert_eq!(decoder.report().decisions().count(), inputs.len());
    drop(decoder);
    assert_eq!(
        frames.iter().map(samples).collect::<Vec<_>>(),
        inputs.iter().map(samples).collect::<Vec<_>>()
    );

    for threads in [1, 4] {
        let (native, observed) = watched_with_limit(threads, Some(0));
        let mut decoder = VideoPolicyDecoder::new(
            native,
            |_question: Question<'_>| -> Result<Decision, At<Infallible>> {
                panic!("publication policy ran despite native storage refusal")
            },
        );
        assert!(decode(&mut decoder, &config, &packets, Some(&NoPulse)).is_err());
        assert!(decoder.is_failed());
        assert!(observed.dropped.load(Ordering::SeqCst));
        assert!(observed.pictures.lock().unwrap().is_empty());
    }
}

#[test]
fn native_factory_workspace_admission_precedes_rav1d_construction() {
    use std::sync::atomic::AtomicUsize;
    for strict in [false, true] {
        let calls = AtomicUsize::new(0);
        let result = VideoPolicyDecoder::try_new(
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                Av1VideoDecoder::with_settings(rav1d_safe::Settings::default())
            },
            if strict {
                PolicySet::new().with_workspace_limit(u64::MAX)
            } else {
                PolicySet::new()
            },
            None,
        );
        assert_eq!(calls.load(Ordering::SeqCst), usize::from(!strict));
        if strict {
            let Err(error) = result else {
                panic!("unknown native workspace admitted")
            };
            assert_eq!(error.stage(), Stage::Policy);
            assert!(
                error
                    .source()
                    .unwrap()
                    .is::<zencodec::operation::UnmetRequirements>()
            );
        } else {
            let mut decoder = result.unwrap();
            decoder
                .configure(&CodecConfig::new(CodecId::Av1, TB), None)
                .unwrap();
            let error = decoder
                .send(&mut Packet::from_vec(vec![0xff]).unwrap(), None)
                .unwrap_err();
            assert_eq!(
                cause::<At<rav1d_safe::Error>>(&error).error(),
                &rav1d_safe::Error::InvalidData
            );
            assert!(decoder.is_failed());
        }
    }
}

#[test]
fn native_mp4_track_facts_agree_across_input_drivers() {
    use zencodec_media::{
        container::{MuxHint, Muxer},
        limits::MediaLimits,
        track::TrackInfo,
    };
    let settings = settings(8, ChromaSubsampling::Yuv444, true);
    let input: Vec<_> = (0..3).map(|i| frame(&settings, i)).collect();
    let (config, packets) = encode(settings, &input);
    let mut track = TrackInfo::video(
        0,
        config.codec.clone(),
        config.time_base,
        config.video.unwrap(),
    )
    .with_config_epoch(config.epoch);
    if let Some(private) = config.private {
        track = track.with_codec_private(private);
    }
    let track = track.build().unwrap();
    for hint in [MuxHint::default(), MuxHint::forward_only()] {
        let mut mux = zenmp4::Mp4Muxer::new();
        mux.begin(core::slice::from_ref(&track), hint).unwrap();
        let mut bytes = Vec::new();
        mux.take_output(&mut bytes);
        for packet in &packets {
            mux.write_packet(packet.clone(), None).unwrap();
            mux.take_output(&mut bytes);
        }
        mux.finish(None).unwrap().apply_to(&mut bytes).unwrap();
        zencodec_media_testkit::check_demuxer_contract(
            || zenmp4::Mp4Demuxer::new(MediaLimits::default()),
            &bytes,
        )
        .unwrap();
    }
}

#[test]
fn native_av1_presentation_cursor_clips_repeats_and_detects_missing_frames() {
    use presentation_map_experiment::{Content, Cursor, Edit, Error, Extent, Interval, Plan, Time};
    use zencodec::time::FrameDuration;
    let settings = settings(8, ChromaSubsampling::Yuv444, true);
    let input: Vec<_> = (0..3).map(|i| frame(&settings, i)).collect();
    let (config, packets) = encode(settings, &input);
    let decoded = decode(&mut watched(1).0, &config, &packets, None).unwrap();
    assert_eq!(decoded.len(), 3);
    for (actual, expected) in decoded.iter().zip(&input) {
        assert_eq!(samples(actual), samples(expected));
    }
    let finite = |duration, start, rate| Edit {
        extent: Extent::Finite(FrameDuration::new(duration, 1000).unwrap()),
        content: Content::Media {
            start: Timestamp::new(start, TB),
            rate_num: rate,
            rate_den: 1,
        },
    };
    let plan = Plan::new(
        Timestamp::new(0, TB),
        &[finite(40, 20, 2), finite(40, 0, 1), finite(30, 40, 0)],
    )
    .unwrap();
    let interval = |frame: &Frame| {
        let timing = frame.timing();
        let start = timing.pts.unwrap();
        // The test's demux-side fixture supplies the final duration explicitly;
        // this is not a claim that the native decoder discovers final duration.
        let end = Timestamp::new(start.ticks() + 40, TB);
        Interval::new(Time::timestamp(start), Time::timestamp(end)).unwrap()
    };
    let mut visible = Vec::new();
    for segment in plan.segments() {
        let mut cursor = Cursor::new(*segment).unwrap();
        for (index, frame) in decoded.iter().enumerate() {
            if let Some(output) = cursor.push(interval(frame)).unwrap() {
                visible.push((
                    index,
                    output.start().on_clock(TB).unwrap().ticks(),
                    output.end().on_clock(TB).unwrap().ticks(),
                ));
                assert_eq!(samples(frame), samples(&input[index]));
            }
        }
        cursor.finish().unwrap();
    }
    // Clip 20..100 ms at double rate, repeat the first frame, then dwell on
    // frame 1. Pixel ownership stays with the decoded frame; only time changes.
    assert_eq!(
        visible,
        [
            (0, 0, 10),
            (1, 10, 30),
            (2, 30, 40),
            (0, 40, 80),
            (1, 80, 110)
        ]
    );
    let mut missing = Cursor::new(plan.segments()[0]).unwrap();
    missing.push(interval(&decoded[0])).unwrap();
    assert_eq!(
        missing.push(interval(&decoded[2])),
        Err(Error::MissingCoverage)
    );
    assert_eq!(missing.finish(), Err(Error::Terminal));
}
