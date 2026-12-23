use super::*;
use zencodec::advanced::MetadataFields;
use zencodec::color::{IccDisposition, resolve_color_emit};
use zencodec::decode::DecodePolicy;
use zencodec::encode::EncodePolicy;
use zencodec::{ColorEmitPolicy, Metadata, MetadataPolicy};

/// Choose the witness to exercise. Call once per fixture. The caller must
/// verify progressive coding and spec violations independently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DecodeFixture {
    /// Valid still. Exercise each field, even without matching metadata.
    Still,
    /// Real progressive or interlaced image.
    Progressive,
    /// Multi-frame input that returns at least two frames without restrictions.
    Animation,
    /// Incomplete image data (not merely absent optional trailing metadata).
    Truncated,
    /// Documented spec violation accepted by a lenient reader.
    Nonconformant,
}

fn frames<'a, J: DecodeJob<'a>>(job: J, data: &'a [u8]) -> Result<u8, J::Error> {
    let mut a = job.animation_frame_decoder(Cow::Borrowed(data), &[])?;
    for i in 0..2 {
        if a.render_next_frame(None)?.is_none() {
            return Ok(i);
        }
    }
    Ok(2)
}

fn refused(category: ErrorCategory, op: UnsupportedOperation) -> bool {
    category == ErrorCategory::Request(RequestError::Unsupported(op))
}

