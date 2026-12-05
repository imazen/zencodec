//! Owned row-source encoding with policy before final-destination effects.
//!
//! Finish-first is the default offer. It stages compressed bytes under the
//! supplied storage budget, releases the source and encoder, then writes.
//! Live output is offered only when begin reports streaming; it does not imply
//! a memory bound. No native workspace or source allocation bound is inferred.
//! Failures consume the operation, retain the selected decision and report
//! confirmed destination appends. Partial output is never retried.
//!
//! ```
//! use zencodec::{encode::RowEncodeStart, operation::PolicySet, storage::StorageBudget};
//! use zencodec_io::row_encode::{self, Options, Raster};
//! use zenpixels::PixelView;
//! fn save<S: RowEncodeStart, W: std::io::Write>(
//!     start: S, pixels: PixelView<'_>, writer: W,
//! ) -> Result<row_encode::Completed, Box<dyn core::error::Error>> {
//!     Ok(row_encode::encode(
//!         start, Raster::new(pixels), writer, PolicySet::new(),
//!         Options::new(StorageBudget::new(64 * 1024 * 1024, 4096), 64 * 1024 * 1024),
//!         None,
//!     )?)
//! }
//! ```
use crate::destination::{Destination, Forward};
use alloc::{boxed::Box, collections::VecDeque};
use core::{
    error::Error,
    fmt,
    num::{NonZeroU32, NonZeroUsize},
};

use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
};
use zencodec::output_patch::OutputAccess;
use zencodec::sample::ExactDepth;
use zencodec::{
    At,
    decode::RowMetadata,
    encode::{
        DynEncodeJob, DynRowAdapter, EncodeDeclaration, EncodeJob, EncodePlan, EncodePlanError,
        InputRequirement, RowEncodeStart, RowEncoder,
    },
    operation::{
        OperationPolicy, OperationReport, OutputSchedule, OutputScheduleOffer, OutputSource,
        StagingFacts, StagingKind,
    },
    storage::{OwnedStorage, StorageBudget},
};
use zenpixels::{ColorSpace, PixelFormat, PixelView, PixelViewMut};

mod engine;

/// Fixed sample declaration for this operation. Color conversion is not implicit.
#[derive(Clone, Debug, PartialEq)]
pub struct Description {
    /// Width in samples.
    pub width: u32,
    /// Total rows.
    pub height: u32,
    /// Complete pixel format accepted by the configured encoder.
    pub pixel_format: PixelFormat,
    /// Optional assertion about current canonical samples, checked before push.
    /// `Some` is strict: unsupported layouts refuse before startup, including
    /// full-storage CMYK claims. `None` does not restrict sample depth.
    /// It does not prove the encoder preserves samples or bound native memory.
    pub exact_depth: Option<ExactDepth>,
    /// Optional evidence and provenance for the raster this source supplies.
    pub pixel_metadata: Option<RowMetadata>,
}
impl Description {
    /// Construct a declaration; execution checks dimensions and size arithmetic.
    pub const fn new(width: u32, height: u32, pixel_format: PixelFormat) -> Self {
        Self {
            width,
            height,
            pixel_format,
            exact_depth: None,
            pixel_metadata: None,
        }
    }
    /// Declare the actual interpretation of the source samples.
    pub fn with_color(
        mut self,
        color: ColorSpace,
    ) -> Result<Self, zenpixels::At<zenpixels::ColorError>> {
        self.pixel_format = PixelFormat::new(self.pixel_format.layout(), color)?;
        Ok(self)
    }

    /// State a sample-grid claim; execution verifies each active row before push.
    /// Supported layouts follow [`EncodeDeclaration::exact_depth`]. A claim
    /// changes admission: it must be verifiable even if the encoder ignores it.
    pub const fn with_exact_depth(mut self, exact: ExactDepth) -> Self {
        self.exact_depth = Some(exact);
        self
    }
    /// Carry proven properties and provenance for every active source row.
    /// An exact-depth claim is separately verified against each row.
    pub fn with_pixel_metadata(mut self, mut metadata: RowMetadata) -> Self {
        self.exact_depth = metadata.claims.depth.take().or(self.exact_depth);
        self.pixel_metadata = Some(metadata);
        self
    }

    fn encode_declaration(&self, access: OutputAccess) -> EncodeDeclaration {
        let mut declaration =
            EncodeDeclaration::new(self.width, self.height, self.pixel_format.clone())
                .with_access(access);
        if let Some(metadata) = self.pixel_metadata.clone() {
            declaration = declaration.with_pixel_metadata(metadata);
        }
        if let Some(exact) = self.exact_depth {
            declaration = declaration.with_exact_depth(exact);
        }
        declaration
    }

