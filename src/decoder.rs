//! AVIF `Decoder` implementation — registry-gated.
//!
//! The decoder does the full container-side composition pass: it parses
//! HEIF box hierarchy, decodes the primary item's AV1 OBU stream via
//! `oxideav_av1`'s registry decoder (each AV1 Image Item Data payload
//! is one §7.5 temporal-unit body, exactly the packet shape that
//! decoder accepts), then stitches grid tiles (HEIF §6.6.2), applies
//! `clap` / `irot` / `imir` post-transforms, and composites an
//! auxiliary alpha plane when one is present. Decode errors from the
//! underlying AV1 crate bubble up unchanged.
//!
//! This module is gated behind the default-on `registry` Cargo feature
//! because it pulls in `oxideav_av1` (which transitively pulls in
//! `oxideav_core`) and exposes the `oxideav_core::Decoder` trait surface.
//! With the feature off the standalone container parser
//! ([`fn@crate::inspect`], [`crate::parse`], [`crate::parse_header`],
//! [`crate::parse_avis`], plus the composition layer in
//! [`crate::grid`] / [`crate::alpha`] / [`crate::transform`] working on
//! [`crate::image::AvifFrame`]) is still the public surface.

use oxideav_core::Decoder;
use oxideav_core::frame::{VideoFrame, VideoPlane};
use oxideav_core::{
    CodecId, CodecParameters, ColorSignal, Error, ExecutionContext, Frame, Packet, PixelFormat,
    Rational, Result, TimeBase,
};
use std::collections::VecDeque;

use crate::api::DecodeOptions;
use crate::av1_config::{Av1CodecConfig, parse_av1c};

use crate::alpha::find_alpha_item_id;
use crate::box_parser::{BoxType, b};
use crate::cicp::effective_cicp;
use crate::derived::{ImageOverlay, MAX_DERIVATION_DEPTH};
use crate::frame_bridge::to_heif;
use crate::grid::ImageGrid;
use crate::image::{AvifFrame, AvifPixelFormat, AvifPlane};
use crate::inspect::AvifInfo;
use crate::meta::{ITEM_TYPE_IDEN, ITEM_TYPE_IOVL, ITEM_TYPE_TMAP, Property};
use crate::parser::{AvifHeader, ITEM_TYPE_AV01, ITEM_TYPE_GRID, classify_brands};
use crate::signal::{color_signal_for, labelled_pixel_format};
use crate::transform::{clap_extent, crop_top_left, rotation_keeps_layout};
use oxideav_heif::compose;
use oxideav_heif::gainmap::{
    DEFAULT_HDR_REFERENCE_WHITE_NITS, GainMapMetadata, reconstruct_tone_map,
};
use oxideav_heif::props as hprops;
use oxideav_heif::{Chroma, HeifFrame, HeifPixelFormat, Plane};

/// Re-export the `inspect` entry point so the registry-gated public API
/// keeps its historical shape (`oxideav_avif::inspect`).
pub use crate::inspect::{inspect, transforms_for};

// `inspect`, `transforms_for`, and `AvifInfo` live in [`crate::inspect`]
// — they don't need the `oxideav-core`/`oxideav-av1` dependency tree.
// The decoder simply re-exports them from there.

/// Inverse of [`to_core_pix`] for the set of formats the AV1 decoder
/// actually emits. The composition path only ever feeds frames through
/// its own [`AvifPixelFormat`] variants.
fn from_core_pix(fmt: PixelFormat) -> Result<AvifPixelFormat> {
    AvifPixelFormat::try_from(fmt).map_err(core_err)
}

/// Convert a framework [`VideoFrame`] (returned by `oxideav_av1`) into
/// the crate-local [`AvifFrame`] the composition layer consumes. Plane
/// data is moved, not copied.
pub(crate) fn core_to_avif_frame(vf: VideoFrame) -> AvifFrame {
    // Only the image planes: a side-channel record the AV1 decoder
    // may attach (significant bits, colour signal) is not a plane the
    // composition layer can place.
    let image_planes = vf.image_plane_count();
    AvifFrame {
        pts: vf.pts,
        planes: vf
            .planes
            .into_iter()
            .take(image_planes)
            .map(|p| AvifPlane {
                stride: p.stride,
                data: p.data,
            })
            .collect(),
    }
}

/// Infer `(format, width, height)` from a decoded AV1 [`VideoFrame`]
/// plus the item's `av1C` record. `oxideav-av1` emits planar Y/U/V
/// with a tight byte stride per plane — one byte per sample for an
/// 8-bit stream, a little-endian 16-bit word per sample when the
/// record declares `high_bitdepth` (§5.5.2 flag pair) — so plane
/// geometry (scaled by the record's storage width) reverses back to a
/// `PixelFormat` at the record's bit depth.
pub(crate) fn infer_av1_pixmap(
    frame: &VideoFrame,
    cfg: &Av1CodecConfig,
) -> Result<(PixelFormat, u32, u32)> {
    if frame.planes.is_empty() {
        return Err(Error::invalid("avif: AV1 frame has no planes"));
    }
    let depth = cfg.bit_depth();
    let bps = if cfg.high_bitdepth { 2usize } else { 1 };
    let y = &frame.planes[0];
    if y.stride == 0 || !y.stride.is_multiple_of(bps) {
        return Err(Error::invalid(format!(
            "avif: AV1 frame Y plane stride {} incompatible with {depth}-bit storage",
            y.stride
        )));
    }
    let width = (y.stride / bps) as u32;
    let height = (y.data.len() / y.stride) as u32;
    let format = match frame.image_plane_count() {
        1 => match depth {
            8 => PixelFormat::Gray8,
            10 => PixelFormat::Gray10Le,
            _ => PixelFormat::Gray12Le,
        },
        3 => {
            let u = &frame.planes[1];
            if u.stride == 0 {
                return Err(Error::invalid("avif: AV1 frame U plane has zero stride"));
            }
            // 4:2:0 — chroma stride is half luma; chroma data len is
            // chroma_stride * (height / 2 ceil). The byte-stride ratio
            // is depth-independent (both planes scale by the same
            // storage width).
            let chroma_h = u.data.len() / u.stride;
            // Use checked / saturating arithmetic here so a corrupt AV1
            // decoder output (e.g. a stride that overflows when doubled)
            // can't trigger a debug-build panic before we surface the
            // mismatch as an InvalidData error.
            let u_stride_doubled = u.stride.saturating_mul(2);
            let chroma_h_doubled = chroma_h.saturating_mul(2);
            // The record's own sub-sampling wins whenever the planes
            // fit it: a 1-pixel-wide or 1-pixel-tall picture has the
            // same plane shapes under several layouts (`ceil(1 / 2)`
            // is 1), which the geometry alone cannot tell apart.
            let (cx, cy) = (
                u32::from(cfg.chroma_subsampling_x),
                u32::from(cfg.chroma_subsampling_y),
            );
            let declared_fits = !cfg.monochrome
                && (cx, cy) != (0, 1)
                && u.stride == (width as usize).div_ceil(1 << cx) * bps
                && chroma_h == (height as usize).div_ceil(1 << cy);
            let sub = if declared_fits {
                (cx as u8, cy as u8)
            } else if u_stride_doubled == y.stride && chroma_h_doubled >= height as usize {
                if chroma_h as u32 == height.div_ceil(2) {
                    (1u8, 1u8)
                } else {
                    (1, 0)
                }
            } else if u.stride == y.stride {
                (0, 0)
            } else {
                return Err(Error::unsupported(format!(
                    "avif: cannot infer AV1 frame format (Y stride {}, U stride {}, U rows {})",
                    y.stride, u.stride, chroma_h
                )));
            };
            match (sub, depth) {
                ((1, 1), 8) => PixelFormat::Yuv420P,
                ((1, 1), 10) => PixelFormat::Yuv420P10Le,
                ((1, 1), _) => PixelFormat::Yuv420P12Le,
                ((1, 0), 8) => PixelFormat::Yuv422P,
                ((1, 0), 10) => PixelFormat::Yuv422P10Le,
                ((1, 0), _) => PixelFormat::Yuv422P12Le,
                ((_, _), 8) => PixelFormat::Yuv444P,
                ((_, _), 10) => PixelFormat::Yuv444P10Le,
                ((_, _), _) => PixelFormat::Yuv444P12Le,
            }
        }
        n => {
            return Err(Error::unsupported(format!(
                "avif: AV1 frame has {n} planes, expected 1 or 3"
            )));
        }
    };
    Ok((format, width, height))
}

const AV1C: BoxType = b(b"av1C");
const ISPE: BoxType = b(b"ispe");
const DIMG: BoxType = b(b"dimg");

/// The stream-level description of one emitted frame — what
/// [`Decoder::output_params`] reports while that frame is the one most
/// recently returned. Frames themselves carry no geometry or format;
/// this record travels next to each queued frame so the description
/// switches exactly at the frame boundary where the shape changes.
#[derive(Clone, Copy, Debug, PartialEq)]
struct OutputShape {
    width: u32,
    height: u32,
    pixel_format: PixelFormat,
    color_signal: ColorSignal,
    /// A sequence track's constant sample rate (`stts` deltas in the
    /// `mdhd` timescale); `None` for a still and for a track whose
    /// samples have differing durations.
    frame_rate: Option<Rational>,
}

impl OutputShape {
    fn to_params(self, codec_id: &CodecId) -> CodecParameters {
        let mut p = CodecParameters::video(codec_id.clone());
        p.width = Some(self.width);
        p.height = Some(self.height);
        p.pixel_format = Some(self.pixel_format);
        p.frame_rate = self.frame_rate;
        p.color_signal = self.color_signal;
        p
    }
}

/// `Decoder` trait impl registered under codec id `avif`.
///
/// **Stream parameters.** Every packet is a whole AVIF file and may
/// decode to a picture of a different size, layout or colour than the
/// one before it (a burst of stills, a grid next to a single coded
/// item, an alpha-carrying file next to an opaque one, a tone-mapped
/// reconstruction, an `avis` sequence whose samples change size at a
/// key frame). [`Decoder::output_params`] describes the frame most
/// recently returned by `receive_frame` (before the first one: the
/// frame that will be returned next), and
/// [`Decoder::output_params_generation`] is bumped exactly when
/// `receive_frame` returns the first frame whose description differs
/// from the previous frame's — never while it stays the same, and
/// with the same rule across [`Decoder::reset`]. Each bump is
/// announced in-band too: `receive_frame` returns one
/// [`Frame::StreamParams`] event (payload == the new
/// `output_params()`) immediately before that frame, so the counter
/// and the events agree 1:1.
pub struct AvifDecoder {
    codec_id: CodecId,
    /// Frames ready to hand out via `receive_frame()`, each with the
    /// stream-level description it is emitted under.
    pending: VecDeque<(Frame, OutputShape)>,
    /// The AvifInfo of the last decoded file, retained for `info()`.
    info: Option<AvifInfo>,
    /// The description of the frame most recently returned by
    /// `receive_frame` (kept across `reset`, so the first frame after
    /// a seek is compared against what the consumer last saw).
    shown: Option<OutputShape>,
    /// The output-description change counter (wrapping).
    generation: u64,
    /// The contract options the decode runs with (gain-map
    /// application, reference white, limits, strictness, layer,
    /// an explicit `threads`).
    options: DecodeOptions,
    /// The worker budget of the last [`Decoder::set_execution_context`]
    /// (serial until one is granted). An explicit `options.threads`
    /// wins over it; see [`Self::effective_options`].
    exec_threads: usize,
}

