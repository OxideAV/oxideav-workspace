//! HDR and wide-gamut pictures on an ordinary (SDR, BT.709) display.
//!
//! The steps, all of them on light that is linear as the display emits it,
//! in units of SDR white:
//!
//! 1. The signal becomes light: the PQ EOTF (Rec. ITU-R BT.2100 Table 4)
//!    or the HLG EOTF, i.e. inverse OETF then OOTF for a display of 1000
//!    cd/m² (BT.2100 Table 5); BT.1886 for wide-gamut SDR.
//! 2. SDR white stands for the 203 cd/m² of the HDR reference white
//!    (Rep. ITU-R BT.2408), so midtones keep the brightness they have next
//!    to it.
//! 3. The primaries become those of BT.709, by the matrix that follows
//!    from their chromaticities. Colours BT.709 cannot hold are clipped
//!    (Rep. ITU-R BT.2407).
//! 4. What lies above the knee, 88 cd/m², is rolled off into what the
//!    display has left, by the EETF of Rep. ITU-R BT.2390 on the
//!    brightest of R, G and B. One factor for all three keeps the
//!    hue, and the result never exceeds white.
//! 5. The inverse of BT.1886 makes it the signal an SDR display expects,
//!    the same one SDR pictures carry.
//!
//! The arithmetic runs in the shader (`yuv_to_rgb.wgsl`); this module
//! chooses the curve and works out the constants.

use oxideav_core::{ColorPrimaries, ColorSignal, TransferCharacteristics};

/// Light of SDR white, in cd/m².
const WHITE: f64 = 203.0;

/// Brightest light expected of a picture, in cd/m²: the nominal peak of
/// HLG, and a usual one for PQ. Anything above shows as white. The
/// mastering display and content light level records would say better, but
/// `CodecParameters` does not carry them.
const PEAK: f64 = 1000.0;

/// How the signal becomes light. The discriminants are the shader's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Curve {
    /// Already what an SDR BT.709 display expects.
    AsIs = 0,
    /// SDR in other primaries.
    Bt1886 = 1,
    Pq = 2,
    Hlg = 3,
}

/// What turns a stream's R'G'B' into that of an SDR BT.709 display.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ToneMap {
    pub curve: Curve,
    /// Rows of the linear-light matrix to BT.709 primaries.
    pub gamut: [[f64; 3]; 3],
    /// Light where the roll-off starts, SDR white being 1.
    pub knee: f64,
    /// PQ signal of the brightest light in the picture.
    pub pq_peak: f64,
    /// PQ signal of SDR white.
    pub pq_white: f64,
}

impl ToneMap {
    /// The map for a stream or picture that signals `signal`. PQ and HLG
    /// exist with BT.2020 primaries only, so that is what they get when
    /// they do not say. SDR is touched only when it states a gamut clearly
    /// wider than BT.709.
    pub fn new(signal: ColorSignal) -> Self {
        let hdr = match signal.transfer {
            TransferCharacteristics::SMPTE_ST2084 => Some(Curve::Pq),
            TransferCharacteristics::ARIB_STD_B67 => Some(Curve::Hlg),
            _ => None,
        };
        let primaries = if hdr.is_some() && signal.primaries.is_unspecified() {
            ColorPrimaries::BT2020
        } else {
            signal.primaries
        };
        let wide = wide_primaries(primaries);
        let curve = match (hdr, wide) {
            (Some(curve), _) => curve,
            (None, Some(_)) => Curve::Bt1886,
            (None, None) => Curve::AsIs,
        };
        let (pq_peak, pq_white) = (pq_signal(PEAK), pq_signal(WHITE));
        Self {
            curve,
            gamut: wide.map_or(IDENTITY, to_bt709),
            knee: if hdr.is_some() {
                // KS = 1.5 maxLum − 0.5, as a PQ signal: maxLum is the
                // display's peak in the scale of the picture's.
                pq_light(1.5 * pq_white - 0.5 * pq_peak) / WHITE
            } else {
                f64::from(f32::MAX)
            },
            pq_peak,
            pq_white,
        }
    }
}

const IDENTITY: [[f64; 3]; 3] = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

/// `(x, y)` of R, G and B (H.273 Table 2).
type Primaries = [[f64; 2]; 3];

const BT709: Primaries = [[0.640, 0.330], [0.300, 0.600], [0.150, 0.060]];

/// Chromaticities of the gamuts clearly larger than BT.709 that are built
/// on the same D65 white.
fn wide_primaries(primaries: ColorPrimaries) -> Option<Primaries> {
    match primaries {
        ColorPrimaries::BT2020 => Some([[0.708, 0.292], [0.170, 0.797], [0.131, 0.046]]),
        // P3 with a D65 white.
        ColorPrimaries::SMPTE_EG432 => Some([[0.680, 0.320], [0.265, 0.690], [0.150, 0.060]]),
        _ => None,
    }
}