    fn attach_to_verified_rows<'a>(&'a self, view: PixelView<'a>) -> PixelView<'a> {
        let view = if let Some(metadata) = &self.pixel_metadata {
            metadata.attach(view)
        } else {
            view
        };
        let claims = view.attached_claims().with_depth(self.exact_depth);
        view.with_assumed_claims(claims)
    }
}
/// A fixed-interpretation source, retained across policy and read on demand.
pub trait Source {
    /// Original source error; retained in the operation's error chain.
    type Error: Error + Send + Sync + 'static;
    /// Fixed declaration. Changing it during read fails before the next encode.
    fn description(&self) -> Description;
    /// Acquisition mechanism, not a retained-memory guarantee.
    fn mechanism(&self) -> OutputSource {
        OutputSource::PullRows
    }
    /// Return a real immutable raster view retained for the entire operation.
    /// The default supplies no borrow. The driver uses this returned storage,
    /// never `mechanism()` or a capability flag, as exact replay evidence.
    fn borrowed_pixels(&self) -> Option<PixelView<'_>> {
        None
    }
    /// Whether ordered traversals can restart at row zero without reconstructing
    /// this source. Defaults to forward-only. This proves no sample identity;
    /// positional replay is checked with per-row digests and optional identity.
    fn supports_positional_replay(&self) -> bool {
        false
    }
    /// Optional opaque identity/version of this retained source. A stable value
    /// is weaker than sample-exact replay. The driver also checks row digests.
    fn replay_identity(&self) -> Result<Option<[u64; 4]>, Self::Error> {
        Ok(None)
    }
    /// Fill every active sample of the requested consecutive rows, honoring
    /// destination stride. No reading beyond the declared image is requested.
    /// A late interpretation change must fail, never relabel earlier samples.
    /// `None` adds no per-call control; any control retained by the source
    /// remains active.
    fn read_rows(
        &mut self,
        first: u32,
        rows: PixelViewMut<'_>,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), Self::Error>;
}
/// Borrow a complete raster through the same row-source interface.
/// An attached exact-depth claim is preserved and verified before each push.
/// Unsupported claimed layouts refuse before startup; this is stricter than
/// using an otherwise identical unclaimed view.
pub struct Raster<'a>(PixelView<'a>, Option<ExactDepth>);
impl<'a> Raster<'a> {
    /// Retain the caller's raster borrow; source padding is not copied.
    pub fn new(pixels: PixelView<'a>) -> Self {
        let depth = pixels.attached_claims().depth;
        Self(pixels, depth)
    }

