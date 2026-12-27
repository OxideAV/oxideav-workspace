//! A VideoToolbox picture bound as Metal textures, without a copy.
//!
//! A hardware decoder on macOS leaves each picture in a `CVPixelBuffer`
//! backed by an `IOSurface`: memory the graphics processor can read as
//! it is. [`import`] wraps the two planes of that surface — luma, and
//! chroma as interleaved (Cb, Cr) pairs — in two Metal textures that
//! share its storage, and hands them to wgpu, whose Metal backend the
//! winit output draws with. Nothing is read or written here: the
//! textures are views of the decoder's buffer.
//!
//! The surface kind is asked for by name (`"cv-pixel-buffer"`), so the
//! player needs no dependency on the crate that decodes; what the kind
//! promises is that
//! [`SurfaceFrame::raw_handle`](oxideav_core::SurfaceFrame::raw_handle)
//! is a `CVPixelBufferRef` valid for as long as the frame lives. The
//! handful of CoreVideo getters used on it are loaded at run time
//! through `dlsym`, like every other system library of the player.
//!
//! Only the two-plane 4:2:0 / 4:2:2 / 4:4:4 layouts at 8 and 10 bits
//! are bound (what the video chip produces). Any other buffer, a buffer
//! without an `IOSurface`, a stream whose label differs from the
//! buffer's layout, or a wgpu device that is not Metal is refused with
//! the reason, and the caller reads the picture back instead.

use std::ffi::c_void;
use std::sync::OnceLock;

use dlsym::Library;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{Encoding, RefEncode, msg_send};
use objc2_metal::{
    MTLDevice, MTLPixelFormat, MTLTexture, MTLTextureDescriptor, MTLTextureType, MTLTextureUsage,
};
use oxideav_core::{PixelFormat, SurfaceFrame, SurfaceKind};

use crate::drivers::yuv_pass::{Biplanar, SourceShape};

/// The surface kind of the VideoToolbox decoders: the handle is a
/// CoreVideo `CVPixelBufferRef`, borrowed from the frame.
pub(crate) use crate::surfaces::CV_PIXEL_BUFFER;

type PixelBufferRef = *mut c_void;

/// The CoreVideo getters used on a pixel buffer. All of them only read
/// the buffer's immutable description.
struct CoreVideo {
    _lib: Library,
    io_surface: unsafe extern "C" fn(PixelBufferRef) -> *mut IoSurface,
    pixel_format: unsafe extern "C" fn(PixelBufferRef) -> u32,
    plane_count: unsafe extern "C" fn(PixelBufferRef) -> usize,
    plane_width: unsafe extern "C" fn(PixelBufferRef, usize) -> usize,
    plane_height: unsafe extern "C" fn(PixelBufferRef, usize) -> usize,
}

// SAFETY: plain function pointers into a framework that stays loaded
// for the life of the process (the `Library` is kept with them).
unsafe impl Send for CoreVideo {}
unsafe impl Sync for CoreVideo {}

fn core_video() -> Option<&'static CoreVideo> {
    static LOADED: OnceLock<Option<CoreVideo>> = OnceLock::new();
    LOADED
        .get_or_init(|| {
            const CANDIDATES: &[&str] = &[
                "/System/Library/Frameworks/CoreVideo.framework/CoreVideo",
                "CoreVideo.framework/CoreVideo",
            ];
            // SAFETY: a system framework, whose initialisers are safe to
            // run; each symbol is given the prototype CVPixelBuffer.h
            // declares for it.
            unsafe {
                let lib = Library::open_first(CANDIDATES).ok()?;
                Some(CoreVideo {
                    io_surface: lib.get("CVPixelBufferGetIOSurface").ok()?.into_inner(),
                    pixel_format: lib
                        .get("CVPixelBufferGetPixelFormatType")
                        .ok()?
                        .into_inner(),
                    plane_count: lib.get("CVPixelBufferGetPlaneCount").ok()?.into_inner(),
                    plane_width: lib.get("CVPixelBufferGetWidthOfPlane").ok()?.into_inner(),
                    plane_height: lib.get("CVPixelBufferGetHeightOfPlane").ok()?.into_inner(),
                    _lib: lib,
                })
            }
        })
        .as_ref()
}

/// An `IOSurface`, only ever handled by reference.
#[repr(C)]
struct IoSurface {
    _opaque: [u8; 0],
}

// SAFETY: `IOSurfaceRef` is `struct __IOSurface *`, which is how the
// Objective-C runtime encodes the `iosurface:` argument below.
unsafe impl RefEncode for IoSurface {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("__IOSurface", &[]));
}

/// Sample layout of a two-plane pixel buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Layout {
    /// Significant bits per sample; above 8 they are the top bits of
    /// 16-bit words.
    bits: u32,
    /// log2 of the chroma subsampling, horizontal and vertical.
    chroma_shift: (u32, u32),
}

