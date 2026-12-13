//! The workspace **image-crate API** (`IMAGE_CRATE_API.md`): the small
//! root vocabulary every `oxideav-<format>` picture crate shares —
//! `probe` / `info` / `decode*` / `encode*`, the pixel type
//! [`AvifImage`], the raw `RgbImage` / `RgbaImage` records and the
//! option records.
//!
//! AVIF is a container whose pixels come from the AV1 codec crate,
//! which is framework-only by rule. So the split is:
//!
//! * **standalone** (no `registry` feature, no `oxideav-core`):
//!   [`probe`], [`info`], the container model ([`crate::parse`] /
//!   [`crate::parse_header`] / [`fn@crate::inspect`]), composition over
//!   caller-supplied planes ([`crate::grid`], [`crate::alpha`],
//!   [`crate::transform`]), and every type on this page — including
//!   [`AvifImage::to_rgb8`] / [`AvifImage::to_rgba8`], which convert
//!   planes a caller decoded with its own AV1 decoder;
//! * **`registry`** (default on): [`crate::decode`], [`crate::decode_with`],
//!   [`crate::decode_rgb8`], [`crate::decode_rgba8`], [`crate::decode_all`],
//!   [`crate::decode_from`], [`crate::encode`], [`crate::encode_rgb8`],
//!   [`crate::encode_rgba8`], [`crate::encode_to`] — the AV1 decode and
//!   encode behind them is `oxideav-av1`.
//!
//! # Pixel layouts
//!
//! [`AvifImage::format`] is the storage layout ([`PixelFormat`] =
//! [`AvifPixelFormat`], variant names mirroring
//! `oxideav_core::PixelFormat`): planar Y′CbCr at 4:2:0 / 4:2:2 /
//! 4:4:4, monochrome, each with or without a full-resolution alpha
//! plane, at 8 bits (one byte per sample) or 10 / 12 bits (one
//! little-endian 16-bit word per sample, value in the low bits), plus
//! the packed monochrome + alpha layouts `Ya8` / `Ya16Le`. An
//! **identity-matrix** item (`color.matrix == 0`, the way AVIF stores
//! RGB) decodes to the 4:4:4 layout with the planes holding **G, B, R**
//! (H.273 §8.3: Y = G, Cb = B, Cr = R); [`AvifImage::from_rgb8`] /
//! [`AvifImage::from_rgba8`] build exactly that, so RGB goes in and out
//! without arithmetic.
//!
//! # RGB conversion
//!
//! [`AvifImage::to_rgb8`] / [`AvifImage::to_rgba8`] are exact per
//! sample: the H.273 matrix of [`AvifImage::color`] (identity copies,
//! BT.601 / BT.709 / BT.2020 non-constant-luminance and the other
//! `Kr` / `Kb` matrices invert the §8.3 equations, limited or full
//! range as signalled, round-to-nearest, clipped), sub-sampled chroma
//! replicated to its co-sited luma samples (no interpolation), and
//! 10 / 12-bit samples brought to 8 bits as `round(v × 255 / (2^d − 1))`.
//! Alpha rides through the same depth scaling; an image without alpha
//! yields opaque `255`.

use std::time::Duration;

use crate::error::{AvifError as Error, Result};
use crate::image::{AvifFrame, AvifPixelFormat, AvifPlane};
use crate::meta::Colr;
use oxideav_heif::props as hprops;

/// The pixel-layout enum under the contract's name (variant names
/// mirror `oxideav_core::PixelFormat`).
pub type PixelFormat = AvifPixelFormat;

/// One plane of an [`AvifImage`] (`stride` bytes per row, `data`
/// row-major).
pub type Plane = AvifPlane;

// ---------------------------------------------------------------------
// Colour + metadata
// ---------------------------------------------------------------------

/// Nominal sample range of a picture (H.273 `VideoFullRangeFlag`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ColorRange {
    /// Not signalled. AVIF never produces this on decode (MIAF
    /// §7.3.6.4 supplies a default); it reads as full range wherever a
    /// flag must be written.
    #[default]
    Unspecified,
    /// Limited (video / studio) range: `VideoFullRangeFlag == 0`.
    Limited,
    /// Full (PC) range: `VideoFullRangeFlag == 1`.
    Full,
}

impl ColorRange {
    /// `VideoFullRangeFlag` as a bool (`Unspecified` → full, the MIAF
    /// default).
    pub fn is_full(self) -> bool {
        self != ColorRange::Limited
    }

    /// From an H.273 `VideoFullRangeFlag`.
    pub fn from_flag(full_range: bool) -> Self {
        if full_range {
            ColorRange::Full
        } else {
            ColorRange::Limited
        }
    }
}

/// The H.273 colour description of a picture: nominal range plus the
/// `ColourPrimaries` / `TransferCharacteristics` /
/// `MatrixCoefficients` code points (one byte each on the wire).
///
/// Filled from the item's `colr` `nclx` on decode; when a file carries
/// none (or only an ICC `colr`) the MIAF §7.3.6.4 default applies —
/// BT.709 primaries (1), sRGB transfer (13), BT.601 matrix (6), full
/// range — which is also [`Default`] here.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColorInfo {
    /// Nominal sample range.
    pub range: ColorRange,
    /// H.273 §8.1 `ColourPrimaries` (1 = BT.709, 9 = BT.2020, 12 =
    /// Display P3, 2 = unspecified).
    pub primaries: u8,
    /// H.273 §8.2 `TransferCharacteristics` (13 = sRGB, 16 = PQ, 18 =
    /// HLG, 2 = unspecified).
    pub transfer: u8,
    /// H.273 §8.3 `MatrixCoefficients` (0 = identity / RGB, 1 = BT.709,
    /// 6 = BT.601, 9 = BT.2020 NCL, 2 = unspecified).
    pub matrix: u8,
}

impl ColorInfo {
    /// Every field as a positional argument, in declaration order.
    pub const fn new(range: ColorRange, primaries: u8, transfer: u8, matrix: u8) -> Self {
        Self {
            range,
            primaries,
            transfer,
            matrix,
        }
    }

    /// The MIAF §7.3.6.4 default for an item without CICP: BT.709
    /// primaries, sRGB transfer, BT.601 matrix, full range.
    pub const fn miaf_default() -> Self {
        Self::new(ColorRange::Full, 1, 13, 6)
    }

    /// The description the RGB constructors use: BT.709 primaries,
    /// sRGB transfer, the identity matrix (planes are G, B, R), full
    /// range.
    pub const fn identity_full_range() -> Self {
        Self::new(ColorRange::Full, 1, 13, 0)
    }

    /// The effective colour of an item from its `colr` (MIAF
    /// §7.3.6.4): the `nclx` code points as signalled, else
    /// [`Self::miaf_default`]. Code points past 255 read as unspecified
    /// (2).
    pub fn from_colr(colr: Option<&Colr>) -> Self {
        match colr {
            Some(Colr::Nclx {
                colour_primaries,
                transfer_characteristics,
                matrix_coefficients,
                full_range,
            }) => {
                let code = |v: u16| u8::try_from(v).unwrap_or(2);
                Self::new(
                    ColorRange::from_flag(*full_range),
                    code(*colour_primaries),
                    code(*transfer_characteristics),
                    code(*matrix_coefficients),
                )
            }
            _ => Self::miaf_default(),
        }
    }

    /// The `colr` `nclx` property carrying this description.
    pub fn to_colr(&self) -> Colr {
        Colr::Nclx {
            colour_primaries: u16::from(self.primaries),
            transfer_characteristics: u16::from(self.transfer),
            matrix_coefficients: u16::from(self.matrix),
            full_range: self.range.is_full(),
        }
    }

    /// `true` for `MatrixCoefficients == 0`: the planes are G, B, R.
    pub fn is_identity_matrix(&self) -> bool {
        self.matrix == 0
    }

    /// Setter: replace `range`.
    pub fn with_range(mut self, range: ColorRange) -> Self {
        self.range = range;
        self
    }
    /// Setter: replace `primaries`.
    pub fn with_primaries(mut self, primaries: u8) -> Self {
        self.primaries = primaries;
        self
    }
    /// Setter: replace `transfer`.
    pub fn with_transfer(mut self, transfer: u8) -> Self {
        self.transfer = transfer;
        self
    }
    /// Setter: replace `matrix`.
    pub fn with_matrix(mut self, matrix: u8) -> Self {
        self.matrix = matrix;
        self
    }

    fn to_heif_colr(self) -> hprops::Colr {
        hprops::Colr::from(&self.to_colr())
    }
}

impl Default for ColorInfo {
    fn default() -> Self {
        Self::miaf_default()
    }
}

/// Embedded metadata of a picture, each as the raw bytes a consumer
/// hands to its own parser.
///
/// * `icc` — the ICC profile of an ICC `colr` (`rICC` / `prof`).
/// * `exif` — the Exif payload from the TIFF header on (the HEIF
///   A.2.1 `exif_tiff_header_offset` word and any bytes before the
///   TIFF header are stripped on decode and re-written on encode).
/// * `xmp` — the XMP packet (`application/rdf+xml` `mime` item).
/// * `gamma` — AVIF carries no gamma value; always `None` on decode,
///   ignored on encode.
#[non_exhaustive]
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Metadata {
    pub icc: Option<Vec<u8>>,
    pub exif: Option<Vec<u8>>,
    pub xmp: Option<Vec<u8>>,
    pub gamma: Option<f32>,
}

impl Metadata {
    /// Every field as a positional argument, in declaration order.
    pub fn new(
        icc: Option<Vec<u8>>,
        exif: Option<Vec<u8>>,
        xmp: Option<Vec<u8>>,
        gamma: Option<f32>,
    ) -> Self {
        Self {
            icc,
            exif,
            xmp,
            gamma,
        }
    }
    /// Setter: replace `icc`.
    pub fn with_icc(mut self, icc: Option<Vec<u8>>) -> Self {
        self.icc = icc;
        self
    }
    /// Setter: replace `exif`.
    pub fn with_exif(mut self, exif: Option<Vec<u8>>) -> Self {
        self.exif = exif;
        self
    }
    /// Setter: replace `xmp`.
    pub fn with_xmp(mut self, xmp: Option<Vec<u8>>) -> Self {
        self.xmp = xmp;
        self
    }
    /// Setter: replace `gamma`.
    pub fn with_gamma(mut self, gamma: Option<f32>) -> Self {
        self.gamma = gamma;
        self
    }

