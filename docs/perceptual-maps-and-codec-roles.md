# Perceptual Maps, Codec Roles, and the `zencodec` ↔ `zenpsy-api` Contract

**Audience:** Authors of `zen*` encoders (`zenjxl` / `jxl-encoder`, `zenjpeg`, `zenavif`, `zenwebp`, `zenpng` / `zenquant`) and application architects integrating perceptual quality targeting or closed-loop IQA steering.  
**Scope:** What `zencodec` owns vs. what `zenpsy-api` owns vs. what each format encoder owns; the six canonical perceptual roles inside a codec; how spatial IQA maps and incremental sessions adapt to each role; a production JPEG XL VarDCT case study; and a cross-format mapping matrix.

---

## 1. Two-Sided Architecture: `zencodec` ↔ Format Encoder ↔ `zenpsy-api`

`zencodec` deliberately carries **zero dependency on `zenpsy-api`**. Perceptual metric injection uses dependency injection on concrete codec configurations (or erased `CustomCodecParams`), avoiding interleaved cross-repo release chains while keeping `zencodec`'s core dependency graph minimal (`zenpixels`, `whereat`, `how-far`, `enough`, `bytemuck`, `spin`).

Each layer owns a distinct, non-overlapping piece of the perceptual rate-distortion problem:

| Concern | `zencodec` (Cross-Codec Surface) | Format Encoder (`jxl-encoder`, `zenjpeg`, `zenavif`, …) | `zenpsy-api` & IQA Metric Crates |
| :--- | :--- | :--- | :--- |
| **Target intent** | Open-loop calibrated `Fidelity::Lossy(Approx*)`, `Effort`, `DecodeComplexity`, `OperatingPoint::adjustments` | Distance-to-target curves `T(d)` / `T(d, display)`, quant tables, closed-loop DI entry points | Polarity (`Direction`), finite `perfect`, `ScoreSpec::loss()`, viewing preset in `MetricId` |
| **Scalar linearity** | Distinguishes open-loop single-pass targets from codec-native closed-loop knobs | Chain-rule `λ_E = λ_score / |df/dE(E_0)|`, multi-seed `accept_bound` unit alignment | Dual emission: headline `ScoreScale::Psychophysical` + pre-compression `ScoreScale::LinearEnergy` |
| **Spatial map adaptation** | Defines cross-codec role contracts & resource-accounting rules | Degree-1 `PowerLaw (s, α, p)`, AM-GM block equilibrium, `bad_rate` guards, `L_p`/max tile pooling | `MapNormalization` (`Density` vs `AdditiveShare` vs `DiagnosticField`), `SpatialPooling` (`Mean`/`Lp`/`Max`), `PreparedReference::{score_specs, map_specs}`, honest `MapGrid`, `visit_rect_densities` |
| **Visual cues & salience** | Zero dependency on cue/salience crates; optional codec-config DI | Weight Role 1 initial AQ & Role 4 tile distortions toward faces, text, or salient subjects | `zenpsy_api::cues` (`CueModel`, `PrecomputedCues`, `CueView`, `SemanticRegion`), `MapView::cue_weighted_mean_rect_density` |
| **In-loop execution** | `ResourceEstimate`, fail-closed `ResourceLimits`, `how_far::Pulse` (`<= 20 ms`), determinism | Stream-faithful internal recon, transform/trellis search, bit pricing `ΔR`, heterogeneous veto | `PrepareReference` lending, `PrepareRegion`, `PreparePatchSession` (`f64` sums, `patch_halo_pixels`, `try_patch`), `zenpsy_api::resource::ResourcePlan` |