/// The layout of a `kCVPixelFormatType_*` code, for the two-plane
/// video-range and full-range formats of `CVPixelBuffer.h`.
fn layout_of(pixel_format: u32) -> Option<Layout> {
    let (bits, chroma_shift) = match &pixel_format.to_be_bytes() {
        b"420v" | b"420f" => (8, (1, 1)),
        b"422v" | b"422f" => (8, (1, 0)),
        b"444v" | b"444f" => (8, (0, 0)),
        b"x420" | b"xf20" => (10, (1, 1)),
        b"x422" | b"xf22" => (10, (1, 0)),
        b"x444" | b"xf44" => (10, (0, 0)),
        _ => return None,
    };
    Some(Layout { bits, chroma_shift })
}

/// The layout the stream's label describes, when it is one a pixel
/// buffer can have. (`Yuv*` and `YuvJ*` differ in range only, which the
/// colour matrix takes from the stream.)
fn layout_of_label(format: PixelFormat) -> Option<Layout> {
    use PixelFormat as P;
    let bits = match format {
        P::Yuv420P | P::Yuv422P | P::Yuv444P | P::YuvJ420P | P::YuvJ422P | P::YuvJ444P => 8,
        P::Yuv420P10Le | P::Yuv422P10Le | P::Yuv444P10Le => 10,
        _ => return None,
    };
    Some(Layout {
        bits,
        chroma_shift: format.chroma_subsampling()?,
    })
}

fn four_cc(code: u32) -> String {
    code.to_be_bytes()
        .iter()
        .map(|&b| if b.is_ascii_graphic() { b as char } else { '?' })
        .collect()
}

/// Whether pictures of `kind` can be drawn from their buffer on
/// `device`: it is the pixel-buffer kind, wgpu runs on Metal and
/// CoreVideo answered.
pub fn draws_in_place(device: &wgpu::Device, kind: SurfaceKind) -> bool {
    // SAFETY: the hal device is only tested for presence.
    let metal = unsafe { device.as_hal::<wgpu::hal::api::Metal>() }.is_some();
    kind == CV_PIXEL_BUFFER && metal && core_video().is_some()
}

/// Bind the planes of `surface` as textures of `device`. `shape` is the
/// stream the picture belongs to; `deep_textures` says whether the
/// device samples 16-bit normalised texels.
///
/// The textures share the decoder's buffer: the returned picture holds
/// a clone of `surface`, which keeps the buffer from being decoded into
/// again for as long as the GPU may read it.
pub fn import(
    device: &wgpu::Device,
    surface: &SurfaceFrame,
    shape: SourceShape,
    deep_textures: bool,
) -> Result<Biplanar, String> {
    if surface.kind() != CV_PIXEL_BUFFER {
        return Err(format!(
            "a {} surface is not a pixel buffer",
            surface.kind()
        ));
    }
    let cv = core_video().ok_or("CoreVideo could not be loaded")?;
    let buffer: PixelBufferRef = surface.raw_handle();
    if buffer.is_null() {
        return Err("the surface has no buffer".into());
    }
    // SAFETY: the kind makes `buffer` a valid CVPixelBufferRef for the
    // life of `surface`; these calls read its description.
    let (code, planes, io_surface) = unsafe {
        (
            (cv.pixel_format)(buffer),
            (cv.plane_count)(buffer),
            (cv.io_surface)(buffer),
        )
    };
    let layout = layout_of(code)
        .filter(|_| planes == 2)
        .ok_or_else(|| format!("no two-plane texture for a '{}' buffer", four_cc(code)))?;
    if layout_of_label(shape.format) != Some(layout) {
        return Err(format!(
            "the stream is {:?}, its buffers are '{}'",
            shape.format,
            four_cc(code)
        ));
    }
    if layout.bits > 8 && !deep_textures {
        return Err("this GPU does not sample 16-bit textures".into());
    }
    // SAFETY: as above.
    let size = |plane| unsafe {
        (
            (cv.plane_width)(buffer, plane) as u32,
            (cv.plane_height)(buffer, plane) as u32,
        )
    };
    let (luma, chroma) = (size(0), size(1));
    let (sx, sy) = layout.chroma_shift;
    let expected_chroma = (
        shape.width.div_ceil(1 << sx),
        shape.height.div_ceil(1 << sy),
    );
    if luma != (shape.width, shape.height) || chroma != expected_chroma {
        return Err(format!(
            "the buffer is {}x{}, the stream {}x{}",
            luma.0, luma.1, shape.width, shape.height
        ));
    }
    // SAFETY: a non-null result is the IOSurface behind `buffer`, alive
    // while `buffer` is; nothing is done with the reference but lending
    // it to Metal below.
    let io_surface =
        unsafe { io_surface.as_ref() }.ok_or("the buffer is not backed by an IOSurface")?;

    let deep = layout.bits > 8;
    let (luma_texel, chroma_texel) = match deep {
        false => (
            (wgpu::TextureFormat::R8Unorm, MTLPixelFormat::R8Unorm),
            (wgpu::TextureFormat::Rg8Unorm, MTLPixelFormat::RG8Unorm),
        ),
        true => (
            (wgpu::TextureFormat::R16Unorm, MTLPixelFormat::R16Unorm),
            (wgpu::TextureFormat::Rg16Unorm, MTLPixelFormat::RG16Unorm),
        ),
    };
    // SAFETY: the hal device is borrowed for the two texture creations
    // only; Metal's device object is thread-safe.
    let hal = unsafe { device.as_hal::<wgpu::hal::api::Metal>() }
        .ok_or("the video output does not draw with Metal")?;
    let metal: &ProtocolObject<dyn MTLDevice> = hal.raw_device();
    let plane = |index: usize, (width, height): (u32, u32), (texel, metal_texel)| {
        let texture = plane_texture(metal, io_surface, index, width, height, metal_texel)
            .ok_or("Metal refused a texture over the buffer")?;
        Ok::<_, String>(wrap(device, texture, texel, width, height))
    };
    Ok(Biplanar {
        luma: plane(0, luma, luma_texel)?,
        chroma: plane(1, chroma, chroma_texel)?,
        bits: layout.bits,
        pin: Some(Box::new(surface.clone())),
    })
}