    /// `true` when nothing is embedded.
    pub fn is_empty(&self) -> bool {
        self.icc.is_none() && self.exif.is_none() && self.xmp.is_none() && self.gamma.is_none()
    }
}

/// The Exif payload from the TIFF header on, out of a HEIF `Exif`
/// item body (A.2.1: a 4-byte big-endian `exif_tiff_header_offset`
/// then the Exif data; the TIFF header sits `offset` bytes into the
/// data). `None` when the body is too short for its own offset.
#[cfg_attr(not(feature = "registry"), allow(dead_code))]
pub(crate) fn exif_tiff_bytes(body: &[u8]) -> Option<Vec<u8>> {
    if body.len() < 4 {
        return None;
    }
    let offset = u32::from_be_bytes([body[0], body[1], body[2], body[3]]) as usize;
    let start = 4usize.checked_add(offset)?;
    if start > body.len() {
        return None;
    }
    Some(body[start..].to_vec())
}

/// The HEIF `Exif` item body for a TIFF-header-first Exif payload: a
/// zero `exif_tiff_header_offset` word then the bytes.
#[cfg_attr(not(feature = "registry"), allow(dead_code))]
pub(crate) fn exif_item_body(tiff: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + tiff.len());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(tiff);
    out
}

// ---------------------------------------------------------------------
// Raw RGB records
// ---------------------------------------------------------------------

/// A tightly packed 8-bit RGB picture: `3 × width` bytes per row,
/// row-major, no padding.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RgbImage {
    pub width: u32,
    pub height: u32,
    /// `width × height × 3` bytes, R G B per pixel.
    pub data: Vec<u8>,
}

impl RgbImage {
    /// Every field as a positional argument, in declaration order.
    pub fn new(width: u32, height: u32, data: Vec<u8>) -> Self {
        Self {
            width,
            height,
            data,
        }
    }
    /// The packed bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.data
    }
    /// The packed bytes, owned.
    pub fn into_raw(self) -> Vec<u8> {
        self.data
    }
}

/// A tightly packed 8-bit RGBA picture: `4 × width` bytes per row,
/// row-major, straight (non-premultiplied) alpha.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RgbaImage {
    pub width: u32,
    pub height: u32,
    /// `width × height × 4` bytes, R G B A per pixel.
    pub data: Vec<u8>,
}

impl RgbaImage {
    /// Every field as a positional argument, in declaration order.
    pub fn new(width: u32, height: u32, data: Vec<u8>) -> Self {
        Self {
            width,
            height,
            data,
        }
    }
    /// The packed bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.data
    }
    /// The packed bytes, owned.
    pub fn into_raw(self) -> Vec<u8> {
        self.data
    }
}

// ---------------------------------------------------------------------
// The pixel type
// ---------------------------------------------------------------------

/// A decoded (or to-be-encoded) AVIF picture in its native planar
/// layout — the contract's `XxxImage`.
///
/// `planes` holds `format.plane_count()` planes in Y, Cb, Cr, A order
/// (one packed plane for `Ya8` / `Ya16Le`), each at its own extent
/// (chroma planes at the sub-sampled size, ceiling division). Rows are
/// `stride` bytes apart; a tightly packed plane has
/// `stride == plane_width × bytes_per_sample`.
///
/// Build one with [`AvifImage::new`] (any layout), [`AvifImage::from_rgb8`]
/// / [`AvifImage::from_rgba8`] (identity-matrix 4:4:4, exact), or
/// through the `registry`-gated [`crate::decode`] family.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq)]
pub struct AvifImage {
    pub width: u32,
    pub height: u32,
    /// Storage layout.
    pub format: PixelFormat,
    /// `format.plane_count()` planes, Y Cb Cr A (or the packed YA plane).
    pub planes: Vec<Plane>,
    /// Range + H.273 primaries / transfer / matrix.
    pub color: ColorInfo,
    /// ICC / Exif / XMP, when the file carried them.
    pub metadata: Metadata,
    /// Coded sample depth — 8, 10 or 12. Equals `format.bit_depth()`
    /// for every layout but `Ya16Le`, whose 16-bit words hold 10- or
    /// 12-bit values.
    pub bit_depth: u8,
}

impl AvifImage {
    /// A picture from its planes; colour defaults to the MIAF default
    /// ([`ColorInfo::miaf_default`]), metadata to none, `bit_depth` to
    /// the layout's (set [`Self::with_bit_depth`] for `Ya16Le`, whose
    /// words hold 10- or 12-bit values). The plane geometry is
    /// validated — `format.plane_count()` planes, each at least its
    /// extent at the layout's bytes per sample under its stride —
    /// so an inconsistent picture cannot exist ([`Error::InvalidData`]).
    pub fn new(width: u32, height: u32, format: PixelFormat, planes: Vec<Plane>) -> Result<Self> {
        let img = Self {
            width,
            height,
            format,
            planes,
            color: ColorInfo::default(),
            metadata: Metadata::default(),
            bit_depth: format.bit_depth(),
        };
        img.validate_geometry()?;
        Ok(img)
    }

    /// Plane count and per-plane coverage of `width × height` at
    /// `format` (chroma extents by ceiling division; the packed YA
    /// layouts carry two samples per pixel in one plane).
    pub(crate) fn validate_geometry(&self) -> Result<()> {
        if self.width == 0 || self.height == 0 {
            return Err(Error::invalid(
                "avif: picture dimensions must be at least 1x1",
            ));
        }
        let expect = self.format.plane_count();
        if self.planes.len() != expect {
            return Err(Error::invalid(format!(
                "avif: {:?} needs {expect} planes, picture carries {}",
                self.format,
                self.planes.len()
            )));
        }
        let bps = self.format.bytes_per_sample();
        let (sx, sy) = self.format.chroma_subsampling();
        let (w, h) = (self.width as usize, self.height as usize);
        for (i, plane) in self.planes.iter().enumerate() {
            let (cols, rows) = if self.format.is_packed_ya() {
                (w * 2, h)
            } else if i == 1 || i == 2 {
                (w.div_ceil(1 << sx), h.div_ceil(1 << sy))
            } else {
                (w, h)
            };
            let row_bytes = cols * bps;
            let need = plane
                .stride
                .checked_mul(rows - 1)
                .and_then(|v| v.checked_add(row_bytes));
            let short = match need {
                Some(n) => plane.data.len() < n,
                None => true,
            };
            if plane.stride < row_bytes || short {
                return Err(Error::invalid(format!(
                    "avif: plane {i} ({} bytes, stride {}) does not cover {rows} rows of \
                     {row_bytes} bytes",
                    plane.data.len(),
                    plane.stride
                )));
            }
        }
        Ok(())
    }

    /// Packed 8-bit RGB (`3 × width × height` bytes) as an
    /// identity-matrix 4:4:4 picture: planes G, B, R, full range,
    /// BT.709 primaries / sRGB transfer. Exact in both directions.
    /// [`Error::InvalidData`] when `data.len() != 3 × width × height`
    /// or either extent is 0.
    pub fn from_rgb8(width: u32, height: u32, data: Vec<u8>) -> Result<Self> {
        let n = width as usize * height as usize;
        if width == 0 || height == 0 || data.len() != n * 3 {
            return Err(Error::invalid(format!(
                "avif: from_rgb8 {width}x{height} needs {} RGB bytes, got {}",
                n * 3,
                data.len()
            )));
        }
        let mut g = Vec::with_capacity(n);
        let mut b = Vec::with_capacity(n);
        let mut r = Vec::with_capacity(n);
        for px in data.as_chunks::<3>().0.iter() {
            r.push(px[0]);
            g.push(px[1]);
            b.push(px[2]);
        }
        let w = width as usize;
        let planes = vec![Plane::new(w, g), Plane::new(w, b), Plane::new(w, r)];
        Ok(Self::new(width, height, PixelFormat::Yuv444P, planes)?
            .with_color(ColorInfo::identity_full_range()))
    }

    /// Packed 8-bit RGBA (`4 × width × height` bytes) as an
    /// identity-matrix 4:4:4 picture with a full-resolution alpha
    /// plane (planes G, B, R, A). Exact in both directions.
    /// [`Error::InvalidData`] when `data.len() != 4 × width × height`
    /// or either extent is 0.
    pub fn from_rgba8(width: u32, height: u32, data: Vec<u8>) -> Result<Self> {
        let n = width as usize * height as usize;
        if width == 0 || height == 0 || data.len() != n * 4 {
            return Err(Error::invalid(format!(
                "avif: from_rgba8 {width}x{height} needs {} RGBA bytes, got {}",
                n * 4,
                data.len()
            )));
        }
        let mut g = Vec::with_capacity(n);
        let mut b = Vec::with_capacity(n);
        let mut r = Vec::with_capacity(n);
        let mut a = Vec::with_capacity(n);
        for px in data.as_chunks::<4>().0.iter() {
            r.push(px[0]);
            g.push(px[1]);
            b.push(px[2]);
            a.push(px[3]);
        }
        let w = width as usize;
        let planes = vec![
            Plane::new(w, g),
            Plane::new(w, b),
            Plane::new(w, r),
            Plane::new(w, a),
        ];
        Ok(Self::new(width, height, PixelFormat::Yuva444P, planes)?
            .with_color(ColorInfo::identity_full_range()))
    }

    /// Setter: replace `color`.
    pub fn with_color(mut self, color: ColorInfo) -> Self {
        self.color = color;
        self
    }
    /// Setter: replace `metadata`.
    pub fn with_metadata(mut self, metadata: Metadata) -> Self {
        self.metadata = metadata;
        self
    }
    /// Setter: replace `bit_depth` (8, 10 or 12; meaningful for
    /// `Ya16Le`, whose storage width is not its coded depth).
    pub fn with_bit_depth(mut self, bit_depth: u8) -> Self {
        self.bit_depth = bit_depth;
        self
    }

    /// Luma width in pixels.
    pub fn width(&self) -> u32 {
        self.width
    }
    /// Luma height in pixels.
    pub fn height(&self) -> u32 {
        self.height
    }
    /// Storage layout.
    pub fn format(&self) -> PixelFormat {
        self.format
    }
    /// Coded sample depth (8 / 10 / 12).
    pub fn bit_depth(&self) -> u8 {
        self.bit_depth
    }
    /// `true` when the layout carries an alpha plane / channel.
    pub fn has_alpha(&self) -> bool {
        self.format.has_alpha()
    }