    /// Retain separate color and alpha depth assertions for verification.
    pub fn with_exact_depth(mut self, depth: ExactDepth) -> Self {
        self.1 = Some(depth);
        self
    }
}
impl Source for Raster<'_> {
    type Error = zencodec::CodecError;
    fn description(&self) -> Description {
        let mut metadata = RowMetadata::from_view(&self.0);
        metadata.claims.depth = self.1;
        let mut desc = Description::new(self.0.width(), self.0.height(), self.0.format().clone());
        if metadata != RowMetadata::default() {
            desc = desc.with_pixel_metadata(metadata);
        }
        desc
    }
    fn mechanism(&self) -> OutputSource {
        OutputSource::BorrowedRaster
    }
    fn borrowed_pixels(&self) -> Option<PixelView<'_>> {
        Some(self.0.as_view())
    }
    fn read_rows(
        &mut self,
        first: u32,
        mut rows: PixelViewMut<'_>,
        pulse: Option<&dyn zencodec::Pulse>,
    ) -> Result<(), Self::Error> {
        let pulse = pulse.unwrap_or(&zencodec::NoPulse);
        if rows.width() != self.0.width()
            || rows.format() != self.0.format()
            || first
                .checked_add(rows.height())
                .is_none_or(|end| end > self.0.height())
        {
            return Err(zencodec::CodecError::new(
                None,
                zencodec::errors::InvalidKind::Buffer.into(),
            ));
        }
        for y in 0..rows.height() {
            pulse
                .check()
                .map_err(|r| zencodec::CodecError::new(None, r.into()))?;
            rows.row_mut(y).copy_from_slice(self.0.row(first + y));
        }
        Ok(())
    }
}
/// Managed payload storage and output limits. Neither bounds native allocations
/// or queue bookkeeping.
pub struct Options {
    storage: StorageBudget,
    max_output_bytes: u64,
    batch_rows: NonZeroU32,
    disk: Option<Disk>,
    raw_disk: Option<engine::RawDisk>,
}
impl Options {
    /// Row buffers and compressed staging share this admission pool.
    /// Zero output allowance is a real limit; it is not an unlimited sentinel.
    pub fn new(storage: StorageBudget, max_output_bytes: u64) -> Self {
        Self {
            storage,
            max_output_bytes,
            batch_rows: NonZeroU32::new(16).unwrap(),
            disk: None,
            raw_disk: None,
        }
    }
    /// Stage finish-first output in an owned private scratch file at its end.
    /// Existing prefixes are preserved. The output limit also caps disk payload.
    /// Replay admits at most `replay_bytes` from the shared storage budget.
    /// Spool writes may block with native state alive. The caller owns path,
    /// permissions and deletion; aliases/external mutation are unsupported.
    /// No fallback, file creation or deletion occurs. Live selection ignores
    /// the scratch file and writes directly to the final destination.
    pub fn with_disk_staging(
        mut self,
        mut file: File,
        replay_bytes: NonZeroUsize,
    ) -> io::Result<Self> {
        let origin = file.stream_position()?;
        if file.seek(SeekFrom::End(0))? != origin {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "scratch must start at its end",
            ));
        }
        self.disk = Some(Disk {
            file,
            origin,
            replay_bytes,
        });
        Ok(self)
    }
    /// Offer a distinct owned scratch file for raw replay, never the compressed
    /// output spool. Starts at the file end and preserves its prefix. The caller
    /// owns path, permissions and deletion and must not alias this with output.
    /// Raw disk bytes are capped separately; RAM digests use the storage budget.
    /// Replay is hash-verified, not an exact private immutable snapshot.
    pub fn with_raw_disk_staging(mut self, mut file: File, max_bytes: u64) -> io::Result<Self> {
        let origin = file.stream_position()?;
        if file.seek(SeekFrom::End(0))? != origin {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "raw scratch must start at its end",
            ));
        }
        self.raw_disk = Some(engine::RawDisk {
            file,
            origin,
            max_bytes,
        });
        Ok(self)
    }
    /// Maximum rows per push for a `Rows` plan. Replay strips are native-owned
    /// and follow the native encoder's requests; this does not bound their size.
    pub fn with_batch_rows(mut self, rows: NonZeroU32) -> Self {
        self.batch_rows = rows;
        self
    }
}
/// Operation boundary that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Stage {
    /// Validate declarations, begin the encoder and admit row storage.
    Prepare,
    /// Select the complete acquisition/output route (output only for raw encoders).
    Policy,
    /// Request source samples or detect changed interpretation.
    Read,
    /// Encode rows or admit pending compressed storage.
    Encode,
    /// Finish and release the encoder.
    Finish,
    /// Flush or read staged compressed output, or admit its replay buffer.
    Replay,
    /// Write or flush the final destination.
    Write,
    /// Seek or overwrite final patches, including restoration to the output end.
    Patch,
    /// Construct and start the admitted job, or reject a changed native plan.
    Start,
}
/// Driver contract refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Refusal {
    /// Empty geometry is not a raster.
    Empty,
    /// Size arithmetic overflow.
    Overflow,
    /// Source declaration changed after preparation.
    SourceChanged,
    /// Total encoded bytes exceed the supplied output allowance.
    OutputLimit,
    /// Layout requires unavailable or unannounced seek-back writes.
    Patches,
    /// Destination access changed while policy was deciding.
    DestinationChanged,
    /// Encoder requests are out of order, inconsistent or outside the declaration.
    RequestOrder {
        /// Zero-based native pass named by the request.
        pass: u32,
        /// First requested row, or zero when rejecting a new pass.
        first: u32,
    },
    /// The encoder exceeded its admitted native pass bound or final pass.
    PassLimit {
        /// Zero-based native pass that could not be admitted.
        pass: u32,
    },
    /// Completion or a new pass arrived before the current traversal completed.
    IncompletePass {
        /// Current or requested zero-based native pass; zero before any fill.
        pass: u32,
    },
    /// A pull did not perform exactly one successful fill, or swallowed a failure.
    PullProtocol,
    /// Samples or identity changed on a repeated source/disk traversal.
    ReplayChanged {
        /// Zero-based traversal on which a discrepancy was detected.
        pass: u32,
        /// Row whose digest differed, or the next row at an identity check.
        first: u32,
    },
    /// Final-pass-only output appeared before its final traversal started.
    EarlyOutput {
        /// Last started pass; `None` means output appeared before the first fill.
        pass: Option<u32>,
    },
    /// No executable input route could reserve its required managed storage.
    NoInputRoute,
}
impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "row encoding refused: {self:?}")
    }
}
impl Error for Refusal {}

