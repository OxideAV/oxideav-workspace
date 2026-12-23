//! Colour mapping for the GPU video path: the stream's
//! [`ColorSignal`] → the 3×4 matrix the shader applies to one
//! `(Y, Cb, Cr)` texture sample.
//!
//! The equations are those of Rec. ITU-T H.273 §8.3: the range
//! de-quantisation (limited: `219 / 224 × 2^(n-8)` around `16 / 128`,
//! full: `2^n − 1` around `2^(n-1)`) followed by the non-constant-
//! luminance matrix built from `(K_R, K_B)`.

use oxideav_core::{
    ColorPrimaries, ColorRange, ColorSignal, MatrixCoefficients, PixelFormat,
    TransferCharacteristics,
};

/// How the samples of a plane sit in the texels they are uploaded to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SampleDepth {
    /// Significant bits per sample (low bits of the texel).
    pub bits: u32,
    /// Bits of the `Unorm` texel: 8 or 16.
    pub texel_bits: u32,
}

impl SampleDepth {
    pub const EIGHT: Self = Self {
        bits: 8,
        texel_bits: 8,
    };
}

/// The range and matrix to draw with, every field the stream left open
/// filled in:
///
/// * range — the signal, else what the label implies (`YuvJ*` is full),
///   else limited, the H.273 default for video;
/// * matrix — the signal; else BT.2020 when the primaries say BT.2020 or
///   the transfer is PQ or HLG, which BT.2100 defines with no other;
///   else BT.601 for JPEG-range labels (JFIF) and standard-definition
///   sizes, BT.709 for anything larger.
pub fn resolve(
    signal: ColorSignal,
    format: PixelFormat,
    width: u32,
    height: u32,
) -> (ColorRange, MatrixCoefficients) {
    let implied = format.implied_color_range();
    let range = if signal.range.is_unspecified() {
        implied.unwrap_or(ColorRange::Limited)
    } else {
        signal.range
    };
    let matrix = if !signal.matrix.is_unspecified() {
        signal.matrix
    } else if signal.primaries == ColorPrimaries::BT2020
        || matches!(
            signal.transfer,
            TransferCharacteristics::SMPTE_ST2084 | TransferCharacteristics::ARIB_STD_B67
        )
    {
        MatrixCoefficients::BT2020_NCL
    } else if implied == Some(ColorRange::Full) || (width <= 1024 && height <= 576) {
        MatrixCoefficients::BT601_525
    } else {
        MatrixCoefficients::BT709
    };
    (range, matrix)
}

/// `(K_R, K_B)` of an H.273 Table 4 matrix. Code points without a pair
/// (constant luminance, ICtCp, reserved) draw as BT.709.
fn weights(matrix: MatrixCoefficients) -> (f64, f64) {
    match matrix.code_point() {
        4 => (0.30, 0.11),
        5 | 6 => (0.299, 0.114),
        7 => (0.212, 0.087),
        9 | 10 => (0.2627, 0.0593),
        _ => (0.2126, 0.0722),
    }
}