### Open-Loop Calibrated Targets vs. Closed-Loop Perceptual Steering
- **Open-loop (`Fidelity::Lossy(Approx*)`):** A single blind pass maps a requested `ApproxZensimA`, `ApproxZensimB`, `ApproxSsim2`, or `ApproxButteraugli` score onto the encoder's calibrated native dial using offline corpus fits. No candidate reconstruction or metric evaluation runs during encode.
- **Closed-loop (DI-injected `zenpsy-api`):** High-effort encoders reconstruct candidate pixels inside the encode loop, evaluate a prepared `zenpsy-api` reference (or `PatchSession`), and iteratively refine quantization fields, transforms, or restoration parameters. Because closed-loop steering multiplies RAM and CPU by the iteration count plus metric cache size, encoders must account for it honestly in `ResourceEstimate` and warn callers—noting that lightweight metrics (such as `Zensim-B` or row-streamed `Margarine`) dramatically reduce loop overhead compared to full multi-octave pyramids.

---

## 2. Six Canonical Perceptual Roles Inside an Encoder

Naively plugging a single `compare(ref, cand)` callback into an encoder fails because modern codecs operate across six distinct roles spanning `10^0` to `10^7` evaluations per frame.

| Role | Encoder Stage | Calls / Frame | Spatial Support | Adaptation Mechanism |
| :--- | :--- | :--- | :--- | :--- |
| **1** | Reference Masking & Initial AQ | `1` | `1×1..8×8` | Reference-only masking `M(x) -> q_0(b) ∝ M(b)^{-γ}` |
| **2** | Partition / Transform / Predictor DP | `10^3–10^4` | `4×4..128×128` | Additive local sensitivity + late Role 5 re-quoting |
| **3** | Coefficient Trellis / Deadzone RDOQ | `10^5–10^7` | Single coeff | Diagonal Hessian / Parseval `½ Σ w_{b,c,k} Δc_k^2 + λ ΔR` |
| **4** | Outer Quant-Field Refinement Loop | `2–12` | Full frame | Intensive `PowerLaw (s, α, p)` + coherent `T(d, display)` |
| **5** | Regional / Group Incremental Polish | `10^2–10^4` | `8×8..128×128` | `LinearEnergy` `PatchSession`/`PrepareRegion` + veto |
| **6** | In-Loop Restoration / Deblocking / EPF | `4–16` / grp | Block + filter halo | Asymmetric `detail_loss` vs. `artifact` objective |

### Role 1 — Pre-Loop Reference Masking & Clamp Envelope
Before any candidate exists, the encoder computes a reference-only spatial masking field `M(b)` (luma/chroma contrast, local variance, fuzzy erosion) to initialize `q_0(b) ∝ M(b)^{-γ}` and set dynamic quantizer clamps `[qf_lower, qf_higher]`. Reference-only HVS adaptation pyramids (cached during `PrepareReference::warm_reference`) satisfy this exact contract and determine how quickly Role 4 converges without saturating clamps. When an application also supplies single-frame visual-importance or semantic cues via `zenpsy_api::cues` (`CueModel` or `PrecomputedCues`), Role 1 (and Role 4 via `MapView::cue_weighted_mean_rect_density`) can bias initial bit allocation and tile weights toward salient subjects, faces, or text without coupling `zencodec` to any saliency crate.

### Role 2 — Semi-Local Partition, Transform & Predictor Selection
Evaluating all overlapping transform shapes (`4×4`..`128×128`) or intra/inter predictors against a full-frame pyramid is too costly inside the initial DP. Codecs therefore separate Role 2 into (a) an additive fast pass weighted by Role 1/4 block sensitivity, and (b) late-stage layout refinement in Role 5 that re-quotes top candidate partitions directly against an incremental `PatchSession`.

### Role 3 — Coefficient Trellis & Deadzone RDOQ
At `10^5–10^7` coefficient decisions per frame, external IQA metrics cannot be queried per symbol. Instead, smooth distortion energies `E(x)` project into Role 3 via a **diagonal Hessian / Parseval frequency weight** `w_{b,c,k} = ∂^2 E / ∂c_{b,c,k}^2` (or first-order adjoint `|∂E/∂x|` mapped through the transform basis), keeping trellis optimization `O(1)` per coefficient while shaping frequency roll-off to the active perceptual model.