/// Test mutable and builder admission separately. Compare active samples,
/// returned metadata and orientation to the unrestricted decode. Absence of
/// an ICC blob cannot establish that a parser never saw it. Strict checks
/// require a known nonconformant witness, not arbitrary trailing bytes.
pub fn check_decode_policy_honesty<D: DecoderConfig>(
    dec: &D,
    data: &[u8],
    fixture: DecodeFixture,
) -> Vec<Observation>
where
    D::Error: CategorizedError,
{
    use DecodeFixture::*;
    let p = DecodePolicy::none();
    let mut rows = Vec::new();
    let unsupported = UnsupportedOperation::DecodePolicy;
    let baseline = dec
        .clone()
        .job()
        .decoder(Cow::Borrowed(data), &[])
        .and_then(Decode::decode);
    let caps = D::capabilities();
    for (name, policy, cap) in [
        ("icc", p.with_allow_icc(false), Some(caps.icc())),
        ("exif", p.with_allow_exif(false), Some(caps.exif())),
        ("xmp", p.with_allow_xmp(false), Some(caps.xmp())),
        ("progressive", p.with_allow_progressive(false), None),
        (
            "animation",
            p.with_allow_animation(false),
            Some(caps.animation()),
        ),
        ("truncated", p.with_allow_truncated(false), None),
        ("partial", p.with_allow_truncated(true), None),
        ("strict", p.with_strict(true), None),
        ("minimal", DecodePolicy::untrusted_minimal(), None),
    ] {
        if !match fixture {
            Still => true,
            Progressive => matches!(name, "progressive" | "minimal"),
            Animation => matches!(name, "animation" | "minimal"),
            Truncated => matches!(name, "truncated" | "partial" | "minimal"),
            Nonconformant => matches!(name, "strict" | "minimal"),
        } {
            continue;
        }
        let record = |s, d: String| observation("policy", name, s, cap, d);
        let setter = dec.clone().job().try_set_policy(policy);
        let builder = dec.clone().job().try_with_policy(policy);
        if setter.as_ref().err() != builder.as_ref().err() {
            rows.push(record(Status::Error, "setter/builder disagree".into()));
            continue;
        }
        let job = match builder {
            Ok(j) => j,
            Err(e) => {
                rows.push(record(
                    if e == unsupported {
                        Status::FailClosed
                    } else {
                        Status::Error
                    },
                    format!("{e:?}"),
                ));
                continue;
            }
        };
        if fixture == Animation {
            let control = frames(dec.clone().job(), data);
            let first = dec.clone().job().try_with_policy(policy).ok().map(|j| {
                j.decoder(Cow::Borrowed(data), &[])
                    .and_then(Decode::decode)
                    .map(|o| {
                        baseline
                            .as_ref()
                            .is_ok_and(|b| grab(o.pixels()) == grab(b.pixels()))
                    })
                    .map_err(|e| e.category())
            });
            let result = frames(job, data);
            let status = match (&control, &result) {
                (Ok(2), _) if matches!(first, Some(Ok(false))) => Status::Ignored,
                (Ok(2), Ok(1)) => Status::Enforced,
                (Ok(2), Ok(2)) => Status::Ignored,
                (Ok(2), Err(e)) if refused(e.category(), unsupported) => Status::FailClosed,
                (Ok(2), Err(e))
                    if matches!(
                        e.category(),
                        ErrorCategory::Policy(_)
                            | ErrorCategory::Request(RequestError::Unsupported(
                                UnsupportedOperation::AnimationDecode
                            ))
                    ) =>
                {
                    Status::Enforced
                }
                _ => Status::Error,
            };
            rows.push(record(
                status,
                format!(
                    "still_matches={first:?} frames (up to two) {:?} -> {:?}",
                    control.map_err(|e| e.category()),
                    result.map_err(|e| e.category())
                ),
            ));
            continue;
        }
        let decoded = job
            .decoder(Cow::Borrowed(data), &[])
            .and_then(Decode::decode);
        let valid_control = baseline.is_ok();
        let result = match decoded {
            Err(e) => {
                let category = e.category();
                let status = if refused(category, unsupported) {
                    Status::FailClosed
                } else if name == "partial" {
                    Status::Unverified
                } else if (fixture == Truncated
                    || (valid_control && matches!(fixture, Progressive | Nonconformant)))
                    && matches!(category, ErrorCategory::Image(_) | ErrorCategory::Policy(_))
                {
                    Status::Enforced
                } else {
                    Status::Error
                };
                record(status, format!("baseline={valid_control} {category:?}"))
            }
            Ok(out) if fixture == Still && valid_control => {
                let before = baseline.as_ref().unwrap();
                let (a, b) = (before.metadata(), out.metadata());
                let channels =
                    |m: &Metadata| [m.icc_profile.is_some(), m.exif.is_some(), m.xmp.is_some()];
                let denied = [
                    policy.allow_icc == Some(false),
                    policy.allow_exif == Some(false),
                    policy.allow_xmp == Some(false),
                ];
                let present = |m: &Metadata| {
                    channels(m)
                        .into_iter()
                        .zip(denied)
                        .any(|(has, deny)| has && deny)
                };
                // The descriptor can retain a profile that was cleared
                // from ImageInfo. Report this separate disclosure channel.
                if policy.allow_icc == Some(false)
                    && let Some(source) = &a.icc_profile
                {
                    let retained = matches!(out.pixel_format().color(),zenpixels::ColorSpace::Icc {profile,..} | zenpixels::ColorSpace::Cmyk{icc:Some(profile),..} if profile==source);
                    rows.push(observation(
                        "descriptor",
                        name,
                        if retained {
                            Status::Ignored
                        } else {
                            Status::Enforced
                        },
                        None,
                        format!("source_icc_retained={retained}"),
                    ));
                }
                let status = if present(&b) {
                    Status::Ignored
                } else if present(&a) {
                    Status::Enforced
                } else {
                    Status::Unverified
                };
                record(
                    status,
                    format!(
                        "{:?}->{:?} samples_equal={} orientation={:?}->{:?} active_icc={}->{}",
                        channels(&a),
                        channels(&b),
                        grab(before.pixels()).bytes == grab(out.pixels()).bytes,
                        a.orientation,
                        b.orientation,
                        matches!(
                            before.pixels().format().color(),
                            zenpixels::ColorSpace::Icc { .. }
                        ),
                        matches!(
                            out.pixels().format().color(),
                            zenpixels::ColorSpace::Icc { .. }
                        )
                    ),
                )
            }
            Ok(_) => {
                let status = if name == "partial" {
                    Status::Control
                } else if fixture == Truncated || valid_control {
                    Status::Ignored
                } else {
                    Status::Error
                };
                record(status, format!("baseline={valid_control} success"))
            }
        };
        rows.push(result);
    }
    rows
}

