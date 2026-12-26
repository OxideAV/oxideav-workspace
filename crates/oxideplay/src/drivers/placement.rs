//! Where a decoded picture goes on the screen: the stream's
//! [`VideoGeometry`] → the size it is shown at and the affine map from
//! the window back to the picture.
//!
//! The order is the one `oxideav_core::geometry` documents: the clean
//! aperture is cut out of the decoded picture, its width is scaled by the
//! pixel aspect ratio, and the display matrix turns the result upright.
//! Only the shape matters here, so the translation of the matrix (which
//! brings the turned picture back to the origin) and its overall scale
//! (the window decides the size) are dropped.

use oxideav_core::VideoGeometry;

/// A picture of known size and geometry, ready to be fitted anywhere.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    /// Shown part of the picture, in samples: left, top, width, height.
    pub crop: [f64; 4],
    /// Size of the upright picture in square pixels.
    pub size: (f64, f64),
    /// The shown part in square pixels, before it is turned.
    flat: (f64, f64),
    /// Linear part `[a, b, c, d]` of the display matrix, scaled to a
    /// determinant of ±1.
    turn: [f64; 4],
}

impl Placement {
    /// Place a `width × height` picture. The parts of `geometry` that are
    /// unspecified or make no sense (an aperture outside the picture, a
    /// matrix that flattens it or has perspective terms) are left out, so
    /// the picture is always shown.
    pub fn new(width: u32, height: u32, geometry: &VideoGeometry) -> Self {
        let (w, h) = (f64::from(width), f64::from(height));
        let crop = geometry
            .clean_aperture
            .and_then(|a| a.rect_in(width, height))
            .and_then(|r| {
                let (left, top) = (r.left.max(0.0), r.top.max(0.0));
                let right = (r.left + r.width).min(w);
                let bottom = (r.top + r.height).min(h);
                (right > left && bottom > top).then_some([left, top, right - left, bottom - top])
            })
            .unwrap_or([0.0, 0.0, w, h]);
        let par = geometry.valid_pixel_aspect().map_or(1.0, |r| r.as_f64());
        let flat = (crop[2] * par, crop[3]);
        let turn = geometry
            .display_matrix
            .filter(|m| m.is_affine())
            .and_then(|m| {
                let [a, b, c, d] = m.linear();
                let scale = (a * d - b * c).abs().sqrt();
                (scale > 0.0).then(|| [a, b, c, d].map(|v| v / scale))
            })
            .unwrap_or([1.0, 0.0, 0.0, 1.0]);
        let [a, b, c, d] = turn;
        Self {
            crop,
            size: (
                a.abs() * flat.0 + c.abs() * flat.1,
                b.abs() * flat.0 + d.abs() * flat.1,
            ),
            flat,
            turn,
        }
    }

    /// Fit the upright picture, centred, into a `width × height` target
    /// and return the rows of the map from the target (0..1, y down) to
    /// the shown part of the picture (0..1, y down):
    /// `u = r0 · (x, y, 1)`, `v = r1 · (x, y, 1)`. Outside 0..1 are the
    /// bars.
    pub fn fit(&self, width: u32, height: u32) -> [[f64; 3]; 2] {
        let (tw, th) = (f64::from(width.max(1)), f64::from(height.max(1)));
        // Target size in square pixels of the picture.
        let zoom = (tw / self.size.0).min(th / self.size.1);
        let (tw, th) = (tw / zoom, th / zoom);
        // Around the centre, the display matrix takes (p, q) to
        // (a·p + c·q, b·p + d·q); this is its inverse.
        let [a, b, c, d] = self.turn;
        let det = a * d - b * c;
        let row = |x: f64, y: f64, extent: f64| {
            let (x, y) = (x * tw / (det * extent), y * th / (det * extent));
            [x, y, 0.5 - 0.5 * (x + y)]
        };
        [row(d, -c, self.flat.0), row(-b, a, self.flat.1)]
    }
}

