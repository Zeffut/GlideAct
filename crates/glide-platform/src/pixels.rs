//! Pure pixel-format helpers shared by screenshot backends.

/// Byte offsets of R, G, B inside one 32-bit pixel for a `CGBitmapInfo`.
pub fn pixel_order(bitmap_info: u32) -> [usize; 3] {
    const BYTE_ORDER_MASK: u32 = 0x7000;
    const ORDER_32_LITTLE: u32 = 2 << 12;
    let alpha = bitmap_info & 0x1F;
    // PremultipliedFirst(2), First(4), NoneSkipFirst(6): alpha precedes RGB.
    let alpha_first = matches!(alpha, 2 | 4 | 6);
    let little = bitmap_info & BYTE_ORDER_MASK == ORDER_32_LITTLE;
    match (little, alpha_first) {
        (true, true) => [2, 1, 0],   // BGRA in memory (the usual screen format)
        (true, false) => [3, 2, 1],  // ABGR
        (false, true) => [1, 2, 3],  // ARGB
        (false, false) => [0, 1, 2], // RGBA
    }
}

/// Scale (w, h) so the longest side is at most `max_side`, keeping aspect.
pub fn fit(w: u32, h: u32, max_side: u32) -> (u32, u32) {
    let longest = w.max(h);
    if max_side == 0 || longest <= max_side {
        return (w, h);
    }
    let k = max_side as f64 / longest as f64;
    (
        ((w as f64 * k).round() as u32).max(1),
        ((h as f64 * k).round() as u32).max(1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitmap_orders() {
        // kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little → BGRA.
        assert_eq!(pixel_order(2 | (2 << 12)), [2, 1, 0]);
        // kCGImageAlphaNoneSkipFirst | 32Little.
        assert_eq!(pixel_order(6 | (2 << 12)), [2, 1, 0]);
        // kCGImageAlphaPremultipliedLast, default byte order → RGBA.
        assert_eq!(pixel_order(1), [0, 1, 2]);
        // AlphaFirst big-endian → ARGB.
        assert_eq!(pixel_order(4 | (4 << 12)), [1, 2, 3]);
    }

    #[test]
    fn fit_keeps_aspect() {
        assert_eq!(fit(2880, 1800, 1280), (1280, 800));
        assert_eq!(fit(1800, 2880, 1280), (800, 1280));
        assert_eq!(fit(1000, 500, 1280), (1000, 500));
        assert_eq!(fit(1000, 500, 0), (1000, 500));
        assert_eq!(fit(10000, 1, 100), (100, 1));
    }
}
