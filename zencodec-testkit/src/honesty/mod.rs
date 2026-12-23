//! Opt-in, fixture-driven checks. Use small, trusted fixtures. Each observation
//! is independent so a failed path cannot mask a second discrepancy.
//! A successful control establishes availability only. In particular it
//! cannot prove a memory ceiling, thread count or parser isolation.
//! Use [`require_honesty`] for strict checks. Inspect individual rows when
//! a test needs a specific capability, fixture or failure category.
#![forbid(unsafe_code)]

use crate::{CollectSink, grab};
use enough::{Stop, StopReason};
use std::borrow::Cow;
use std::fmt::{self, Write};
use zencodec::animation::FrameDuration;
use zencodec::decode::{AnimationFrameDecoder, Decode, DecodeJob, DecoderConfig, StreamingDecode};
use zencodec::encode::{AnimationFrameEncoder, EncodeJob, Encoder, EncoderConfig};
use zencodec::errors::{CategorizedError, LimitKind, RequestError, ResourceError};
use zencodec::resources::AllocPreference;
use zencodec::{
    CodecErrorExt, ErrorCategory, ResourceLimits, SharedPulse, ThreadingPolicy,
    UnsupportedOperation,
};
use zenpixels::PixelView;

mod policy;
pub use policy::{
    DecodeFixture, check_decode_policy_honesty, check_encode_policy_and_metadata_leakage,
    check_transcode_metadata_leakage,
};
#[cfg(test)]
mod tests;

/// Result of a single challenge. A refused policy is distinct from support.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[non_exhaustive]
pub enum Status {
    /// Matched the fixture's expected effect.
    Enforced,
    /// Correct typed unsupported-operation refusal.
    FailClosed,
    /// Completed despite the challenged restriction.
    Ignored,
    /// Wrong error, invalid control or unexpected result.
    Error,
    /// No discriminating witness.
    Unverified,
    /// Completed the positive control.
    Control,
}

/// One row of evidence. The capability bit is absent for unadvertised axes.
/// A false bit with a successful refusal may reflect partial support.
#[must_use]
#[derive(Debug)]
#[non_exhaustive]
pub struct Observation {
    /// Entry point exercised.
    pub path: &'static str,
    /// Restriction or positive control.
    pub check: &'static str,
    /// Observed result.
    pub status: Status,
    /// Relevant static capability, if defined.
    pub advertised: Option<bool>,
    /// Bounded facts, without native diagnostic text or metadata payloads.
    pub detail: String,
}

fn is_probe(path: &str) -> bool {
    matches!(path, "probe" | "full" | "anim_probe" | "anim_full")
}

impl Observation {
    /// Fail unexpected errors and silent successes, including unadvertised
    /// limit escapes and source data surviving a discard request.
    ///
    /// Only the `tight` memory comparison and one-byte probe memory
    /// challenge are diagnostic. A header can require no heap allocation.
    pub fn is_failure(&self) -> bool {
        matches!(self.status, Status::Ignored | Status::Error)
            && self.check != "tight"
            && !(is_probe(self.path) && self.check == "memory")
    }

    /// An advertised restriction failed its challenge. Probes must honor
    /// input and cancellation even when they can skip raster allocation.
    pub fn contradicts_capability(&self) -> bool {
        if is_probe(self.path) {
            return self.advertised == Some(true)
                && matches!(self.check, "input" | "stop")
                && self.is_failure();
        }
        self.advertised == Some(true)
            && self.status == Status::Ignored
            && matches!(
                self.path,
                "decode" | "push" | "stream" | "frames" | "encode" | "animate"
            )
            && matches!(self.check, "pixels" | "memory" | "input" | "stop")
    }
}

impl fmt::Display for Observation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{} {:?}", self.path, self.check, self.status)?;
        if let Some(flag) = self.advertised {
            write!(f, " advertised={flag}")?;
        }
        write!(f, " {}", self.detail)
    }
}