### Role 4 — Outer Full-Frame Quant-Field Refinement Loop
Role 4 iteratively reconstructs the frame, invokes `WarmReference::with_evaluation` (lending scratch buffers with zero per-iteration allocation), reduces the spatial map to per-tile distortions `tile_dist[b]`, and updates block quantizers multiplicatively (`q · (tile_dist / T)^γ` below target; `q · min(tile_dist / T, M_max)` above target).

Six invariants are required so arbitrary `zenpsy-api` metrics converge cleanly in Role 4:

1. **Extensive-to-Intensive Geometric Conversion (`MapNormalization` & `SpatialPooling`):**
   - `MapNormalization::Density` maps carry `O(1)` local pixel/cell densities (`mean(map) ≈ E`).
   - `MapNormalization::AdditiveShare` maps carry extensive Euler attribution shares (`Σ_cell loss(c) ≈ E`, so `mean(map) ≈ E / (W × H)`).
   - Codecs MUST consume maps through `MapView::visit_rect_densities` (or multiply `AdditiveShare` cells by `(W × H) / A_cell`). Averaging an unnormalized `AdditiveShare` map collapses `tile_dist` by `65,536×` at `256×256` and `8.3×10^6×` at 4K, clamping every block to `qf_lower`.
   - Inspect `PreparedReference::map_specs()` / `ScoreSpec::spatial_pooling()` (`SpatialPooling::Mean`, `Lp(u8)`, `Max`) to pick `MapView::mean_rect_density`, `L_p` pooling, or `MapView::max_rect_density` without string-matching metric keys (and `MapView::cue_weighted_mean_rect_density` when weighting distortion by an injected `zenpsy_api::cues::CueView`).
2. **Degree-1 Homogeneity (`PowerLaw`) vs. `RelativeToScore`:**
   - Global ratio rescaling `rms_b · (frame_loss / rms_frame)` couples disjoint regions via `rms_frame`, breaking crop invariance and exploding mild background blocks on sparse-error frames.
   - Replace it for every production metric family with calibrated local `PowerLaw` pooling over each coding tile `B`:
     `tile_dist[B] = s · ((1 / |B|) · Σ_{p ∈ B} (d_p^α)^p)^{1/p}`
     where `α` linearizes `d_p^α ∝ d^{1.0}` and `p` matches the metric's pooling tail (`p = 4` for SSIM/wavelet averages, `p = 16` for peak-sensitive HVS maps).
3. **AM-GM Block Equilibrium & Avoiding the `bad_rate` Trap:**
   - When `arith_mean(d_p) == E` across heterogeneous blocks, `geom_mean(d_b) < arith_mean(d_b)` (`≈ 0.78..0.85 · E`). Because multiplicative updates evolve `ln q_b` linearly in `ln(tile_dist / T)`, `scale = 1.0` equilibrates at `E > T` (under-encoding and missing multi-seed bounds). Calibrating `s` so `median_i geom_mean_b(tile_dist[b] / T) = 1.0` eliminates systematic under-shoot.
   - Conversely, comparing an unscaled map (e.g., raw CVVDP `D_px ∈ [2, 40]`) against a small target (`10 - JOD ∈ [0.0029, 0.30]`) pushes every block into `tile_dist > T`, triggering uniform above-target quantizer inflation (`+155%..+286%` empirical bitrate bloat).
4. **Dual-Use Target Unit Coherence:**
   `tile_dist[b]`, `final_score`, and `T = target(d)` MUST share identical physical units so both per-block updates (`tile_dist[b] / T`) and multi-seed winner selection (`final_score ≤ 1.05 · T`) agree.
5. **Stream-Faithful Internal Reconstruction:**
   The candidate frame fed to the metric must execute the exact decoder pipeline (dequant, inverse transform, DC prediction/smoothing, in-loop deblocking/EPF/CDEF, patches, splines, exact inverse color) so Role 4 optimizes true decoded pixels rather than a pre-filter proxy.