/// Actual samples contradict the declared grid. The complete strip is refused.
/// Earlier live bytes remain irrevocable; no finish or alternate route is tried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExactDepthContradiction {
    /// Absolute zero-based first row containing an off-grid active sample.
    /// This can be later than the first row of the refused strip.
    pub first_row: u32,
    /// The asserted grid that did not hold for that row.
    pub claim: ExactDepth,
}
impl fmt::Display for ExactDepthContradiction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "row samples contradict exact-depth claim at row {}",
            self.first_row
        )
    }
}
impl Error for ExactDepthContradiction {}
type Cause = Box<dyn Error + Send + Sync>;
/// Terminal error. Default formatting omits backend payloads and source data.
pub struct Failure {
    /// Boundary that failed.
    pub stage: Stage,
    /// Confirmed destination appends, including partial writes.
    pub emitted: u64,
    /// Confirmed overwritten bytes, separate from appended extent.
    pub patched_bytes: u64,
    /// Bounded policy history, including after later source/codec/I/O failure.
    pub report: Box<OperationReport>,
    cause: Cause,
}
impl fmt::Debug for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RowEncodeFailure")
            .field("stage", &self.stage)
            .field("emitted", &self.emitted)
            .field("patched_bytes", &self.patched_bytes)
            .field("report", &self.report)
            .finish_non_exhaustive()
    }
}
impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "row encoding failed during {:?} after {} appended bytes",
            self.stage, self.emitted
        )
    }
}
impl Error for Failure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.cause.as_ref())
    }
}
/// Successful destination completion and bounded decision history.
#[derive(Debug)]
pub struct Completed {
    /// Confirmed appended bytes.
    pub emitted: u64,
    /// Confirmed overwritten bytes, separate from appended extent.
    pub patched_bytes: u64,
    /// Executed schedule.
    pub schedule: OutputSchedule,
    /// Decisions made before source reads and final output writes.
    pub report: OperationReport,
}
fn check(pulse: &dyn zencodec::Pulse) -> Result<(), Cause> {
    pulse
        .check()
        .map_err(|r| At::wrap(zencodec::CodecError::new(None, r.into())).into())
}
fn validate_source<S: Source>(
    source: &S,
    desc: &Description,
    mechanism: OutputSource,
) -> Result<(), Cause> {
    if source.description() != *desc || source.mechanism() != mechanism {
        return Err(Refusal::SourceChanged.into());
    }
    Ok(())
}
fn count(total: &mut u64, len: usize, limit: u64) -> Result<(), Cause> {
    let next = total.checked_add(len as u64).ok_or(Refusal::Overflow)?;
    if next > limit {
        return Err(Refusal::OutputLimit.into());
    }
    *total = next;
    Ok(())
}
fn write_all(
    writer: &mut impl Write,
    mut bytes: &[u8],
    emitted: &mut u64,
    pulse: &dyn zencodec::Pulse,
) -> Result<(), Cause> {
    while !bytes.is_empty() {
        check(pulse)?;
        match writer.write(bytes) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero).into()),
            Ok(n) if n <= bytes.len() => {
                *emitted += n as u64;
                bytes = &bytes[n..];
            }
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "writer returned an invalid count",
                )
                .into());
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    check(pulse)
}
struct Disk {
    file: File,
    origin: u64,
    replay_bytes: NonZeroUsize,
}
impl Disk {
    fn append(&mut self, bytes: &[u8], pulse: &dyn zencodec::Pulse) -> Result<(), Cause> {
        let mut written = 0;
        write_all(&mut self.file, bytes, &mut written, pulse)
    }
    fn replay(
        &mut self,
        total: u64,
        storage: &StorageBudget,
        writer: &mut impl Write,
        emitted: &mut u64,
        boundary: &mut Stage,
        pulse: &dyn zencodec::Pulse,
    ) -> Result<(), Cause> {
        *boundary = Stage::Replay;
        check(pulse)?;
        self.file.flush()?;
        self.file.seek(SeekFrom::Start(self.origin))?;
        let size = total.min(self.replay_bytes.get() as u64) as usize;
        let mut buffer = storage.bytes(size)?;
        let mut remaining = total;
        while remaining != 0 {
            *boundary = Stage::Replay;
            check(pulse)?;
            let n = remaining.min(size as u64) as usize;
            self.file.read_exact(&mut buffer.as_mut_slice()[..n])?;
            check(pulse)?;
            *boundary = Stage::Write;
            write_all(writer, &buffer.as_slice()[..n], emitted, pulse)?;
            remaining -= n as u64;
        }
        Ok(())
    }
}
fn stage(
    bytes: &[u8],
    storage: &StorageBudget,
    packets: &mut VecDeque<OwnedStorage<u8>>,
) -> Result<(), Cause> {
    if !bytes.is_empty() {
        packets.try_reserve(1)?;
        let mut owned = storage.bytes(bytes.len())?;
        owned.as_mut_slice().copy_from_slice(bytes);
        packets.push_back(owned);
    }
    Ok(())
}
/// Encode a retained fixed-interpretation source through a prepared schedule.
///
/// Default policy chooses finish-first. No row-level refusal falls back to
/// whole-image allocation. Policy runs once before reading source rows or
/// publishing the header. The encoder, source, storage and writer stay retained
/// across that decision. Unknown total wait retention is reported honestly.
///
/// Finish-first admits compressed chunks as they appear and drops source,
/// row buffer and encoder before destination writes. Source I/O and explicit
/// staging can still wait while native state is alive. Live mode pauses source
/// reads during synchronous writes; this alone proves no native memory bound.
/// Cancellation is checked around native calls and each writer operation; it
/// cannot interrupt a blocking OS write. No retries or implicit finish on drop.
/// `None` adds no per-call control. Controls retained by the encoder or source
/// and all configured policy and resource requirements still apply.
pub fn encode<E: RowEncodeStart, S: Source, W: Write, R: OperationPolicy>(
    encoder: E,
    source: S,
    writer: W,
    resolver: R,
    options: Options,
    pulse: Option<&dyn zencodec::Pulse>,
) -> Result<Completed, At<Failure>> {
    encode_to_destination(encoder, source, Forward(writer), resolver, options, pulse)
}