/// Report every [strict failure](Observation::is_failure) in one testkit
/// result. An empty selection fails so a misspelled path cannot pass a test.
/// To require a feature, also assert [`Status::Enforced`] on its specific row.
///
/// ```
/// use zencodec_testkit::{ReferenceDecoderConfig, ReferenceEncoderConfig, TestImage};
/// use zencodec_testkit::honesty::{DecodeFixture, check_decode_policy_honesty, require_honesty};
/// use zencodec::encode::{EncodeJob, Encoder, EncoderConfig};
///
/// let image = TestImage::rgba8_gradient(8, 6);
/// let bytes = ReferenceEncoderConfig::new().job().encoder().unwrap()
///     .encode(image.as_slice()).unwrap().into_vec();
/// let rows = check_decode_policy_honesty(
///     &ReferenceDecoderConfig, &bytes, DecodeFixture::Still,
/// );
/// // An implementation may explicitly decline unsupported policies.
/// require_honesty(&rows).unwrap();
/// ```
pub fn require_honesty(rows: &[Observation]) -> crate::Conformance {
    if rows.is_empty() {
        return Err(crate::fail("honesty", "no observations selected"));
    }
    let mut failures = String::new();
    for row in rows.iter().filter(|row| row.is_failure()) {
        writeln!(failures, "{row}").expect("writing to String");
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(crate::fail("honesty", failures))
    }
}

fn observation(
    path: &'static str,
    check: &'static str,
    status: Status,
    advertised: Option<bool>,
    detail: impl Into<String>,
) -> Observation {
    Observation {
        path,
        check,
        status,
        advertised,
        detail: detail.into(),
    }
}

struct Cancelled;
impl Stop for Cancelled {
    fn check(&self) -> Result<(), StopReason> {
        Err(StopReason::Cancelled)
    }
}

type Limits = ResourceLimits;
struct Cases {
    width: u32,
    height: u32,
    bytes: u64,
    packed: u64,
    animation: bool,
    pixels_cap: bool,
    memory_cap: bool,
    input_cap: Option<bool>,
    stop: bool,
}

