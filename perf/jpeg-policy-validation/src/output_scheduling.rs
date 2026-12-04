//! Native scheduling qualification. These observations are not allocation bounds.
use crate::fixtures;
use std::io::{self, Write};
use zencodec::encode::{EncodeDeclaration, EncodeJob, EncoderConfig, RowEncodeStart, RowEncoder};
use zenpixels::PixelView;

#[derive(Clone, Copy, Debug)]
enum Schedule {
    FinishFirst,
    EachStrip,
    PartialDrain,
}

fn run<J: EncodeJob>(job: J, pixels: &PixelView<'_>, schedule: Schedule) -> (Vec<u8>, bool, usize) {
    let decl = EncodeDeclaration::new(pixels.width(), pixels.height(), pixels.format().clone());
    let mut encoder = job.row_encoder(&decl).unwrap();
    let timing = encoder.plan().timing;
    let mut output = Vec::new();
    let mut observations = 0;
    let mut drain = |encoder: &mut J::RowEnc| {
        let pending = encoder.pending_output().to_vec();
        // A paused consumer must be able to inspect output repeatedly without
        // advancing input, codec state, or the pending byte range.
        assert_eq!(encoder.pending_output(), pending);
        assert_eq!(encoder.pending_output(), pending);
        if !pending.is_empty() {
            observations += 1;
        }
        match schedule {
            Schedule::FinishFirst => {}
            Schedule::EachStrip => {
                output.extend_from_slice(&pending);
                encoder.consume_output(pending.len());
                assert!(encoder.pending_output().is_empty());
            }
            Schedule::PartialDrain => {
                let mut consumed = 0;
                while consumed < pending.len() {
                    let n = (pending.len() - consumed).min(7);
                    output.extend_from_slice(&encoder.pending_output()[..n]);
                    encoder.consume_output(n);
                    consumed += n;
                    assert_eq!(encoder.pending_output(), &pending[consumed..]);
                }
            }
        }
    };
    drain(&mut encoder);
    for y in 0..pixels.height() {
        encoder.push_rows(pixels.sub_rows(y, 1).unwrap()).unwrap();
        drain(&mut encoder);
    }
    let rest = encoder.finish().unwrap();
    output.extend_from_slice(rest.data());
    (output, timing.streams(), observations)
}

#[test]
fn native_jpeg_output_scheduling_preserves_exact_bytes_and_configuration() {
    let raw = fixtures::raw();
    let full = fixtures::pixels(&raw);
    for progressive in [false, true] {
        for optimized in [false, true] {
            // Tiny height refuses a misleading header-only streaming claim.
            for height in [8, fixtures::HEIGHT] {
                let pixels = full.sub_rows(0, height).unwrap();
                let config = fixtures::config(progressive, optimized);
                let (expected, streams, _) =
                    run(config.clone().job(), &pixels, Schedule::FinishFirst);
                assert_eq!(
                    streams,
                    !progressive && !optimized && height == fixtures::HEIGHT
                );
                let decoded = fixtures::oracle(&expected);
                for schedule in [Schedule::EachStrip, Schedule::PartialDrain] {
                    let (actual, actual_streams, pending) =
                        run(config.clone().job(), &pixels, schedule);
                    assert_eq!(actual_streams, streams);
                    assert_eq!(
                        actual, expected,
                        "{progressive}/{optimized}/{height}/{schedule:?}"
                    );
                    assert_eq!(fixtures::oracle(&actual), decoded);
                    assert_eq!(pending > 0, streams);
                }
                // Shared convenience must also preserve the requested codec
                // settings and produce identical bytes despite different batches.
                let mut writer = ShortWriter(Vec::new());
                let completed = zencodec_io::row_encode::encode(
                    config.clone().job(),
                    zencodec_io::row_encode::Raster::new(pixels),
                    &mut writer,
                    zencodec::operation::PolicySet::new(),
                    zencodec_io::row_encode::Options::new(
                        zencodec::storage::StorageBudget::new(1 << 20, 1024),
                        1 << 20,
                    ),
                    Some(&zencodec::how_far::NoPulse),
                )
                .unwrap();
                assert_eq!(completed.emitted as usize, writer.0.len());
                assert_eq!(writer.0, expected);
            }
        }
    }
}