impl AvifDecoder {
    pub fn new(codec_id: CodecId) -> Self {
        Self {
            codec_id,
            pending: VecDeque::new(),
            info: None,
            shown: None,
            generation: 0,
            options: DecodeOptions::default(),
            exec_threads: 1,
        }
    }

    /// The options a decode runs with: [`Self::options`] with the
    /// execution context's worker budget filled in when no explicit
    /// `threads` was set (the `threads` codec option or
    /// [`DecodeOptions::with_threads`]).
    pub fn effective_options(&self) -> DecodeOptions {
        let mut o = self.options;
        if o.threads.is_none() && self.exec_threads > 1 {
            o.threads = Some(self.exec_threads);
        }
        o
    }

    /// The worker budget the next decode runs the AV1 decoder with.
    pub fn threads(&self) -> usize {
        self.effective_options().worker_count()
    }

    /// Build a decoder from a parameter set, its options parsed
    /// strictly against [`AvifDecoderOptions`]'s schema: `gain_map`
    /// (`base`, the default, or `apply`) selects
    /// [`set_tone_mapped`](Self::set_tone_mapped); `reference_white`
    /// (cd/m², default 203) sets
    /// [`set_reference_white`](Self::set_reference_white); `threads`
    /// fixes the AV1 worker budget (`0`, the default, follows the
    /// execution context); `max_width` / `max_height` / `max_pixels` /
    /// `max_bytes` (`0` = unlimited), `strict` and `layer` (`-1` =
    /// the file's `lsel`) set the matching [`DecodeOptions`] fields.
    /// An unknown key or a malformed value is refused.
    pub fn with_params(params: &CodecParameters) -> Result<Self> {
        let o = oxideav_core::parse_options::<AvifDecoderOptions>(&params.options)?;
        let mut d = Self::new(params.codec_id.clone());
        d.options = o.apply_to(d.options);
        d.set_reference_white(o.reference_white)?;
        Ok(d)
    }

    /// Gain-map application (av1-avif §4.2.2, HEIF Amd 1:2025
    /// §6.6.2.4, ISO 21496-1 §6): with `true` the decoder yields the
    /// `tmap` alternative of the primary — the `tmap` item that is the
    /// primary itself, or the one in an `altr` group with it (MIAF
    /// Amd 1 §7.3.11.5) whose base input it is — reconstructed with the
    /// gain map fully applied (the weight of 1.0 / −1.0 of §6.6.2.4.1)
    /// and re-encoded in the `tmap` item's own `colr` at its `pixi`
    /// depth (the base's alpha carried over). Default `false`: the
    /// base image, what readers without tone-map support show. A
    /// `tmap` that is the input of another derived item is always
    /// applied (§6.6.2.4.1). Files without a `tmap` decode the same
    /// either way.
    pub fn set_tone_mapped(&mut self, tone_mapped: bool) {
        self.options.tone_mapped = tone_mapped;
    }

    /// Builder form of [`set_tone_mapped`](Self::set_tone_mapped).
    pub fn with_tone_mapped(mut self, tone_mapped: bool) -> Self {
        self.options.tone_mapped = tone_mapped;
        self
    }

    /// Whether gain maps are applied (see
    /// [`set_tone_mapped`](Self::set_tone_mapped)).
    pub fn tone_mapped(&self) -> bool {
        self.options.tone_mapped
    }

    /// The full [`DecodeOptions`] this decoder runs the contract
    /// functions with ([`crate::decode_with`] / [`crate::decode_all`]).
    pub fn options(&self) -> &DecodeOptions {
        &self.options
    }

    /// Replace the [`DecodeOptions`] (limits, strictness, gain-map
    /// application, reference white, layer selection).
    pub fn set_options(&mut self, options: DecodeOptions) {
        self.options = options;
    }

    /// Builder form of [`set_options`](Self::set_options).
    pub fn with_options(mut self, options: DecodeOptions) -> Self {
        self.options = options;
        self
    }

    /// The HDR reference white, in cd/m², a PQ-coded reconstruction is
    /// anchored at (ISO 21496-1 fixes none; 203 is the value its
    /// headroom definition uses as the example and the default).
    /// Finite and positive, else refused.
    pub fn set_reference_white(&mut self, nits: f64) -> Result<()> {
        if !(nits.is_finite() && nits > 0.0) {
            return Err(Error::invalid(format!(
                "avif: reference white {nits} cd/m² is not a positive finite luminance"
            )));
        }
        self.options.reference_white_nits = nits;
        Ok(())
    }

    /// The description the stream-level queries answer with: the
    /// frame most recently returned by `receive_frame`, else (before
    /// the first one) the frame that will be returned next.
    fn current_shape(&self) -> Option<OutputShape> {
        self.shown.or_else(|| self.pending.front().map(|(_, s)| *s))
    }

    /// The colour signal (`oxideav-core` [`ColorSignal`]: range +
    /// H.273 primaries / transfer / matrix) of the frame most recently
    /// returned (before the first one: of the next frame) — the
    /// primary item's effective `colr` under MIAF §7.3.6.4 (its
    /// `nclx`, else the MIAF default: full range, BT.709 / sRGB /
    /// BT.601) for a still, the `av01` sample entry's `colr` for a
    /// sequence. `None` before anything was decoded. The same value
    /// as [`Decoder::output_params`]'s `color_signal`.
    pub fn color_signal(&self) -> Option<ColorSignal> {
        self.current_shape().map(|s| s.color_signal)
    }

    /// The framework pixel-format label of the frame most recently
    /// returned (before the first one: of the next frame): planar RGB
    /// (`Gbrp*` / `Gbrap*`, planes G B R \[A\]) for an identity-matrix
    /// 4:4:4 picture, `YuvJ*` for a full-range 8-bit Y′CbCr picture,
    /// the storage layout otherwise (see
    /// [`crate::signal::labelled_pixel_format`]). `None` before
    /// anything was decoded.
    pub fn output_format(&self) -> Option<PixelFormat> {
        self.current_shape().map(|s| s.pixel_format)
    }

    /// Parse an AVIF file and decode the primary item's **output
    /// image** (HEIF §6.3): the reconstructed image of a coded `av01`
    /// item or of a derived item (`grid` tile stitch, `iovl` overlay
    /// composition, `iden` identity — recursively over their inputs),
    /// with the alpha auxiliary composited and the item's
    /// transformative properties applied in `ipma` order. The frame is
    /// queued for `receive_frame` with its description (size, label,
    /// colour signal). Returns the resolved `AvifInfo` on success.
    pub fn decode_file(&mut self, file: &[u8]) -> Result<AvifInfo> {
        // The contract implementation does the work; this adapter only
        // re-labels the result for the framework.
        // A file whose primary belongs to a `brst` image burst queues
        // every member in group order (each with its own shape — a
        // change between members is announced like any other).
        let (images, info) =
            crate::api_codec::decode_still_pictures(file, &self.effective_options())
                .map_err(core_err)?;
        for image in images {
            let signal = color_signal_for(Some(&image.color.to_colr()));
            let shape = OutputShape {
                width: image.width,
                height: image.height,
                pixel_format: labelled_pixel_format(image.format, &signal),
                color_signal: signal,
                frame_rate: None,
            };
            self.pending
                .push_back((Frame::Video(VideoFrame::from(image)), shape));
        }
        self.info = Some(info.clone());
        Ok(info)
    }

    pub fn info(&self) -> Option<&AvifInfo> {
        self.info.as_ref()
    }

    /// Decode every frame of an AVIF Image Sequence (AVIS) — av1-avif
    /// §6.3 + ISO/IEC 14496-12 §8 (movie / track / sample-table boxes).
    ///
    /// Walks the track's `stbl` to recover the sample byte ranges and
    /// `(duration, is_sync)` per sample, lifts the
    /// `AV1CodecConfigurationRecord` from `stsd` → `av01` → `av1C`, and
    /// fans every sample through a single shared AV1 registry decoder
    /// instance so inter-prediction across samples is preserved (when
    /// the underlying av1 crate supports it).
    ///
    /// Each successfully decoded sample is queued on `pending` with a
    /// `pts` derived from the cumulative `stts` duration so the
    /// `Decoder::receive_frame` consumer can pull frames in
    /// presentation order. Samples that the av1 decoder rejects are
    /// surfaced as the first error returned by this function — the
    /// caller can then `flush` and re-try, or treat the sequence as
    /// partially-decodable. Returns the count of frames queued.
    ///
    /// AVIS files that lack a `moov` (and thus look like still images
    /// with no sequence track) bubble up `Error::InvalidData` from
    /// [`parse_avis`](crate::avis::parse_avis); callers detecting this should fall back to the
    /// still-image [`Self::decode_file`] path.
    pub fn decode_avis_file(&mut self, file: &[u8]) -> Result<usize> {
        let mut frames_queued = 0usize;
        let opts = self.effective_options();
        let pending = &mut self.pending;
        crate::api_codec::decode_sequence_with(file, &opts, None, |picture, pts, seq, _| {
            let shape = OutputShape {
                width: picture.width,
                height: picture.height,
                pixel_format: labelled_pixel_format(picture.format, &seq.signal),
                color_signal: seq.signal,
                frame_rate: seq.frame_rate,
            };
            let mut vf = VideoFrame::from(picture);
            vf.pts = pts;
            pending.push_back((Frame::Video(vf), shape));
            frames_queued += 1;
            Ok(())
        })
        .map_err(core_err)?;
        Ok(frames_queued)
    }
}

/// Bridge: convert a crate-local [`crate::error::AvifError`] into the
/// framework `Error` variants. The decoder calls this on every
/// container-side `Result<T>` so the trait surface still returns
/// `oxideav_core::Result`.
pub(crate) fn core_err(e: crate::error::AvifError) -> Error {
    Error::from(e)
}

/// Defensive sanity check on a parsed `av1C` record before its bytes are
/// handed to the AV1 decoder. AVIF §2.2.1 + AV1 §A.4 constrain the fields
/// the record carries; corrupt values are a strong signal that the rest of
/// the OBU stream is adversarial. Rejecting here keeps the host from
/// feeding garbage into the AV1 entropy decoder, where prior fuzzing has
/// surfaced arithmetic-overflow panics (see fuzz_regressions tests).
///
/// Checks (spec citations):
///
/// * AV1 §A.4 — `seq_profile` ∈ {0,1,2}.
/// * AV1 §A.3 — `seq_level_idx_0` ∈ \[0..=23\] ∪ {31}; values 24..=30 are reserved.
/// * AV1 §5.5.2 — at most one of `monochrome` / chroma-subsampling needs
///   coherence: `monochrome == 1` requires both `chroma_subsampling_x` and
///   `chroma_subsampling_y` set to 1 (4:0:0 carries no chroma planes).
/// * AV1 §5.5.2 — 4:2:2 (sub_x=1, sub_y=0) is only valid for `seq_profile == 2`.
/// * AV1 §5.5.2 — 4:4:4 (sub_x=0, sub_y=0) is only valid for `seq_profile ∈ {1, 2}`.
pub(crate) fn validate_av1_config(cfg: &Av1CodecConfig) -> Result<()> {
    if cfg.seq_profile > 2 {
        return Err(Error::invalid(format!(
            "av1C: seq_profile={} > 2 (AV1 §A.4)",
            cfg.seq_profile
        )));
    }
    // AV1 §A.3: reserved values are 24..=30. 31 is the "level not specified" sentinel.
    if (24..=30).contains(&cfg.seq_level_idx_0) {
        return Err(Error::invalid(format!(
            "av1C: seq_level_idx_0={} is reserved (AV1 §A.3)",
            cfg.seq_level_idx_0
        )));
    }
    let sub_x = cfg.chroma_subsampling_x;
    let sub_y = cfg.chroma_subsampling_y;
    if cfg.monochrome && !(sub_x && sub_y) {
        return Err(Error::invalid(format!(
            "av1C: monochrome=1 requires chroma_subsampling_x=chroma_subsampling_y=1, \
             got x={sub_x} y={sub_y} (AV1 §5.5.2)"
        )));
    }
    // 4:2:2 = (1, 0) is only legal in profile 2.
    if !cfg.monochrome && sub_x && !sub_y && cfg.seq_profile != 2 {
        return Err(Error::invalid(format!(
            "av1C: 4:2:2 subsampling requires seq_profile=2, got profile={} (AV1 §5.5.2)",
            cfg.seq_profile
        )));
    }
    // 4:4:4 = (0, 0) is only legal in profiles 1 or 2.
    if !cfg.monochrome && !sub_x && !sub_y && cfg.seq_profile == 0 {
        return Err(Error::invalid(
            "av1C: 4:4:4 subsampling requires seq_profile in {1, 2}, got profile=0 (AV1 §5.5.2)",
        ));
    }
    Ok(())
}