    /// The single plane's bytes for the one-plane layouts (`Gray8` /
    /// `Gray10Le` / `Gray12Le`, packed `Ya8` / `Ya16Le`); `None` for
    /// the planar Y′CbCr layouts — use [`Self::into_raw`].
    pub fn as_bytes(&self) -> Option<&[u8]> {
        if self.planes.len() == 1 {
            self.planes.first().map(|p| p.data.as_slice())
        } else {
            None
        }
    }

    /// Every plane's bytes concatenated in plane order, strides as
    /// reported in `planes`.
    pub fn into_raw(self) -> Vec<u8> {
        let total: usize = self.planes.iter().map(|p| p.data.len()).sum();
        let mut out = Vec::with_capacity(total);
        for p in self.planes {
            out.extend_from_slice(&p.data);
        }
        out
    }

    /// The picture as tightly packed 8-bit RGB (see the module docs for
    /// the exact conversion). Alpha, if any, is dropped.
    ///
    /// A `MatrixCoefficients` the converter has no kernel for — the
    /// reserved code points, unspecified (2), the constant-luminance
    /// BT.2020 (10), chromaticity-derived (12 / 13) and ICtCp (14)
    /// matrices, YCgCo (8) — is converted as the MIAF default BT.601 (6)
    /// at the signalled range; [`Self::try_to_rgb8`] reports it as
    /// [`Error::Unsupported`] instead for callers that must know.
    ///
    /// # Panics
    ///
    /// Never for a picture this crate decoded or [`Self::new`]
    /// validated; only when the public fields were later assigned
    /// planes that do not cover `width × height` at `format`
    /// ([`Self::try_to_rgb8`] reports that as an error).
    pub fn to_rgb8(&self) -> Vec<u8> {
        self.rgb_bytes_or_bt601(3, 1)
            .expect("AvifImage::to_rgb8: planes inconsistent with width/height/format")
    }

    /// The picture as tightly packed 8-bit RGBA, alpha opaque (`255`)
    /// when the layout has none. Matrix fallback as [`Self::to_rgb8`].
    ///
    /// # Panics
    ///
    /// As [`Self::to_rgb8`].
    pub fn to_rgba8(&self) -> Vec<u8> {
        self.rgb_bytes_or_bt601(4, 1)
            .expect("AvifImage::to_rgba8: planes inconsistent with width/height/format")
    }

    /// [`Self::to_rgb8`] on up to `threads` workers: the picture is
    /// converted in bands of rows, each band by one worker writing its
    /// own rows of the output. The bytes are those of [`Self::to_rgb8`]
    /// for every `threads` (`0` and `1` are serial).
    ///
    /// # Panics
    ///
    /// As [`Self::to_rgb8`].
    pub fn to_rgb8_threads(&self, threads: usize) -> Vec<u8> {
        self.rgb_bytes_or_bt601(3, threads)
            .expect("AvifImage::to_rgb8_threads: planes inconsistent with width/height/format")
    }

    /// [`Self::to_rgba8`] on up to `threads` workers (see
    /// [`Self::to_rgb8_threads`]).
    ///
    /// # Panics
    ///
    /// As [`Self::to_rgb8`].
    pub fn to_rgba8_threads(&self, threads: usize) -> Vec<u8> {
        self.rgb_bytes_or_bt601(4, threads)
            .expect("AvifImage::to_rgba8_threads: planes inconsistent with width/height/format")
    }

    /// Fallible, exact [`Self::to_rgb8`]: [`Error::Unsupported`] for a
    /// matrix without a kernel (no BT.601 fallback),
    /// [`Error::InvalidData`] for planes inconsistent with the layout.
    pub fn try_to_rgb8(&self) -> Result<Vec<u8>> {
        self.rgb_bytes(3, self.color, 1)
    }

    /// Fallible, exact [`Self::to_rgba8`] (see [`Self::try_to_rgb8`]).
    pub fn try_to_rgba8(&self) -> Result<Vec<u8>> {
        self.rgb_bytes(4, self.color, 1)
    }

    /// The exact conversion, else the BT.601 reading of a matrix the
    /// converter does not know.
    fn rgb_bytes_or_bt601(&self, channels: usize, threads: usize) -> Result<Vec<u8>> {
        match self.rgb_bytes(channels, self.color, threads) {
            Err(Error::Unsupported(_)) => {
                self.rgb_bytes(channels, self.color.with_matrix(6), threads)
            }
            other => other,
        }
    }

    /// The whole-picture conversion [`Self::rgb_bytes`] is checked
    /// against: the container crate's converter over one frame holding
    /// every plane.
    #[cfg(test)]
    fn rgb_bytes_whole(&self, channels: usize, color: ColorInfo) -> Result<Vec<u8>> {
        let frame = AvifFrame::new(None, self.planes.clone());
        let frame = crate::frame_bridge::to_heif(
            &frame,
            self.format,
            self.bit_depth,
            self.width,
            self.height,
        )?;
        let rgb = oxideav_heif::rgb::to_rgb(&frame, Some(&color.to_heif_colr()))?;
        let n = self.width as usize * self.height as usize;
        let depth = rgb.bit_depth;
        let max = (1u32 << depth) - 1;
        let to8 = |v: u16| -> u8 {
            if depth == 8 {
                v as u8
            } else {
                ((u32::from(v).min(max) * 255 + max / 2) / max) as u8
            }
        };
        let mut out = Vec::with_capacity(n * channels);
        for px in rgb.data.chunks_exact(rgb.channels).take(n) {
            out.extend_from_slice(&[to8(px[0]), to8(px[1]), to8(px[2])]);
            if channels == 4 {
                out.push(if rgb.channels >= 4 { to8(px[3]) } else { 255 });
            }
        }
        Ok(out)
    }

    /// `channels` = 3 (RGB) or 4 (RGBA), 8 bits per channel, converted
    /// with `color`.
    ///
    /// Identity-matrix 4:4:4 pictures at full range (the planes are
    /// G, B, R) are interleaved directly; everything else goes through
    /// the container crate's converter a band of rows at a time, so
    /// the working set is the output plus one band per worker — never
    /// a second (16-bit) copy of the whole picture. `threads` workers
    /// share the bands; the bytes do not depend on it.
    fn rgb_bytes(&self, channels: usize, color: ColorInfo, threads: usize) -> Result<Vec<u8>> {
        if !matches!(self.bit_depth, 8 | 10 | 12) {
            return Err(Error::invalid(format!(
                "avif: bit_depth {} is not 8, 10 or 12",
                self.bit_depth
            )));
        }
        if let Some(out) = self.identity_rgb_bytes(channels, color, threads)? {
            return Ok(out);
        }
        self.banded_rgb_bytes(channels, color, RGB_BAND_ROWS, threads)
    }