6. **Display-Referenced Dual-Scaling:**
   On viewing-condition-aware metrics (such as ColorVideoVDP), moving from a 200 cd/m² 250-lux desktop monitor to a 3000 cd/m² 5-lux HDR OLED amplifies both `D_px` and `10 - JOD` by `3×–20×` for identical compression error. Therefore:
   - Under **nominal quality/distance**, codecs look up a display-matched target `T(d, display)` so nominal quality stays bitrate-coherent across displays while reallocating spatial bits to match the display's CSF.
   - Under **explicit fixed perceptual quality** (fixed `ΔJOD`), holding `T = ΔJOD` constant spends strictly more bits on the brighter, dimmer-ambient display.

### Role 5 — Regional / Superblock Incremental Terminal Search
Terminal search evaluates discrete local edits (`8×8..128×128` transform changes, quantizer nudges, coefficient tail cuts) inside each coding group or superblock:

- **Prefer `ScoreScale::LinearEnergy`:** Select `eval.linear_energy_score()` over concave `ScoreScale::Psychophysical` scores so regional deltas `ΔE` stay locally additive across quality tiers. Convert a headline-score multiplier `λ_score` via chain rule at the group's operating energy `E_0`: `λ_E = λ_score / |df/dE(E_0)|`.
- **Choose `PatchSession` vs. `PrepareRegion`:** Multi-scale pyramids (`fast-ssim2`, `cvvdp`) require `PatchSession` (updating the full-frame dirty cone `R ⊕ halo` with `f64` running sums and bypassing differential `L_4` subtraction on full-frame reset to avoid `(10^{-14})^{1/4} ≈ 3.16e-4` dust). Local/row-streamed metrics (`margarine`) use zero-copy `PrepareRegion` borrowing the parent cache.
- **Transactional Heterogeneous Cross-Metric Veto:** Single-metric high-effort optimization Goodharts metric blind spots (localized ringing in `L_1`/`L_4` pools, micro-peak overspend in `L_16` pools). Accept move `m` iff `ΔE_rank(m) + λ_E · ΔR(m) < 0` **and** `ΔE_veto(m) ≤ ε_veto` under an orthogonal metric, rolling back the primary ranker transactionally (`PatchDecision::Rollback`) whenever the veto rejects.

### Role 6 — In-Loop Restoration, Deblocking, and EPF Fitting
Symmetric pixel-error metrics (MSE, L2, standard SSIM) systematically over-blur fine micro-textures because smoothing reduces quantization noise faster than it penalizes detail loss. Role 6 requires an **asymmetric directional edge/texture objective** separating blur from residual artifacts:

`O(e) = w_blur · max(0, ||∇_ref|| - ||∇_cand||) + w_art · max(0, ||∇_cand|| - ||∇_ref||)` (`w_blur > w_art` on textures)

Codecs either compute this multi-octave directional kernel directly or consume explicit `detail_loss` and `artifact` component maps (`MapNormalization::DiagnosticField`) when exposed by the metric.

---

## 3. Case Study: JPEG XL VarDCT & Cross-Format Mapping Matrix

### 3.1 JPEG XL VarDCT (`jxl-encoder`) Shipped Calibration Summary
`jxl-encoder` (`psy-loop` + `adaptive-rdo-polish`) implements all six roles over `zenpsy-api`, calibrating five published metric families out-of-the-box plus metadata-driven / `PowerLaw` DI for custom metrics:

| IQA Family | Role 4 Score & Map | Role 4 `(s, α, p)` & Target `T(d)` | Role 5 Linear Key & Mode |
| :--- | :--- | :--- | :--- |
| **`butteraugli`** | `"max"` / `"diffmap"` (`Density`) | `(1.2, 1.0, 16)`, `T = d` | Native / `PrepareRegion` |
| **`margarine`** | `"max"` / `"diffmap"` (`Density`) | `(1.2, 1.0, 16)`, `T = d` | `"max"` (`PrepareRegion`, ~4× faster / ~¼ RAM) |
| **`ssimulacra2`** | `"ssimulacra2.weighted_sum"` / `"diffmap"` (`AdditiveShare` -> `W·H` density) | `(1.15, 1.0, 4)`, `T = S^{-1}(ssim2(d))` | `"ssimulacra2.weighted_sum"` (`PatchSession`) |
| **`cvvdp`** | `"cvvdp"` (`10 - JOD`) / `"diffmap"` (`Density` `D_px`) | `(0.00288, 1.0, 16)`, `T(d, display)` (`WebSdr80` / `Phone` / `Tv`) | `"cvvdp.distortion"` (`PatchSession`) |
| **`zensim-a`** | primary loss / `"diffmap"` (`Density`) | `sqrt` + `L_2`, `T = d` | Primary (`PatchSession`) |
| **Custom (`zenpsy-api` DI)** | primary / `LinearEnergy` / configured map (`Density` or `AdditiveShare`) | `jxl.steering.*` metadata or `PsySteeringPolicy::PowerLaw`, `T = d` | `PsyJudgeConfig` (`PatchSession`) |

