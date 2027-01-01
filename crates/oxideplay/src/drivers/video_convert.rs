//! Frame preparation shared by the video outputs. Keep row padding and
//! let the renderer consume each plane at its own pitch.

use std::borrow::Cow;

use oxideav_core::{Error, PixelFormat, Result, VideoFrame, VideoPlane};
use oxideav_pixfmt::{ConvertOptions, FrameInfo, convert};

/// Check the last visible byte too. Decoders can omit the trailing
/// padding of the final row. Side channels never count as image data.
pub fn checked_plane(
    frame: &VideoFrame,
    index: usize,
    row_bytes: usize,
    rows: usize,
) -> Result<&VideoPlane> {
    let p = frame
        .image_planes()
        .get(index)
        .ok_or_else(|| Error::invalid("missing video plane"))?;
    let end = rows
        .checked_sub(1)
        .and_then(|n| n.checked_mul(p.stride))
        .and_then(|n| n.checked_add(row_bytes));
    if row_bytes == 0 || p.stride < row_bytes || !end.is_some_and(|n| n <= p.data.len()) {
        return Err(Error::invalid("short video plane or invalid stride"));
    }
    Ok(p)
}

/// Borrow native 4:2:0 directly, including odd or padded frames. For a
/// converted picture the returned planes own pixfmt's original allocation.
pub fn to_yuv420p(
    frame: &VideoFrame,
    format: PixelFormat,
    width: u32,
    height: u32,
) -> Result<Cow<'_, VideoFrame>> {
    let (w, h) = (width as usize, height as usize);
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let result = if format == PixelFormat::Yuv420P {
        Cow::Borrowed(frame)
    } else {
        let info = FrameInfo::new(format, width, height);
        match convert(
            frame,
            info,
            PixelFormat::Yuv420P,
            &ConvertOptions::default(),
        ) {
            Ok(pic) => Cow::Owned(pic),
            // Preserve the neutral placeholder for unsupported conversions.
            Err(Error::Unsupported(_)) => {
                let gray = |stride: usize, rows| VideoPlane {
                    stride,
                    data: vec![128; stride * rows],
                };
                Cow::Owned(VideoFrame {
                    pts: frame.pts,
                    planes: vec![gray(w, h), gray(cw, ch), gray(cw, ch)],
                })
            }
            Err(e) => return Err(e),
        }
    };
    checked_plane(&result, 0, w, h)?;
    checked_plane(&result, 1, cw, ch)?;
    checked_plane(&result, 2, cw, ch)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn padded() -> VideoFrame {
        let plane = |stride, len| VideoPlane {
            stride,
            data: vec![100; len],
        };
        VideoFrame {
            pts: None,
            planes: vec![plane(8, 21), plane(4, 7), plane(5, 8)],
        }
    }

    #[test]
    fn native_odd_420_is_borrowed_with_independent_strides() {
        let f = padded();
        let yuv = to_yuv420p(&f, PixelFormat::Yuv420P, 5, 3).unwrap();
        assert!(matches!(yuv, Cow::Borrowed(_)));
        assert_eq!(yuv.planes[2].stride, 5);
        assert_eq!(yuv.planes[0].data.as_ptr(), f.planes[0].data.as_ptr());
    }

    #[test]
    fn missing_or_short_planes_are_rejected_before_upload() {
        let invalid = |f: &VideoFrame| assert!(to_yuv420p(f, PixelFormat::Yuv420P, 5, 3).is_err());
        for i in 0..3 {
            let mut f = padded();
            f.planes[i].data.pop();
            invalid(&f);
            f.planes[i].stride = 2;
            invalid(&f);
        }
        let mut f = padded();
        f.planes.pop();
        f.set_significant_bits(vec![8, 8, 8]);
        invalid(&f);
        assert!(checked_plane(&padded(), 0, 1, usize::MAX).is_err());
    }
}