/// Soft upper bound on the AV1 OBU payload size we are willing to forward
/// from an AVIF item. Files in the wild rarely exceed a few MB per item;
/// rejecting absurdly large payloads here avoids handing the AV1 decoder
/// a buffer that would dominate the fuzz wall-clock budget.
///
/// `32 MiB` is generous — even a 8K HDR still tops out around 5 MiB in
/// practice — and keeps the limit well above all real-world fixtures
/// shipped under `tests/fixtures/`.
pub(crate) const MAX_AV1_ITEM_BYTES: usize = 32 * 1024 * 1024;

/// Decode a single av01 item's OBU bitstream into a `VideoFrame` plus
/// its inferred `(format, width, height)` triple. The slim
/// [`VideoFrame`] no longer carries those fields, so we recover them
/// from plane geometry.
/// Which reconstructed image of a (possibly layered) AV1 Image Item to
/// surface — av1-avif §2.3: the `a1op` operating point to process and
/// the `lsel` spatial layer to render.
#[derive(Clone, Copy, Debug, Default)]
struct LayerSelect {
    /// `a1op` `op_index`; `None` = operating point 0.
    operating_point: Option<u8>,
    /// `lsel` `layer_id`; `None` or `0xFFFF` = the top (last decoded)
    /// layer.
    layer_id: Option<u16>,
}

fn decode_av01_item(
    obu_bytes: &[u8],
    av1c: &[u8],
    ispe: Option<(u32, u32)>,
    select: LayerSelect,
    threads: usize,
) -> Result<(VideoFrame, PixelFormat, u32, u32)> {
    if obu_bytes.len() > MAX_AV1_ITEM_BYTES {
        return Err(Error::invalid(format!(
            "avif: av01 item payload {} bytes exceeds soft cap {} bytes",
            obu_bytes.len(),
            MAX_AV1_ITEM_BYTES
        )));
    }
    let cfg = parse_av1c(av1c)?; // eagerly validate
    validate_av1_config(&cfg)?;
    check_av1c_matches_stream(obu_bytes, &cfg)?;
    // Every shown frame of the temporal unit, in decode order — a
    // layered item (av1-avif §2.3.1) shows one frame per spatial
    // layer, increasing `spatial_id`.
    let frames: Vec<VideoFrame> = match select.operating_point {
        Some(op) if op > 0 => decode_at_operating_point(obu_bytes, ispe, op)?,
        _ => {
            let mut params = CodecParameters::video(CodecId::new("av1"));
            if let Some((w, h)) = ispe {
                params.width = Some(w);
                params.height = Some(h);
            }
            params.extradata = av1c.to_vec();
            let mut av1 = av1_decoder(&params, threads)?;
            let pkt = Packet::new(0, TimeBase::new(1, 90_000), obu_bytes.to_vec());
            av1.send_packet(&pkt)?;
            // The item's temporal unit is the whole stream: end it, so
            // a decoder that hands frames out only once their decode
            // finished (frame-parallel work on a thread budget) returns
            // every shown frame of the unit to the drain.
            av1.flush()?;
            drain_shown_frames(&mut *av1)?
        }
    };
    if frames.is_empty() {
        return Err(Error::invalid("avif: AV1 item decoded to no shown frame"));
    }
    let frame = match select.layer_id {
        Some(id) if id != 0xFFFF => {
            let idx = usize::from(id);
            if idx >= frames.len() {
                return Err(Error::invalid(format!(
                    "avif: lsel layer_id {id} but the item decodes {} layer frame(s) \
                     (av1-avif §2.3.2.2: the layer shall be present and produce an output frame)",
                    frames.len()
                )));
            }
            frames.into_iter().nth(idx).expect("index checked")
        }
        _ => frames.into_iter().last().expect("non-empty"),
    };
    let (format, width, height) = infer_av1_pixmap(&frame, &cfg)?;
    Ok((frame, format, width, height))
}

/// The AV1 registry decoder every item, sequence and alpha-sequence
/// decode of this crate runs, with `threads` workers (advisory: the
/// output is byte-identical at any budget). The decoder may return
/// [`Frame::StreamParams`] events between pictures (`oxideav-core`
/// 0.1.43); every drain loop of this crate skips them
/// ([`drain_shown_frames`], `api_codec::next_media_frame`). Under
/// `cfg(test)` an event injector can wrap it (see
/// `tests::inject_stream_params`) so the drain loops are exercised on
/// real fixtures with an event before every picture.
pub(crate) fn av1_decoder(params: &CodecParameters, threads: usize) -> Result<Box<dyn Decoder>> {
    let mut av1 = oxideav_av1::registry::make_decoder(params)?;
    if threads > 1 {
        av1.set_execution_context(&ExecutionContext::with_threads(threads));
    }
    #[cfg(test)]
    let av1 = tests::maybe_inject(av1);
    Ok(av1)
}

/// Every shown frame an AV1 decoder returns for the temporal unit just
/// sent, in decode order. A [`Frame::StreamParams`] event (a decoder
/// announcing a mid-stream shape change — e.g. between the spatial
/// layers of a layered item, av1-avif §2.3.1) carries no picture and
/// is skipped: each picture's geometry is read from its own planes
/// ([`infer_av1_pixmap`]). Any other non-video frame kind is refused.
/// `NeedMore` / `Eof` end the drain; any other error after at least
/// one frame ends the unit with what was decoded.
pub(crate) fn drain_shown_frames(av1: &mut dyn Decoder) -> Result<Vec<VideoFrame>> {
    let mut out = Vec::new();
    loop {
        match av1.receive_frame() {
            Ok(Frame::Video(v)) => out.push(v),
            Ok(f) if f.is_stream_params() => {}
            Ok(other) => {
                return Err(Error::unsupported(format!(
                    "avif: AV1 decoder returned non-video frame: {other:?}"
                )));
            }
            Err(Error::NeedMore | Error::Eof) => break,
            Err(e) => {
                if out.is_empty() {
                    return Err(e);
                }
                break;
            }
        }
    }
    Ok(out)
}

/// av1-avif §2.2.1: "The values of the fields in the
/// AV1CodecConfigurationBox shall match those of the Sequence Header
/// OBU in the AV1 Image Item Data." The layout fields decide how the
/// decoded planes are read (storage width, plane count, chroma
/// extents), so a record that disagrees with the stream on bit depth,
/// monochrome or sub-sampling would label the picture wrongly — the
/// item is refused instead. Walks the item's OBUs up to the first
/// Sequence Header; an item without one is left to the AV1 decoder.
fn check_av1c_matches_stream(obu_bytes: &[u8], cfg: &Av1CodecConfig) -> Result<()> {
    use oxideav_av1::{ObuType, parse_obu};
    let mut off = 0usize;
    while off < obu_bytes.len() {
        let Ok((desc, consumed)) = parse_obu(&obu_bytes[off..]) else {
            return Ok(());
        };
        if desc.obu_type == ObuType::SequenceHeader {
            let Ok(seq) = oxideav_av1::sequence_header::parse_sequence_header(desc.payload) else {
                return Ok(());
            };
            let cc = &seq.color_config;
            let stream = (
                cc.bit_depth,
                cc.mono_chrome,
                cc.subsampling_x,
                cc.subsampling_y,
            );
            let record = (
                cfg.bit_depth(),
                cfg.monochrome,
                cfg.chroma_subsampling_x,
                cfg.chroma_subsampling_y,
            );
            if stream != record {
                return Err(Error::invalid(format!(
                    "avif: av1C (bit depth {}, monochrome {}, subsampling {}/{}) disagrees with \
                     the Sequence Header OBU (bit depth {}, monochrome {}, subsampling {}/{}) — \
                     av1-avif §2.2.1",
                    record.0,
                    record.1,
                    u8::from(record.2),
                    u8::from(record.3),
                    stream.0,
                    stream.1,
                    u8::from(stream.2),
                    u8::from(stream.3)
                )));
            }
            return Ok(());
        }
        if consumed == 0 {
            return Ok(());
        }
        off += consumed;
    }
    Ok(())
}

/// Decode an item's temporal unit at a non-default operating point
/// (av1-avif §2.3.2.1 `a1op`): the registry decoder has no
/// operating-point control, so the unit is wrapped in a one-frame IVF
/// stream for the AV1 crate's operating-point-aware file decoder and
/// its frames are lifted into `VideoFrame`s.
fn decode_at_operating_point(
    obu_bytes: &[u8],
    ispe: Option<(u32, u32)>,
    op: u8,
) -> Result<Vec<VideoFrame>> {
    use oxideav_av1::encoder::ivf::{FOURCC_AV01, build_file_header, build_frame_header};
    let (w, h) = ispe.unwrap_or((0, 0));
    let mut ivf = Vec::with_capacity(44 + obu_bytes.len());
    ivf.extend_from_slice(&build_file_header(
        FOURCC_AV01,
        w.min(u32::from(u16::MAX)) as u16,
        h.min(u32::from(u16::MAX)) as u16,
        30,
        1,
        1,
    ));
    ivf.extend_from_slice(&build_frame_header(obu_bytes.len() as u32, 0));
    ivf.extend_from_slice(obu_bytes);
    let frames = oxideav_av1::decode_av1_at_operating_point(&ivf, op).map_err(|e| {
        Error::invalid(format!(
            "avif: AV1 decode at operating point {op} failed: {e}"
        ))
    })?;
    frames
        .into_iter()
        .map(|f| match f {
            oxideav_av1::decoder::Frame::Spec(sf) => {
                let bps = if sf.bit_depth > 8 { 2 } else { 1 };
                Ok(VideoFrame {
                    pts: None,
                    planes: sf
                        .planes
                        .iter()
                        .zip(&sf.plane_dims)
                        .map(|(data, &(pw, _))| VideoPlane {
                            stride: pw as usize * bps,
                            data: data.clone(),
                        })
                        .collect(),
                })
            }
            #[allow(unreachable_patterns)]
            other => Err(Error::unsupported(format!(
                "avif: AV1 decoder returned an unexpected frame kind: {other:?}"
            ))),
        })
        .collect()
}

/// Upper bound on a grid canvas (`output_width × output_height`) in
/// pixels — 16384 × 16384, the largest coded extent an AV1
/// Professional-profile image reaches. Rejected before any tile is
/// decoded, so a hostile descriptor cannot drive a multi-gigabyte
/// allocation.
pub const MAX_GRID_CANVAS_PIXELS: u64 = 1 << 28;

/// Upper bound on the number of item decodes one file may trigger.
/// A derivation graph is a DAG in which an item may be referenced by
/// many derived items (diamonds are legal); outputs are memoised per
/// item, so this bounds the distinct items decoded, not the fan-out —
/// a hostile graph of nested grids referencing each other cannot go
/// exponential.
pub const MAX_ITEM_DECODES: u32 = 4096;