impl Cases {
    fn run<E: std::error::Error + 'static>(
        &self,
        path: &'static str,
        classify: impl Fn(&E) -> Option<ErrorCategory>,
        mut execute: impl FnMut(Limits, SharedPulse) -> Result<bool, E>,
    ) -> Vec<Observation> {
        use LimitKind::*;
        let mut rows = Vec::new();
        let (w, h) = (self.width, self.height);
        let n = u64::from(w) * u64::from(h);
        let l = Limits::none();
        let mut allowed = l.with_max_width(w).with_max_height(h).with_max_pixels(n);
        if self.input_cap.is_some() {
            allowed = allowed.with_max_input_bytes(self.bytes);
        } else {
            allowed = allowed.with_max_output(self.bytes);
        }
        if self.animation {
            allowed = allowed
                .with_max_frames(3)
                .with_max_total_pixels(n.saturating_mul(3))
                .with_max_animation_ms(300);
        }
        let control = |name, result: Result<bool, E>| match result {
            Ok(true) => observation(path, name, Status::Control, None, "valid"),
            Ok(false) => observation(path, name, Status::Error, None, "invalid control"),
            Err(e) => observation(
                path,
                name,
                Status::Error,
                None,
                format!("{:?}", classify(&e)),
            ),
        };
        for (name, limits) in [
            ("baseline", l),
            ("boundary", allowed),
            ("width_ok", l.with_max_width(w)),
            ("height_ok", l.with_max_height(h)),
            ("pixels_ok", l.with_max_pixels(n)),
            (
                "bytes_ok",
                if self.input_cap.is_some() {
                    l.with_max_input_bytes(self.bytes)
                } else {
                    l.with_max_output(self.bytes)
                },
            ),
            ("memory_ok", l.with_max_memory(1 << 30)),
            ("sequential", l.with_threading(ThreadingPolicy::Sequential)),
            ("parallel", l.with_threading(ThreadingPolicy::Parallel)),
            (
                "fallible",
                l.with_prefer_fallible_allocations(AllocPreference::Fallible),
            ),
        ] {
            let row = control(name, execute(limits, SharedPulse::default()));
            let blocked = name == "baseline" && row.status == Status::Error;
            rows.push(row);
            if blocked {
                return rows;
            }
        }
        let mut challenge = |name, limits, kind: Option<LimitKind>, cap| {
            // Discovery reports the canvas even when decoding would be refused.
            // Only a full scan has to enforce the frame-count work limit.
            if is_probe(path)
                && (matches!(kind, Some(Width | Height | Pixels | TotalPixels | Duration))
                    || (path == "anim_probe" && kind == Some(Frames)))
            {
                rows.push(control(name, execute(limits, SharedPulse::default())));
                return;
            }
            let pulse = if kind.is_none() {
                SharedPulse::new(zencodec::how_far::StopOnly::new(Cancelled))
            } else {
                SharedPulse::default()
            };
            let (status, detail) = match execute(limits, pulse) {
                Ok(valid) => (Status::Ignored, format!("success valid={valid}")),
                Err(e) => {
                    let category = classify(&e);
                    let cause = e.limit_exceeded().map(|v| v.kind());
                    let correct = match kind {
                        Some(k) => {
                            category == Some(ErrorCategory::Resource(ResourceError::Limits(k)))
                                && cause == Some(k)
                        }
                        None => category == Some(ErrorCategory::Stopped(StopReason::Cancelled)),
                    };
                    (
                        if correct {
                            Status::Enforced
                        } else {
                            Status::Error
                        },
                        format!("{category:?} cause={cause:?}"),
                    )
                }
            };
            rows.push(observation(path, name, status, cap, detail));
        };
        challenge(
            "width",
            l.with_max_width(w.saturating_sub(1)),
            Some(Width),
            None,
        );
        challenge(
            "height",
            l.with_max_height(h.saturating_sub(1)),
            Some(Height),
            None,
        );
        challenge(
            "pixels",
            l.with_max_pixels(n.saturating_sub(1)),
            Some(Pixels),
            Some(self.pixels_cap),
        );
        if let Some(cap) = self.input_cap {
            challenge(
                "input",
                l.with_max_input_bytes(self.bytes.saturating_sub(1)),
                Some(InputSize),
                Some(cap),
            );
        } else {
            challenge("output", l.with_max_output(1), Some(OutputSize), None);
        }
        for (name, size) in [("memory", 1), ("tight", self.packed.saturating_sub(1))] {
            challenge(
                name,
                l.with_max_memory(size),
                Some(Memory),
                Some(self.memory_cap),
            );
        }
        if self.animation {
            challenge("frames", l.with_max_frames(2), Some(Frames), None);
            challenge(
                "total",
                l.with_max_total_pixels(n.saturating_mul(2)),
                Some(TotalPixels),
                None,
            );
            challenge(
                "duration",
                l.with_max_animation_ms(250),
                Some(Duration),
                None,
            );
        }
        challenge("stop", l, None, Some(self.stop));
        rows
    }
}

// Check each switch separately. A combined policy could be refused even
// when the codec accepts (and then ignores) one of its fields.
fn probe_metadata(
    path: &'static str,
    mut probe: impl FnMut(
        zencodec::decode::DecodePolicy,
    ) -> Result<Option<zencodec::ImageInfo>, ErrorCategory>,
    width: u32,
    height: u32,
) -> [Observation; 3] {
    let p = zencodec::decode::DecodePolicy::none();
    [
        ("icc", p.with_allow_icc(false)),
        ("exif", p.with_allow_exif(false)),
        ("xmp", p.with_allow_xmp(false)),
    ]
    .map(|(name, policy)| {
        let (status, detail) = match probe(policy) {
            Ok(None) => (Status::FailClosed, "policy unsupported".into()),
            Err(e) => (Status::Error, format!("{e:?}")),
            Ok(Some(info)) if (info.width, info.height) != (width, height) => {
                (Status::Error, "wrong dimensions".into())
            }
            Ok(Some(info)) => {
                let leaked = (policy.allow_icc == Some(false)
                    && info.source_color.icc_profile.is_some())
                    || (policy.allow_exif == Some(false) && info.embedded_metadata.exif.is_some())
                    || (policy.allow_xmp == Some(false) && info.embedded_metadata.xmp.is_some());
                if leaked {
                    (Status::Ignored, "disabled metadata returned".into())
                } else {
                    (Status::Control, "disabled metadata absent".into())
                }
            }
        };
        observation(path, name, status, None, detail)
    })
}