/// Encode to an actual forward or seek-back destination. Layout admission occurs
/// before policy, source reads and output publication. Patches are fully checked
/// before final tail writes. I/O failure can leave partial overwrites; their
/// confirmed byte count is distinct from appended extent. No automatic spooling
/// converts a forward destination into a seekable one.
pub fn encode_to_destination<E: RowEncodeStart, S: Source, D: Destination, R: OperationPolicy>(
    encoder: E,
    source: S,
    writer: D,
    resolver: R,
    options: Options,
    pulse: Option<&dyn zencodec::Pulse>,
) -> Result<Completed, At<Failure>> {
    engine::run(
        DirectStartup {
            starter: Some(encoder),
            started: None,
        },
        source,
        writer,
        resolver,
        options,
        pulse,
    )
}

/// Encode a configured job to a writer, admitting its plan before native startup.
///
/// Unlike the direct adapter, this retains the lightweight job across policy
/// and supplies current color before header creation. `Rows` pushes strips;
/// `Replay` fills native-owned strips. Unsupported preflight and whole-raster
/// input refuse before encoder construction; there is no fallback.
/// Pass a `PolicySet` or `BoundPolicy` for mandatory requirements. Evidence
/// unavailable from the generic job stays unknown, including metadata/fidelity.
/// The complete checked request-to-destination convenience is a separate layer.
pub fn encode_job<J: EncodeJob, S: Source, W: Write, R: OperationPolicy>(
    job: J,
    source: S,
    writer: W,
    resolver: R,
    options: Options,
    pulse: Option<&dyn zencodec::Pulse>,
) -> Result<Completed, At<Failure>>
where
    J::RowEnc: RowEncoder,
{
    encode_job_to_destination(job, source, Forward(writer), resolver, options, pulse)
}

/// Execute a retained job's declared row route against actual destination access.
///
/// Sequence: admit preparation workspace, plan without native startup, admit
/// the route policy, revalidate the retained
/// source/destination, reserve driver rows, start once via [`EncodeJob::row_encoder`],
/// compare [`RowEncoder::plan`], then read/publish. A refusal or startup
/// failure never retries another route. Strict unknown workspace/wait evidence
/// refuses; byte timing alone never establishes either bound.
///
/// This is an adapter primitive for an already configured job. It does not
/// select registry configurations or certify descriptive metadata treatment.
pub fn encode_job_to_destination<J: EncodeJob, S: Source, D: Destination, R: OperationPolicy>(
    job: J,
    source: S,
    writer: D,
    resolver: R,
    options: Options,
    pulse: Option<&dyn zencodec::Pulse>,
) -> Result<Completed, At<Failure>>
where
    J::RowEnc: RowEncoder,
{
    engine::run(
        PlannedStartup(job),
        source,
        writer,
        resolver,
        options,
        pulse,
    )
}

/// Run an already configured registry job through the planned row driver.
///
/// This is the erased-job counterpart of [`encode_job`]. The retained job plans
/// before policy and constructs its encoder only after admission. Native errors
/// keep their concrete causes; no typed-job shim or policy error conversion is
/// required from the caller. Job evidence unavailable from these generic traits
/// stays unknown; strict metadata, range and workspace requirements refuse.
pub fn encode_dyn_job<S: Source, W: Write, R: OperationPolicy>(
    job: Box<dyn DynEncodeJob>,
    source: S,
    writer: W,
    resolver: R,
    options: Options,
    pulse: Option<&dyn zencodec::Pulse>,
) -> Result<Completed, At<Failure>> {
    encode_dyn_job_to_destination(job, source, Forward(writer), resolver, options, pulse)
}

/// Run a retained erased job against a forward or seek-back destination.
///
/// Admission, source revalidation, declared startup, output limits, staging and
/// partial-publication reporting are identical to [`encode_job_to_destination`].
/// Only construction and native calls use the existing object-safe codec traits.
pub fn encode_dyn_job_to_destination<S: Source, D: Destination, R: OperationPolicy>(
    job: Box<dyn DynEncodeJob>,
    source: S,
    writer: D,
    resolver: R,
    options: Options,
    pulse: Option<&dyn zencodec::Pulse>,
) -> Result<Completed, At<Failure>> {
    engine::run(
        DynPlannedStartup(job),
        source,
        writer,
        resolver,
        options,
        pulse,
    )
}