/// The window that shows a `size` picture at one screen pixel per square
/// pixel, or as large as `monitor` allows with room for the title bar and
/// a dock: an upright phone clip is 1920 lines high.
pub fn window_size(size: (f64, f64), monitor: Option<(u32, u32)>) -> (u32, u32) {
    let bound = monitor
        .filter(|&(w, h)| w > 0 && h > 0)
        // No window system goes past 16 bits.
        .unwrap_or((16_384, 16_384));
    let (bw, bh) = (f64::from(bound.0), f64::from(bound.1));
    let mut zoom = 1.0;
    if size.0.round() > bw || size.1.round() > bh {
        zoom = 0.9 * (bw / size.0).min(bh / size.1);
    }
    let side = |v: f64| (v * zoom).round().max(1.0) as u32;
    (side(size.0), side(size.1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxideav_core::{CleanAperture, DisplayMatrix, DisplayOrientation, Rational};

    fn orientations() -> impl Iterator<Item = DisplayOrientation> {
        (0..8).map(|k| DisplayOrientation::new(k % 4, k >= 4))
    }

    fn apply(rows: [[f64; 3]; 2], x: f64, y: f64) -> (f64, f64) {
        let [u, v] = rows.map(|r| r[0] * x + r[1] * y + r[2]);
        (u, v)
    }

    fn assert_near(got: (f64, f64), want: (f64, f64), what: &str) {
        assert!(
            (got.0 - want.0).abs() < 1e-9 && (got.1 - want.1).abs() < 1e-9,
            "{what}: {got:?} != {want:?}"
        );
    }

    /// Nothing specified: the picture fills a window of its own size.
    #[test]
    fn an_open_geometry_is_the_plain_picture() {
        let p = Placement::new(720, 576, &VideoGeometry::new());
        assert_eq!(p.crop, [0.0, 0.0, 720.0, 576.0]);
        assert_eq!(p.size, (720.0, 576.0));
        assert_eq!(p.fit(720, 576), [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0]]);
    }

    /// Every orientation, with and without the other two parts, is shown
    /// at the size core computes and puts each point of the picture where
    /// the display matrix says.
    #[test]
    fn points_land_where_the_display_matrix_puts_them() {
        let clap = CleanAperture::from_crop(720, 576, 8, 4, 704, 568);
        for o in orientations() {
            for (par, clap) in [
                (None, None),
                (Some(Rational::new(64, 45)), None),
                (Some(Rational::new(8, 9)), Some(clap)),
            ] {
                let mut g = VideoGeometry::new().with_orientation(o);
                g.pixel_aspect = par;
                g.clean_aperture = clap;
                let p = Placement::new(720, 576, &g);
                let (dw, dh) = g.display_size(720, 576).expect("resolvable");
                let what = format!("{o:?} {par:?} {clap:?}");
                assert!((p.size.0 - f64::from(dw)).abs() <= 0.5, "{what}");
                assert!((p.size.1 - f64::from(dh)).abs() <= 0.5, "{what}");

                let rows = p.fit(dw * 2, dh * 2);
                let m = DisplayMatrix::from_orientation_in(o, 100, 100);
                for (u, v) in [(0.0, 0.0), (0.25, 0.0), (0.0, 0.25), (0.9, 0.7)] {
                    let (x, y) = m.apply(u * 100.0, v * 100.0);
                    let back = apply(rows, x / 100.0, y / 100.0);
                    assert!(
                        (back.0 - u).abs() < 2e-3 && (back.1 - v).abs() < 2e-3,
                        "{what}: {back:?} != {:?}",
                        (u, v)
                    );
                }
            }
        }
    }

    #[test]
    fn the_upright_shape_is_the_one_letterboxed() {
        // A phone clip in a landscape window: bars left and right.
        let g = VideoGeometry::new().with_orientation(DisplayOrientation::rotated_cw(1));
        let rows = Placement::new(1920, 1080, &g).fit(1920, 1080);
        // The upright 607.5 × 1080 picture starts at x = 656.25.
        let edge = 656.25 / 1920.0;
        assert_near(apply(rows, edge, 0.0), (0.0, 1.0), "top left");
        assert_near(apply(rows, 1.0 - edge, 1.0), (1.0, 0.0), "bottom right");
        assert!(apply(rows, 0.3, 0.5).1 > 1.0, "bar");
        // 16:9 out of 720 × 576: no bars in a 16:9 window.
        let g = VideoGeometry::new().with_pixel_aspect(Rational::new(64, 45));
        let rows = Placement::new(720, 576, &g).fit(1280, 720);
        assert_near(apply(rows, 0.0, 0.0), (0.0, 0.0), "anamorphic");
        assert_near(apply(rows, 1.0, 1.0), (1.0, 1.0), "anamorphic");
    }

    /// A turn that is not a multiple of 90 degrees keeps its angle and
    /// its proportions inside the smallest box that holds it.
    #[test]
    fn any_angle_is_drawn_inside_its_bounding_box() {
        let (s, c) = 30f64.to_radians().sin_cos();
        let f = |v: f64| (v * 65536.0 * 2.0).round() as i32; // twice the size: ignored
        let m = DisplayMatrix::from_fixed([f(c), f(s), 0, f(-s), f(c), 0, 0, 0, 1 << 30]);
        let p = Placement::new(400, 200, &VideoGeometry::new().with_display_matrix(m));
        assert!((p.size.0 - (400.0 * c + 200.0 * s)).abs() < 0.1, "{p:?}");
        assert!((p.size.1 - (400.0 * s + 200.0 * c)).abs() < 0.1, "{p:?}");
        let rows = p.fit(1000, 1000);
        assert_near(apply(rows, 0.5, 0.5), (0.5, 0.5), "centre");
        for (x, y) in [(0.01, 0.01), (0.99, 0.01), (0.01, 0.99), (0.99, 0.99)] {
            let (u, v) = apply(rows, x, y);
            let shown = (0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v);
            assert!(!shown, "corner ({x}, {y}) is not a bar");
        }
    }

    #[test]
    fn nonsense_leaves_the_picture_on_screen() {
        let r = |n| Rational::new(n, 1);
        let whole = Placement::new(64, 48, &VideoGeometry::new());
        let zeroed = Rational::new(1, 0);
        for g in [
            VideoGeometry::new().with_pixel_aspect(Rational::new(0, 1)),
            VideoGeometry::new().with_pixel_aspect(Rational::new(-4, 3)),
            VideoGeometry::new().with_clean_aperture(CleanAperture::new(
                r(16),
                r(16),
                r(500),
                r(0),
            )),
            VideoGeometry::new().with_clean_aperture(CleanAperture::new(r(16), zeroed, r(0), r(0))),
            VideoGeometry::new().with_display_matrix(DisplayMatrix::from_fixed([0; 9])),
            VideoGeometry::new().with_display_matrix(DisplayMatrix::from_fixed([
                1 << 16,
                1 << 16,
                0,
                1 << 16,
                1 << 16,
                0,
                0,
                0,
                1 << 30,
            ])),
        ] {
            assert_eq!(Placement::new(64, 48, &g), whole, "{g:?}");
        }
        // An aperture larger than the picture is cut to it.
        let g = VideoGeometry::new().with_clean_aperture(CleanAperture::centered(100, 20));
        assert_eq!(Placement::new(64, 48, &g).crop, [0.0, 14.0, 64.0, 20.0]);
    }

    #[test]
    fn the_window_fits_the_monitor() {
        let screen = Some((1920, 1080));
        assert_eq!(window_size((1280.0, 720.0), screen), (1280, 720));
        assert_eq!(window_size((1920.0, 1080.0), screen), (1920, 1080));
        assert_eq!(window_size((1080.0, 1920.0), screen), (547, 972));
        assert_eq!(window_size((3840.0, 2160.0), None), (3840, 2160));
        assert_eq!(window_size((3840.0, 2160.0), Some((0, 0))), (3840, 2160));
        let (w, h) = window_size((1e12, 480.0), None);
        assert!(w <= 16_384 && h == 1);
    }
}