/// Exercise decode limits on a known-good still, plus an optional three-frame
/// animation with the same canvas and 100 ms per frame. Probes must report
/// the original dimensions despite decode limits and honor cancellation and
/// input limits. Full animation scans must also enforce the frame limit.
/// Probes accepting a metadata restriction must omit the disabled field.
/// These checks cannot prove parser isolation or measure the working set.
pub fn check_resource_limits_honesty<D>(
    dec: &D,
    bytes: &[u8],
    animation: Option<&[u8]>,
) -> Vec<Observation>
where
    D: DecoderConfig,
    D::Error: CategorizedError,
{
    let classify = |e: &D::Error| Some(e.category());
    let output = match dec
        .clone()
        .job()
        .decoder(Cow::Borrowed(bytes), &[])
        .and_then(Decode::decode)
    {
        Ok(out) => grab(out.pixels()),
        Err(e) => {
            return vec![observation(
                "decode",
                "baseline",
                Status::Error,
                None,
                format!("{:?}", classify(&e)),
            )];
        }
    };
    let caps = D::capabilities();
    let mut cases = Cases {
        width: output.width,
        height: output.rows,
        bytes: bytes.len() as u64,
        packed: output.bytes.len() as u64,
        animation: false,
        pixels_cap: caps.enforces_max_pixels(),
        memory_cap: caps.enforces_max_memory(),
        input_cap: Some(caps.enforces_max_input_bytes()),
        stop: caps.stop(),
    };
    let mut results = Vec::new();
    let geometry =
        |info: zencodec::ImageInfo| info.width == output.width && info.height == output.rows;
    for (data, animated) in [(Some(bytes), false), (animation, true)] {
        let Some(data) = data else { continue };
        cases.bytes = data.len() as u64;
        cases.animation = animated;
        let job = |l, p| dec.clone().job().with_limits(l).with_pulse(p);
        let paths = if animated {
            ["anim_probe", "anim_full"]
        } else {
            ["probe", "full"]
        };
        for path in paths {
            let probe = |job: &D::Job<'_>, data: &[u8]| {
                if matches!(path, "full" | "anim_full") {
                    job.probe_full(data)
                } else {
                    job.probe(data)
                }
            };
            results.extend(
                cases.run::<D::Error>(path, classify, |l, p| probe(&job(l, p), data).map(geometry)),
            );
            results.extend(probe_metadata(
                path,
                |policy| match dec.clone().job().try_with_policy(policy) {
                    Err(UnsupportedOperation::DecodePolicy) => Ok(None),
                    Err(e) => Err(e.category()),
                    Ok(job) => probe(&job, data).map(Some).map_err(|e| e.category()),
                },
                cases.width,
                cases.height,
            ));
        }
        if animated {
            results.extend(cases.run::<D::Error>("frames", classify, |l, p| {
                let mut decoder = job(l, p).animation_frame_decoder(Cow::Borrowed(data), &[])?;
                for _ in 0..3 {
                    let Some(frame) = decoder.render_next_frame(None)? else {
                        return Ok(false);
                    };
                    if frame.duration() != FrameDuration::from_millis(100)
                        || frame.pixels().width() != output.width
                        || frame.pixels().height() != output.rows
                    {
                        return Ok(false);
                    }
                }
                Ok(decoder.render_next_frame(None)?.is_none())
            }));
        }
    }
    cases.bytes = bytes.len() as u64;
    cases.animation = false;
    let job = |l, p| dec.clone().job().with_limits(l).with_pulse(p);
    results.extend(cases.run::<D::Error>("decode", classify, |l, p| {
        let out = job(l, p).decoder(Cow::Borrowed(bytes), &[])?.decode()?;
        Ok(grab(out.pixels()) == output)
    }));
    results.extend(cases.run::<D::Error>("push", classify, |l, p| {
        let mut sink = CollectSink::default();
        let info = job(l, p).push_decoder(Cow::Borrowed(bytes), &mut sink, &[])?;
        Ok(sink.verify_completion(&info).is_ok() && sink.into_pixels().is_ok_and(|v| v == output))
    }));
    if caps.streaming() {
        results.extend(cases.run::<D::Error>("stream", classify, |l, p| {
            let mut decoder = job(l, p).streaming_decoder(Cow::Borrowed(bytes), &[])?;
            let mut rows = 0;
            let mut remaining = output.bytes.as_slice();
            while let Some((y, strip)) = decoder.next_batch()? {
                let batch = grab(strip);
                if y != rows
                    || batch.rows == 0
                    || batch.width != output.width
                    || batch.desc != output.desc
                {
                    return Ok(false);
                }
                let Some(rest) = remaining.strip_prefix(batch.bytes.as_slice()) else {
                    return Ok(false);
                };
                remaining = rest;
                rows += batch.rows;
            }
            Ok(rows == output.rows && remaining.is_empty())
        }));
    }
    results
}