fn validate_row_plan(
    plan: EncodePlan,
    declaration: &EncodeDeclaration,
) -> Result<EncodePlan, Cause> {
    plan.validate(declaration)?;
    if matches!(plan.input, InputRequirement::WholeRaster) {
        return Err(EncodePlanError::InputProtocol.into());
    }
    Ok(plan)
}

enum StartupPlan {
    ObservedRows(zencodec::encode::OutputTiming),
    Declared(EncodePlan),
}
impl StartupPlan {
    fn timing(&self) -> zencodec::encode::OutputTiming {
        match self {
            Self::ObservedRows(timing) => *timing,
            Self::Declared(plan) => plan.timing,
        }
    }
    fn input(&self) -> InputRequirement {
        match self {
            Self::ObservedRows(_) => InputRequirement::Rows,
            Self::Declared(plan) => plan.input,
        }
    }
    fn output_phase(&self) -> Option<zencodec::encode::OutputPhase> {
        match self {
            Self::ObservedRows(_) => None,
            Self::Declared(plan) => Some(plan.output_phase),
        }
    }
}

trait RowStartup {
    type Enc: RowEncoder;
    // Direct row-start entry points preserve supplied-encoder buffer ordering
    // and OutputSchedule-only policy resolution.
    const SUPPLIED_ENCODER: bool;
    fn plan(&mut self, declaration: &EncodeDeclaration) -> Result<StartupPlan, Cause>;
    fn start(self, declaration: &EncodeDeclaration, plan: &StartupPlan)
    -> Result<Self::Enc, Cause>;
}
struct DirectStartup<S: RowEncodeStart> {
    starter: Option<S>,
    started: Option<S::RowEnc>,
}
impl<S: RowEncodeStart> RowStartup for DirectStartup<S> {
    type Enc = S::RowEnc;
    const SUPPLIED_ENCODER: bool = true;
    fn plan(&mut self, declaration: &EncodeDeclaration) -> Result<StartupPlan, Cause> {
        let starter = self.starter.take().ok_or(Refusal::PullProtocol)?;
        let enc = starter.start(declaration)?;
        let plan = enc.plan().clone();
        if plan.input != InputRequirement::Rows {
            return Err(EncodePlanError::InputProtocol.into());
        }
        self.started = Some(enc);
        Ok(StartupPlan::ObservedRows(plan.timing))
    }
    fn start(self, _: &EncodeDeclaration, _: &StartupPlan) -> Result<Self::Enc, Cause> {
        self.started.ok_or_else(|| Refusal::PullProtocol.into())
    }
}
struct PlannedStartup<J>(J);
impl<J: EncodeJob> RowStartup for PlannedStartup<J>
where
    J::RowEnc: RowEncoder,
{
    type Enc = J::RowEnc;
    const SUPPLIED_ENCODER: bool = false;
    fn plan(&mut self, declaration: &EncodeDeclaration) -> Result<StartupPlan, Cause> {
        Ok(StartupPlan::Declared(validate_row_plan(
            self.0.plan_encode(declaration)?,
            declaration,
        )?))
    }
    fn start(
        self,
        declaration: &EncodeDeclaration,
        plan: &StartupPlan,
    ) -> Result<Self::Enc, Cause> {
        let StartupPlan::Declared(plan) = plan else {
            return Err(Refusal::PullProtocol.into());
        };
        let encoder = self.0.row_encoder(declaration)?;
        plan.validate_started(encoder.plan())?;
        Ok(encoder)
    }
}

