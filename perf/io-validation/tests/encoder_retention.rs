//! A scheduling counterexample, using native QOI plus deliberately retained raw
//! input. The retaining wrapper is a control, not a claim about QOI internals.
#![forbid(unsafe_code)]
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::task::{Context, Poll};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use zenbitmaps::{QoiDecoderConfig, QoiEncoderConfig};
use zencodec::decode::DecoderConfig;
use zencodec::encode::{
    EncodeDeclaration, EncodeOutput, EncodePlan, EncoderConfig, RowEncodeStart, RowEncoder,
};
use zencodec::output_patch::OutputFinish;
use zencodec_io::tokio_io::{BytesSource, Inline, decode_async, transcode_async};
use zencodec_io::{DriveOptions, EncoderSink};
use zenpixels::{PixelFormat, PixelView};

#[derive(Default)]
struct State {
    raw_bytes: AtomicUsize,
    finalized: AtomicBool,
    streaming: AtomicBool,
    writer_open: AtomicBool,
}

struct RetainingJob<J> {
    inner: J,
    retain: bool,
    state: Arc<State>,
}

struct RetainingRow<R> {
    inner: R,
    retain: bool,
    raw: Vec<u8>,
    state: Arc<State>,
}

impl<J: RowEncodeStart> RowEncodeStart for RetainingJob<J> {
    type RowEnc = RetainingRow<J::RowEnc>;
    type Error = J::Error;
    fn start(self, declaration: &EncodeDeclaration) -> Result<Self::RowEnc, Self::Error> {
        let inner = self.inner.start(declaration)?;
        self.state
            .streaming
            .store(inner.plan().timing.streams(), SeqCst);
        Ok(RetainingRow {
            inner,
            retain: self.retain,
            raw: Vec::new(),
            state: self.state,
        })
    }
}

impl<R: RowEncoder> RowEncoder for RetainingRow<R> {
    type Error = R::Error;
    fn reject(op: zencodec::UnsupportedOperation) -> Self::Error {
        R::reject(op)
    }
    fn plan(&self) -> &EncodePlan {
        self.inner.plan()
    }
    fn push_rows(&mut self, pixels: PixelView<'_>) -> Result<(), Self::Error> {
        if self.retain {
            for y in 0..pixels.height() {
                self.raw.extend_from_slice(pixels.row(y));
            }
            self.state.raw_bytes.store(self.raw.len(), SeqCst);
        }
        self.inner.push_rows(pixels)
    }
    fn preferred_strip_height(&self) -> u32 {
        self.inner.preferred_strip_height()
    }
    fn pending_output(&self) -> &[u8] {
        self.inner.pending_output()
    }
    fn consume_output(&mut self, n: usize) {
        self.inner.consume_output(n);
    }
    fn finish_output(self) -> Result<OutputFinish<EncodeOutput>, Self::Error> {
        let output = self.inner.finish_output()?;
        drop(self.raw);
        self.state.raw_bytes.store(0, SeqCst);
        self.state.finalized.store(true, SeqCst);
        Ok(output)
    }
    fn finish(self) -> Result<EncodeOutput, Self::Error> {
        let output = self.inner.finish()?;
        drop(self.raw);
        self.state.raw_bytes.store(0, SeqCst);
        self.state.finalized.store(true, SeqCst);
        Ok(output)
    }
}

struct GateWriter {
    state: Arc<State>,
    at_stall: Option<(usize, bool)>,
    bytes: Vec<u8>,
}
impl AsyncWrite for GateWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if !self.state.writer_open.load(SeqCst) {
            self.at_stall = Some((
                self.state.raw_bytes.load(SeqCst),
                self.state.finalized.load(SeqCst),
            ));
            return Poll::Pending;
        }
        let n = bytes.len().min(97);
        self.bytes.extend_from_slice(&bytes[..n]);
        Poll::Ready(Ok(n))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

fn fixture() -> Arc<[u8]> {
    let raw = [32, 64, 128, 255].repeat(512 * 512);
    QoiEncoderConfig::new()
        .encode(PixelView::new(&raw, 512, 512, 2048, &PixelFormat::RGBA8_SRGB).unwrap())
        .unwrap()
        .data()
        .into()
    // The original raw fixture is dropped before the observed drive starts.
}

#[tokio::test]
async fn production_work_quotas_preserve_native_qoi_bytes() {
    let encoded = fixture();
    for quota in [1, 7, 64, usize::MAX] {
        let decoder = QoiDecoderConfig::new()
            .job()
            .into_incremental_decoder(&[])
            .unwrap();
        let encoder = QoiEncoderConfig::new().job();
        let mut source = BytesSource(encoded.clone());
        let mut output = Vec::new();
        let options = DriveOptions::default()
            .with_limits(zencodec_io::IoLimits::new(65536, 8, 2))
            .with_work_quota(zencodec_io::WorkQuota::new(quota).unwrap());
        let written = transcode_async(
            decoder,
            encoder,
            &mut source,
            &mut output,
            Inline,
            options,
            None,
        )
        .await
        .unwrap();
        assert_eq!(written as usize, encoded.len());
        assert_eq!(
            output.as_slice(),
            encoded.as_ref(),
            "quota {quota} changed native QOI bytes"
        );
    }
}