/// Exercise one-shot encode, and optionally three distinct 100 ms frames.
/// Supply a reader that validates complete output including geometry and
/// frame count. Classify with `|e| Some(e.category())` for categorized
/// codecs, returning `None` for unmapped native errors. Tight memory is
/// relative to the caller's packed input and need not be a lower bound
/// on encoder-owned memory.
pub fn check_encode_resource_limits<E>(
    enc: &E,
    pixels: PixelView<'_>,
    animation: Option<[PixelView<'_>; 3]>,
    classify: impl Fn(&E::Error) -> Option<ErrorCategory>,
    mut valid: impl FnMut(&[u8], bool) -> bool,
) -> Vec<Observation>
where
    E: EncoderConfig,
    <E::Job as EncodeJob>::Enc: Encoder<Error = E::Error>,
    <E::Job as EncodeJob>::AnimationFrameEnc: AnimationFrameEncoder<Error = E::Error>,
{
    let caps = E::capabilities();
    let mut results = Vec::new();
    for animated in [false, true] {
        if animated && animation.is_none() {
            continue;
        }
        let name = if animated { "animate" } else { "encode" };
        let encode = |l, p| {
            let job = enc.clone().job().with_limits(l).with_pulse(p);
            if animated && let Some(frames) = &animation {
                let mut a = job.animation_frame_encoder()?;
                for view in frames {
                    a.push_frame(view.clone(), FrameDuration::from_millis(100), None)?;
                }
                a.finish(None)
            } else {
                job.encoder()?.encode(pixels.clone())
            }
        };
        let len = match encode(Limits::none(), SharedPulse::default()) {
            Ok(out) => out.into_vec().len(),
            Err(e) => {
                results.push(observation(
                    name,
                    "baseline",
                    Status::Error,
                    None,
                    format!("{:?}", classify(&e)),
                ));
                continue;
            }
        };
        let cases = Cases {
            width: pixels.width(),
            height: pixels.height(),
            bytes: len as u64,
            packed: u64::from(pixels.width())
                * u64::from(pixels.height())
                * pixels.format().layout().bytes_per_pixel() as u64,
            animation: animated,
            pixels_cap: caps.enforces_max_pixels(),
            memory_cap: caps.enforces_max_memory(),
            input_cap: None,
            stop: caps.stop(),
        };
        results.extend(cases.run(name, &classify, |l, p| {
            encode(l, p).map(|out| valid(&out.into_vec(), animated))
        }));
    }
    results
}