/// A Metal texture whose storage is plane `plane` of `io_surface`.
fn plane_texture(
    device: &ProtocolObject<dyn MTLDevice>,
    io_surface: &IoSurface,
    plane: usize,
    width: u32,
    height: u32,
    texel: MTLPixelFormat,
) -> Option<Retained<ProtocolObject<dyn MTLTexture>>> {
    let descriptor = MTLTextureDescriptor::new();
    descriptor.setPixelFormat(texel);
    descriptor.setUsage(MTLTextureUsage::ShaderRead);
    // SAFETY: a 2D texture description with the plane's own non-zero
    // size (checked against the stream's by the caller).
    unsafe {
        descriptor.setWidth(width as usize);
        descriptor.setHeight(height as usize);
    }
    // SAFETY: `-[MTLDevice newTextureWithDescriptor:iosurface:plane:]`
    // with the argument types of its declaration in MTLDevice.h. It
    // returns a new texture the caller owns (or nil), and the texture
    // retains the IOSurface it reads from.
    unsafe {
        msg_send![
            device,
            newTextureWithDescriptor: &*descriptor,
            iosurface: io_surface,
            plane: plane,
        ]
    }
}

/// Hand a Metal texture to wgpu as a texture that can only be sampled.
fn wrap(
    device: &wgpu::Device,
    texture: Retained<ProtocolObject<dyn MTLTexture>>,
    format: wgpu::TextureFormat,
    width: u32,
    height: u32,
) -> wgpu::Texture {
    let size = wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };
    // SAFETY: `texture` was created on the Metal device behind `device`
    // as a 2D, single-level texture of exactly this format and size,
    // and its contents are defined (the decoded picture), which is what
    // wgpu requires of a texture it did not create itself.
    unsafe {
        let raw = wgpu::hal::metal::Device::texture_from_raw(
            texture,
            format,
            MTLTextureType::Type2D,
            1,
            1,
            wgpu::hal::CopyExtent {
                width,
                height,
                depth: 1,
            },
        );
        device.create_texture_from_hal::<wgpu::hal::api::Metal>(
            raw,
            &wgpu::TextureDescriptor {
                label: Some("decoder-plane"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_two_plane_buffers_have_a_layout() {
        let code = |s: &[u8; 4]| u32::from_be_bytes(*s);
        assert_eq!(
            layout_of(code(b"420v")),
            Some(Layout {
                bits: 8,
                chroma_shift: (1, 1)
            })
        );
        assert_eq!(layout_of(code(b"420f")), layout_of(code(b"420v")));
        assert_eq!(
            layout_of(code(b"x422")),
            Some(Layout {
                bits: 10,
                chroma_shift: (1, 0)
            })
        );
        // Three planes, packed, grey, 16-bit, RGB: all read back.
        for other in [b"y420", b"2vuy", b"L008", b"sv22", b"BGRA"] {
            assert_eq!(layout_of(code(other)), None, "{other:?}");
        }
        assert_eq!(four_cc(code(b"x420")), "x420");
        assert_eq!(four_cc(7), "????");
    }

    #[test]
    fn the_label_must_describe_the_buffer() {
        use PixelFormat as P;
        let code = |s: &[u8; 4]| u32::from_be_bytes(*s);
        for (label, buffer) in [
            (P::Yuv420P, b"420v"),
            (P::YuvJ420P, b"420f"),
            (P::Yuv422P, b"422v"),
            (P::Yuv444P10Le, b"x444"),
            (P::Yuv420P10Le, b"x420"),
        ] {
            assert_eq!(layout_of_label(label), layout_of(code(buffer)), "{label:?}");
        }
        // Decoded at 4:4:4 and re-sampled by the read-back.
        assert_ne!(layout_of_label(P::Yuv411P), layout_of(code(b"444v")));
        assert_ne!(layout_of_label(P::Yuv420P), layout_of(code(b"x420")));
        assert_eq!(layout_of_label(P::Bgra), None);
        assert_eq!(layout_of_label(P::Yuv420P12Le), None);
    }
}