/// Supply a matching ICC profile, a reader and any additional
/// forbidden byte markers (e.g. comments seeded via codec-specific options).
/// The reader should inspect compressed metadata too. Intrinsic color must
/// match an empty-input control. This cannot check unrelated private chunks.
pub fn check_encode_policy_and_metadata_leakage<E>(
    enc: &E,
    pixels: PixelView<'_>,
    profile: &[u8],
    markers: &[&[u8]],
    mut inspect: impl FnMut(&str, &[u8]) -> Option<Metadata>,
) -> Vec<Observation>
where
    E: EncoderConfig,
    <E::Job as EncodeJob>::Enc: Encoder<Error = E::Error>,
{
    let mut rows = Vec::new();
    let caps = E::capabilities();
    let encode = |job: E::Job| job.encoder()?.encode(pixels.clone()).map(|o| o.into_vec());
    let clean = encode(enc.clone().job())
        .ok()
        .and_then(|b| inspect("clean", &b));
    let icc = Metadata::none().with_icc(profile.to_vec());
    let exif = Metadata::none().with_exif(crate::fixtures::rich_exif_le());
    let xmp = Metadata::none().with_xmp(crate::fixtures::sample_xmp());
    let cicp = Metadata::none().with_cicp(zencodec::Cicp::SRGB);
    let p = EncodePolicy::none();
    for (name, policy) in [
        ("strict", p.with_strict(true)),
        ("verbatim", p.with_color(ColorEmitPolicy::Verbatim)),
        ("compact", p.with_color(ColorEmitPolicy::Compact)),
        (
            "compatibility",
            p.with_color(ColorEmitPolicy::Compatibility),
        ),
        ("balanced", p.with_color(ColorEmitPolicy::Balanced)),
    ] {
        let record = |s, d: String| observation("emit", name, s, None, d);
        let setter = enc.clone().job().try_set_policy(policy);
        let builder = enc.clone().job().try_with_policy(policy);
        if setter.as_ref().err() != builder.as_ref().err() {
            rows.push(record(Status::Error, "setter/builder disagree".into()));
            continue;
        }
        let job = match builder {
            Ok(j) => j,
            Err(e) => {
                rows.push(record(
                    if e == UnsupportedOperation::EncodePolicy {
                        Status::FailClosed
                    } else {
                        Status::Error
                    },
                    format!("{e:?}"),
                ));
                continue;
            }
        };
        let row = match encode(job.with_unfiltered_metadata(icc.clone())) {
            Err(e) => record(
                if e.error_category()
                    .is_some_and(|c| refused(c, UnsupportedOperation::EncodePolicy))
                {
                    Status::FailClosed
                } else if name == "strict"
                    && matches!(e.error_category(), Some(ErrorCategory::Policy(_)))
                {
                    Status::Enforced
                } else {
                    Status::Error
                },
                format!("{:?}", e.error_category()),
            ),
            Ok(b) => {
                if let Some(meta) = inspect(name, &b) {
                    let exact = meta.icc_profile == icc.icc_profile;
                    let src = zencodec::SourceColor::default().with_icc_profile(profile.to_vec());
                    let plan = resolve_color_emit(
                        &src,
                        pixels.format().color(),
                        caps,
                        policy.resolve_color(ColorEmitPolicy::Balanced),
                    );
                    let status = match &plan {
                        // Opaque profiles can round-trip even if the resolver
                        // cannot identify their primaries and transfer.
                        _ if name == "verbatim" && caps.icc() && exact => Status::Enforced,
                        Err(_) if name == "strict" => Status::Ignored,
                        Err(_) => Status::Unverified,
                        Ok(plan) => {
                            let icc_ok = match plan.icc {
                                IccDisposition::KeepSource => exact,
                                IccDisposition::Drop => {
                                    meta.icc_profile.is_none()
                                        || clean
                                            .as_ref()
                                            .is_some_and(|c| c.icc_profile == meta.icc_profile)
                                }
                                _ => meta.icc_profile.is_some(),
                            };
                            // Native YUV matrix/range may differ from RGB.
                            // Missing secondary signaling cannot be inferred
                            // through a reader exposing only the primary.
                            let cicp_ok = match (plan.cicp, meta.cicp) {
                                (Some(a), Some(b)) => {
                                    a.color_primaries == b.color_primaries
                                        && a.transfer_characteristics == b.transfer_characteristics
                                }
                                (Some(_), None) => false,
                                (None, _) => true,
                            };
                            if icc_ok && !cicp_ok && exact && meta.cicp.is_none() {
                                Status::Unverified
                            } else if !icc_ok || !cicp_ok {
                                Status::Ignored
                            } else if name == "strict" {
                                Status::Unverified
                            } else {
                                Status::Enforced
                            }
                        }
                    };
                    record(
                        status,
                        format!("plan={plan:?} exact_icc={exact} cicp={:?}", meta.cicp),
                    )
                } else {
                    record(Status::Error, "unreadable".into())
                }
            }
        };
        rows.push(row);
    }
    for (channel, meta, cap) in [
        ("icc", icc, caps.icc()),
        ("exif", exif, caps.exif()),
        ("xmp", xmp, caps.xmp()),
        ("cicp", cicp, caps.cicp()),
    ] {
        for (path, policy) in [
            ("strip", MetadataPolicy::Custom(MetadataFields::DISCARD_ALL)),
            ("retain", MetadataPolicy::PreserveExact),
        ] {
            let record = |s, d: String| observation(path, channel, s, Some(cap), d);
            let job = match enc
                .clone()
                .job()
                .try_with_metadata_policy(meta.clone(), policy)
            {
                Ok(j) => j,
                Err(e) => {
                    rows.push(record(retention_status(e.as_ref()), "admission".into()));
                    continue;
                }
            };
            let bytes = match encode(job) {
                Ok(b) => b,
                Err(e) => {
                    rows.push(record(
                        retention_status(&e),
                        format!("encode {:?}", e.error_category()),
                    ));
                    continue;
                }
            };
            let read = inspect(&format!("{path}_{channel}"), &bytes);
            let marker = markers
                .iter()
                .copied()
                .chain([b"TestCam".as_slice(), b"W5M0MpCehiHzreSzNTczkc9d", profile])
                .any(|m| !m.is_empty() && bytes.windows(m.len()).any(|s| s == m));
            let status = if path == "strip" && marker {
                Status::Ignored
            } else if let (Some(actual), Some(base)) = (&read, &clean) {
                let ok = if path == "strip" {
                    actual.exif == base.exif
                        && actual.xmp == base.xmp
                        && actual.icc_profile == base.icc_profile
                        && actual.cicp == base.cicp
                } else {
                    let expected = zenmeta::metadata::filter(&meta, &MetadataPolicy::PreserveExact);
                    match channel {
                        "icc" => actual.icc_profile == expected.icc_profile,
                        "exif" => actual.exif == expected.exif,
                        "xmp" => actual.xmp == expected.xmp,
                        _ => actual.cicp == expected.cicp,
                    }
                };
                if ok && path == "retain" && channel == "cicp" && base.cicp == actual.cicp {
                    Status::Unverified
                } else if ok {
                    Status::Enforced
                } else {
                    Status::Ignored
                }
            } else {
                Status::Error
            };
            rows.push(record(
                status,
                format!("marker={marker} readable={}", read.is_some()),
            ));
        }
    }
    rows
}

