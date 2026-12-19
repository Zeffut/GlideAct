//! Display geometry and screenshots.

use super::ffi::*;
use crate::pixels::{fit, pixel_order};
use core_foundation::base::TCFType;
use core_foundation::data::CFData;
use glide_core::observation::{Point, Rect, ScreenInfo, Screenshot};
use glide_core::{Error, Result};
use image::codecs::jpeg::JpegEncoder;
use image::{ImageBuffer, Rgb};

const JPEG_QUALITY: u8 = 70;

fn to_rect(r: CGRect) -> Rect {
    Rect {
        x: r.origin.x,
        y: r.origin.y,
        w: r.size.width,
        h: r.size.height,
    }
}

/// Main display size (points) and backing scale.
pub fn screen_info() -> ScreenInfo {
    // SAFETY: plain queries; the display mode is released below.
    unsafe {
        let id = CGMainDisplayID();
        let bounds = CGDisplayBounds(id);
        let mut scale = 1.0;
        let mode = CGDisplayCopyDisplayMode(id);
        if !mode.is_null() {
            let w = CGDisplayModeGetWidth(mode);
            let pw = CGDisplayModeGetPixelWidth(mode);
            if w > 0 {
                scale = pw as f64 / w as f64;
            }
            CGDisplayModeRelease(mode);
        }
        ScreenInfo {
            width: bounds.size.width,
            height: bounds.size.height,
            scale,
        }
    }
}

/// Bounds of every active display, in global points.
pub fn display_bounds() -> Vec<Rect> {
    let mut ids = [0u32; 16];
    let mut count = 0u32;
    // SAFETY: buffer of 16 ids, count written by the callee.
    let err = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    if err != 0 {
        return Vec::new();
    }
    ids[..count as usize]
        .iter()
        .map(|&id| to_rect(unsafe { CGDisplayBounds(id) }))
        .collect()
}

/// Current pointer location.
pub fn cursor_position() -> Option<Point> {
    // SAFETY: CGEventCreate(NULL) returns a +1 event (or null), released by `Owned`.
    unsafe {
        let ev = Owned::from_create(CGEventCreate(std::ptr::null_mut()) as _)?;
        let p = CGEventGetLocation(ev.as_mut_ptr());
        Some(Point { x: p.x, y: p.y })
    }
}

/// Capture the main display, downscale so the longest side is at most
/// `max_side` pixels, and encode as JPEG.
pub fn screenshot(max_side: u32) -> Result<Screenshot> {
    let points_w = screen_info().width;
    // SAFETY: the image is released at the end of this block; the copied
    // CFData is owned by the `CFData` wrapper.
    let (w, h, bpr, info, data) = unsafe {
        let img = CGDisplayCreateImage(CGMainDisplayID());
        if img.is_null() {
            return Err(Error::Platform(
                "screen capture failed (is Screen Recording permission granted?)".into(),
            ));
        }
        let w = CGImageGetWidth(img);
        let h = CGImageGetHeight(img);
        let bpr = CGImageGetBytesPerRow(img);
        let bpp = CGImageGetBitsPerPixel(img);
        let info = CGImageGetBitmapInfo(img);
        let provider = CGImageGetDataProvider(img);
        let data = if provider.is_null() {
            std::ptr::null()
        } else {
            CGDataProviderCopyData(provider)
        };
        CGImageRelease(img);
        if data.is_null() || bpp != 32 {
            if !data.is_null() {
                drop(CFData::wrap_under_create_rule(data));
            }
            return Err(Error::Platform(format!(
                "unsupported screen pixel format ({bpp} bpp)"
            )));
        }
        (w, h, bpr, info, CFData::wrap_under_create_rule(data))
    };
    let bytes = data.bytes();
    if w == 0 || h == 0 || bytes.len() < bpr * h {
        return Err(Error::Platform("empty screen capture".into()));
    }
    let order = pixel_order(info);
    let full: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::from_fn(w as u32, h as u32, |x, y| {
        let o = y as usize * bpr + x as usize * 4;
        let px = &bytes[o..o + 4];
        Rgb([px[order[0]], px[order[1]], px[order[2]]])
    });
    let (ow, oh) = fit(w as u32, h as u32, max_side);
    let scaled = if (ow, oh) == (w as u32, h as u32) {
        full
    } else {
        image::imageops::thumbnail(&full, ow, oh)
    };
    let mut jpeg = Vec::with_capacity((ow * oh / 4) as usize);
    JpegEncoder::new_with_quality(&mut jpeg, JPEG_QUALITY)
        .encode_image(&scaled)
        .map_err(|e| Error::Platform(format!("jpeg encoding failed: {e}")))?;
    Ok(Screenshot {
        media_type: "image/jpeg".into(),
        data: jpeg,
        width: ow,
        height: oh,
        points_per_pixel: if ow > 0 { points_w / ow as f64 } else { 1.0 },
    })
}