/// Per-file decode state: the `dimg` recursion stack (cycle guard),
/// memoised item output images, the decode budget and the caller's
/// [`crate::DecodeOptions`] that steer the walk.
pub(crate) struct DecodeCtx {
    stack: Vec<u32>,
    cache: std::collections::HashMap<(u32, bool), ItemImage>,
    decodes: u32,
    /// Apply the gain map of a `tmap` primary (else its base).
    tone_mapped: bool,
    /// HDR reference white for PQ-coded reconstructions.
    reference_white_nits: f64,
    /// Cap on any derived canvas (grid / overlay) on the way to the
    /// output, in pixels — the caller's bound (`u64::MAX` when
    /// unlimited), applied alongside this crate's own
    /// ([`MAX_GRID_CANVAS_PIXELS`] /
    /// [`crate::overlay::MAX_OVERLAY_CANVAS_PIXELS`]).
    max_pixels: u64,
    /// Spatial layer to render for the top-level coded item instead
    /// of its `lsel`.
    layer: Option<u16>,
    /// Worker budget handed to every AV1 item decode (`≥ 1`).
    threads: usize,
    /// How many times each item's output image is asked for by the
    /// graph (see [`item_uses`]); built on the first decode. An item
    /// used once is never memoised — its image moves to its one
    /// consumer instead of being cloned into the cache.
    uses: Option<std::sync::Arc<std::collections::HashMap<u32, u32>>>,
}

impl DecodeCtx {
    pub(crate) fn new(opts: &crate::api::DecodeOptions) -> Self {
        Self {
            stack: Vec::new(),
            cache: std::collections::HashMap::new(),
            decodes: 0,
            tone_mapped: opts.tone_mapped,
            reference_white_nits: opts.reference_white_nits,
            max_pixels: opts.max_pixels.unwrap_or(u64::MAX),
            layer: opts.layer,
            threads: opts.worker_count(),
            uses: None,
        }
    }

    /// `true` when more than one consumer asks for `item_id`'s output
    /// image, so it is worth keeping after its first decode.
    fn is_shared(&mut self, meta: &crate::meta::Meta, item_id: u32) -> bool {
        let uses = self
            .uses
            .get_or_insert_with(|| std::sync::Arc::new(item_uses(meta)));
        uses.get(&item_id).copied().unwrap_or(0) > 1
    }
}

/// How often each item's output image is consumed by the item graph:
/// once per item reference naming it as a target (a `dimg` input
/// listed twice counts twice; any reference type counts, which only
/// errs towards memoising), and once per master an auxiliary points at
/// with `auxl` (the master's decode asks for the auxiliary).
fn item_uses(meta: &crate::meta::Meta) -> std::collections::HashMap<u32, u32> {
    let mut uses = std::collections::HashMap::new();
    for e in &meta.irefs {
        for &to in &e.to_ids {
            *uses.entry(to).or_insert(0u32) += 1;
        }
        if &e.reference_type == b"auxl" {
            *uses.entry(e.from_id).or_insert(0u32) += e.to_ids.len() as u32;
        }
    }
    uses
}

/// An image item's output image (HEIF §6.3) — the container crate's
/// planar frame, which its composition layer works on directly. The
/// crate-local layout (packed `Ya8` / `Ya16Le`, the framework
/// `PixelFormat`) is produced once, for the primary's final output.
pub(crate) type ItemImage = HeifFrame;

fn heif_err(e: oxideav_heif::HeifError) -> Error {
    core_err(crate::error::AvifError::from(e))
}

/// Decode the output image of any image item — coded or derived —
/// recursively over its `dimg` inputs (HEIF §6.3 / §6.6.1):
///
/// 1. the **reconstructed image**: the AV1 decode of an `av01` item,
///    the tile stitch of a `grid`, the canvas composition of an
///    `iovl`, or the single input of an `iden`;
/// 2. the alpha auxiliary (`auxl` + alpha `auxC`) attached to the
///    frame when `with_alpha` is set — the caller's rendering context
///    decides: the primary and overlay inputs carry their alpha, grid
///    tiles and auxiliaries themselves do not;
/// 3. the item's transformative properties (`clap` / `irot` /
///    `imir`) applied in `ipma` order (§6.3) by the container's
///    composition layer — an odd clean aperture on subsampled chroma
///    promotes the picture to 4:4:4 (MIAF §7.3.6.7).
///
/// `depth` + the context's stack guard the walk against hostile
/// graphs: chains deeper than [`MAX_DERIVATION_DEPTH`] and `dimg`
/// cycles are rejected before any decode; outputs are memoised per
/// `(item, with_alpha)` so shared inputs decode once, and the total
/// number of item decodes is capped by [`MAX_ITEM_DECODES`].
pub(crate) fn decode_item_output(
    hdr: &AvifHeader<'_>,
    item_id: u32,
    depth: u32,
    ctx: &mut DecodeCtx,
    with_alpha: bool,
) -> Result<ItemImage> {
    if depth > MAX_DERIVATION_DEPTH {
        return Err(Error::invalid(format!(
            "avif: derivation chain deeper than {MAX_DERIVATION_DEPTH} at item {item_id}"
        )));
    }
    if ctx.stack.contains(&item_id) {
        return Err(Error::invalid(format!(
            "avif: derivation cycle through item {item_id}"
        )));
    }
    let shared = ctx.is_shared(&hdr.meta, item_id);
    let memoised = if shared {
        ctx.cache.get(&(item_id, with_alpha)).cloned()
    } else {
        // The one consumer takes the image a parallel pre-decode left.
        ctx.cache.remove(&(item_id, with_alpha))
    };
    if let Some(cached) = memoised {
        return Ok(cached);
    }
    if ctx.decodes >= MAX_ITEM_DECODES {
        return Err(Error::invalid(format!(
            "avif: derivation graph needs more than {MAX_ITEM_DECODES} item decodes"
        )));
    }
    ctx.decodes += 1;
    ctx.stack.push(item_id);
    let result = decode_item_output_inner(hdr, item_id, depth, ctx, with_alpha);
    ctx.stack.pop();
    if let Ok(image) = &result
        && shared
    {
        ctx.cache.insert((item_id, with_alpha), image.clone());
    }
    result
}

fn decode_item_output_inner(
    hdr: &AvifHeader<'_>,
    item_id: u32,
    depth: u32,
    ctx: &mut DecodeCtx,
    with_alpha: bool,
) -> Result<ItemImage> {
    let info = hdr
        .meta
        .item_by_id(item_id)
        .ok_or_else(|| Error::invalid(format!("avif: item {item_id} unknown")))?;
    let item_type = info.item_type;
    let mut image = if item_type == ITEM_TYPE_AV01 {
        let layer = if depth == 0 { ctx.layer } else { None };
        decode_coded_item(hdr, item_id, layer, ctx.threads)?
    } else if item_type == ITEM_TYPE_TMAP {
        let (base, _gain) = tone_map_inputs(hdr, item_id)?;
        if depth == 0 && !ctx.tone_mapped {
            // Not applied: the base image is what a reader without
            // tone-map support shows (its own output image, its own
            // `colr` — the `tmap` item's transforms are the
            // alternative's, not the base's).
            return decode_item_output(hdr, base, depth + 1, ctx, with_alpha);
        }
        decode_tone_map_item(hdr, item_id, depth, ctx, with_alpha)?
    } else if item_type == ITEM_TYPE_GRID {
        decode_grid_item(hdr, item_id, depth, ctx)?
    } else if item_type == ITEM_TYPE_IOVL {
        decode_overlay_item(hdr, item_id, depth, ctx)?
    } else if item_type == ITEM_TYPE_IDEN {
        let inputs = hdr.meta.iref_targets(&DIMG, item_id);
        if inputs.len() != 1 {
            return Err(Error::invalid(format!(
                "avif: iden item {item_id} has {} dimg inputs, expected exactly 1 (HEIF §6.6.2.1)",
                inputs.len()
            )));
        }
        decode_item_output(hdr, inputs[0], depth + 1, ctx, with_alpha)?
    } else {
        return Err(Error::unsupported(format!(
            "avif: item {item_id} type '{}' cannot be decoded to pixels",
            String::from_utf8_lossy(&item_type)
        )));
    };
    if with_alpha && let Some(alpha_id) = find_alpha_item_id(&hdr.meta, item_id) {
        if image.format.has_alpha {
            return Err(Error::unsupported(format!(
                "avif: item {item_id} already carries alpha and has an alpha auxiliary {alpha_id}"
            )));
        }
        let alpha = decode_item_output(hdr, alpha_id, depth + 1, ctx, false)?;
        // The alpha plane's samples are co-located with the master's
        // (MIAF §7.3.5.2), and each item's output image is its
        // reconstructed image after its own transformative properties
        // (HEIF §6.3). An auxiliary that carries transforms of its own
        // is therefore attached to the master's *output* image; one
        // that carries none is co-located with the master's
        // reconstructed samples and goes through the master's
        // transforms with it.
        let alpha_transformed = !transforms_for(&hdr.meta, alpha_id).is_empty();
        if alpha_transformed {
            image = apply_item_transforms(hdr, item_id, image)?;
        }
        let mut alpha = alpha_as_gray(&alpha, image.width, image.height)?;
        // An alpha information property on the auxiliary states which
        // sample values mean opaque / transparent; the plane is brought
        // to the §6.9.1 convention (0 … maximum) before it is attached.
        if let Some(info) = crate::alpha::alpha_information(&hdr.meta, alpha_id) {
            compose::normalise_alpha(&mut alpha, &info);
        }
        if alpha.format.bit_depth != image.format.bit_depth {
            return Err(Error::invalid(format!(
                "avif alpha: alpha item {alpha_id} is {}-bit but master item {item_id} is \
                     {}-bit — the auxiliary shall be encoded at the master's bit depth \
                     (av1-avif §4.1)",
                alpha.format.bit_depth, image.format.bit_depth
            )));
        }
        image = compose::attach_alpha(&image, &alpha).map_err(heif_err)?;
        if alpha_transformed {
            return Ok(image);
        }
    }
    apply_item_transforms(hdr, item_id, image)
}

/// `image` (the reconstructed image of `item_id`) after the item's
/// transformative properties in `ipma` order (HEIF §6.3).
fn apply_item_transforms(
    hdr: &AvifHeader<'_>,
    item_id: u32,
    mut image: ItemImage,
) -> Result<ItemImage> {
    for prop in transforms_for(&hdr.meta, item_id) {
        image = match prop {
            Property::Clap(clap) => {
                // A degenerate / non-fitting clean aperture is treated
                // as absent, as this crate always has.
                if clap_extent(clap, image.width, image.height).is_none() {
                    continue;
                }
                compose::apply_clap(&image, &hprops::Clap::from(clap))
            }
            Property::Irot(irot) => {
                let turns = irot.angle & 0x03;
                if turns != 0 {
                    let (sx, sy) = image.format.chroma.shift();
                    rotation_keeps_layout((sx as u8, sy as u8), turns).map_err(core_err)?;
                }
                compose::apply_irot(&image, &hprops::Irot::new(turns))
            }
            Property::Imir(imir) => {
                compose::apply_imir(&image, &hprops::Imir::new(imir.axis & 0x01))
            }
            _ => continue,
        }
        .map_err(heif_err)?;
    }
    Ok(image)
}