struct ShortWriter(Vec<u8>);
impl Write for ShortWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = bytes.len().min(3);
        self.0.extend_from_slice(&bytes[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// This is the executing adapter witness for the shared schedule resolver.
// Source, encoder and destination stay held across selection; no re-preparation.
fn execute_prepared<E: RowEncodeStart, R: zencodec::operation::OperationPolicy>(
    encoder: E,
    resolver: R,
    source_calls: &std::cell::Cell<u32>,
    writer_calls: &std::cell::Cell<u32>,
    writer: &mut impl Write,
) -> Result<(u64, zencodec::operation::DecisionRecord), Box<dyn std::error::Error>> {
    use zencodec_io::row_encode::{self, Description, Options, Source};
    struct Generated<'a> {
        calls: &'a std::cell::Cell<u32>,
        random: u32,
    }
    impl Source for Generated<'_> {
        type Error = std::convert::Infallible;
        fn description(&self) -> Description {
            Description::new(
                fixtures::WIDTH,
                fixtures::HEIGHT,
                zenpixels::PixelFormat::RGB8_SRGB,
            )
        }
        fn read_rows(
            &mut self,
            first: u32,
            mut rows: zenpixels::PixelViewMut<'_>,
            _: Option<&dyn zencodec::Pulse>,
        ) -> Result<(), Self::Error> {
            assert_eq!(first, self.calls.get());
            for y in 0..rows.height() {
                for byte in rows.row_mut(y) {
                    self.random ^= self.random << 13;
                    self.random ^= self.random >> 17;
                    self.random ^= self.random << 5;
                    *byte = self.random as u8;
                }
            }
            self.calls.set(first + rows.height());
            Ok(())
        }
    }
    struct CountWrites<'a, W> {
        calls: &'a std::cell::Cell<u32>,
        writer: &'a mut W,
    }
    impl<W: Write> Write for CountWrites<'_, W> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.calls.set(self.calls.get() + 1);
            self.writer.write(bytes)
        }
        fn flush(&mut self) -> io::Result<()> {
            self.writer.flush()
        }
    }
    let completed = row_encode::encode(
        encoder,
        Generated {
            calls: source_calls,
            random: 0x12345678,
        },
        CountWrites {
            calls: writer_calls,
            writer,
        },
        resolver,
        Options::new(
            zencodec::storage::StorageBudget::new(1 << 20, 1024),
            1 << 20,
        ),
        Some(&zencodec::how_far::NoPulse),
    )?;
    Ok((
        completed.emitted,
        completed.report.decisions().next().unwrap().clone(),
    ))
}

#[test]
fn native_jpeg_prepared_schedule_policy_runs_before_source_or_destination_effects() {
    use std::cell::Cell;
    use zencodec::operation::{OutputSchedule, PolicySet, Selection};
    let raw = fixtures::raw();
    for optimized in [false, true] {
        for schedule in [OutputSchedule::FinishFirst, OutputSchedule::Live] {
            for bound in [None, Some(0)] {
                let source_calls = Cell::new(0);
                let writer_calls = Cell::new(0);
                let mut policy = PolicySet::new().require_output_schedule(schedule);
                if let Some(bytes) = bound {
                    policy = policy.with_output_wait_limit(bytes);
                }
                let config = fixtures::config(false, optimized);
                let mut output = ShortWriter(Vec::new());
                let result = execute_prepared(
                    config.clone().job(),
                    policy,
                    &source_calls,
                    &writer_calls,
                    &mut output,
                );
                if bound.is_some() || (optimized && schedule == OutputSchedule::Live) {
                    let error = result.unwrap_err();
                    assert!(
                        zencodec::find_cause::<zencodec::operation::PolicyFailure>(error.as_ref())
                            .is_some()
                    );
                    assert_eq!(source_calls.get(), 0);
                    assert_eq!(writer_calls.get(), 0);
                    assert!(output.0.is_empty());
                } else {
                    let (emitted, record) = result.unwrap();
                    let bytes = output.0;
                    assert_eq!(emitted as usize, bytes.len());
                    assert!(
                        matches!(record.selected, Some(Selection::OutputSchedule(o)) if o.schedule == schedule && o.wait_retained_upper_bound.is_none())
                    );
                    assert_eq!(source_calls.get(), fixtures::HEIGHT);
                    let (reference, _, _) =
                        run(config.job(), &fixtures::pixels(&raw), Schedule::FinishFirst);
                    assert_eq!(bytes, reference);
                    assert_eq!(fixtures::oracle(&bytes), fixtures::oracle(&reference));
                }
            }
        }
    }
}