/// Matrix from linear RGB in `from` to linear RGB in BT.709.
fn to_bt709(from: Primaries) -> [[f64; 3]; 3] {
    let inverse = invert(rgb_to_xyz(BT709));
    let xyz = rgb_to_xyz(from);
    [0, 1, 2].map(|r| [0, 1, 2].map(|c| (0..3).map(|k| inverse[r][k] * xyz[k][c]).sum()))
}

/// Linear RGB → CIE XYZ: one column per primary, scaled so that
/// `R = G = B = 1` gives D65.
fn rgb_to_xyz(primaries: Primaries) -> [[f64; 3]; 3] {
    let xyz = |[x, y]: [f64; 2]| [x / y, 1.0, (1.0 - x - y) / y];
    let [r, g, b] = primaries.map(xyz);
    let columns = [0, 1, 2].map(|i| [r[i], g[i], b[i]]);
    let white = xyz([0.3127, 0.3290]);
    let scale = invert(columns).map(|row| (0..3).map(|k| row[k] * white[k]).sum::<f64>());
    columns.map(|row| [row[0] * scale[0], row[1] * scale[1], row[2] * scale[2]])
}

/// Inverse of a 3×3 matrix, by its cofactors.
fn invert(m: [[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let cofactor = |r: usize, c: usize| {
        let (r1, r2, c1, c2) = ((r + 1) % 3, (r + 2) % 3, (c + 1) % 3, (c + 2) % 3);
        m[r1][c1] * m[r2][c2] - m[r1][c2] * m[r2][c1]
    };
    let det: f64 = (0..3).map(|c| m[0][c] * cofactor(0, c)).sum();
    [0, 1, 2].map(|r| [0, 1, 2].map(|c| cofactor(c, r) / det))
}

const M1: f64 = 2610.0 / 16384.0;
const M2: f64 = 2523.0 / 4096.0 * 128.0;
const C1: f64 = 3424.0 / 4096.0;
const C2: f64 = 2413.0 / 4096.0 * 32.0;
const C3: f64 = 2392.0 / 4096.0 * 32.0;

/// PQ signal (0..1) of a light in cd/m²: the inverse EOTF.
fn pq_signal(light: f64) -> f64 {
    let y = (light / 10_000.0).powf(M1);
    ((C1 + C2 * y) / (1.0 + C3 * y)).powf(M2)
}

/// Light in cd/m² of a PQ signal (0..1): the EOTF.
fn pq_light(signal: f64) -> f64 {
    let e = signal.powf(1.0 / M2);
    10_000.0 * ((e - C1).max(0.0) / (C2 - C3 * e)).powf(1.0 / M1)
}

/// The shader's steps in `f64`, for the tests to hold it against.
#[cfg(test)]
pub mod reference {
    use super::*;

    /// Light of an R'G'B' signal in its own primaries, in cd/m².
    pub fn light(curve: Curve, signal: [f64; 3]) -> [f64; 3] {
        let signal = signal.map(|v| v.clamp(0.0, 1.0));
        match curve {
            Curve::AsIs | Curve::Bt1886 => signal.map(|v| WHITE * v.powf(2.4)),
            Curve::Pq => signal.map(pq_light),
            Curve::Hlg => {
                let a = 0.178_832_77;
                let b = 1.0 - 4.0 * a;
                let c = 0.5 - a * f64::ln(4.0 * a);
                let scene = signal.map(|v| {
                    if v <= 0.5 {
                        v * v / 3.0
                    } else {
                        (((v - c) / a).exp() + b) / 12.0
                    }
                });
                let y = 0.2627 * scene[0] + 0.6780 * scene[1] + 0.0593 * scene[2];
                scene.map(|v| {
                    if y > 0.0 {
                        1000.0 * y.powf(0.2) * v
                    } else {
                        0.0
                    }
                })
            }
        }
    }

    /// BT.2390 EETF, from a picture that peaks at 1000 cd/m² to a display
    /// that peaks at 203, blacks at zero. Light in and out, in cd/m².
    pub fn eetf(light: f64) -> f64 {
        let peak = pq_signal(PEAK);
        let max_lum = pq_signal(WHITE) / peak;
        let ks = 1.5 * max_lum - 0.5;
        let e1 = (pq_signal(light) / peak).min(1.0);
        let e2 = if e1 < ks {
            e1
        } else {
            let t = (e1 - ks) / (1.0 - ks);
            (2.0 * t.powi(3) - 3.0 * t.powi(2) + 1.0) * ks
                + (t.powi(3) - 2.0 * t.powi(2) + t) * (1.0 - ks)
                + (-2.0 * t.powi(3) + 3.0 * t.powi(2)) * max_lum
        };
        pq_light(e2 * peak)
    }

    /// R'G'B' of the stream → R'G'B' of an SDR BT.709 display.
    pub fn display(map: &ToneMap, signal: [f64; 3]) -> [f64; 3] {
        if map.curve == Curve::AsIs {
            return signal.map(|v| v.clamp(0.0, 1.0));
        }
        let from = light(map.curve, signal);
        let to = map
            .gamut
            .map(|row| (0..3).map(|k| row[k] * from[k]).sum::<f64>().max(0.0));
        let top = to[0].max(to[1]).max(to[2]);
        let gain = if map.curve == Curve::Bt1886 || top <= 0.0 {
            1.0
        } else {
            eetf(top) / top
        };
        to.map(|v| (v * gain / WHITE).min(1.0).powf(1.0 / 2.4))
    }
}

#[cfg(test)]
mod tests {
    use super::reference::*;
    use super::*;

    fn assert_near(got: f64, want: f64, tol: f64, what: &str) {
        assert!((got - want).abs() <= tol, "{what}: {got} != {want}");
    }

    /// The signal levels BT.2408 tabulates for a 1000 cd/m² display.
    #[test]
    fn curves_match_the_published_levels() {
        for (light, signal) in [
            (100.0, 0.508),
            (203.0, 0.581),
            (1000.0, 0.752),
            (10_000.0, 1.0),
        ] {
            assert_near(pq_signal(light), signal, 5e-4, "PQ");
            assert_near(
                pq_light(pq_signal(light)),
                light,
                1e-6 * light,
                "PQ round trip",
            );
        }
        assert_eq!(pq_light(0.0), 0.0);
        for (signal, light) in [(0.0, 0.0), (0.75, 203.0), (1.0, 1000.0)] {
            let got = reference::light(Curve::Hlg, [signal; 3]);
            assert_near(got[0], light, 0.5, "HLG");
        }
    }

    /// Against the matrix printed in BT.2407.
    #[test]
    fn the_gamut_matrix_follows_from_the_chromaticities() {
        let want = [
            [1.6605, -0.5876, -0.0728],
            [-0.1246, 1.1329, -0.0083],
            [-0.0182, -0.1006, 1.1187],
        ];
        let bt2020 = wide_primaries(ColorPrimaries::BT2020).unwrap();
        for (got, want) in to_bt709(bt2020).iter().zip(want) {
            for (g, w) in got.iter().zip(want) {
                assert_near(*g, w, 6e-5, "BT.2020 to BT.709");
            }
        }
        let p3 = wide_primaries(ColorPrimaries::SMPTE_EG432).unwrap();
        for m in [to_bt709(bt2020), to_bt709(p3), to_bt709(BT709)] {
            for row in m {
                assert_near(row.iter().sum(), 1.0, 1e-9, "white stays white");
            }
        }
    }

    /// Midtones pass, the peak lands on white, nothing ever turns darker
    /// as the picture gets brighter.
    #[test]
    fn the_roll_off_only_bends_the_highlights() {
        let knee = ToneMap::new(ColorSignal::from_code_points(9, 16, 9, false)).knee * WHITE;
        assert_near(knee, 88.0, 1.0, "knee");
        for light in [0.01, 1.0, 26.0, 0.999 * knee] {
            assert_near(eetf(light), light, 1e-6 * light, "below the knee");
        }
        assert_near(eetf(PEAK), WHITE, 1e-6, "peak");
        assert_near(eetf(4000.0), WHITE, 1e-6, "above the peak");
        let mut last = 0.0;
        for step in 1..=1000 {
            let out = eetf(f64::from(step));
            assert!(out > last && out <= f64::from(step) + 1e-9, "{step}: {out}");
            last = out;
        }
    }

    #[test]
    fn the_curve_follows_the_signal() {
        let curve = |p, t| ToneMap::new(ColorSignal::from_code_points(p, t, 2, false)).curve;
        for sdr in [(2, 2), (1, 1), (5, 6), (6, 6), (1, 13), (2, 14)] {
            assert_eq!(curve(sdr.0, sdr.1), Curve::AsIs, "{sdr:?}");
        }
        assert_eq!(curve(9, 14), Curve::Bt1886);
        assert_eq!(curve(12, 1), Curve::Bt1886);
        assert_eq!(curve(9, 16), Curve::Pq);
        assert_eq!(curve(2, 18), Curve::Hlg);
        // Unstated primaries are those of BT.2100; stated ones win.
        let gamut = |p| ToneMap::new(ColorSignal::from_code_points(p, 16, 9, false)).gamut;
        assert_eq!(gamut(2), gamut(9));
        assert_eq!(gamut(1), IDENTITY);
    }
}