/// Attach a decoded alpha auxiliary sample to its master sample (HEIF
/// §7.5.3, av1-avif §4.1): only the luma of the alpha picture is
/// relevant, resized to the master's extents when they differ (the
/// same nearest-neighbour reading as an alpha item), and it shall have
/// the master's bit depth.
pub(crate) fn attach_alpha_sample(
    master: ItemImage,
    alpha: &VideoFrame,
    config: &Av1CodecConfig,
    information: Option<&oxideav_heif::props::AlphaInformation>,
) -> Result<ItemImage> {
    let (fmt, w, h) = infer_av1_pixmap(alpha, config)?;
    let layout = from_core_pix(fmt)?;
    let frame = core_to_avif_frame(alpha.clone());
    let alpha = to_heif(&frame, layout, config.bit_depth(), w, h).map_err(core_err)?;
    let mut alpha = alpha_as_gray(&alpha, master.width, master.height)?;
    // The alpha sample entry's alpha information box, when present,
    // maps the samples to the §6.9.1 convention.
    if let Some(info) = information {
        compose::normalise_alpha(&mut alpha, info);
    }
    if alpha.format.bit_depth != master.format.bit_depth {
        return Err(Error::invalid(format!(
            "avis alpha: the alpha sequence is {}-bit but the master is {}-bit — an \
             AV1 Alpha Image Sequence shall have the master's bit depth (av1-avif §4.1)",
            alpha.format.bit_depth, master.format.bit_depth
        )));
    }
    compose::attach_alpha(&master, &alpha).map_err(heif_err)
}

/// Present one decoded sequence sample (MIAF §6.6 step 2): the sample
/// entry's clean aperture first, then the track matrix's mirror and
/// rotation (HEIF §7.2.1 NOTE 2: the CleanApertureBox clipping "takes
/// place before applying the rotation specified by the matrix"), with
/// the rules the item path applies to `clap` / `imir` / `irot`
/// (a non-fitting aperture is treated as absent; a quarter turn of a
/// 4:2:2 picture is refused).
pub(crate) fn present_sample(
    mut image: ItemImage,
    presentation: &crate::avis::Presentation,
) -> Result<ItemImage> {
    if let Some(clap) = &presentation.clap
        && clap_extent(clap, image.width, image.height).is_some()
    {
        image = compose::apply_clap(&image, &hprops::Clap::from(clap)).map_err(heif_err)?;
    }
    if let Some((mirror, turns)) = presentation
        .matrix
        .as_ref()
        .and_then(crate::transform::matrix_orientation)
    {
        if mirror {
            image = compose::apply_imir(&image, &hprops::Imir::new(1)).map_err(heif_err)?;
        }
        if turns != 0 {
            let (sx, sy) = image.format.chroma.shift();
            rotation_keeps_layout((sx as u8, sy as u8), turns).map_err(core_err)?;
            image = compose::apply_irot(&image, &hprops::Irot::new(turns)).map_err(heif_err)?;
        }
    }
    Ok(image)
}

/// Decode one coded `av01` item: AV1 decode + the `ispe` clamp against
/// a padded coded frame, re-laid out as the container frame. `layer`
/// overrides the item's `lsel` choice of spatial layer; `threads` is
/// the AV1 decoder's worker budget.
fn decode_coded_item(
    hdr: &AvifHeader<'_>,
    item_id: u32,
    layer: Option<u16>,
    threads: usize,
) -> Result<ItemImage> {
    let bytes = hdr.item_data(item_id).map_err(core_err)?;
    let av1c = match hdr.meta.property_for(item_id, &AV1C) {
        Some(Property::Av1C(b)) => b.clone(),
        _ => {
            return Err(Error::invalid(format!(
                "avif: item {item_id} missing av1C property"
            )));
        }
    };
    let ispe = match hdr.meta.property_for(item_id, &ISPE) {
        Some(Property::Ispe(e)) => Some((e.width, e.height)),
        _ => None,
    };
    let select = LayerSelect {
        operating_point: match hdr.meta.property_for(item_id, b"a1op") {
            Some(Property::A1op(a)) => Some(a.op_index),
            _ => None,
        },
        layer_id: layer.or(match hdr.meta.property_for(item_id, b"lsel") {
            Some(Property::Lsel(l)) => Some(l.layer_id),
            _ => None,
        }),
    };
    let (core_frame, fmt_core, mut w, mut h) =
        decode_av01_item(&bytes, &av1c, ispe, select, threads)?;
    let bit_depth = parse_av1c(&av1c)?.bit_depth();
    let mut frame = core_to_avif_frame(core_frame);
    let format = from_core_pix(fmt_core)?;
    if let Some((iw, ih)) = ispe
        && iw > 0
        && ih > 0
        && iw <= w
        && ih <= h
        && (iw != w || ih != h)
    {
        frame = crop_top_left(&frame, format, w, h, iw, ih).map_err(core_err)?;
        w = iw;
        h = ih;
    }
    crate::frame_bridge::to_heif_owned(frame, format, bit_depth, w, h).map_err(core_err)
}

/// Decode a `grid` derived item: decode each `dimg` input (its output
/// image, alpha-less — av1-avif §7 forbids transforms in a grid's
/// input chain, and a grid's alpha is an auxiliary of the grid item
/// itself), then stitch into the declared canvas (HEIF §6.6.2.3).
fn decode_grid_item(
    hdr: &AvifHeader<'_>,
    grid_id: u32,
    depth: u32,
    ctx: &mut DecodeCtx,
) -> Result<ItemImage> {
    if hdr.meta.location_by_id(grid_id).is_none() {
        return Err(Error::invalid("avif: grid item missing in iloc"));
    }
    let grid_bytes = hdr.item_data(grid_id).map_err(core_err)?;
    let grid = ImageGrid::parse(&grid_bytes).map_err(core_err)?;
    let tile_ids = hdr.meta.iref_targets(&DIMG, grid_id);
    if tile_ids.is_empty() {
        return Err(Error::invalid("avif: grid item has no dimg iref"));
    }
    if tile_ids.len() != grid.expected_tile_count() {
        return Err(Error::invalid(format!(
            "avif: grid declares {} tiles but dimg lists {}",
            grid.expected_tile_count(),
            tile_ids.len()
        )));
    }
    if grid.output_width == 0 || grid.output_height == 0 {
        return Err(Error::invalid("avif: grid output dimensions zero"));
    }
    let canvas = u64::from(grid.output_width) * u64::from(grid.output_height);
    if canvas > MAX_GRID_CANVAS_PIXELS {
        return Err(Error::invalid(format!(
            "avif: grid canvas {}x{} exceeds {MAX_GRID_CANVAS_PIXELS} pixels",
            grid.output_width, grid.output_height
        )));
    }
    if canvas > ctx.max_pixels {
        return Err(Error::ResourceExhausted(format!(
            "avif: grid canvas {}x{} exceeds the {} pixels allowed",
            grid.output_width, grid.output_height, ctx.max_pixels
        )));
    }
    let mut tiles: Vec<HeifFrame> = Vec::with_capacity(tile_ids.len());
    if ctx.threads > 1 && tile_ids.len() > 1 {
        decode_tiles_parallel(hdr, &tile_ids, depth + 1, ctx)?;
    }
    for (i, tid) in tile_ids.iter().enumerate() {
        // Serial, or the memoised output of the parallel walk above.
        let tile = decode_item_output(hdr, *tid, depth + 1, ctx, false)?;
        if let Some(first) = tiles.first() {
            if first.format != tile.format {
                return Err(Error::invalid(format!(
                    "avif: grid tile {i} format {:?} differs from tile 0 {:?}",
                    tile.format, first.format
                )));
            }
            if (first.width, first.height) != (tile.width, tile.height) {
                return Err(Error::invalid(format!(
                    "avif: grid tile {i} dims {}x{} differ from tile 0 {}x{}",
                    tile.width, tile.height, first.width, first.height
                )));
            }
        }
        tiles.push(tile);
    }
    crate::grid::composite_grid_frames(&grid, &tiles).map_err(core_err)
}

/// Decode the distinct, not-yet-memoised tiles of a grid on up to
/// `ctx.threads` workers (round-robin over the tile order, each tile
/// on a child context with the AV1 budget split evenly — a 12-tile
/// grid on 8 workers codes each tile serially; the same output image
/// as the serial walk, item by item). Outputs land in `ctx.cache` and
/// the decode budget / cycle guard are kept: each child starts from
/// the parent's derivation stack, its decode count is added back
/// under [`MAX_ITEM_DECODES`], and the first failing tile in tile
/// order is reported.
fn decode_tiles_parallel(
    hdr: &AvifHeader<'_>,
    tile_ids: &[u32],
    depth: u32,
    ctx: &mut DecodeCtx,
) -> Result<()> {
    let mut todo: Vec<u32> = Vec::with_capacity(tile_ids.len());
    for &tid in tile_ids {
        if !todo.contains(&tid) && !ctx.cache.contains_key(&(tid, false)) {
            todo.push(tid);
        }
    }
    if todo.len() < 2 {
        return Ok(());
    }
    if ctx.decodes.saturating_add(todo.len() as u32) > MAX_ITEM_DECODES {
        return Err(Error::invalid(format!(
            "avif: derivation graph needs more than {MAX_ITEM_DECODES} item decodes"
        )));
    }
    let workers = ExecutionContext::with_threads(ctx.threads).effective_workers(todo.len());
    let per_tile = (ctx.threads / workers).max(1);
    let seed = DecodeCtx {
        stack: ctx.stack.clone(),
        cache: std::collections::HashMap::new(),
        decodes: 0,
        tone_mapped: ctx.tone_mapped,
        reference_white_nits: ctx.reference_white_nits,
        max_pixels: ctx.max_pixels,
        layer: None,
        threads: per_tile,
        uses: ctx.uses.clone(),
    };
    // (tile index, tile id, output, decodes spent)
    type TileOut = (usize, u32, Result<ItemImage>, u32);
    let outs: Vec<TileOut> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|w| {
                let todo = &todo;
                let seed = &seed;
                scope.spawn(move || {
                    let mut out: Vec<TileOut> = Vec::new();
                    for (i, &tid) in todo.iter().enumerate().skip(w).step_by(workers) {
                        let mut child = DecodeCtx {
                            stack: seed.stack.clone(),
                            cache: std::collections::HashMap::new(),
                            uses: seed.uses.clone(),
                            ..*seed
                        };
                        let r = decode_item_output(hdr, tid, depth, &mut child, false);
                        out.push((i, tid, r, child.decodes));
                    }
                    out
                })
            })
            .collect();
        let mut all = Vec::with_capacity(todo.len());
        for h in handles {
            match h.join() {
                Ok(v) => all.extend(v),
                Err(_) => all.push((
                    usize::MAX,
                    0,
                    Err(Error::invalid("avif: a grid tile decode worker panicked")),
                    0,
                )),
            }
        }
        all
    });
    let mut outs = outs;
    outs.sort_by_key(|o| o.0);
    let mut spent = 0u32;
    for (_, tid, r, n) in outs {
        spent = spent.saturating_add(n);
        let image = r?;
        ctx.cache.insert((tid, false), image);
    }
    ctx.decodes = ctx.decodes.saturating_add(spent);
    if ctx.decodes > MAX_ITEM_DECODES {
        return Err(Error::invalid(format!(
            "avif: derivation graph needs more than {MAX_ITEM_DECODES} item decodes"
        )));
    }
    Ok(())
}

const COLR: BoxType = b(b"colr");
const PREM: BoxType = b(b"prem");
const PIXI: BoxType = b(b"pixi");
const ALTR: BoxType = b(b"altr");