    /// The direct path of [`Self::rgb_bytes`]: `Some` for a planar
    /// 4:4:4 picture under the H.273 identity matrix at full range —
    /// `R = Cr`, `G = Y`, `B = Cb` sample for sample (§8.3), deeper
    /// samples brought to 8 bits as `round(v × 255 / (2^d − 1))`.
    fn identity_rgb_bytes(
        &self,
        channels: usize,
        color: ColorInfo,
        threads: usize,
    ) -> Result<Option<Vec<u8>>> {
        let format = self.format;
        let planar_444 = !format.is_packed_ya()
            && format.plane_count() >= 3
            && format.chroma_subsampling() == (0, 0);
        if !planar_444
            || color.matrix != 0
            || !color.range.is_full()
            || self.planes.len() != format.plane_count()
            || format.bit_depth() != self.bit_depth
        {
            return Ok(None);
        }
        let (w, h) = (self.width as usize, self.height as usize);
        if w == 0 || h == 0 {
            return Err(Error::invalid("avif: zero-sized frame"));
        }
        let bps = format.bytes_per_sample();
        let row_bytes = w * bps;
        for plane in &self.planes {
            if plane.stride < row_bytes || plane.data.len() < plane.stride * (h - 1) + row_bytes {
                return Err(Error::invalid(format!(
                    "avif: colour plane too short ({} bytes, stride {}, need {h} rows of {row_bytes})",
                    plane.data.len(),
                    plane.stride
                )));
            }
        }
        let alpha = format.has_alpha().then(|| &self.planes[3]);
        let (g, b, r) = (&self.planes[0], &self.planes[1], &self.planes[2]);
        let mut out = vec![255u8; w * h * channels];
        fn row(p: &Plane, y: usize, row_bytes: usize) -> &[u8] {
            let s = y * p.stride;
            &p.data[s..s + row_bytes]
        }
        let row_of = |p, y| row(p, y, row_bytes);
        let max = (1u32 << self.bit_depth) - 1;
        let half = max / 2;
        let to8 = |row: &[u8], x: usize| -> u8 {
            let v = u32::from(u16::from_le_bytes([row[2 * x], row[2 * x + 1]]));
            ((v.min(max) * 255 + half) / max) as u8
        };
        // One band of output rows starting at luma row `first`.
        let fill = |first: usize, band: &mut [u8]| -> Result<()> {
            for (i, dst) in band.chunks_exact_mut(w * channels).enumerate() {
                let y = first + i;
                let (rr, gr, br) = (row_of(r, y), row_of(g, y), row_of(b, y));
                let ar = alpha.map(|a| row_of(a, y));
                if bps == 1 {
                    match (channels, ar) {
                        (4, Some(ar)) => {
                            for (x, px) in dst.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                                *px = [rr[x], gr[x], br[x], ar[x]];
                            }
                        }
                        _ => {
                            for (x, px) in dst.chunks_exact_mut(channels).enumerate() {
                                px[0] = rr[x];
                                px[1] = gr[x];
                                px[2] = br[x];
                            }
                        }
                    }
                } else {
                    for (x, px) in dst.chunks_exact_mut(channels).enumerate() {
                        px[0] = to8(rr, x);
                        px[1] = to8(gr, x);
                        px[2] = to8(br, x);
                        if channels == 4
                            && let Some(ar) = ar
                        {
                            px[3] = to8(ar, x);
                        }
                    }
                }
            }
            Ok(())
        };
        for_each_band(&mut out, w * channels, RGB_BAND_ROWS, threads, &fill)?;
        Ok(Some(out))
    }

    /// The general path of [`Self::rgb_bytes`]: the container crate's
    /// conversion applied to bands of `band_rows` luma rows (an even
    /// count, so a band starts on a chroma row of every sub-sampled
    /// layout; chroma is replicated to its co-sited luma samples, so
    /// the bands convert exactly as the whole picture would).
    fn banded_rgb_bytes(
        &self,
        channels: usize,
        color: ColorInfo,
        band_rows: usize,
        threads: usize,
    ) -> Result<Vec<u8>> {
        let format = self.format;
        let (w, h) = (self.width as usize, self.height as usize);
        if w == 0 || h == 0 {
            return Err(Error::invalid("avif: zero-sized frame"));
        }
        if self.planes.len() != format.plane_count() {
            return Err(Error::invalid(format!(
                "avif: {format:?} frame carries {} planes, expected {}",
                self.planes.len(),
                format.plane_count()
            )));
        }
        let colr = color.to_heif_colr();
        let bps = format.bytes_per_sample();
        let (sx, sy) = format.chroma_subsampling();
        let colour_planes = if format.plane_count() == 1 || format.is_packed_ya() {
            1
        } else {
            3
        };
        let band_rows = band_rows.max(2) & !1;
        // One band of output rows starting at luma row `row`: its rows
        // of every plane, through the container's converter, narrowed
        // to 8 bits into the band's bytes.
        let convert = |row: usize, dst: &mut [u8]| -> Result<()> {
            let rows = dst.len() / (w * channels);
            let mut planes = Vec::with_capacity(self.planes.len());
            for (i, plane) in self.planes.iter().enumerate() {
                let chroma = (1..colour_planes).contains(&i);
                let (first, count, cols) = if chroma {
                    (row >> sy, rows.div_ceil(1 << sy), w.div_ceil(1 << sx))
                } else if format.is_packed_ya() {
                    (row, rows, w * 2)
                } else {
                    (row, rows, w)
                };
                let row_bytes = cols * bps;
                let mut data = Vec::with_capacity(row_bytes * count);
                for r in first..first + count {
                    let s = r * plane.stride;
                    let src = plane.data.get(s..s + row_bytes).ok_or_else(|| {
                        Error::invalid(format!(
                            "avif: plane {i} too short ({} bytes, stride {}) for row {r} of \
                             {row_bytes} bytes",
                            plane.data.len(),
                            plane.stride
                        ))
                    })?;
                    data.extend_from_slice(src);
                }
                planes.push(Plane::new(row_bytes, data));
            }
            let band = crate::frame_bridge::to_heif_owned(
                AvifFrame::new(None, planes),
                format,
                self.bit_depth,
                self.width,
                rows as u32,
            )?;
            let rgb = oxideav_heif::rgb::to_rgb(&band, Some(&colr))?;
            let n = w * rows;
            if rgb.channels < 3 || rgb.data.len() < n * rgb.channels {
                return Err(Error::invalid(
                    "avif: RGB conversion returned fewer samples than the picture holds",
                ));
            }
            let depth = rgb.bit_depth;
            let max = (1u32 << depth) - 1;
            let half = max / 2;
            let to8 = |v: u16| -> u8 {
                if depth == 8 {
                    v as u8
                } else {
                    ((u32::from(v).min(max) * 255 + half) / max) as u8
                }
            };
            let alpha = rgb.channels >= 4;
            for (px, out) in rgb
                .data
                .chunks_exact(rgb.channels)
                .zip(dst.chunks_exact_mut(channels))
            {
                out[0] = to8(px[0]);
                out[1] = to8(px[1]);
                out[2] = to8(px[2]);
                if channels == 4 {
                    out[3] = if alpha { to8(px[3]) } else { 255 };
                }
            }
            Ok(())
        };
        let mut out = vec![0u8; w * h * channels];
        for_each_band(&mut out, w * channels, band_rows, threads, &convert)?;
        Ok(out)
    }
}

/// Run `job(first_row, band)` over `out` cut into bands of `band_rows`
/// rows of `row_bytes` bytes (the last one shorter), on up to `threads`
/// scoped workers — each band is written by exactly one job, so the
/// result does not depend on `threads`. The first failing band in row
/// order is the error.
fn for_each_band<F>(
    out: &mut [u8],
    row_bytes: usize,
    band_rows: usize,
    threads: usize,
    job: &F,
) -> Result<()>
where
    F: Fn(usize, &mut [u8]) -> Result<()> + Sync,
{
    let band_bytes = (row_bytes * band_rows).max(1);
    let bands = out.len().div_ceil(band_bytes);
    let workers = threads.clamp(1, bands.max(1));
    if workers == 1 {
        for (i, band) in out.chunks_mut(band_bytes).enumerate() {
            job(i * band_rows, band)?;
        }
        return Ok(());
    }
    // Consecutive runs of bands per worker (each worker walks its own
    // stretch of the picture in memory order).
    let per_worker = bands.div_ceil(workers);
    let results: Vec<Result<()>> = std::thread::scope(|scope| {
        let handles: Vec<_> = out
            .chunks_mut(band_bytes * per_worker)
            .enumerate()
            .map(|(wi, stretch)| {
                scope.spawn(move || {
                    for (i, band) in stretch.chunks_mut(band_bytes).enumerate() {
                        job((wi * per_worker + i) * band_rows, band)?;
                    }
                    Ok(())
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join().unwrap_or_else(|_| {
                    Err(Error::invalid("avif: an RGB conversion worker panicked"))
                })
            })
            .collect()
    });
    results.into_iter().collect()
}

/// Luma rows per band of the RGB conversion: 64 rows of a 12 MP
/// picture are a few hundred kilobytes of intermediates.
const RGB_BAND_ROWS: usize = 64;

// ---------------------------------------------------------------------
// Frames, header info, options
// ---------------------------------------------------------------------

/// One picture of a multi-picture file ([`crate::decode_all`]): a
/// sample of an `avis` image sequence (with its display `delay`) or
/// one entity of an image-burst group (no delay).
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    pub image: AvifImage,
    /// How long the frame is shown before the next one (sequence
    /// samples); `None` for bursts and stills.
    pub delay: Option<Duration>,
}

impl Frame {
    /// Every field as a positional argument, in declaration order.
    pub fn new(image: AvifImage, delay: Option<Duration>) -> Self {
        Self { image, delay }
    }
}

/// What [`probe`] + a header parse say about a file, without decoding
/// pixels.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageInfo {
    /// Output extents of the primary item (`ispe` / derived canvas,
    /// after `clap` and `irot`); a sequence's sample size (the `av01`
    /// sample entry's, else `tkhd`'s) after the entry's `clap` and the
    /// track matrix's rotation — the extents a decode yields.
    pub width: u32,
    pub height: u32,
    /// The layout a decode yields: depth and chroma from `av1C`, alpha
    /// from the attached auxiliary.
    pub format: PixelFormat,
    /// Pictures a [`crate::decode_all`] yields: samples of a sequence,
    /// entities of the primary's burst group, else 1.
    pub frames: u32,
    pub has_alpha: bool,
    /// The primary's effective colour (MIAF default when unsignalled).
    pub color: ColorInfo,
    pub has_icc: bool,
    pub has_exif: bool,
    pub has_xmp: bool,
    /// Coded sample depth from `av1C` (8 / 10 / 12).
    pub bit_depth: u8,
    /// `true` for an `avis` image sequence with a sample table.
    pub is_sequence: bool,
}

impl ImageInfo {
    /// Every field as a positional argument, in declaration order.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        width: u32,
        height: u32,
        format: PixelFormat,
        frames: u32,
        has_alpha: bool,
        color: ColorInfo,
        has_icc: bool,
        has_exif: bool,
        has_xmp: bool,
        bit_depth: u8,
        is_sequence: bool,
    ) -> Self {
        Self {
            width,
            height,
            format,
            frames,
            has_alpha,
            color,
            has_icc,
            has_exif,
            has_xmp,
            bit_depth,
            is_sequence,
        }
    }
}

/// Bounds and switches for [`crate::decode_with`]. The limits are
/// checked against the header before any pixel allocation and reported
/// as [`Error::LimitExceeded`]; `None` means unlimited.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DecodeOptions {
    /// Refuse a picture wider than this (default `Some(16384)`, the
    /// largest AV1 coded extent this crate composes).
    pub max_width: Option<u32>,
    /// Refuse a picture taller than this (default `Some(16384)`).
    pub max_height: Option<u32>,
    /// Refuse a picture — or any derived canvas on the way to it —
    /// with more pixels than this (default `Some(1 << 28)`).
    pub max_pixels: Option<u64>,
    /// Refuse an input longer than this many bytes (default
    /// `Some(1 << 30)`, 1 GiB).
    pub max_bytes: Option<u64>,
    /// Strict conformance: the `ftyp` must declare an AVIF brand
    /// (`avif` / `avis` / `avio`; a HEIF-structural-only brand set is
    /// refused) and a file claiming `mif1` must carry every HEIF
    /// §10.2.1.1 mandatory box. Default `false`: the lenient reading
    /// this crate has always applied.
    pub strict: bool,
    /// Apply the gain map of a `tmap` alternative (HEIF Amd 1
    /// §6.6.2.4, ISO 21496-1): the reconstructed HDR rendition in the
    /// `tmap` item's own colour instead of the base image. Default
    /// `false` — the base, what readers without tone-map support show.
    pub tone_mapped: bool,
    /// HDR reference white (cd/m²) for a PQ-coded reconstruction;
    /// default 203.
    pub reference_white_nits: f64,
    /// Render this spatial layer of a layered primary item instead of
    /// the file's `lsel` choice (av1-avif §2.3.2.2); `None` honours the
    /// file.
    pub layer: Option<u16>,
    /// Worker budget for the AV1 decode of every coded item / sample
    /// (the `ExecutionContext` handed to `oxideav-av1`, which walks a
    /// multi-tile intra frame tile-parallel and runs its post-filters
    /// by row band — byte-identical to the serial decode at any
    /// budget). `None` or `Some(1)` = serial, the default.
    pub threads: Option<usize>,
}