async fn observe(encoded: Arc<[u8]>, retain: bool, finish_first: bool) -> (Arc<State>, GateWriter) {
    let state = Arc::new(State::default());
    let encoder = RetainingJob {
        inner: QoiEncoderConfig::new().job(),
        retain,
        state: state.clone(),
    };
    let decoder = QoiDecoderConfig::new()
        .job()
        .into_incremental_decoder(&[])
        .unwrap();
    let mut source = BytesSource(encoded.clone());
    let mut writer = GateWriter {
        state: state.clone(),
        at_stall: None,
        bytes: Vec::new(),
    };
    let mut work = Box::pin(async {
        if finish_first {
            // A finite admitted-job control: complete into owned encoded
            // storage, releasing raw state before waiting on the writer.
            // This is NOT a generic bounded-output spool implementation.
            let (_, sink) = decode_async(
                decoder,
                EncoderSink::new(encoder),
                &mut source,
                Inline,
                DriveOptions::default(),
                None,
            )
            .await
            .unwrap();
            let output = sink.finish().unwrap();
            writer.write_all(output.data()).await.unwrap();
        } else {
            transcode_async(
                decoder,
                encoder,
                &mut source,
                &mut writer,
                Inline,
                DriveOptions::default(),
                None,
            )
            .await
            .unwrap();
        }
    });
    std::future::poll_fn(|cx| {
        assert!(work.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    state.writer_open.store(true, SeqCst);
    work.await;
    (state, writer)
}

#[tokio::test]
async fn output_timing_does_not_establish_raw_storage_release() {
    let encoded = fixture();
    for (retain, finish_first) in [(true, false), (true, true), (false, false)] {
        let (state, writer) = observe(encoded.clone(), retain, finish_first).await;
        let (raw, finalized) = writer.at_stall.expect("writer must actually stall");
        assert!(state.streaming.load(SeqCst));
        assert_eq!(
            writer.bytes.as_slice(),
            encoded.as_ref(),
            "scheduling changed QOI bytes"
        );
        if finish_first {
            assert_eq!(raw, 0, "finalization must release the retained raw input");
            assert!(finalized);
        }
        if !retain {
            assert_eq!(raw, 0);
        }
        // Observe the existing driver without enshrining its retention as a
        // permanent expectation. Raw length is a logical observation, not RSS.
        println!(
            "retain={retain} finish_first={finish_first} raw_bytes_at_stall={raw} finalized_at_stall={finalized} encoded_bytes={} exact=true",
            encoded.len()
        );
    }
}

#[path = "../src/policy/mod.rs"]
mod policy;

#[tokio::test]
async fn one_policy_decision_selects_a_schedule_that_releases_raw_before_waiting() {
    use policy::*;
    use std::convert::Infallible;
    use zencodec::{At, NoPulse};
    let encoded = fixture();
    for retains_whole_raster in [true, false] {
        // This adapter knows which control wrapper it configured. A general
        // backend needs qualified ownership facts; OutputTiming cannot supply them.
        let mut calls = 0;
        let mut resolver = |q: Question<'_>| -> Result<Decision, At<Infallible>> {
            calls += 1;
            let strategy = if retains_whole_raster {
                Execution::Buffered
            } else {
                Execution::Sequential
            };
            Ok(Decision::choose(
                q.choices()
                    .unwrap()
                    .iter()
                    .find(|c| c.value.action == Action::Execution(strategy))
                    .unwrap(),
            ))
        };
        let offers = [Execution::Buffered, Execution::Sequential].map(|strategy| Alternative {
            action: Action::Execution(strategy),
            ram: Evidence::Unknown,
            disk: Evidence::Upper(0),
            accounting: Accounting::Operation,
            effects: Effects(0),
            needs_replay: false,
            preserves_published: false,
        });
        let selected = Engine::new(PolicySet::default(), 1)
            .resolve(
                Facts::Execution(ExecutionFacts {
                    resident_input: 0,
                    source_length: Some(encoded.len() as u64),
                    network: true,
                }),
                &offers,
                Requirements {
                    ram: None,
                    disk: Some(0),
                    accounting: Accounting::Operation,
                    effects: Effects(0),
                },
                Context::default(),
                &mut resolver,
                Some(&NoPulse),
            )
            .unwrap();
        let finish_first = selected.alternative.action == Action::Execution(Execution::Buffered);
        let (_, writer) = observe(encoded.clone(), retains_whole_raster, finish_first).await;
        let (retained_rows, finalized) = writer.at_stall.unwrap();
        assert_eq!(retained_rows, 0);
        assert_eq!(finalized, retains_whole_raster);
        assert_eq!(
            calls, 1,
            "writer stalls do not re-enter the policy callback"
        );
        assert_eq!(writer.bytes.as_slice(), encoded.as_ref());
    }
}