*Minimum spatial support lesson:* Canonical 6-octave SSIMULACRA2 indexes its 108-element weight vector by `(c · n_scales + s) · 6`; below `256×256` (`n_scales < 6`), channel `Y` shifts onto `X`'s near-zero coarse weights. Calibration and cross-family monotonicity suites must evaluate on `>= 256×256` images covering smooth gradients, `8×8`-misaligned geometric edges, and structured multi-octave textures.

### 3.2 Specializing the Six Roles Across Other `zen*` Codecs

| Codec | Role 1 (AQ Mask) | Role 2 (Partition/TX) | Role 3 (Trellis) | Role 4 (Outer Loop) | Role 5 (Regional) | Role 6 (Restoration) |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **JPEG XL (`zenjxl`)** | XYB `aq` + fuzzy erosion | 27 `AcStrategy` + CfL | VarDCT RDOQ + EOB | Per-`AcStrategy` `quant_field` | Group `GroupJudge` + veto | 4-octave asymmetric EPF `0..7` |
| **JPEG (`zenjpeg`)** | jpegli AQ modulation | `8×8` + chroma subsampling | mozjpeg/jpegli trellis | Iterative AQ block-scale / quant-table loop | MCU-row / block perturbation | Pre-quant deringing / deblocking |
| **AV1 (`zenavif`)** | Spatio-temporal variance AQ | `4×4..128×128` partition & TX-type | `txb` trellis RDOQ | Superblock `delta-q` refinement | Superblock `PatchSession` + veto | CDEF + Wiener/SGRPROJ asymmetric fit |
| **WebP (`zenwebp`)** | 4-segment spatial complexity | `16×16`/`4×4` intra mode DP | Trellis quant | 4-segment quantizer loop | Macroblock mode re-quote | In-loop deblocking sharpness/level |
| **PNG / Palette (`zenquant`)** | Perceptual AQ importance map | Palette clustering | Viterbi error diffusion | Iterative perceptual palette budget | Local dither / tile refinement | Edge-preserving dither clamping |

---

## 4. Resource Estimation, Determinism, and Cancellation

When a `zencodec`-conforming encoder enables closed-loop `zenpsy-api` steering (or visual-cue DI via `zenpsy_api::cues`):
1. **Honest `ResourceEstimate`:** Fold `zenpsy_api::resource` pre-allocation plans (`plan_prepare`, `plan_score`, `ResourcePlan::combine_warm`, `CueModel::plan_cues` / `OperationKind::AnalyzeCues`) — and legacy `PrepareReference::reference_memory(w, h)` / `PreparePatchSession::patch_session_memory()` where still used — directly into `ResourceEstimate` peak memory and threading scaling knees, and scale `time_ms` by `(1 + iters)`.
2. **Fail-closed `ResourceLimits`:** Compare the combined persistent + per-lane scratch memory from `ResourcePlan` / `ReferenceMemory` against `ResourceLimits::max_memory_bytes` **before** calling `prepare_reference` or `analyze_cues`, rejecting over-budget encodes immediately instead of OOMing mid-pyramid.
3. **Determinism & `how_far::Pulse`:** Require identical bitstreams across `1` vs. `N` worker threads (accumulating global `PatchSession` totals in deterministic order) and forward `how_far::Pulse` via `EvalOpts::with_pulse` so cancellation latency stays `<= 20 ms`.