impl Default for DecodeOptions {
    fn default() -> Self {
        Self {
            max_width: Some(16_384),
            max_height: Some(16_384),
            max_pixels: Some(1 << 28),
            max_bytes: Some(1 << 30),
            strict: false,
            tone_mapped: false,
            reference_white_nits: oxideav_heif::gainmap::DEFAULT_HDR_REFERENCE_WHITE_NITS,
            layer: None,
            threads: None,
        }
    }
}

impl DecodeOptions {
    /// The defaults (see the field docs).
    pub fn new() -> Self {
        Self::default()
    }
    /// Setter: replace `max_width` (`None` = unlimited).
    pub fn with_max_width(mut self, max_width: Option<u32>) -> Self {
        self.max_width = max_width;
        self
    }
    /// Setter: replace `max_height` (`None` = unlimited).
    pub fn with_max_height(mut self, max_height: Option<u32>) -> Self {
        self.max_height = max_height;
        self
    }
    /// Setter: replace `max_pixels` (`None` = unlimited).
    pub fn with_max_pixels(mut self, max_pixels: Option<u64>) -> Self {
        self.max_pixels = max_pixels;
        self
    }
    /// Setter: replace `max_bytes` (`None` = unlimited).
    pub fn with_max_bytes(mut self, max_bytes: Option<u64>) -> Self {
        self.max_bytes = max_bytes;
        self
    }
    /// Setter: replace `strict`.
    pub fn with_strict(mut self, strict: bool) -> Self {
        self.strict = strict;
        self
    }
    /// Setter: replace `tone_mapped`.
    pub fn with_tone_mapped(mut self, tone_mapped: bool) -> Self {
        self.tone_mapped = tone_mapped;
        self
    }
    /// Setter: replace `reference_white_nits`.
    pub fn with_reference_white_nits(mut self, reference_white_nits: f64) -> Self {
        self.reference_white_nits = reference_white_nits;
        self
    }
    /// Setter: replace `layer`.
    pub fn with_layer(mut self, layer: Option<u16>) -> Self {
        self.layer = layer;
        self
    }
    /// Setter: replace `threads` (`None` / `Some(1)` = serial).
    pub fn with_threads(mut self, threads: Option<usize>) -> Self {
        self.threads = threads;
        self
    }

    /// The worker budget as a count (`threads`, at least 1).
    pub fn worker_count(&self) -> usize {
        self.threads.unwrap_or(1).max(1)
    }

    /// Check an input length against `max_bytes`
    /// ([`Error::LimitExceeded`] when over).
    pub fn check_bytes(&self, len: usize) -> Result<()> {
        if let Some(max) = self.max_bytes
            && len as u64 > max
        {
            return Err(Error::limit(format!(
                "avif: input is {len} bytes, more than the {max} allowed"
            )));
        }
        Ok(())
    }

    /// Check a picture's extents against `max_width` / `max_height` /
    /// `max_pixels` ([`Error::LimitExceeded`] when over).
    pub fn check_dims(&self, width: u32, height: u32) -> Result<()> {
        if self.max_width.is_some_and(|m| width > m) || self.max_height.is_some_and(|m| height > m)
        {
            return Err(Error::limit(format!(
                "avif: picture is {width}x{height}, more than the {:?}x{:?} allowed",
                self.max_width, self.max_height
            )));
        }
        let pixels = u64::from(width) * u64::from(height);
        if let Some(max) = self.max_pixels
            && pixels > max
        {
            return Err(Error::limit(format!(
                "avif: picture holds {pixels} pixels, more than the {max} allowed"
            )));
        }
        Ok(())
    }
}

/// Chroma layout of an encode ([`crate::still::StillImage`] and the
/// RGB one-call paths). Mirrors the AV1 §6.4.2 subsampling pairings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StillChroma {
    /// Chroma at half extent on both axes (`subsampling_x =
    /// subsampling_y = 1`). Requires even luma extents.
    #[default]
    Yuv420,
    /// Chroma at half horizontal extent (`subsampling_x = 1`,
    /// `subsampling_y = 0`). Requires an even luma width. Codes as AV1
    /// Professional profile.
    Yuv422,
    /// Chroma at full extent.
    Yuv444,
    /// Luma only (4:0:0).
    Monochrome,
}

#[cfg_attr(not(feature = "registry"), allow(dead_code))]
impl StillChroma {
    /// `(subsampling_x, subsampling_y)` as shift amounts.
    pub(crate) fn subsampling(self) -> (u32, u32) {
        match self {
            StillChroma::Yuv420 => (1, 1),
            StillChroma::Yuv422 => (1, 0),
            StillChroma::Yuv444 => (0, 0),
            StillChroma::Monochrome => (0, 0), // no chroma planes
        }
    }

    pub(crate) fn has_chroma(self) -> bool {
        self != StillChroma::Monochrome
    }
}

/// Search effort of the AV1 still encoder behind every coded item
/// ([`EncodeOptions::speed`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum EncodeSpeed {
    /// The production point (default): the reduced search ladders —
    /// a 12 MP 8-bit still in seconds single-threaded, about a second
    /// on 8 threads.
    #[default]
    Fast,
    /// A fuller search (rect partitions, refined deblock, fuller CDEF
    /// / restoration sweeps): roughly 2.5 × the wall clock for a small
    /// rate gain.
    Balanced,
    /// The exhaustive search with every election: minutes per 12 MP
    /// picture.
    Thorough,
}

/// How a picture is split into coded items — the `grid` policy of
/// [`EncodeOptions`] (the registry's `grid` option). A `grid` derived
/// image (HEIF §6.6.2.3) codes the picture as independent AV1 tiles,
/// each with its own working set, so a large picture's memory and
/// wall clock follow the tile size and the worker budget instead of
/// the whole canvas; the single-item coding keeps cross-tile
/// prediction and the smallest file for pictures the AV1 encoder
/// holds comfortably.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GridTiling {
    /// Single item up to [`crate::still::AUTO_GRID_MAX_SINGLE_PIXELS`]
    /// luma samples (or the single-item coded bound), a grid of tiles
    /// at most [`crate::still::AUTO_GRID_TILE`] pixels per axis above
    /// it — the production default (see the README's budget table).
    #[default]
    Auto,
    /// One coded item whenever the coded extents fit the single-item
    /// bound ([`crate::still::STILL_MAX_CODED_DIM`] per axis); larger
    /// canvases take the fewest tiles that fit it.
    Single,
    /// A grid of tiles at most this many pixels per axis (at least
    /// [`crate::still::GRID_MIN_TILE_DIM`], at most
    /// [`crate::still::STILL_MAX_CODED_DIM`]) whenever the picture
    /// exceeds it on either axis; a picture that fits is one item.
    MaxTile(u32),
}

/// Tuning for the encoders ([`crate::encode`], [`crate::encode_rgb8`],
/// [`crate::encode_rgba8`], [`crate::still::encode_still`] …). The
/// default is a lossless colour encode (`base_q_idx = 0`), lossless
/// alpha, straight (non-premultiplied) alpha signalling, 4:2:0 for the
/// RGB one-call paths, every metadata block embedded.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncodeOptions {
    /// AV1 `base_q_idx` for the colour planes. `0` = lossless
    /// (default); higher = lossier / smaller (255 = coarsest). See
    /// [`Self::with_quality`] for the 0–100 scale.
    pub base_q_idx: u8,
    /// AV1 `base_q_idx` for the alpha auxiliary. Defaults to `0`
    /// (lossless) — alpha artefacts are far more visible than colour
    /// ones, and flat alpha planes are cheap.
    pub alpha_q_idx: u8,
    /// Emit the `prem` iref declaring the colour planes premultiplied
    /// by alpha (HEIF §6.10.1.1). Signalling only — the samples are
    /// stored as given.
    pub premultiplied_alpha: bool,
    /// Chroma layout of [`crate::encode_rgb8`] / [`crate::encode_rgba8`]
    /// (default 4:2:0, at every extent — an odd one has the rounded-up
    /// chroma planes). [`crate::encode`] keeps the image's own layout.
    pub chroma: StillChroma,
    /// Embed `metadata.exif` as an `Exif` item (default `true`).
    pub embed_exif: bool,
    /// Embed `metadata.xmp` as a `mime` item (default `true`).
    pub embed_xmp: bool,
    /// Embed `metadata.icc` as an ICC `colr` next to the `nclx` one
    /// (default `true`).
    pub embed_icc: bool,
    /// Search effort of the AV1 encode (default [`EncodeSpeed::Fast`]).
    pub speed: EncodeSpeed,
    /// Worker threads for the AV1 tile search of every coded item
    /// (default `1`). The tile layout is derived from the picture size
    /// alone, so the coded bytes never depend on this value. The
    /// tiles of a grid are coded on up to this many workers at once
    /// (each with a share of the budget) — the bytes never depend on
    /// that either.
    pub threads: usize,
    /// How the picture splits into coded items (default
    /// [`GridTiling::Auto`]). Honoured by [`crate::encode`] and the
    /// registry encoder ([`crate::still::encode_still_auto`]);
    /// [`crate::still::encode_still`] / [`crate::still::encode_still_grid`]
    /// are the explicit shapes and ignore it.
    pub grid: GridTiling,
    /// Mathematically lossless coding (default `false`): the colour
    /// planes **and** the alpha auxiliary are coded with the AV1
    /// lossless arm (`base_q_idx = 0`, no quantiser deltas) whatever
    /// `base_q_idx` / `alpha_q_idx` say, and the RGB one-call paths
    /// ([`crate::encode_rgb8`] / [`crate::encode_rgba8`]) keep the
    /// samples as RGB — the H.273 identity matrix
    /// (`matrix_coefficients = 0`) in 4:4:4 at full range, signalled in
    /// the `colr` `nclx` and the AV1 sequence header — instead of
    /// converting to Y′CbCr, so the decoded picture equals the source
    /// sample for sample. See [`Self::with_lossless`].
    pub lossless: bool,
    /// Image sequences only ([`crate::encode_all`] on timed frames):
    /// code every sample as a KEY frame (every sample a sync sample,
    /// `avio` brand) instead of KEY + P groups. Default `false` — the
    /// samples of a group predict from the previous one, which is far
    /// smaller on real motion and far slower to code (the inter search
    /// of the AV1 coder is exhaustive; see the README's sequence
    /// timings). KEY frames are searched at [`Self::speed`] and coded
    /// on [`Self::threads`] workers, one sample per worker.
    pub all_intra: bool,
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self {
            base_q_idx: 0,
            alpha_q_idx: 0,
            premultiplied_alpha: false,
            chroma: StillChroma::Yuv420,
            embed_exif: true,
            embed_xmp: true,
            embed_icc: true,
            speed: EncodeSpeed::Fast,
            threads: 1,
            grid: GridTiling::Auto,
            lossless: false,
            all_intra: false,
        }
    }
}