/// Challenge a publication rule forbidding source payloads. Forward the
/// decoder's actual pixel view, including attached color, with a checked
/// discard-all metadata request. A surviving profile may be required for
/// correct rendering. This check measures disclosure regardless of intent.
///
/// Supply unique markers actually present in comments or private chunks and
/// a reader that returns extracted metadata even for compressed carriers.
/// This checks exact profile bytes, EXIF/XMP and the given markers. It does
/// not prohibit regenerated color signaling or certify anonymization.
pub fn check_transcode_metadata_leakage<E>(
    enc: &E,
    decoded: &zencodec::decode::DecodeOutput,
    markers: &[&[u8]],
    inspect: impl FnOnce(&[u8]) -> Option<Metadata>,
) -> Observation
where
    E: EncoderConfig,
    <E::Job as EncodeJob>::Enc: Encoder<Error = E::Error>,
{
    let record = |status, detail: String| observation("transcode", "discard", status, None, detail);
    let source = decoded.metadata();
    let job = match enc.clone().job().try_with_metadata_policy(
        source.clone(),
        MetadataPolicy::Custom(MetadataFields::DISCARD_ALL),
    ) {
        Ok(job) => job,
        Err(err) => return record(retention_status(err.as_ref()), "admission".into()),
    };
    let output = match job
        .encoder()
        .and_then(|writer| writer.encode(decoded.pixels()))
    {
        Ok(o) => o.into_vec(),
        Err(e) => {
            return record(
                retention_status(&e),
                format!("encode {:?}", e.error_category()),
            );
        }
    };
    let marker = markers
        .iter()
        .copied()
        .chain(source.icc_profile.as_deref())
        .any(|m| !m.is_empty() && output.windows(m.len()).any(|s| s == m));
    let Some(m) = inspect(&output) else {
        return record(
            if marker {
                Status::Ignored
            } else {
                Status::Error
            },
            format!("marker={marker} unreadable"),
        );
    };
    let profile = source.icc_profile.is_some() && source.icc_profile == m.icc_profile;
    let (exif, xmp) = (m.exif.is_some(), m.xmp.is_some());
    let status = if marker || profile || exif || xmp {
        Status::Ignored
    } else if source.icc_profile.is_none()
        && source.exif.is_none()
        && source.xmp.is_none()
        && markers.iter().all(|m| m.is_empty())
    {
        Status::Unverified
    } else {
        Status::Enforced
    };
    record(
        status,
        format!("marker={marker} same_icc={profile} exif={exif} xmp={xmp}"),
    )
}

fn retention_status(e: &(dyn std::error::Error + 'static)) -> Status {
    if e.unsupported_operation() == Some(&UnsupportedOperation::MetadataRetention)
        || e.error_category()
            .is_some_and(|c| refused(c, UnsupportedOperation::MetadataRetention))
    {
        Status::FailClosed
    } else {
        Status::Error
    }
}