/// The `tmap` item that is `primary_id`'s alternative: the primary
/// itself when it is a `tmap`, else a `tmap` whose base input (first
/// `dimg` target, HEIF Amd 1 §6.6.2.4.1) is the primary — preferring
/// one that shares an `altr` entity group with it (MIAF Amd 1
/// §7.3.11.5, av1-avif §4.2.2). `None` when the file carries no such
/// item.
pub(crate) fn tone_map_of(hdr: &AvifHeader<'_>, primary_id: u32) -> Option<u32> {
    let meta = &hdr.meta;
    if meta.item_by_id(primary_id)?.item_type == ITEM_TYPE_TMAP {
        return Some(primary_id);
    }
    let candidates: Vec<u32> = meta
        .items
        .iter()
        .filter(|i| i.item_type == ITEM_TYPE_TMAP)
        .filter(|i| meta.iref_targets(&DIMG, i.id).first() == Some(&primary_id))
        .map(|i| i.id)
        .collect();
    if candidates.is_empty() {
        return None;
    }
    let groups = meta.groups().unwrap_or_default();
    candidates
        .iter()
        .copied()
        .find(|&t| {
            groups.iter().any(|g| {
                g.grouping_type == ALTR
                    && g.entity_ids.contains(&t)
                    && g.entity_ids.contains(&primary_id)
            })
        })
        .or(candidates.first().copied())
}

/// The `(base, gain map)` inputs of a `tmap` item: exactly two `dimg`
/// targets, base first (HEIF Amd 1 §6.6.2.4.1 `reference_count` shall
/// be 2).
fn tone_map_inputs(hdr: &AvifHeader<'_>, tmap_id: u32) -> Result<(u32, u32)> {
    let inputs = hdr.meta.iref_targets(&DIMG, tmap_id);
    match inputs.as_slice() {
        [base, gain] => Ok((*base, *gain)),
        other => Err(Error::invalid(format!(
            "avif: tmap item {tmap_id} has {} dimg inputs, expected exactly 2 (base, gain map) \
             — HEIF Amd 1 §6.6.2.4.1",
            other.len()
        ))),
    }
}

/// The `colr` of an item as the container's type, when it has one.
fn container_colr(hdr: &AvifHeader<'_>, item_id: u32) -> Option<hprops::Colr> {
    match hdr.meta.property_for(item_id, &COLR) {
        Some(Property::Colr(c)) => Some(hprops::Colr::from(c)),
        _ => None,
    }
}

/// Decode a `tmap` derived item with its gain map applied (HEIF Amd 1
/// §6.6.2.4.1 "Reconstruction is done by applying the gain map to the
/// base image according to the algorithm described in ISO 21496-1";
/// the item's `colr` describes "the reconstructed image if the gain
/// map input item is fully applied"): the base's output image (alpha
/// included when the caller renders alpha) and the gain map's output
/// image go through the container's normative reconstruction — the
/// `ToneMapImage` body (version 0 + ISO 21496-1 C.2 metadata), the
/// base's and the gain map's `colr`, the `tmap` item's `colr` as the
/// alternate colorimetry, its `pixi` depth (else the base's), the
/// configured HDR reference white for a PQ alternate.
fn decode_tone_map_item(
    hdr: &AvifHeader<'_>,
    tmap_id: u32,
    depth: u32,
    ctx: &mut DecodeCtx,
    with_alpha: bool,
) -> Result<ItemImage> {
    let (base_id, gain_id) = tone_map_inputs(hdr, tmap_id)?;
    if hdr.meta.location_by_id(tmap_id).is_none() {
        return Err(Error::invalid("avif: tmap item missing in iloc"));
    }
    let body = hdr.item_data(tmap_id).map_err(core_err)?;
    let metadata = GainMapMetadata::parse_tmap_body(&body).map_err(heif_err)?;
    let base = decode_item_output(hdr, base_id, depth + 1, ctx, with_alpha)?;
    let gain = decode_item_output(hdr, gain_id, depth + 1, ctx, false)?;
    let base_colr = container_colr(hdr, base_id);
    let gain_colr = container_colr(hdr, gain_id);
    let alternate_colr = container_colr(hdr, tmap_id);
    let bit_depth = match hdr.meta.property_for(tmap_id, &PIXI) {
        Some(Property::Pixi(p)) if p.max_bit_depth() > 0 => p.max_bit_depth(),
        _ => base.format.bit_depth,
    };
    let reference_white = if ctx.reference_white_nits > 0.0 {
        ctx.reference_white_nits
    } else {
        DEFAULT_HDR_REFERENCE_WHITE_NITS
    };
    reconstruct_tone_map(
        &base,
        base_colr.as_ref(),
        &gain,
        gain_colr.as_ref(),
        alternate_colr.as_ref(),
        &metadata,
        bit_depth,
        reference_white,
    )
    .map_err(heif_err)
}

/// True when `item_id`'s colour samples are signalled pre-multiplied
/// by its alpha auxiliary — a `prem` item reference in either
/// direction (HEIF 2017 §6.10.1.1 alpha → master; HEIF 2025 §6.9.1
/// master → auxiliary) — or an alpha information property on its
/// alpha auxiliary that says so ([`crate::alpha::alpha_information`]).
fn is_premultiplied(hdr: &AvifHeader<'_>, item_id: u32) -> bool {
    hdr.meta
        .irefs
        .iter()
        .any(|e| e.reference_type == PREM && (e.from_id == item_id || e.to_ids.contains(&item_id)))
        || find_alpha_item_id(&hdr.meta, item_id)
            .and_then(|alpha| crate::alpha::alpha_information(&hdr.meta, alpha))
            .is_some_and(|info| info.is_premultiplied())
}

/// Decode an `iovl` derived item: parse the descriptor, decode every
/// input's output image (alpha included), and composite onto the
/// canvas (HEIF §6.6.2.2 + §6.9.1) — the fill converted with the
/// output's colour information (MIAF §7.3.6.4 default when absent).
fn decode_overlay_item(
    hdr: &AvifHeader<'_>,
    iovl_id: u32,
    depth: u32,
    ctx: &mut DecodeCtx,
) -> Result<ItemImage> {
    if hdr.meta.location_by_id(iovl_id).is_none() {
        return Err(Error::invalid("avif: iovl item missing in iloc"));
    }
    let bytes = hdr.item_data(iovl_id).map_err(core_err)?;
    let sources = hdr.meta.iref_targets(&DIMG, iovl_id);
    if sources.is_empty() {
        return Err(Error::invalid("avif: iovl item has no dimg iref"));
    }
    let desc = ImageOverlay::parse(&bytes, sources.len()).map_err(core_err)?;
    let area = u64::from(desc.output_width) * u64::from(desc.output_height);
    if desc.output_width == 0 || desc.output_height == 0 {
        return Err(Error::invalid("avif: iovl canvas dimensions zero"));
    }
    if area > crate::overlay::MAX_OVERLAY_CANVAS_PIXELS {
        return Err(Error::invalid(format!(
            "avif: iovl canvas {}x{} exceeds {} pixels",
            desc.output_width,
            desc.output_height,
            crate::overlay::MAX_OVERLAY_CANVAS_PIXELS
        )));
    }
    if area > ctx.max_pixels {
        return Err(Error::ResourceExhausted(format!(
            "avif: iovl canvas {}x{} exceeds the {} pixels allowed",
            desc.output_width, desc.output_height, ctx.max_pixels
        )));
    }
    let mut inputs: Vec<(HeifFrame, bool)> = Vec::with_capacity(sources.len());
    for (i, &src) in sources.iter().enumerate() {
        let image = decode_item_output(hdr, src, depth + 1, ctx, true)?;
        if let Some((first, _)) = inputs.first()
            && (first.format.chroma, first.format.bit_depth)
                != (image.format.chroma, image.format.bit_depth)
        {
            return Err(Error::unsupported(format!(
                "avif overlay: input {i} layout ({}-bit {:?}) differs from input 0 \
                     ({}-bit {:?}) — mixed layouts are not composited",
                image.format.bit_depth,
                image.format.chroma,
                first.format.bit_depth,
                first.format.chroma
            )));
        }
        inputs.push((image, is_premultiplied(hdr, src)));
    }
    let colr = match hdr.meta.property_for(iovl_id, &COLR) {
        Some(Property::Colr(c)) => Some(c.clone()),
        _ => match hdr.meta.property_for(sources[0], &COLR) {
            Some(Property::Colr(c)) => Some(c.clone()),
            _ => None,
        },
    };
    let colr = effective_cicp(colr.as_ref()).to_colr();
    let overlay_inputs: Vec<compose::OverlayInput<'_>> = inputs
        .iter()
        .map(|(frame, premultiplied)| compose::OverlayInput::new(frame, *premultiplied))
        .collect();
    crate::overlay::composite_overlay_frames(&desc, &overlay_inputs, &colr).map_err(core_err)
}

/// Reduce a decoded alpha auxiliary to the single-plane gray frame the
/// attachment consumes: only the luma plane of a colour-coded alpha is
/// relevant (HEIF §6.9.1), and an alpha plane whose extents differ from
/// the master's is resized to them (§6.9.1 — the rescaling is
/// unspecified; this crate's reading is nearest-neighbour, kept here
/// so the result is independent of the container's resampler).
fn alpha_as_gray(alpha: &ItemImage, master_w: u32, master_h: u32) -> Result<ItemImage> {
    let depth = alpha.format.bit_depth;
    let bps = alpha.format.bytes_per_sample();
    let (aw, ah) = (alpha.width, alpha.height);
    let luma = &alpha.planes[0];
    let mut data = Vec::with_capacity(master_w as usize * master_h as usize * bps);
    if (aw, ah) == (master_w, master_h) {
        for r in 0..ah as usize {
            let s = r * luma.stride;
            data.extend_from_slice(&luma.data[s..s + aw as usize * bps]);
        }
    } else {
        for r in 0..master_h {
            let sr = (u64::from(r) * u64::from(ah) / u64::from(master_h)) as usize;
            let row = sr * luma.stride;
            for c in 0..master_w {
                let sc = (u64::from(c) * u64::from(aw) / u64::from(master_w)) as usize;
                data.extend_from_slice(&luma.data[row + sc * bps..row + (sc + 1) * bps]);
            }
        }
    }
    let format = HeifPixelFormat::new(Chroma::Mono, depth, false).map_err(heif_err)?;
    let out = HeifFrame {
        width: master_w,
        height: master_h,
        format,
        planes: vec![Plane {
            stride: master_w as usize * bps,
            data,
        }],
    };
    out.validate().map_err(heif_err)?;
    Ok(out)
}