impl EncodeOptions {
    /// The historical three-field constructor (`base_q_idx`,
    /// `alpha_q_idx`, `premultiplied_alpha`); the other fields take
    /// their defaults.
    pub fn new(base_q_idx: u8, alpha_q_idx: u8, premultiplied_alpha: bool) -> Self {
        Self {
            base_q_idx,
            alpha_q_idx,
            premultiplied_alpha,
            ..Self::default()
        }
    }
    /// Setter: replace `base_q_idx`.
    pub fn with_base_q_idx(mut self, base_q_idx: u8) -> Self {
        self.base_q_idx = base_q_idx;
        self
    }
    /// Setter: replace `alpha_q_idx`.
    pub fn with_alpha_q_idx(mut self, alpha_q_idx: u8) -> Self {
        self.alpha_q_idx = alpha_q_idx;
        self
    }
    /// Setter: replace `premultiplied_alpha`.
    pub fn with_premultiplied_alpha(mut self, premultiplied_alpha: bool) -> Self {
        self.premultiplied_alpha = premultiplied_alpha;
        self
    }
    /// Setter: replace `chroma`.
    pub fn with_chroma(mut self, chroma: StillChroma) -> Self {
        self.chroma = chroma;
        self
    }
    /// Setter: replace `embed_exif`.
    pub fn with_embed_exif(mut self, embed_exif: bool) -> Self {
        self.embed_exif = embed_exif;
        self
    }
    /// Setter: replace `embed_xmp`.
    pub fn with_embed_xmp(mut self, embed_xmp: bool) -> Self {
        self.embed_xmp = embed_xmp;
        self
    }
    /// Setter: replace `embed_icc`.
    pub fn with_embed_icc(mut self, embed_icc: bool) -> Self {
        self.embed_icc = embed_icc;
        self
    }
    /// Setter: replace `speed`.
    pub fn with_speed(mut self, speed: EncodeSpeed) -> Self {
        self.speed = speed;
        self
    }
    /// Setter: replace `threads` (clamped to at least 1).
    pub fn with_threads(mut self, threads: usize) -> Self {
        self.threads = threads.max(1);
        self
    }
    /// Setter: replace `grid`.
    pub fn with_grid(mut self, grid: GridTiling) -> Self {
        self.grid = grid;
        self
    }

    /// Setter: replace `lossless`. `true` is the explicit request for
    /// an exact round trip — colour and alpha coded losslessly, RGB
    /// input kept as identity-matrix 4:4:4 RGB — and wins over
    /// `base_q_idx`, `alpha_q_idx`, [`Self::with_quality`] and `chroma`
    /// in whichever order they are set.
    pub fn with_lossless(mut self, lossless: bool) -> Self {
        self.lossless = lossless;
        self
    }

    /// Setter: replace `all_intra` (image sequences as KEY frames
    /// only).
    pub fn with_all_intra(mut self, all_intra: bool) -> Self {
        self.all_intra = all_intra;
        self
    }

    /// The `base_q_idx` the colour planes are coded with: `0` when
    /// [`Self::lossless`] is set, else the `base_q_idx` field.
    pub fn colour_q_idx(&self) -> u8 {
        if self.lossless { 0 } else { self.base_q_idx }
    }

    /// The `base_q_idx` the alpha auxiliary is coded with: `0` when
    /// [`Self::lossless`] is set, else the `alpha_q_idx` field.
    pub fn alpha_plane_q_idx(&self) -> u8 {
        if self.lossless { 0 } else { self.alpha_q_idx }
    }

    /// `true` when the colour planes are coded losslessly
    /// ([`Self::colour_q_idx`] is `0`) — the condition under which the
    /// RGB one-call paths code identity-matrix RGB instead of Y′CbCr.
    pub fn is_colour_lossless(&self) -> bool {
        self.colour_q_idx() == 0
    }

    /// Colour quality on a 0–100 scale (100 = lossless): sets
    /// `base_q_idx = ((100 − quality) × 255 + 50) / 100`, so 100 → 0,
    /// 90 → 26, 75 → 64, 50 → 128, 0 → 255. Values above 100 clamp to
    /// 100. Alpha stays at its own `alpha_q_idx` (lossless by
    /// default). At 100 the colour planes are coded losslessly, which
    /// on the RGB one-call paths means exact RGB (the identity
    /// matrix in 4:4:4 — see [`Self::lossless`]); every other quality
    /// codes the same bytes as before.
    pub fn with_quality(mut self, quality: u8) -> Self {
        let q = u32::from(quality.min(100));
        self.base_q_idx = (((100 - q) * 255 + 50) / 100) as u8;
        self
    }
}

// ---------------------------------------------------------------------
// probe / info (standalone)
// ---------------------------------------------------------------------

const BRAND_AVIF: [u8; 4] = *b"avif";
const BRAND_AVIS: [u8; 4] = *b"avis";
const BRAND_AVIO: [u8; 4] = *b"avio";

/// `true` when `bytes` start with an ISOBMFF `ftyp` box whose major or
/// compatible brands include an AVIF brand (`avif` / `avis` / `avio`,
/// av1-avif §6). No allocation, never panics, `false` on short input
/// or on a HEIF file that is not AVIF.
pub fn probe(bytes: &[u8]) -> bool {
    if bytes.len() < 16 || &bytes[4..8] != b"ftyp" {
        return false;
    }
    let size32 = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let (size, brands_start) = match size32 {
        0 => (bytes.len(), 16),
        1 => {
            if bytes.len() < 24 {
                return false;
            }
            let large = u64::from_be_bytes([
                bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14],
                bytes[15],
            ]);
            (usize::try_from(large).unwrap_or(usize::MAX), 24)
        }
        n => (n, 16),
    };
    let major_at = brands_start - 8;
    if size < brands_start {
        return false;
    }
    let end = size.min(bytes.len());
    let is_avif = |b: &[u8]| b == BRAND_AVIF || b == BRAND_AVIS || b == BRAND_AVIO;
    if is_avif(&bytes[major_at..major_at + 4]) {
        return true;
    }
    bytes[brands_start..end]
        .as_chunks::<4>()
        .0
        .iter()
        .any(|b| is_avif(b.as_slice()))
}

/// Header-only description of an AVIF file: extents, the layout a
/// decode yields, the picture count, alpha, colour and metadata
/// presence. Parses `ftyp` + `meta` (and the sample table of an
/// `avis` sequence), never a coded payload.
pub fn info(bytes: &[u8]) -> Result<ImageInfo> {
    let (ftyp_payload, _) = crate::box_parser::find_box(bytes, b"ftyp")?
        .ok_or_else(|| Error::invalid("avif: missing ftyp"))?;
    let (major, _minor, compat) = crate::parser::parse_ftyp(ftyp_payload)?;
    let brands = crate::parser::classify_brands(&major, &compat)?;
    if (brands.is_sequence || brands.has_msf1) && has_moov(bytes) {
        return sequence_info(bytes);
    }
    still_info(bytes)
}

pub(crate) fn has_moov(bytes: &[u8]) -> bool {
    crate::box_parser::find_box(bytes, b"moov")
        .ok()
        .flatten()
        .is_some()
}

/// The `nclx` and ICC `colr` properties of an item, wherever they sit
/// in its association list (an item may carry one of each — MIAF
/// §7.3.6.4).
pub(crate) fn item_colrs(
    meta: &crate::meta::Meta,
    item_id: u32,
) -> (Option<Colr>, Option<Vec<u8>>) {
    let mut nclx = None;
    let mut icc = None;
    for prop in meta.properties_for(item_id) {
        if let crate::meta::Property::Colr(c) = prop {
            match c {
                Colr::Nclx { .. } if nclx.is_none() => nclx = Some(c.clone()),
                Colr::Icc(bytes) if icc.is_none() => icc = Some(bytes.clone()),
                _ => {}
            }
        }
    }
    (nclx, icc)
}

/// The layout a decode of the primary yields, from the inspected
/// `av1C` flags plus alpha presence.
pub(crate) fn layout_of_info(
    bit_depth: u8,
    monochrome: bool,
    chroma: Option<(bool, bool)>,
    has_alpha: bool,
) -> Result<PixelFormat> {
    let (sx, sy) = match chroma {
        Some((x, y)) => (u8::from(x), u8::from(y)),
        None => (1, 1),
    };
    PixelFormat::from_layout(bit_depth, sx, sy, monochrome, has_alpha).ok_or_else(|| {
        Error::unsupported(format!(
            "avif: no pixel layout for {bit_depth}-bit subsampling ({sx}, {sy}) \
             monochrome={monochrome} alpha={has_alpha}"
        ))
    })
}

/// The entities of a `brst` image-burst group (HEIF §6.8.9) that
/// contains `item_id`, in group order; empty when there is none.
pub(crate) fn burst_members(meta: &crate::meta::Meta, item_id: u32) -> Vec<u32> {
    meta.groups()
        .unwrap_or_default()
        .into_iter()
        .find(|g| g.is_burst() && g.entity_ids.contains(&item_id))
        .map(|g| g.entity_ids)
        .unwrap_or_default()
}

