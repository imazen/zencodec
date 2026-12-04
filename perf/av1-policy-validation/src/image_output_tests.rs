use crate::fixtures::*;
use std::sync::Arc;
use zenavif::media::Av1VideoDecoder;
use zencodec::how_far::NoPulse;
use zencodec::operation::FrameSummary;
use zencodec_media::session::VideoDecoder;
use zenpixels::SampleType;
use zenpixels::sample::ChromaSubsampling;

#[test]
fn output_native_av1_keeps_mapping_ownership_codes_roles_and_timing() {
    let artifacts = std::env::var_os("AV1_POLICY_ARTIFACTS")
        .expect("AV1_POLICY_ARTIFACTS must name persistent output");
    let root = std::path::Path::new(&artifacts);
    std::fs::create_dir_all(root).unwrap();
    for bits in [8, 10, 12] {
        for (sub, identity) in [
            (ChromaSubsampling::Mono, false),
            (ChromaSubsampling::Yuv420, false),
            (ChromaSubsampling::Yuv422, false),
            (ChromaSubsampling::Yuv444, false),
            (ChromaSubsampling::Yuv444, true),
        ] {
            let settings = settings(bits, sub, identity);
            let inputs: Vec<_> = (0..3).map(|i| frame(&settings, i)).collect();
            let (config, packets) = encode(settings.clone(), &inputs);
            let mut native_settings = rav1d_safe::Settings::default();
            native_settings.threads = 1;
            let mut decoder = Av1VideoDecoder::with_settings(native_settings).unwrap();
            let frames = decode(&mut decoder, &config, &packets, Some(&NoPulse)).unwrap();
            assert_eq!(frames.len(), inputs.len());
            oracle(
                root,
                &format!("output-{bits}-{sub:?}-{identity}"),
                &settings,
                &packets,
                &frames,
            );
            decoder.reset(Some(&NoPulse)).unwrap();
            drop(decoder);
            for (native, input) in frames.into_iter().zip(inputs) {
                let expected = samples(&native);
                assert_eq!(expected, samples(&input));
                let interpretation = native.interpretation().clone();
                let timing = native.timing();
                let presentation = native.presentation();
                let owner = Arc::downgrade(native.picture());
                let addresses: Vec<_> = {
                    let mapped = native.map().unwrap();
                    (0..mapped.plane_count())
                        .map(|p| {
                            let plane = mapped.plane(p).unwrap();
                            assert!(matches!(
                                plane.format().sample(),
                                SampleType::U8 | SampleType::U16
                            ));
                            plane.row(0).as_ptr() as usize
                        })
                        .collect()
                };
                zencodec::operation::resolve_frame(
                    native.interpretation(),
                    native.timing(),
                    &mut |question: zencodec::operation::Question<'_>| -> Result<_, zencodec::At<std::convert::Infallible>> {
                        let zencodec::operation::Question::Frame {
                            interpretation: q_interp,
                            timing: q_timing,
                            choices,
                        } = question
                        else {
                            panic!("wrong publication domain")
                        };
                        assert!(core::ptr::eq(q_interp, interpretation.as_ref()));
                        assert_eq!(q_timing, timing);
                        let summary = FrameSummary::new(q_interp, q_timing);
                        assert_eq!(summary.planes, addresses.len());
                        assert_eq!(
                            summary.encoding,
                            Some(interpretation.uniform_code_encoding().unwrap())
                        );
                        Ok(zencodec::operation::Decision::choose(
                            choices.first().unwrap(),
                        ))
                    },
                    Some(&NoPulse),
                )
                .unwrap();
                let retained = native.clone();
                drop(native);
                assert!(owner.upgrade().is_some());
                assert!(Arc::ptr_eq(retained.interpretation(), &interpretation));
                assert_eq!(retained.timing(), timing);
                assert_eq!(retained.presentation(), presentation);
                assert_eq!(
                    (
                        retained.interpretation().geometry.coded_width,
                        retained.interpretation().geometry.coded_height,
                    ),
                    (settings.width, settings.height)
                );
                assert_eq!(
                    retained
                        .with_planar(Some(&NoPulse), |view| view.planes().len())
                        .unwrap(),
                    addresses.len()
                );
                let mapped = retained.map().unwrap();
                assert_eq!(mapped.plane_count(), interpretation.layout.planes().len());
                let mut actual = Vec::new();
                for (p, address) in addresses.iter().enumerate() {
                    let plane = mapped.plane(p).unwrap();
                    assert_eq!(
                        plane.format().role(),
                        interpretation.layout.planes()[p].role()
                    );
                    let enc = plane.format().sample_encoding().unwrap();
                    assert_eq!(enc, interpretation.uniform_code_encoding().unwrap());
                    assert_eq!(enc.code_bits(), bits);
                    let pointer = plane.row(0).as_ptr() as usize;
                    assert_eq!(pointer, *address, "mapping must not copy the native plane");
                    for y in 0..plane.height() {
                        match plane.format().sample() {
                            SampleType::U8 => actual.extend_from_slice(plane.row(y)),
                            SampleType::U16 => {
                                actual.extend(
                                    plane
                                        .row_as::<u16>(y)
                                        .unwrap()
                                        .iter()
                                        .flat_map(|word| word.to_le_bytes()),
                                );
                            }
                            other => panic!("unexpected AV1 storage {other:?}"),
                        }
                    }
                }
                assert_eq!(actual, expected);
                assert!(mapped.plane(mapped.plane_count()).is_none());
                drop(mapped);
                drop(retained);
                assert!(
                    owner.upgrade().is_none(),
                    "final frame release must release the native picture"
                );
            }
        }
    }
}