struct DynPlannedStartup(Box<dyn DynEncodeJob>);
impl RowStartup for DynPlannedStartup {
    type Enc = DynRowAdapter;
    const SUPPLIED_ENCODER: bool = false;
    fn plan(&mut self, declaration: &EncodeDeclaration) -> Result<StartupPlan, Cause> {
        Ok(StartupPlan::Declared(validate_row_plan(
            self.0.plan_encode(declaration)?,
            declaration,
        )?))
    }
    fn start(
        self,
        declaration: &EncodeDeclaration,
        plan: &StartupPlan,
    ) -> Result<Self::Enc, Cause> {
        let StartupPlan::Declared(plan) = plan else {
            return Err(Refusal::PullProtocol.into());
        };
        let encoder = self.0.into_row_encoder(declaration)?;
        plan.validate_started(encoder.plan())?;
        Ok(DynRowAdapter(encoder))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn raster_honors_both_strides_and_refuses_context_mismatch_before_copy() {
        let input = [1, 2, 3, 99, 98, 97, 4, 5, 6];
        let spec = PixelFormat::RGB8_DISPLAY_P3;
        let pixels = PixelView::new(&input, 1, 2, 6, &spec).unwrap();
        let mut source = Raster::new(pixels);
        let mut output = [77; 12];
        let view = PixelViewMut::new(&mut output, 1, 2, 9, &zenpixels::formats::RGB8_SRGB).unwrap();
        assert!(
            source
                .read_rows(0, view, Some(&zencodec::how_far::NoPulse))
                .is_err()
        );
        assert_eq!(output, [77; 12]);
        let view = PixelViewMut::new(&mut output, 1, 2, 9, &spec).unwrap();
        source
            .read_rows(0, view, Some(&zencodec::how_far::NoPulse))
            .unwrap();
        assert_eq!(output, [1, 2, 3, 77, 77, 77, 77, 77, 77, 4, 5, 6]);
    }
}

#[cfg(test)]
mod patch_tests {
    use super::*;
    use crate::destination::SeekBack;
    use zencodec::{
        encode::{EncodeOutput, OutputTiming},
        output_patch::{OutputFinish, Patch, PatchError},
    };
    struct PatchingStart {
        bad: bool,
    }
    impl RowEncodeStart for PatchingStart {
        type RowEnc = Patching;
        type Error = io::Error;
        fn start(self, _: &EncodeDeclaration) -> Result<Patching, io::Error> {
            Ok(Patching {
                plan: EncodePlan::rows(OutputTiming::streaming(0).with_patches()),
                pending: true,
                bad: self.bad,
            })
        }
    }
    struct Patching {
        plan: EncodePlan,
        pending: bool,
        bad: bool,
    }
    impl RowEncoder for Patching {
        type Error = io::Error;
        fn reject(op: zencodec::UnsupportedOperation) -> Self::Error {
            io::Error::other(op)
        }
        fn plan(&self) -> &EncodePlan {
            &self.plan
        }
        fn pending_output(&self) -> &[u8] {
            if self.pending { &[0, 0] } else { &[] }
        }
        fn consume_output(&mut self, _: usize) {
            self.pending = false;
        }
        fn push_rows(&mut self, _: PixelView<'_>) -> Result<(), Self::Error> {
            Ok(())
        }
        fn finish_output(self) -> Result<OutputFinish<EncodeOutput>, Self::Error> {
            Ok(OutputFinish::new(
                EncodeOutput::new(alloc::vec![3], zencodec::ImageFormat::Unknown),
                alloc::vec![Patch {
                    offset: if self.bad { u64::MAX } else { 0 },
                    bytes: alloc::vec![1, 2],
                }],
            ))
        }
    }
    struct Short {
        cursor: io::Cursor<alloc::vec::Vec<u8>>,
        patch: bool,
        fail: bool,
    }
    impl Write for Short {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.patch && self.fail && self.cursor.position() == 7 {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            self.cursor.write(&bytes[..bytes.len().min(1)])
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl Seek for Short {
        fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
            if matches!(from, SeekFrom::Start(6)) {
                self.patch = true;
            }
            self.cursor.seek(from)
        }
    }
    fn source() -> Raster<'static> {
        Raster::new(PixelView::new(&[7, 8, 9], 1, 1, 3, &zenpixels::formats::RGB8_SRGB).unwrap())
    }
    fn options() -> Options {
        Options::new(StorageBudget::new(1024, 16), 1024)
    }
    #[test]
    fn cancellation_during_patch_or_restore_prevents_later_effects() {
        use core::sync::atomic::{AtomicBool, Ordering::Relaxed};
        use zencodec::how_far::{Child, Execution, PhaseSpec, PlanError, Report};
        struct Cancel(AtomicBool);
        impl zencodec::enough::Stop for Cancel {
            fn check(&self) -> Result<(), zencodec::enough::StopReason> {
                if self.0.load(Relaxed) {
                    Err(zencodec::enough::StopReason::Cancelled)
                } else {
                    Ok(())
                }
            }
        }
        impl Report for Cancel {
            fn advance(&self, _: u64) {}
        }
        impl zencodec::Pulse for Cancel {
            fn split(
                &self,
                _: Execution,
                _: &[PhaseSpec<'_>],
            ) -> Result<alloc::vec::Vec<Child<'_>>, PlanError> {
                Err(PlanError::Unsupported)
            }
        }
        struct Writer<'a> {
            cursor: io::Cursor<alloc::vec::Vec<u8>>,
            pulse: &'a Cancel,
            positions: usize,
            flushes: usize,
            cancel_on_patch: bool,
            cancel_on_restore: bool,
        }
        impl Write for Writer<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                let n = self.cursor.write(bytes)?;
                if self.positions == 2 && self.cancel_on_patch {
                    self.pulse.0.store(true, Relaxed);
                }
                Ok(n)
            }
            fn flush(&mut self) -> io::Result<()> {
                self.flushes += 1;
                Ok(())
            }
        }
        impl Seek for Writer<'_> {
            fn seek(&mut self, at: SeekFrom) -> io::Result<u64> {
                self.positions += 1;
                let pos = self.cursor.seek(at)?;
                if self.positions == 3 && self.cancel_on_restore {
                    self.pulse.0.store(true, Relaxed);
                }
                Ok(pos)
            }
        }
        for schedule in [OutputSchedule::FinishFirst, OutputSchedule::Live] {
            for mode in 0..3 {
                let pulse = Cancel(AtomicBool::new(false));
                let mut writer = Writer {
                    cursor: io::Cursor::new(alloc::vec::Vec::new()),
                    pulse: &pulse,
                    positions: 0,
                    flushes: 0,
                    cancel_on_patch: mode == 0,
                    cancel_on_restore: mode == 1,
                };
                let result = encode_to_destination(
                    PatchingStart { bad: false },
                    source(),
                    SeekBack::new(&mut writer).unwrap(),
                    zencodec::operation::PolicySet::new().require_output_schedule(schedule),
                    options(),
                    Some(&pulse),
                );
                assert_eq!(writer.cursor.get_ref(), &[1, 2, 3]);
                if mode == 2 {
                    let completed = result.unwrap();
                    assert_eq!((completed.emitted, completed.patched_bytes), (3, 2));
                    assert_eq!((writer.positions, writer.flushes), (3, 1));
                } else {
                    let error = result.unwrap_err();
                    assert_eq!(
                        zencodec::find_cause::<zencodec::CodecError>(&error)
                            .unwrap()
                            .category(),
                        zencodec::ErrorCategory::Stopped(zencodec::enough::StopReason::Cancelled)
                    );
                    assert_eq!((error.error().emitted, error.error().patched_bytes), (3, 2));
                    assert_eq!(writer.flushes, 0);
                    assert_eq!(writer.positions, if mode == 0 { 2 } else { 3 });
                }
            }
        }
    }
    #[test]
    fn incompatible_destination_refuses_before_policy_or_any_output() {
        let mut bytes = alloc::vec::Vec::new();
        let error =
            encode(
                PatchingStart { bad: false },
                source(),
                &mut bytes,
                |_: zencodec::operation::Question<'_>| -> Result<
                    zencodec::operation::Decision,
                    zencodec::At<core::convert::Infallible>,
                > { panic!("must refuse before policy") },
                options(),
                Some(&zencodec::how_far::NoPulse),
            )
            .unwrap_err();
        assert!(bytes.is_empty());
        assert_eq!(
            zencodec::find_cause::<Refusal>(&error),
            Some(&Refusal::Patches)
        );
        assert_eq!(error.error().emitted, 0);
    }
    #[test]
    fn patches_preflight_all_ranges_and_report_partial_overwrites_separately() {
        for schedule in [OutputSchedule::FinishFirst, OutputSchedule::Live] {
            for (bad, fail) in [(false, false), (true, false), (false, true)] {
                let mut writer = Short {
                    cursor: io::Cursor::new(b"prefix".to_vec()),
                    patch: false,
                    fail,
                };
                writer.cursor.set_position(6);
                let result = encode_to_destination(
                    PatchingStart { bad },
                    source(),
                    SeekBack::new(&mut writer).unwrap(),
                    zencodec::operation::PolicySet::new().require_output_schedule(schedule),
                    options(),
                    Some(&zencodec::how_far::NoPulse),
                );
                assert_eq!(&writer.cursor.get_ref()[..6], b"prefix");
                if bad {
                    let error = result.unwrap_err();
                    assert_eq!(
                        zencodec::find_cause::<PatchError>(&error),
                        Some(&PatchError::OutOfRange)
                    );
                    let prior = if schedule == OutputSchedule::Live {
                        2
                    } else {
                        0
                    };
                    assert_eq!(error.error().emitted, prior);
                    assert_eq!(writer.cursor.get_ref().len(), 6 + prior as usize);
                    assert_eq!(error.error().patched_bytes, 0);
                } else if fail {
                    let error = result.unwrap_err();
                    assert_eq!(error.error().stage, Stage::Patch);
                    assert_eq!(error.error().emitted, 3);
                    assert_eq!(error.error().patched_bytes, 1);
                    assert_eq!(
                        zencodec::find_cause::<io::Error>(&error).unwrap().kind(),
                        io::ErrorKind::BrokenPipe
                    );
                    assert_eq!(&writer.cursor.get_ref()[6..], &[1, 0, 3]);
                } else {
                    let completed = result.unwrap();
                    assert_eq!(completed.emitted, 3);
                    assert_eq!(completed.patched_bytes, 2);
                    assert_eq!(writer.cursor.position(), 9);
                    assert_eq!(&writer.cursor.get_ref()[6..], &[1, 2, 3]);
                }
            }
        }
    }
}