fn still_info(bytes: &[u8]) -> Result<ImageInfo> {
    let hdr = crate::parser::parse_header(bytes)?;
    let primary_id = hdr
        .meta
        .primary_item_id
        .ok_or_else(|| Error::invalid("avif: missing pitm"))?;
    let info = crate::inspect::inspect(bytes)?;
    let bit_depth = info.bit_depth.unwrap_or(8);
    let format = layout_of_info(
        bit_depth,
        info.monochrome,
        info.chroma_subsampling,
        info.has_alpha,
    )?;
    let (nclx, icc) = item_colrs(&hdr.meta, primary_id);
    // A derived primary without its own `colr` inherits its first
    // input's (what `inspect` resolved).
    let colour = nclx.or_else(|| match &info.colour {
        Some(c @ Colr::Nclx { .. }) => Some(c.clone()),
        _ => None,
    });
    let has_icc = icc.is_some() || matches!(info.colour, Some(Colr::Icc(_)));
    let burst = burst_members(&hdr.meta, primary_id);
    let frames = if burst.is_empty() {
        1
    } else {
        u32::try_from(burst.len()).unwrap_or(u32::MAX)
    };
    // What a decode yields: the primary's `clap` (when it fits — a
    // degenerate aperture passes the frame through) then an odd
    // `irot` quarter turn swaps the axes (HEIF §6.5.10 order).
    let (mut width, mut height) = (info.width, info.height);
    for prop in hdr.meta.properties_for(primary_id) {
        match prop {
            crate::meta::Property::Clap(clap) => {
                if let Some((w, h)) = crate::transform::clap_extent(clap, width, height) {
                    width = w;
                    height = h;
                }
            }
            crate::meta::Property::Irot(irot) if irot.angle & 1 == 1 => {
                std::mem::swap(&mut width, &mut height);
            }
            _ => {}
        }
    }
    Ok(ImageInfo::new(
        width,
        height,
        format,
        frames,
        info.has_alpha,
        ColorInfo::from_colr(colour.as_ref()),
        has_icc,
        info.exif_item_id.is_some(),
        info.xmp_item_id.is_some(),
        bit_depth,
        false,
    ))
}