impl Decoder for AvifDecoder {
    fn codec_id(&self) -> &CodecId {
        &self.codec_id
    }

    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        // Every AVIF packet is a complete file. We dispatch to the
        // sequence (`avis`) path when the brand classification flags
        // it; otherwise fall through to the still-image path. The
        // still-image path is also used when the file claims `avis`
        // but lacks a `moov` (rare malformed-encoder output) — that
        // way we don't lose access to a valid `meta`-only image just
        // because the brand label was wrong.
        //
        // Classification reads only the `ftyp` box: a pure
        // image-sequence file legally carries just `ftyp` + `moov` +
        // `mdat` with no `meta` (the MetaBox belongs to image *items*),
        // so the still-image header walk must not gate the sequence
        // route.
        let (ftyp_payload, _) = crate::box_parser::find_box(&packet.data, &b(b"ftyp"))
            .map_err(core_err)?
            .ok_or_else(|| Error::invalid("avif: missing ftyp"))?;
        let (major_brand, _minor, compatible_brands) =
            crate::parser::parse_ftyp(ftyp_payload).map_err(core_err)?;
        let brands = classify_brands(&major_brand, &compatible_brands).map_err(core_err)?;
        if brands.is_sequence || brands.has_msf1 {
            // Probe for moov; fall back to still-image path when the
            // sequence claim is bogus.
            if crate::box_parser::find_box(&packet.data, &b(b"moov"))
                .ok()
                .flatten()
                .is_some()
            {
                self.decode_avis_file(&packet.data).map(|_| ())
            } else {
                self.decode_file(&packet.data).map(|_| ())
            }
        } else {
            self.decode_file(&packet.data).map(|_| ())
        }
    }

    /// Returns the next queued frame — preceded, when its description
    /// differs from the frame returned before it, by one
    /// [`Frame::StreamParams`] event carrying the new description
    /// (the `oxideav-core` 0.1.43 contract). When the event is
    /// returned the generation has already moved and
    /// [`output_params`](Decoder::output_params) already answers the
    /// new shape; the frame itself follows on the next call. The first
    /// shape is never announced in-band (that is what
    /// `output_params()` answers up front), and the same rule holds
    /// across [`reset`](Decoder::reset).
    fn receive_frame(&mut self) -> Result<Frame> {
        let shape = self
            .pending
            .front()
            .map(|(_, s)| *s)
            .ok_or(Error::NeedMore)?;
        if self.shown.is_some_and(|prev| prev != shape) {
            // A mid-stream change: bump, switch the description and
            // announce it; the frame stays queued for the next call
            // (which then sees `shown == shape` and returns it).
            self.generation = self.generation.wrapping_add(1);
            self.shown = Some(shape);
            return Ok(Frame::StreamParams(Box::new(
                shape.to_params(&self.codec_id),
            )));
        }
        // Resolving the description at the very first frame is not a
        // change.
        self.shown = Some(shape);
        let (frame, _) = self.pending.pop_front().expect("front checked");
        Ok(frame)
    }

    fn flush(&mut self) -> Result<()> {
        Ok(())
    }

    /// Drops the queued frames. The description of the frame last
    /// returned (and the generation) stay: the first frame returned
    /// after the reset bumps the generation only when its shape
    /// differs from that one.
    fn reset(&mut self) -> Result<()> {
        self.pending.clear();
        self.info = None;
        Ok(())
    }

    /// The worker budget for the AV1 decode of every item / sample
    /// (see [`DecodeOptions::threads`]); an explicit `threads` option
    /// wins over it. Byte-identical output at any budget.
    fn set_execution_context(&mut self, ctx: &ExecutionContext) {
        self.exec_threads = ctx.threads.max(1);
    }

    /// The label of the frame most recently returned (before the
    /// first one: of the next frame) — forwarded from
    /// [`output_params`](Decoder::output_params).
    fn output_pixel_format(&self) -> Option<PixelFormat> {
        self.output_params().and_then(|p| p.pixel_format)
    }

    /// The frame most recently returned by `receive_frame` (before the
    /// first one: the next frame to be returned): its width / height
    /// (after every transformative property — the emitted planes'
    /// extents), framework pixel-format label, colour signal (the
    /// item's or the sample entry's effective `colr`, MIAF §7.3.6.4)
    /// and, for an `avis` track with uniform sample durations, its
    /// frame rate. `None` before anything was decoded.
    fn output_params(&self) -> Option<CodecParameters> {
        self.current_shape().map(|s| s.to_params(&self.codec_id))
    }

    /// Bumped (wrapping) when `receive_frame` returns the first frame
    /// whose description differs from the one before it — see
    /// [`AvifDecoder`]'s stream-parameter notes.
    fn output_params_generation(&self) -> u64 {
        self.generation
    }
}

/// The registry decoder's option schema (see
/// [`AvifDecoder::with_params`]), parsed strictly through
/// [`oxideav_core::parse_options`].
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AvifDecoderOptions {
    /// `gain_map=apply` (`tone_mapped`): the `tmap` alternative of the
    /// primary with its gain map applied; default `false` = the base.
    pub tone_mapped: bool,
    /// `reference_white` in cd/m² (default 203).
    pub reference_white: f64,
    /// `threads`: the AV1 worker budget; `0` (default) follows the
    /// execution context.
    pub threads: u32,
    /// `max_width` (`0` = unlimited; default 16384).
    pub max_width: u32,
    /// `max_height` (`0` = unlimited; default 16384).
    pub max_height: u32,
    /// `max_pixels` (`0` = unlimited; default `1 << 28`).
    pub max_pixels: u32,
    /// `max_bytes` (`0` = unlimited; default `1 << 30`).
    pub max_bytes: u32,
    /// `strict` conformance (default `false`).
    pub strict: bool,
    /// `layer`: the spatial layer to render (`-1` = the file's `lsel`).
    pub layer: i32,
}

impl Default for AvifDecoderOptions {
    fn default() -> Self {
        let d = DecodeOptions::default();
        Self {
            tone_mapped: d.tone_mapped,
            reference_white: d.reference_white_nits,
            threads: 0,
            max_width: d.max_width.unwrap_or(0),
            max_height: d.max_height.unwrap_or(0),
            max_pixels: d
                .max_pixels
                .map(|p| p.min(u64::from(u32::MAX)) as u32)
                .unwrap_or(0),
            max_bytes: d
                .max_bytes
                .map(|p| p.min(u64::from(u32::MAX)) as u32)
                .unwrap_or(0),
            strict: d.strict,
            layer: -1,
        }
    }
}

impl AvifDecoderOptions {
    /// The defaults (the [`DecodeOptions`] defaults, serial, the
    /// file's `lsel`).
    pub fn new() -> Self {
        Self::default()
    }

    /// Fold these options into a [`DecodeOptions`] (every field set).
    pub fn apply_to(&self, mut o: DecodeOptions) -> DecodeOptions {
        let nz32 = |v: u32| (v > 0).then_some(v);
        o.tone_mapped = self.tone_mapped;
        o.reference_white_nits = self.reference_white;
        o.threads = (self.threads > 0).then_some(self.threads as usize);
        o.max_width = nz32(self.max_width);
        o.max_height = nz32(self.max_height);
        o.max_pixels = nz32(self.max_pixels).map(u64::from);
        o.max_bytes = nz32(self.max_bytes).map(u64::from);
        o.strict = self.strict;
        o.layer = u16::try_from(self.layer).ok();
        o
    }
}

impl oxideav_core::CodecOptionsStruct for AvifDecoderOptions {
    const SCHEMA: &'static [oxideav_core::OptionField] = &[
        oxideav_core::OptionField {
            name: "gain_map",
            kind: oxideav_core::OptionKind::Enum(&["base", "apply"]),
            default: oxideav_core::OptionValue::String(String::new()),
            help: "base (default): the primary as readers without tone-map support show it; apply: the tmap alternative with its gain map applied",
        },
        oxideav_core::OptionField {
            name: "reference_white",
            kind: oxideav_core::OptionKind::F32,
            default: oxideav_core::OptionValue::F32(203.0),
            help: "HDR reference white in cd/m2 for a PQ-coded tone-mapped reconstruction (default 203)",
        },
        oxideav_core::OptionField {
            name: "threads",
            kind: oxideav_core::OptionKind::U32,
            default: oxideav_core::OptionValue::U32(0),
            help: "AV1 decode worker budget (tile / band / wave / stripe parallel, byte-identical); 0 = the execution context's budget (serial unless granted)",
        },
        oxideav_core::OptionField {
            name: "max_width",
            kind: oxideav_core::OptionKind::U32,
            default: oxideav_core::OptionValue::U32(16_384),
            help: "Refuse a picture wider than this (0 = unlimited)",
        },
        oxideav_core::OptionField {
            name: "max_height",
            kind: oxideav_core::OptionKind::U32,
            default: oxideav_core::OptionValue::U32(16_384),
            help: "Refuse a picture taller than this (0 = unlimited)",
        },
        oxideav_core::OptionField {
            name: "max_pixels",
            kind: oxideav_core::OptionKind::U32,
            default: oxideav_core::OptionValue::U32(1 << 28),
            help: "Refuse a picture or derived canvas with more pixels than this (0 = unlimited)",
        },
        oxideav_core::OptionField {
            name: "max_bytes",
            kind: oxideav_core::OptionKind::U32,
            default: oxideav_core::OptionValue::U32(1 << 30),
            help: "Refuse an input longer than this many bytes (0 = unlimited)",
        },
        oxideav_core::OptionField {
            name: "strict",
            kind: oxideav_core::OptionKind::Bool,
            default: oxideav_core::OptionValue::Bool(false),
            help: "Strict conformance: an AVIF brand is required and a claimed mif1 must carry its mandatory boxes",
        },
        oxideav_core::OptionField {
            name: "layer",
            kind: oxideav_core::OptionKind::I32,
            default: oxideav_core::OptionValue::I32(-1),
            help: "Spatial layer of a layered primary to render (-1 = the file's lsel)",
        },
    ];

    fn apply(&mut self, key: &str, value: &oxideav_core::OptionValue) -> Result<()> {
        match key {
            "gain_map" => self.tone_mapped = value.as_str()? == "apply",
            "reference_white" => self.reference_white = f64::from(value.as_f32()?),
            "threads" => self.threads = value.as_u32()?,
            "max_width" => self.max_width = value.as_u32()?,
            "max_height" => self.max_height = value.as_u32()?,
            "max_pixels" => self.max_pixels = value.as_u32()?,
            "max_bytes" => self.max_bytes = value.as_u32()?,
            "strict" => self.strict = value.as_bool()?,
            "layer" => {
                let l = value.as_i32()?;
                if l < -1 || l > i32::from(u16::MAX) {
                    return Err(Error::invalid(format!(
                        "avif: layer {l} is outside -1..=65535"
                    )));
                }
                self.layer = l;
            }
            other => return Err(Error::invalid(format!("unknown option '{other}'"))),
        }
        Ok(())
    }
}