/// Rows of the matrix taking `(y, cb, cr, 1)` — `Unorm` texture samples
/// in 0..1 — to R, G and B.
pub fn yuv_to_rgb_rows(
    range: ColorRange,
    matrix: MatrixCoefficients,
    depth: SampleDepth,
) -> [[f32; 4]; 3] {
    let texel_max = ((1u64 << depth.texel_bits) - 1) as f64;
    let step = (1u64 << (depth.bits - 8)) as f64;
    let mid = (1u64 << (depth.bits - 1)) as f64;
    // component = sample × scale + offset
    let (y, c) = if range == ColorRange::Full {
        let max = ((1u64 << depth.bits) - 1) as f64;
        ((texel_max / max, 0.0), (texel_max / max, -mid / max))
    } else {
        (
            (texel_max / (219.0 * step), -16.0 / 219.0),
            (texel_max / (224.0 * step), -mid / (224.0 * step)),
        )
    };
    // Weights of the normalised (Y, Cb, Cr) in each of R, G, B.
    let rgb: [[f64; 3]; 3] = match matrix.code_point() {
        // Identity: the planes carry G, B, R, all with the luma
        // quantisation.
        0 => {
            let (scale, offset) = (y.0 as f32, y.1 as f32);
            return [
                [0.0, 0.0, scale, offset],
                [scale, 0.0, 0.0, offset],
                [0.0, scale, 0.0, offset],
            ];
        }
        // YCgCo: Cb carries Cg, Cr carries Co.
        8 => [[1.0, -1.0, 1.0], [1.0, 1.0, 0.0], [1.0, -1.0, -1.0]],
        _ => {
            let (kr, kb) = weights(matrix);
            let kg = 1.0 - kr - kb;
            let (r_cr, b_cb) = (2.0 * (1.0 - kr), 2.0 * (1.0 - kb));
            [
                [1.0, 0.0, r_cr],
                [1.0, -b_cb * kb / kg, -r_cr * kr / kg],
                [1.0, b_cb, 0.0],
            ]
        }
    };
    rgb.map(|[yw, cb, cr]| {
        [
            (yw * y.0) as f32,
            (cb * c.0) as f32,
            (cr * c.0) as f32,
            (yw * y.1 + (cb + cr) * c.1) as f32,
        ]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(rows: [[f32; 4]; 3], codes: [u32; 3], texel_bits: u32) -> [f32; 3] {
        let max = ((1u64 << texel_bits) - 1) as f32;
        let s = codes.map(|c| c as f32 / max);
        rows.map(|r| r[0] * s[0] + r[1] * s[1] + r[2] * s[2] + r[3])
    }

    fn assert_rgb(got: [f32; 3], want: [f32; 3], tol: f32) {
        for (g, w) in got.iter().zip(want) {
            assert!((g - w).abs() <= tol, "{got:?} != {want:?}");
        }
    }

    #[test]
    fn limited_range_black_and_white_reach_the_ends_of_the_scale() {
        for (bits, texel_bits) in [(8, 8), (10, 16), (12, 16), (16, 16)] {
            let depth = SampleDepth { bits, texel_bits };
            let s = bits - 8;
            for m in [
                MatrixCoefficients::BT709,
                MatrixCoefficients::BT601_525,
                MatrixCoefficients::BT2020_NCL,
            ] {
                let rows = yuv_to_rgb_rows(ColorRange::Limited, m, depth);
                let neutral = 128 << s;
                assert_rgb(
                    apply(rows, [16 << s, neutral, neutral], texel_bits),
                    [0.0; 3],
                    1e-4,
                );
                assert_rgb(
                    apply(rows, [235 << s, neutral, neutral], texel_bits),
                    [1.0; 3],
                    1e-4,
                );
            }
        }
    }

    #[test]
    fn full_range_uses_the_whole_code_space() {
        let rows = yuv_to_rgb_rows(
            ColorRange::Full,
            MatrixCoefficients::BT601_525,
            SampleDepth::EIGHT,
        );
        assert_rgb(apply(rows, [0, 128, 128], 8), [0.0; 3], 1e-4);
        assert_rgb(apply(rows, [255, 128, 128], 8), [1.0; 3], 1e-4);
    }

    /// Primary red through each matrix: the codes are H.273 equations
    /// 20–22 + 32–34 evaluated by hand and rounded, so allow 1 code.
    #[test]
    fn red_survives_its_own_matrix() {
        for (m, codes) in [
            (MatrixCoefficients::BT709, [63, 102, 240]),
            (MatrixCoefficients::BT601_525, [81, 90, 240]),
            (MatrixCoefficients::BT2020_NCL, [74, 97, 240]),
        ] {
            let rows = yuv_to_rgb_rows(ColorRange::Limited, m, SampleDepth::EIGHT);
            assert_rgb(apply(rows, codes, 8), [1.0, 0.0, 0.0], 0.01);
        }
    }

    #[test]
    fn identity_matrix_reads_the_planes_as_gbr() {
        for range in [ColorRange::Full, ColorRange::Limited] {
            let rows = yuv_to_rgb_rows(range, MatrixCoefficients::IDENTITY, SampleDepth::EIGHT);
            let (lo, hi) = if range == ColorRange::Full {
                (0, 255)
            } else {
                (16, 235)
            };
            assert_rgb(apply(rows, [lo, lo, hi], 8), [1.0, 0.0, 0.0], 1e-4);
            assert_rgb(apply(rows, [hi, lo, lo], 8), [0.0, 1.0, 0.0], 1e-4);
            assert_rgb(apply(rows, [lo, hi, lo], 8), [0.0, 0.0, 1.0], 1e-4);
        }
    }

    #[test]
    fn open_fields_resolve_by_label_and_size() {
        let open = ColorSignal::unspecified();
        let yuv = PixelFormat::Yuv420P;
        assert_eq!(
            resolve(open, yuv, 1920, 1080),
            (ColorRange::Limited, MatrixCoefficients::BT709)
        );
        assert_eq!(
            resolve(open, yuv, 720, 576),
            (ColorRange::Limited, MatrixCoefficients::BT601_525)
        );
        assert_eq!(
            resolve(open, PixelFormat::YuvJ420P, 4000, 3000),
            (ColorRange::Full, MatrixCoefficients::BT601_525)
        );
        for transfer in [16, 18] {
            assert_eq!(
                resolve(
                    ColorSignal::from_code_points(2, transfer, 2, false),
                    yuv,
                    1920,
                    1080
                ),
                (ColorRange::Limited, MatrixCoefficients::BT2020_NCL)
            );
        }
        // What the stream states always wins.
        let stated = ColorSignal::from_code_points(9, 16, 9, true);
        assert_eq!(
            resolve(stated, yuv, 720, 576),
            (ColorRange::Full, MatrixCoefficients::BT2020_NCL)
        );
    }
}
