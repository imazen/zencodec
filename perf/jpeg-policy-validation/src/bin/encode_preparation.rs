//! Native allocation probe: profile with heaptrack; this program has no timers.
//! No source raster is allocated or read, and no encoded output is published.
//! Native buffer allocations are the subject of this probe.
#![forbid(unsafe_code)]

use std::{error::Error, hint::black_box, io};
use zencodec::{
    CodecSet, ImageFormat,
    encode::{EncodeDeclaration, EncoderConfig, Fidelity},
    operation::{EncodeOptions, PolicySet},
    output_patch::OutputAccess,
    storage::StorageBudget,
};
use zencodec_io::row_encode::{self, Description, Options, Source, Stage};
use zenjpeg::JpegEncoderConfig;
use zenpixels::{PixelFormat, PixelViewMut};

const WIDTH: u32 = 2048;
const HEIGHT: u32 = 2048;

struct Unread;
impl Source for Unread {
    type Error = io::Error;
    fn description(&self) -> Description {
        Description::new(WIDTH, HEIGHT, PixelFormat::RGB8_SRGB)
    }
    fn read_rows(
        &mut self,
        _: u32,
        _: PixelViewMut<'_>,
        _: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), Self::Error> {
        panic!("refused preparation must not request pixels")
    }
}
struct Unwritten;
impl io::Write for Unwritten {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        panic!("refused preparation must not publish bytes")
    }
    fn flush(&mut self) -> io::Result<()> {
        panic!("refused preparation must not touch the destination")
    }
}

fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let args: Vec<_> = std::env::args().collect();
    if args.len() != 4 {
        return Err(
            "usage: encode_preparation prepare|construct|begin|refuse 1|4 fixed|progressive".into(),
        );
    }
    let count: usize = args[2].parse()?;
    if ![1, 4].contains(&count) {
        return Err("only measured counts 1 and 4 are permitted".into());
    }
    let config = match args[3].as_str() {
        "fixed" => JpegEncoderConfig::new()
            .with_progressive(false)
            .with_huffman(false),
        "progressive" => JpegEncoderConfig::new()
            .with_progressive(true)
            .with_huffman(true),
        _ => return Err("expected fixed or progressive".into()),
    };
    #[cfg(feature = "native-preflight")]
    if args[1].starts_with("native-") {
        use zencodec::encode::{EncodeJob, RowEncoder};
        let jobs: Vec<_> = (0..count).map(|_| config.clone().job()).collect();
        let declaration = EncodeDeclaration::new(WIDTH, HEIGHT, PixelFormat::RGB8_SRGB)
            .with_access(OutputAccess::Forward);
        match args[1].as_str() {
            "native-prepare" => {
                black_box(jobs);
            }
            "native-plan" => {
                for job in &jobs {
                    let plan = job.plan_encode(&declaration)?;
                    assert_eq!(plan.timing.streams(), args[3] == "fixed");
                    black_box(plan);
                }
                black_box(jobs);
            }
            "native-begin" => {
                let mut encoders = Vec::new();
                for job in jobs {
                    let encoder = job.row_encoder(&declaration)?;
                    assert_eq!(encoder.plan().timing.streams(), args[3] == "fixed");
                    encoders.push(encoder);
                }
                black_box(encoders);
            }
            _ => return Err("unknown native preparation stage".into()),
        }
        return Ok(());
    }
    if args[1] == "refuse" {
        if count != 1 {
            return Err("refusal probe retains exactly one encoder".into());
        }
        let required = PolicySet::new().with_workspace_limit(0);
        let error = row_encode::encode(
            config.job(),
            Unread,
            Unwritten,
            required,
            Options::new(StorageBudget::new(2 * 1024 * 1024, 16), 1024 * 1024),
            Some(&zencodec::how_far::NoPulse),
        )
        .expect_err("unknown native workspace cannot establish the required bound");
        assert_eq!(error.error().stage, Stage::Policy);
        assert_eq!(error.error().emitted, 0);
        black_box(error);
        return Ok(());
    }
    let codecs = CodecSet::new().with_encoder(config);
    let request = EncodeOptions::new(ImageFormat::Jpeg).prefer_fidelities(
        (0..count)
            .map(|i| Fidelity::codec_quality(75.0 + i as f32))
            .collect::<Vec<_>>(),
    );
    let jobs = request.prepare(&codecs)?;
    assert_eq!(jobs.len(), count);
    if args[1] == "prepare" {
        black_box(jobs);
        return Ok(());
    }
    if !["construct", "begin"].contains(&args[1].as_str()) {
        return Err("expected prepare, construct, begin or refuse".into());
    }
    let declaration = EncodeDeclaration::new(WIDTH, HEIGHT, PixelFormat::RGB8_SRGB)
        .with_access(OutputAccess::Forward);
    if args[1] == "begin" {
        let mut encoders = Vec::new();
        for job in jobs {
            let encoder = job.into_job().into_row_encoder(&declaration)?;
            assert_eq!(encoder.plan().timing.streams(), args[3] == "fixed");
            encoders.push(encoder);
        }
        black_box(encoders);
    } else {
        let mut encoders = Vec::new();
        for job in jobs {
            let encoder = job.into_job().into_encoder()?;
            encoders.push(encoder);
        }
        // All candidates remain alive at the same time, as in eager route discovery.
        black_box(encoders);
    }
    Ok(())
}