pub fn make_decoder(params: &CodecParameters) -> Result<Box<dyn Decoder>> {
    Ok(Box::new(AvifDecoder::with_params(params)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &[u8] = include_bytes!("../tests/fixtures/monochrome.avif");

    /// `validate_av1_config` rejects `seq_profile > 2` (AV1 §A.4 reserves
    /// profiles 3..=7).
    #[test]
    fn validate_av1_config_rejects_high_profile() {
        let mut cfg = parse_av1c(&[0x81, 0x00, 0x0c, 0x00]).unwrap();
        cfg.seq_profile = 3;
        let err = validate_av1_config(&cfg).unwrap_err();
        match err {
            Error::InvalidData(s) => assert!(s.contains("seq_profile"), "got: {s}"),
            other => panic!("expected InvalidData, got {other:?}"),
        }
    }

    /// `validate_av1_config` rejects reserved `seq_level_idx_0` values
    /// (24..=30 are reserved per AV1 §A.3).
    #[test]
    fn validate_av1_config_rejects_reserved_level() {
        let mut cfg = parse_av1c(&[0x81, 0x00, 0x0c, 0x00]).unwrap();
        cfg.seq_level_idx_0 = 27;
        let err = validate_av1_config(&cfg).unwrap_err();
        match err {
            Error::InvalidData(s) => assert!(s.contains("seq_level_idx_0"), "got: {s}"),
            other => panic!("expected InvalidData, got {other:?}"),
        }
    }

    /// `validate_av1_config` rejects a monochrome record that doesn't
    /// also set chroma_subsampling_x=chroma_subsampling_y=1 — AV1 §5.5.2
    /// requires both bits for 4:0:0.
    #[test]
    fn validate_av1_config_rejects_monochrome_without_subsampling() {
        let mut cfg = parse_av1c(&[0x81, 0x00, 0x0c, 0x00]).unwrap();
        cfg.monochrome = true;
        cfg.chroma_subsampling_x = false;
        cfg.chroma_subsampling_y = true;
        let err = validate_av1_config(&cfg).unwrap_err();
        match err {
            Error::InvalidData(s) => assert!(s.contains("monochrome"), "got: {s}"),
            other => panic!("expected InvalidData, got {other:?}"),
        }
    }

    /// `validate_av1_config` rejects 4:2:2 declared on `seq_profile=0` —
    /// AV1 §5.5.2 only allows 4:2:2 chroma in profile 2.
    #[test]
    fn validate_av1_config_rejects_422_outside_profile_2() {
        let mut cfg = parse_av1c(&[0x81, 0x00, 0x0c, 0x00]).unwrap();
        cfg.seq_profile = 0;
        cfg.chroma_subsampling_x = true;
        cfg.chroma_subsampling_y = false;
        let err = validate_av1_config(&cfg).unwrap_err();
        match err {
            Error::InvalidData(s) => assert!(s.contains("4:2:2"), "got: {s}"),
            other => panic!("expected InvalidData, got {other:?}"),
        }
    }

    /// `validate_av1_config` rejects 4:4:4 on `seq_profile=0` — AV1
    /// §5.5.2 confines 4:4:4 to profiles 1 and 2.
    #[test]
    fn validate_av1_config_rejects_444_in_profile_0() {
        let mut cfg = parse_av1c(&[0x81, 0x00, 0x0c, 0x00]).unwrap();
        cfg.seq_profile = 0;
        cfg.chroma_subsampling_x = false;
        cfg.chroma_subsampling_y = false;
        let err = validate_av1_config(&cfg).unwrap_err();
        match err {
            Error::InvalidData(s) => assert!(s.contains("4:4:4"), "got: {s}"),
            other => panic!("expected InvalidData, got {other:?}"),
        }
    }

    /// `validate_av1_config` accepts the canonical 4:2:0 / profile-0 /
    /// level 1 layout used by every still-image AVIF fixture in this
    /// crate's `tests/fixtures/`.
    #[test]
    fn validate_av1_config_accepts_canonical_420_profile0() {
        // 0x81 = marker=1 version=1; 0x00 = seq_profile=0 level=0;
        // 0x0c = chroma_subsampling_x=chroma_subsampling_y=1 (4:2:0).
        let cfg = parse_av1c(&[0x81, 0x00, 0x0c, 0x00]).unwrap();
        validate_av1_config(&cfg).expect("canonical 4:2:0 / profile 0 must validate");
    }

    #[test]
    fn decoder_decodes_monochrome_fixture_end_to_end() {
        // The AV1 hand-off is the conformance-grade `oxideav_av1`
        // spec-driver decoder, so this real-world 1280×720 monochrome
        // still must decode to pixels — a decode error here is a
        // regression in the container hand-off or the AV1 crate.
        let mut d = AvifDecoder::new(CodecId::new(crate::CODEC_ID_STR));
        let pkt = Packet::new(0, TimeBase::new(1, 1), FIXTURE.to_vec());
        d.send_packet(&pkt).expect("send_packet");
        let frame = d.receive_frame().expect("receive_frame");
        let vf = match frame {
            Frame::Video(v) => v,
            other => panic!("expected VideoFrame, got {other:?}"),
        };
        // Monochrome primary, no alpha auxiliary → exactly one plane
        // at the fixture's 1280×720 extent.
        assert_eq!(vf.image_plane_count(), 1);
        let y = &vf.planes[0];
        assert_eq!(y.stride, 1280);
        assert_eq!(y.data.len() / y.stride, 720);
    }

    // ---- In-band `Frame::StreamParams` from the inner AV1 decoder ----

    use std::sync::atomic::{AtomicUsize, Ordering};

    /// While non-zero, [`av1_decoder`] wraps every AV1 decoder in an
    /// [`EventInjector`]. Global (not thread-local) so grid tiles
    /// decoded on worker threads are covered too; concurrently running
    /// tests see the injection as well, which is harmless by design —
    /// the events must not change any decode.
    static INJECT: AtomicUsize = AtomicUsize::new(0);
    /// Events the injectors returned (proves the paths were exercised).
    pub(super) static INJECTED: AtomicUsize = AtomicUsize::new(0);

    pub(super) fn maybe_inject(inner: Box<dyn Decoder>) -> Box<dyn Decoder> {
        if INJECT.load(Ordering::SeqCst) > 0 {
            Box::new(EventInjector { inner, held: None })
        } else {
            inner
        }
    }

    /// Run `f` with event injection on.
    pub(crate) fn inject_stream_params<T>(f: impl FnOnce() -> T) -> T {
        struct Guard;
        impl Drop for Guard {
            fn drop(&mut self) {
                INJECT.fetch_sub(1, Ordering::SeqCst);
            }
        }
        INJECT.fetch_add(1, Ordering::SeqCst);
        let _g = Guard;
        f()
    }

    /// A decoder wrapper that returns a `Frame::StreamParams` event
    /// before every video frame of the inner decoder (the first one
    /// included — harsher than the contract, which never announces the
    /// first shape) and passes everything else through.
    struct EventInjector {
        inner: Box<dyn Decoder>,
        held: Option<Frame>,
    }

    impl Decoder for EventInjector {
        fn codec_id(&self) -> &CodecId {
            self.inner.codec_id()
        }
        fn send_packet(&mut self, packet: &Packet) -> Result<()> {
            self.inner.send_packet(packet)
        }
        fn receive_frame(&mut self) -> Result<Frame> {
            if let Some(f) = self.held.take() {
                return Ok(f);
            }
            let f = self.inner.receive_frame()?;
            if matches!(f, Frame::Video(_)) {
                self.held = Some(f);
                INJECTED.fetch_add(1, Ordering::SeqCst);
                let p = self
                    .inner
                    .output_params()
                    .unwrap_or_else(|| CodecParameters::video(CodecId::new("av1")));
                return Ok(Frame::StreamParams(Box::new(p)));
            }
            Ok(f)
        }
        fn flush(&mut self) -> Result<()> {
            self.inner.flush()
        }
        fn reset(&mut self) -> Result<()> {
            self.held = None;
            self.inner.reset()
        }
        fn set_execution_context(&mut self, ctx: &ExecutionContext) {
            self.inner.set_execution_context(ctx);
        }
    }

    /// A scripted decoder: hands out `script` in order, then `NeedMore`.
    struct Scripted(VecDeque<Result<Frame>>, CodecId);

    impl Decoder for Scripted {
        fn codec_id(&self) -> &CodecId {
            &self.1
        }
        fn send_packet(&mut self, _: &Packet) -> Result<()> {
            Ok(())
        }
        fn receive_frame(&mut self) -> Result<Frame> {
            self.0.pop_front().unwrap_or(Err(Error::NeedMore))
        }
        fn flush(&mut self) -> Result<()> {
            Ok(())
        }
    }

    fn event(w: u32) -> Result<Frame> {
        let mut p = CodecParameters::video(CodecId::new("av1"));
        p.width = Some(w);
        Ok(Frame::StreamParams(Box::new(p)))
    }

    fn picture(v: u8) -> Result<Frame> {
        Ok(Frame::Video(VideoFrame {
            pts: Some(i64::from(v)),
            planes: vec![VideoPlane {
                stride: 1,
                data: vec![v],
            }],
        }))
    }

    #[test]
    fn drain_skips_stream_params_events_anywhere() {
        let script = [
            event(1),
            picture(1),
            event(2),
            event(3),
            picture(2),
            event(4),
        ];
        let mut d = Scripted(script.into_iter().collect(), CodecId::new("av1"));
        let frames = drain_shown_frames(&mut d).unwrap();
        let got: Vec<u8> = frames.iter().map(|f| f.planes[0].data[0]).collect();
        assert_eq!(got, [1, 2]);
        // Only events: no picture, no error from the drain itself.
        let mut d = Scripted([event(1)].into_iter().collect(), CodecId::new("av1"));
        assert!(drain_shown_frames(&mut d).unwrap().is_empty());
    }

    #[test]
    fn sequence_pull_skips_events_and_keeps_end_of_stream() {
        use crate::api_codec::next_media_frame;
        let script = [event(1), picture(7), event(2), event(3)];
        let mut d = Scripted(script.into_iter().collect(), CodecId::new("av1"));
        let f = next_media_frame(&mut d).unwrap().expect("a picture");
        assert_eq!(f.pts(), Some(7));
        assert!(next_media_frame(&mut d).unwrap().is_none(), "NeedMore");
        // After flush: events then end of stream — the drain stops
        // with the error, never yields the event.
        let script = [event(1), Err(Error::Eof)];
        let mut d = Scripted(script.into_iter().collect(), CodecId::new("av1"));
        assert!(matches!(next_media_frame(&mut d), Err(Error::Eof)));
    }

    #[test]
    fn drain_still_refuses_other_frame_kinds() {
        let audio = Frame::Audio(oxideav_core::AudioFrame {
            samples: 0,
            pts: None,
            data: Vec::new(),
        });
        let mut d = Scripted(
            [event(1), Ok(audio)].into_iter().collect(),
            CodecId::new("av1"),
        );
        assert!(matches!(
            drain_shown_frames(&mut d),
            Err(Error::Unsupported(_))
        ));
    }

    /// Every fixture (stills, grids, alpha, gain maps, `avis` with an
    /// alpha track) decodes identically when the inner AV1 decoder
    /// returns an event before every picture: the item drain, the
    /// sequence drain (per packet and after `flush`) and the alpha
    /// sequence drain all skip it.
    #[test]
    fn every_fixture_decodes_identically_with_injected_events() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let mut checked = 0;
        let mut names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("avif"))
            .collect();
        names.sort();
        for path in names {
            let bytes = std::fs::read(&path).unwrap();
            for tone_mapped in [false, true] {
                let opts = DecodeOptions::default().with_tone_mapped(tone_mapped);
                let plain = crate::decode_all_with(&bytes, &opts);
                let before = INJECTED.load(Ordering::SeqCst);
                let injected = inject_stream_params(|| crate::decode_all_with(&bytes, &opts));
                assert!(
                    INJECTED.load(Ordering::SeqCst) > before,
                    "{path:?}: injector never fired"
                );
                match (plain, injected) {
                    (Ok(a), Ok(b)) => assert!(a == b, "{path:?}: decode differs"),
                    (a, b) => panic!("{path:?}: {:?} vs {:?}", a.err(), b.err()),
                }
            }
            checked += 1;
        }
        assert!(checked >= 12, "{checked} fixtures");
    }

    /// The registry decoder over the same injection: frames and
    /// descriptions as without it.
    #[test]
    fn registry_decoder_survives_injected_events() {
        let bytes = include_bytes!("../tests/fixtures/alpha_video.avif");
        let run = || {
            let mut d = AvifDecoder::new(CodecId::new(crate::CODEC_ID_STR));
            d.send_packet(&Packet::new(0, TimeBase::new(1, 1), bytes.to_vec()))
                .unwrap();
            let mut out = Vec::new();
            while let Ok(f) = d.receive_frame() {
                match f {
                    Frame::Video(v) => out.push((
                        v.pts,
                        v.planes
                            .into_iter()
                            .map(|p| (p.stride, p.data))
                            .collect::<Vec<_>>(),
                        d.output_params(),
                    )),
                    other => panic!("unexpected {other:?}"),
                }
            }
            out
        };
        let plain = run();
        let injected = inject_stream_params(run);
        assert!(!plain.is_empty());
        assert_eq!(plain.len(), injected.len());
        for (a, b) in plain.iter().zip(&injected) {
            assert_eq!(a.0, b.0);
            assert!(a.1 == b.1, "planes differ");
            assert_eq!(format!("{:?}", a.2), format!("{:?}", b.2));
        }
    }
}