fn sequence_info(bytes: &[u8]) -> Result<ImageInfo> {
    let (meta, presentation) = crate::avis::parse_avis_presented(bytes)?;
    let av1c = meta.av1_codec_config.as_deref().ok_or_else(|| {
        Error::invalid("avis: track stsd → av01 → av1C is missing (av1-avif §2.2.1)")
    })?;
    let cfg = oxideav_heif::Av1Config::parse(av1c)?;
    let bit_depth = cfg.bit_depth();
    // An `av01` alpha auxiliary track (HEIF §7.5.3) is attached to
    // every sample.
    let has_alpha = presentation.alpha.is_some();
    let format = layout_of_info(
        bit_depth,
        cfg.monochrome,
        Some((cfg.chroma_subsampling_x, cfg.chroma_subsampling_y)),
        has_alpha,
    )?;
    // What a decode yields (MIAF §6.6 step 2): the coded sample size
    // (the `av01` entry's, else the `tkhd` one), cut to the entry's
    // clean aperture, axes swapped by an odd matrix quarter turn.
    let (mut width, mut height) = presentation
        .entry_dims
        .or(meta.display_dims)
        .unwrap_or((0, 0));
    if let Some(clap) = &presentation.clap
        && let Some((w, h)) = crate::transform::clap_extent(clap, width, height)
    {
        (width, height) = (w, h);
    }
    if let Some((_, turns)) = presentation
        .matrix
        .as_ref()
        .and_then(crate::transform::matrix_orientation)
        && turns & 1 == 1
    {
        std::mem::swap(&mut width, &mut height);
    }
    let (has_exif, has_xmp, has_icc) = match crate::parser::parse_header(bytes) {
        Ok(hdr) => {
            // The cover still of the sequence (av1-avif §6.3) may carry
            // the metadata items.
            let primary = hdr.meta.primary_item_id;
            match primary.and_then(|_| crate::inspect::inspect(bytes).ok()) {
                Some(i) => (
                    i.exif_item_id.is_some(),
                    i.xmp_item_id.is_some(),
                    matches!(i.colour, Some(Colr::Icc(_)))
                        || primary
                            .map(|p| item_colrs(&hdr.meta, p).1.is_some())
                            .unwrap_or(false),
                ),
                None => (false, false, false),
            }
        }
        Err(_) => (false, false, false),
    };
    Ok(ImageInfo::new(
        width,
        height,
        format,
        u32::try_from(meta.samples.len()).unwrap_or(u32::MAX),
        has_alpha,
        ColorInfo::from_colr(meta.colr.as_ref()),
        has_icc,
        has_exif,
        has_xmp,
        bit_depth,
        true,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lcg(n: usize, seed: u32) -> Vec<u8> {
        let mut s = seed;
        (0..n)
            .map(|_| {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (s >> 24) as u8
            })
            .collect()
    }

    /// Noise planes for `format` at `depth` bits (padded strides when
    /// `pad` is set, so the stride-aware row walks are exercised).
    fn noise_picture(
        w: u32,
        h: u32,
        format: PixelFormat,
        depth: u8,
        pad: usize,
        seed: u32,
    ) -> AvifImage {
        let (sx, sy) = format.chroma_subsampling();
        let ya = format.is_packed_ya();
        let colour = if format.plane_count() == 1 || ya {
            1
        } else {
            3
        };
        let bps = format.bytes_per_sample();
        let planes = (0..format.plane_count())
            .map(|p| {
                let chroma = (1..colour).contains(&p);
                let (pw, ph) = if chroma {
                    (
                        (w as usize).div_ceil(1 << sx),
                        (h as usize).div_ceil(1 << sy),
                    )
                } else {
                    (w as usize * if ya { 2 } else { 1 }, h as usize)
                };
                let stride = pw * bps + pad;
                let raw = lcg(pw * ph * 2, seed + p as u32 * 17);
                let mut data = vec![0u8; stride * ph];
                for y in 0..ph {
                    for x in 0..pw {
                        let v =
                            u16::from_le_bytes([raw[2 * (y * pw + x)], raw[2 * (y * pw + x) + 1]])
                                & ((1u16 << depth) - 1);
                        if bps == 1 {
                            data[y * stride + x] = v as u8;
                        } else {
                            data[y * stride + 2 * x..y * stride + 2 * x + 2]
                                .copy_from_slice(&v.to_le_bytes());
                        }
                    }
                }
                Plane::new(stride, data)
            })
            .collect();
        AvifImage::new(w, h, format, planes)
            .unwrap()
            .with_bit_depth(depth)
    }

    /// The direct identity path and the banded general path give the
    /// bytes of the whole-picture conversion — every layout, depth,
    /// range and kernel, heights that end mid-band and on an odd row,
    /// bands of 2 rows up, padded strides.
    #[test]
    fn rgb_conversion_paths_equal_the_whole_picture_conversion() {
        use PixelFormat as F;
        let layouts = [
            (F::Yuv420P, 8),
            (F::Yuv422P, 8),
            (F::Yuv444P, 8),
            (F::Gray8, 8),
            (F::Yuva420P, 8),
            (F::Yuva422P, 8),
            (F::Yuva444P, 8),
            (F::Ya8, 8),
            (F::Yuv420P10Le, 10),
            (F::Yuv444P10Le, 10),
            (F::Yuva444P12Le, 12),
            (F::Yuv422P12Le, 12),
            (F::Gray12Le, 12),
            (F::Ya16Le, 10),
        ];
        let colours = [
            ColorInfo::miaf_default(),
            ColorInfo::miaf_default().with_range(ColorRange::Limited),
            ColorInfo::new(ColorRange::Limited, 1, 1, 1),
            ColorInfo::new(ColorRange::Full, 9, 16, 9),
            ColorInfo::identity_full_range(),
            ColorInfo::identity_full_range().with_range(ColorRange::Limited),
        ];
        let mut cells = 0;
        for (format, depth) in layouts {
            for &(w, h) in &[(1u32, 1u32), (7, 5), (16, 2), (33, 67), (64, 130)] {
                for (c, colour) in colours.iter().enumerate() {
                    let pad = if (w + h) % 2 == 0 { 0 } else { 6 };
                    let img = noise_picture(w, h, format, depth, pad, w * 3 + h + c as u32)
                        .with_color(*colour);
                    for channels in [3usize, 4] {
                        let want = img.rgb_bytes_whole(channels, *colour).unwrap();
                        let label = format!("{format:?} {w}x{h} colour {c} x{channels}");
                        for threads in [0usize, 1, 2, 3, 8] {
                            assert!(
                                img.rgb_bytes(channels, *colour, threads).unwrap() == want,
                                "{label} threads {threads}"
                            );
                        }
                        for band in [2usize, 6, 64] {
                            for threads in [1usize, 3, 16] {
                                assert!(
                                    img.banded_rgb_bytes(channels, *colour, band, threads)
                                        .unwrap()
                                        == want,
                                    "{label} band {band} threads {threads}"
                                );
                            }
                        }
                        cells += 1;
                    }
                }
            }
        }
        assert_eq!(cells, 14 * 5 * 6 * 2);
        // The public views on a budget are the serial ones.
        let big = noise_picture(64, 200, F::Yuva420P, 8, 4, 9);
        assert!(big.to_rgba8_threads(4) == big.to_rgba8());
        assert!(big.to_rgb8_threads(3) == big.to_rgb8());
        // The identity path is taken where it applies, and only there.
        let rgb = noise_picture(9, 4, F::Yuva444P, 8, 3, 1);
        assert!(
            rgb.identity_rgb_bytes(4, ColorInfo::identity_full_range(), 1)
                .unwrap()
                .is_some()
        );
        assert!(
            rgb.identity_rgb_bytes(4, ColorInfo::miaf_default(), 1)
                .unwrap()
                .is_none()
        );
        // A plane that does not cover the picture is an error on both.
        let mut short = noise_picture(8, 8, F::Yuv444P, 8, 0, 2);
        short.planes[2].data.truncate(40);
        assert!(short.try_to_rgb8().is_err());
        short.color = ColorInfo::identity_full_range();
        assert!(short.try_to_rgb8().is_err());
    }

    fn ftyp(major: &[u8; 4], compat: &[&[u8; 4]]) -> Vec<u8> {
        let mut v = Vec::new();
        let size = 16 + 4 * compat.len();
        v.extend_from_slice(&(size as u32).to_be_bytes());
        v.extend_from_slice(b"ftyp");
        v.extend_from_slice(major);
        v.extend_from_slice(&[0, 0, 0, 0]);
        for c in compat {
            v.extend_from_slice(*c);
        }
        v
    }

    #[test]
    fn probe_accepts_avif_brands_only() {
        assert!(probe(&ftyp(b"avif", &[b"mif1", b"miaf"])));
        assert!(probe(&ftyp(b"mif1", &[b"avif"])));
        assert!(probe(&ftyp(b"avis", &[b"msf1"])));
        assert!(probe(&ftyp(b"avio", &[])));
        assert!(!probe(&ftyp(b"heic", &[b"mif1", b"miaf"])));
        assert!(!probe(&ftyp(b"mif1", &[b"heic"])));
        assert!(!probe(b""));
        assert!(!probe(b"\0\0\0\x10ftypavif"));
        assert!(!probe(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0"));
        // A truncated compatible-brand list is scanned as far as it goes.
        let mut t = ftyp(b"mif1", &[b"miaf", b"avif"]);
        t.truncate(22);
        assert!(!probe(&t));
        // Largesize header.
        let mut large = Vec::new();
        large.extend_from_slice(&1u32.to_be_bytes());
        large.extend_from_slice(b"ftyp");
        large.extend_from_slice(&28u64.to_be_bytes());
        large.extend_from_slice(b"avif");
        large.extend_from_slice(&[0, 0, 0, 0]);
        large.extend_from_slice(b"mif1");
        assert!(probe(&large));
    }

    #[test]
    fn rgb_round_trips_through_identity_planes() {
        let rgb: Vec<u8> = (0..3 * 4 * 2).map(|i| (i * 7 % 256) as u8).collect();
        let img = AvifImage::from_rgb8(4, 2, rgb.clone()).unwrap();
        assert_eq!(img.format(), PixelFormat::Yuv444P);
        assert!(img.color.is_identity_matrix());
        assert_eq!(img.to_rgb8(), rgb);
        let rgba = img.to_rgba8();
        assert_eq!(rgba.len(), 4 * 2 * 4);
        assert!(rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
        let with_alpha: Vec<u8> = (0..4 * 4 * 2).map(|i| (i * 13 % 256) as u8).collect();
        let img = AvifImage::from_rgba8(4, 2, with_alpha.clone()).unwrap();
        assert_eq!(img.format(), PixelFormat::Yuva444P);
        assert_eq!(img.to_rgba8(), with_alpha);
        assert_eq!(
            img.to_rgb8(),
            with_alpha
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|p| p[..3].to_vec())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn limited_range_luma_maps_to_rgb_extremes() {
        // BT.709 limited: Y = 16 → 0, Y = 235 → 255 with neutral chroma.
        let planes = vec![
            Plane::new(2, vec![16, 235, 128, 128]),
            Plane::new(1, vec![128]),
            Plane::new(1, vec![128]),
        ];
        let img = AvifImage::new(2, 2, PixelFormat::Yuv420P, planes)
            .unwrap()
            .with_color(ColorInfo::new(ColorRange::Limited, 1, 1, 1));
        let rgb = img.to_rgb8();
        assert_eq!(&rgb[0..3], &[0, 0, 0]);
        assert_eq!(&rgb[3..6], &[255, 255, 255]);
        // Y = 128 limited → (128 − 16) × 255 / 219 = 130.4 → 130.
        assert_eq!(&rgb[6..9], &[130, 130, 130]);
        // The same samples full range: 16 and 235 stay.
        let full = img
            .clone()
            .with_color(ColorInfo::new(ColorRange::Full, 1, 1, 1));
        let rgb = full.to_rgb8();
        assert_eq!(&rgb[0..3], &[16, 16, 16]);
        assert_eq!(&rgb[3..6], &[235, 235, 235]);
    }

    #[test]
    fn deep_samples_scale_to_eight_bits_by_rounding() {
        // 10-bit gray: 0 → 0, 1023 → 255, 512 → round(512*255/1023) = 128.
        let words: Vec<u8> = [0u16, 1023, 512, 2]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let img = AvifImage::new(4, 1, PixelFormat::Gray10Le, vec![Plane::new(8, words)]).unwrap();
        let rgb = img.to_rgb8();
        assert_eq!(rgb[0], 0);
        assert_eq!(rgb[3], 255);
        assert_eq!(rgb[6], 128);
        assert_eq!(rgb[9], 0); // 2 * 255 / 1023 = 0.498 → 0
        assert_eq!(img.as_bytes().map(|b| b.len()), Some(8));
    }

    #[test]
    fn unknown_matrix_falls_back_to_bt601_in_the_infallible_view() {
        let planes = vec![
            Plane::new(2, vec![16, 235, 128, 128]),
            Plane::new(1, vec![128]),
            Plane::new(1, vec![128]),
        ];
        let img = AvifImage::new(2, 2, PixelFormat::Yuv420P, planes)
            .unwrap()
            .with_color(ColorInfo::new(ColorRange::Limited, 1, 1, 131));
        assert!(matches!(img.try_to_rgb8(), Err(Error::Unsupported(_))));
        let bt601 = img
            .clone()
            .with_color(ColorInfo::new(ColorRange::Limited, 1, 1, 6));
        assert_eq!(img.to_rgb8(), bt601.to_rgb8());
        assert_eq!(img.to_rgba8(), bt601.to_rgba8());
    }

    #[test]
    fn packed_ya_carries_alpha() {
        let img = AvifImage::new(
            2,
            1,
            PixelFormat::Ya8,
            vec![Plane::new(4, vec![200, 10, 50, 255])],
        )
        .unwrap();
        let rgba = img.to_rgba8();
        assert_eq!(rgba, vec![200, 200, 200, 10, 50, 50, 50, 255]);
        assert!(img.has_alpha());
    }

    #[test]
    fn inconsistent_planes_cannot_be_constructed() {
        // Plane count.
        assert!(matches!(
            AvifImage::new(4, 4, PixelFormat::Yuv420P, vec![Plane::new(4, vec![0; 4])]),
            Err(Error::InvalidData(_))
        ));
        // Short chroma plane (2x2 needs 4 bytes).
        let short = vec![
            Plane::new(4, vec![0; 16]),
            Plane::new(2, vec![0; 3]),
            Plane::new(2, vec![0; 4]),
        ];
        assert!(AvifImage::new(4, 4, PixelFormat::Yuv420P, short).is_err());
        // Zero extent.
        assert!(AvifImage::new(0, 4, PixelFormat::Gray8, vec![Plane::new(0, vec![])]).is_err());
        // Odd 4:2:0 extents use ceiling chroma; a wider stride is fine.
        let odd = vec![
            Plane::new(3, vec![0; 9]),
            Plane::new(4, vec![0; 8]),
            Plane::new(2, vec![0; 4]),
        ];
        let img = AvifImage::new(3, 3, PixelFormat::Yuv420P, odd).unwrap();
        assert!(img.as_bytes().is_none());
        assert_eq!(img.to_rgb8().len(), 27);
        // A picture whose public fields were assigned inconsistent
        // planes afterwards is reported, not a panic, by the try_ view.
        let mut broken =
            AvifImage::new(2, 2, PixelFormat::Gray8, vec![Plane::new(2, vec![0; 4])]).unwrap();
        broken.planes.clear();
        assert!(broken.try_to_rgb8().is_err());
        assert_eq!(broken.into_raw().len(), 0);
    }

    #[test]
    fn quality_scale_maps_to_q_idx() {
        assert_eq!(EncodeOptions::default().with_quality(100).base_q_idx, 0);
        assert_eq!(EncodeOptions::default().with_quality(90).base_q_idx, 26);
        assert_eq!(EncodeOptions::default().with_quality(50).base_q_idx, 128);
        assert_eq!(EncodeOptions::default().with_quality(0).base_q_idx, 255);
        assert_eq!(EncodeOptions::default().with_quality(200).base_q_idx, 0);
        let o = EncodeOptions::new(3, 4, true);
        assert_eq!(
            (o.base_q_idx, o.alpha_q_idx, o.premultiplied_alpha),
            (3, 4, true)
        );
        assert_eq!(o.chroma, StillChroma::Yuv420);
        assert!(o.embed_exif && o.embed_xmp && o.embed_icc);
    }

    #[test]
    fn exif_offset_word_is_stripped_and_rewritten() {
        let body = [0, 0, 0, 2, 0xAA, 0xBB, b'M', b'M', 0, 42];
        assert_eq!(exif_tiff_bytes(&body), Some(vec![b'M', b'M', 0, 42]));
        assert_eq!(exif_tiff_bytes(&[0, 0, 0, 9, 1]), None);
        assert_eq!(exif_tiff_bytes(&[0, 0]), None);
        assert_eq!(exif_item_body(b"II"), vec![0, 0, 0, 0, b'I', b'I']);
    }

    #[test]
    fn decode_limits_are_reported_as_limit_exceeded() {
        let o = DecodeOptions::default()
            .with_max_width(Some(8))
            .with_max_pixels(Some(10));
        assert!(matches!(o.check_dims(9, 1), Err(Error::LimitExceeded(_))));
        assert!(matches!(o.check_dims(4, 4), Err(Error::LimitExceeded(_))));
        assert!(o.check_dims(5, 2).is_ok());
        assert!(matches!(
            DecodeOptions::default()
                .with_max_bytes(Some(3))
                .check_bytes(4),
            Err(Error::LimitExceeded(_))
        ));
        let unlimited = DecodeOptions::default()
            .with_max_width(None)
            .with_max_height(None)
            .with_max_pixels(None)
            .with_max_bytes(None);
        assert!(unlimited.check_dims(u32::MAX, u32::MAX).is_ok());
        assert!(unlimited.check_bytes(usize::MAX).is_ok());
    }

    #[test]
    fn info_describes_fixture_headers() {
        let bytes = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/yuv420_10bit_full.avif"
        ))
        .unwrap();
        assert!(probe(&bytes));
        let i = info(&bytes).unwrap();
        assert_eq!(i.format, PixelFormat::Yuv420P10Le);
        assert_eq!(i.bit_depth, 10);
        assert_eq!(i.frames, 1);
        assert!(!i.is_sequence);
        assert_eq!(i.color.range, ColorRange::Full);
        assert!(i.width > 0 && i.height > 0);

        let bytes = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/alpha_video.avif"
        ))
        .unwrap();
        let i = info(&bytes).unwrap();
        assert!(i.is_sequence);
        assert!(i.frames > 1);

        let bytes = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/monochrome.avif"
        ))
        .unwrap();
        let i = info(&bytes).unwrap();
        assert_eq!(i.format, PixelFormat::Gray8);
        assert!(!i.has_alpha);
        assert!(info(b"not an avif file at all, just bytes").is_err());
    }
}
