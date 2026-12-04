use gdk_pixbuf::Pixbuf;
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

pub(crate) const MAX_ICON_FILE_BYTES: u64 = 4 * 1024 * 1024;
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

pub(crate) fn clamp_icon_size(target_size: i32, default: i32) -> i32 {
    if target_size <= 0 { default } else { target_size }.clamp(1, 512)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawIconPixmap {
    pub width: i32,
    pub height: i32,
    pub pixels: Vec<u8>,
}

/// Verify that extracted bytes start with known safe image magic signatures (PNG, ICO, SVG/XML).
pub(crate) fn has_valid_image_magic(bytes: &[u8]) -> bool {
    if bytes.starts_with(PNG_MAGIC) || bytes.starts_with(&[0x00, 0x00, 0x01, 0x00]) {
        return true;
    }
    let prefix = &bytes[..bytes.len().min(512)];
    let head = match std::str::from_utf8(prefix) {
        Ok(s) => s,
        Err(e) if e.valid_up_to() > 0 => std::str::from_utf8(&prefix[..e.valid_up_to()]).unwrap_or(""),
        Err(_) => return false,
    };
    let trimmed = head.trim_start_matches('\u{feff}').trim_start();
    trimmed.starts_with("<svg") || trimmed.starts_with("<?xml")
}

/// Find the non-transparent bounding box in a pixbuf to crop empty borders.
pub fn find_non_transparent_bbox(pb: &Pixbuf) -> (i32, i32, i32, i32) {
    let w = pb.width();
    let h = pb.height();
    if w <= 0 || h <= 0 || !pb.has_alpha() {
        return (0, 0, (w - 1).max(0), (h - 1).max(0));
    }

    let n_channels = pb.n_channels() as usize;
    let rowstride = pb.rowstride() as usize;
    let pixel_bytes = pb.read_pixel_bytes();
    let pixels = pixel_bytes.as_ref();

    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = -1;
    let mut max_y = -1;

    for y in 0..h {
        let row_start = (y as usize) * rowstride;
        for x in 0..w {
            let offset = row_start + (x as usize) * n_channels;
            if offset + 3 < pixels.len() {
                let alpha = pixels[offset + 3];
                if alpha > 10 {
                    if x < min_x {
                        min_x = x;
                    }
                    if x > max_x {
                        max_x = x;
                    }
                    if y < min_y {
                        min_y = y;
                    }
                    if y > max_y {
                        max_y = y;
                    }
                }
            }
        }
    }

    if max_x >= min_x && max_y >= min_y {
        (min_x, min_y, max_x, max_y)
    } else {
        (0, 0, (w - 1).max(0), (h - 1).max(0))
    }
}

/// Scale and center a pixbuf into a square of exact dimension `target_size`,
/// trimming excess transparent margins.
pub fn normalize_pixbuf_to_size(pb: Pixbuf, target_size: i32) -> Pixbuf {
    let w = pb.width();
    let h = pb.height();
    if w <= 0 || h <= 0 || target_size <= 0 {
        return pb;
    }

    let (min_x, min_y, max_x, max_y) = find_non_transparent_bbox(&pb);
    let (crop_x, crop_y, crop_w, crop_h) = if max_x >= min_x && max_y >= min_y {
        let cw = (max_x - min_x + 1).max(1);
        let ch = (max_y - min_y + 1).max(1);
        (min_x, min_y, cw, ch)
    } else {
        (0, 0, w, h)
    };

    let cropped = if crop_x == 0 && crop_y == 0 && crop_w == w && crop_h == h {
        pb
    } else {
        pb.new_subpixbuf(crop_x, crop_y, crop_w, crop_h)
    };

    let glyph_max = if target_size >= 16 {
        target_size - 2
    } else {
        target_size
    };
    let cw = cropped.width();
    let ch = cropped.height();

    let (scaled_w, scaled_h) = if cw >= ch {
        let sw = glyph_max;
        let sh = ((ch as f64 / cw as f64) * glyph_max as f64).round().max(1.0) as i32;
        (sw, sh)
    } else {
        let sh = glyph_max;
        let sw = ((cw as f64 / ch as f64) * glyph_max as f64).round().max(1.0) as i32;
        (sw, sh)
    };

    let scaled = cropped
        .scale_simple(scaled_w, scaled_h, gdk_pixbuf::InterpType::Bilinear)
        .unwrap_or(cropped);
    let actual_w = scaled.width().min(target_size);
    let actual_h = scaled.height().min(target_size);

    if let Some(canvas) = Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, true, 8, target_size, target_size) {
        canvas.fill(0x00000000);
        let offset_x = (target_size - actual_w) / 2;
        let offset_y = (target_size - actual_h) / 2;
        scaled.copy_area(0, 0, actual_w, actual_h, &canvas, offset_x, offset_y);
        canvas
    } else {
        scaled
    }
}

/// Convert ARGB32 raw byte streams (e.g. from StatusNotifierItem D-Bus) to a `Pixbuf`.
pub fn pixmap_to_pixbuf(pixmaps: &[RawIconPixmap]) -> Option<Pixbuf> {
    const MAX_DIM: i32 = 512;
    if pixmaps.is_empty() {
        return None;
    }

    // Pick largest area within caps (not just width).
    let best = pixmaps
        .iter()
        .filter(|p| p.width > 0 && p.height > 0 && p.width <= MAX_DIM && p.height <= MAX_DIM)
        .max_by_key(|p| (p.width as u64) * (p.height as u64))?;

    if best.pixels.is_empty() {
        return None;
    }

    let expected_len = match (best.width as u64)
        .checked_mul(best.height as u64)
        .and_then(|n| n.checked_mul(4))
    {
        Some(n) if n <= (isize::MAX as u64) && n == best.pixels.len() as u64 => n as usize,
        _ => {
            log_debug!(
                "icon",
                "Rejecting pixmap {}x{} (len {})",
                best.width,
                best.height,
                best.pixels.len()
            );
            return None;
        }
    };
    let mut rgba = Vec::with_capacity(expected_len);
    for &[a, r, g, b] in best.pixels.as_chunks::<4>().0 {
        rgba.push(r);
        rgba.push(g);
        rgba.push(b);
        rgba.push(a);
    }

    if rgba.len() != expected_len {
        return None;
    }

    Some(Pixbuf::from_mut_slice(
        rgba,
        gdk_pixbuf::Colorspace::Rgb,
        true,
        8,
        best.width,
        best.height,
        best.width * 4,
    ))
}

fn png_ihdr_dimensions(png_bytes: &[u8]) -> Option<(u32, u32)> {
    // 8-byte signature + 4-byte len + 4-byte "IHDR" + 4-byte width + 4-byte height = 24 bytes
    if png_bytes.len() < 24 || !png_bytes.starts_with(PNG_MAGIC) || &png_bytes[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([png_bytes[16], png_bytes[17], png_bytes[18], png_bytes[19]]);
    let h = u32::from_be_bytes([png_bytes[20], png_bytes[21], png_bytes[22], png_bytes[23]]);
    Some((w, h))
}

/// Decode PNG bytes via Cairo `libpng16` without pre-scaling to `target_size`,
/// so `normalize_pixbuf_to_size` performs a single crop + scale pass.
pub(crate) fn decode_png_bytes_raw(png_bytes: &[u8]) -> Option<Pixbuf> {
    let (ihdr_w, ihdr_h) = png_ihdr_dimensions(png_bytes)?;
    if ihdr_w == 0 || ihdr_h == 0 || ihdr_w > 4096 || ihdr_h > 4096 {
        return None;
    }
    let mut cursor = std::io::Cursor::new(png_bytes);
    let mut surface = cairo::ImageSurface::create_from_png(&mut cursor).ok()?;
    let w = surface.width();
    let h = surface.height();
    let stride = surface.stride();
    if w <= 0 || h <= 0 || w > 4096 || h > 4096 || stride < w * 4 {
        return None;
    }
    let format = surface.format();
    if !matches!(format, cairo::Format::ARgb32 | cairo::Format::Rgb24) {
        return None;
    }
    let has_alpha = format == cairo::Format::ARgb32;
    let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
    {
        let data = surface.data().ok()?;
        for y in 0..h as usize {
            let row = &data[y * (stride as usize)..y * (stride as usize) + (w as usize) * 4];
            for &px in row.as_chunks::<4>().0 {
                let raw = u32::from_ne_bytes(px);
                let a = if has_alpha { ((raw >> 24) & 0xff) as u8 } else { 0xff };
                let r_pre = (raw >> 16) & 0xff;
                let g_pre = (raw >> 8) & 0xff;
                let b_pre = raw & 0xff;
                let (r, g, b) = if a == 0 {
                    (0, 0, 0)
                } else if a == 255 {
                    (r_pre as u8, g_pre as u8, b_pre as u8)
                } else {
                    let a32 = u32::from(a);
                    (
                        ((r_pre * 255 + a32 / 2) / a32).min(255) as u8,
                        ((g_pre * 255 + a32 / 2) / a32).min(255) as u8,
                        ((b_pre * 255 + a32 / 2) / a32).min(255) as u8,
                    )
                };
                rgba.push(r);
                rgba.push(g);
                rgba.push(b);
                rgba.push(a);
            }
        }
    }
    Some(Pixbuf::from_mut_slice(
        rgba,
        gdk_pixbuf::Colorspace::Rgb,
        true,
        8,
        w,
        h,
        w * 4,
    ))
}

/// Decode PNG bytes directly in-process via `cairo::ImageSurface::create_from_png` (`libpng16`),
/// completely bypassing `gdk-pixbuf`'s `libglycin` / `bwrap` sandboxed loader subprocesses and threads.
/// Safe to call from any thread even before `gdk::init`.
#[cfg(test)]
pub fn decode_png_bytes_to_pixbuf(png_bytes: &[u8], target_size: i32) -> Option<Pixbuf> {
    let pb = decode_png_bytes_raw(png_bytes)?;
    let w = pb.width();
    let h = pb.height();
    let size = clamp_icon_size(target_size, 32);
    if w > size || h > size {
        let (sw, sh) = if w >= h {
            (size, ((h as f64 / w as f64) * size as f64).round().max(1.0) as i32)
        } else {
            (((w as f64 / h as f64) * size as f64).round().max(1.0) as i32, size)
        };
        pb.scale_simple(sw, sh, gdk_pixbuf::InterpType::Bilinear).or(Some(pb))
    } else {
        Some(pb)
    }
}

/// Render a clean, lightweight fallback application icon (`Pixbuf`) in-process
/// without touching `GtkIconTheme` or `libglycin`.
pub fn fallback_executable_pixbuf(target_size: i32) -> Option<Pixbuf> {
    static FALLBACK_ICON_PNG: std::sync::OnceLock<Option<Vec<u8>>> = std::sync::OnceLock::new();
    let cached_bytes = FALLBACK_ICON_PNG.get_or_init(|| {
        let png_path = crate::icon::desktop::resolve_xdg_png_icon("application-x-executable")?;
        let meta = fs::metadata(&png_path).ok()?;
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_ICON_FILE_BYTES {
            return None;
        }
        fs::read(&png_path).ok()
    });
    let size = clamp_icon_size(target_size, 32);
    if let Some(bytes) = cached_bytes.as_deref() {
        if let Some(pb) = decode_png_bytes_raw(bytes) {
            return Some(normalize_pixbuf_to_size(pb, size));
        }
    }
    let tile_size = size.max(8);
    let pb = Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, true, 8, tile_size, tile_size)?;
    pb.fill(0x00000000);
    let pad = (tile_size / 6).max(1);
    let inner = (tile_size - pad * 2).max(2);
    if let Some(box_pb) = Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, true, 8, inner, inner) {
        // Subtle slate-grey rounded square tile (RGBA 0x6c7086d8)
        box_pb.fill(0x6c7086d8);
        box_pb.copy_area(0, 0, inner, inner, &pb, pad, pad);
    }
    Some(pb)
}

/// Peek only the 8-byte PNG header before deciding whether to read a file into memory.
#[cfg(test)]
pub(crate) fn has_png_file_header(path: &Path) -> bool {
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    let mut head = [0u8; 8];
    f.read_exact(&mut head).is_ok() && head == *PNG_MAGIC
}

/// Load a file into a `Pixbuf` suitable for normalizing at `target_size`, enforcing
/// `MAX_ICON_FILE_BYTES` (4 MB) and regular-file checks via a single file open.
/// Uses fast in-process Cairo `libpng16` decoding for PNGs so `libglycin` is never spawned.
pub(crate) fn load_file_pixbuf_fast(path: &Path, target_size: i32) -> Option<Pixbuf> {
    let size = clamp_icon_size(target_size, 32);
    let f = fs::File::open(path).ok()?;
    let meta = f.metadata().ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_ICON_FILE_BYTES {
        return None;
    }
    let mut bytes = Vec::with_capacity(meta.len().min(MAX_ICON_FILE_BYTES) as usize);
    if f.take(MAX_ICON_FILE_BYTES + 1).read_to_end(&mut bytes).is_ok()
        && bytes.len() as u64 <= MAX_ICON_FILE_BYTES
        && bytes.starts_with(PNG_MAGIC)
    {
        if let Some(pb) = decode_png_bytes_raw(&bytes) {
            return Some(pb);
        }
    }
    Pixbuf::from_file_at_scale(path, size, size, true).ok()
}

type NormalizedCacheKey = (PathBuf, u64, Option<SystemTime>, i32);

struct NormalizedIconCache {
    entries: HashMap<NormalizedCacheKey, glib::Bytes>,
    total_bytes: usize,
}

impl NormalizedIconCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            total_bytes: 0,
        }
    }
}

fn normalized_icon_cache() -> &'static Mutex<NormalizedIconCache> {
    static CACHE: OnceLock<Mutex<NormalizedIconCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(NormalizedIconCache::new()))
}

fn tight_rgba_bytes(pb: &Pixbuf, size: i32) -> glib::Bytes {
    let stride = pb.rowstride() as usize;
    let row_bytes = (size as usize) * 4;
    let raw = pb.read_pixel_bytes();
    if stride == row_bytes && raw.len() == row_bytes * (size as usize) {
        return raw;
    }
    let slice = raw.as_ref();
    let mut packed = Vec::with_capacity(row_bytes * (size as usize));
    for y in 0..size as usize {
        let start = y * stride;
        let end = start + row_bytes;
        if end <= slice.len() {
            packed.extend_from_slice(&slice[start..end]);
        }
    }
    glib::Bytes::from_owned(packed)
}

/// Load and normalize an icon file to `(size, size)` using a bounded, byte-budgeted
/// RGBA cache keyed by `(path, len, mtime, size)`.
pub(crate) fn load_normalized_file_pixbuf_cached(path: &Path, target_size: i32) -> Option<Pixbuf> {
    const MAX_ENTRIES: usize = 256;
    const MAX_BYTES: usize = 8 * 1024 * 1024;

    let size = clamp_icon_size(target_size, 32);
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_ICON_FILE_BYTES {
        return None;
    }
    let key: NormalizedCacheKey = (path.to_path_buf(), meta.len(), meta.modified().ok(), size);

    {
        let cache = crate::util::lock(normalized_icon_cache());
        if let Some(bytes) = cache.entries.get(&key) {
            return Some(Pixbuf::from_bytes(
                bytes,
                gdk_pixbuf::Colorspace::Rgb,
                true,
                8,
                size,
                size,
                size * 4,
            ));
        }
    }

    let raw = load_file_pixbuf_fast(path, size)?;
    let norm = normalize_pixbuf_to_size(raw, size);
    if norm.width() == size && norm.height() == size && norm.has_alpha() && norm.n_channels() == 4 {
        let bytes = tight_rgba_bytes(&norm, size);
        let byte_len = bytes.len();
        if byte_len <= MAX_BYTES {
            let mut cache = crate::util::lock(normalized_icon_cache());
            if cache.entries.len() >= MAX_ENTRIES || cache.total_bytes.saturating_add(byte_len) > MAX_BYTES {
                cache.entries.clear();
                cache.total_bytes = 0;
            }
            if let std::collections::hash_map::Entry::Vacant(e) = cache.entries.entry(key) {
                e.insert(bytes);
                cache.total_bytes += byte_len;
            }
        }
    }
    Some(norm)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::icon::tests_common::TestTempDir;

    #[test]
    fn test_pixmap_rejects_oversize() {
        let huge = RawIconPixmap {
            width: 99999,
            height: 99999,
            pixels: vec![0; 16],
        };
        assert!(pixmap_to_pixbuf(&[huge]).is_none());
        let mismatch = RawIconPixmap {
            width: 2,
            height: 2,
            pixels: vec![0; 4],
        };
        assert!(pixmap_to_pixbuf(&[mismatch]).is_none());
    }

    #[test]
    fn test_normalize_pixbuf_to_size() {
        let pb = Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, true, 8, 48, 48).unwrap();
        let normalized = normalize_pixbuf_to_size(pb, 22);
        assert_eq!(normalized.width(), 22);
        assert_eq!(normalized.height(), 22);
    }

    #[test]
    fn test_pixmap_to_pixbuf_conversion() {
        let raw = RawIconPixmap {
            width: 2,
            height: 2,
            // ARGB32 format: A=255, R=100, G=150, B=200
            pixels: vec![
                255, 100, 150, 200, 255, 100, 150, 200, 255, 100, 150, 200, 255, 100, 150, 200,
            ],
        };
        let pb = pixmap_to_pixbuf(&[raw]);
        assert!(pb.is_some());
        let pb = pb.unwrap();
        assert_eq!(pb.width(), 2);
        assert_eq!(pb.height(), 2);
    }

    #[test]
    fn test_find_non_transparent_bbox() {
        let pb = Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, true, 8, 10, 10).unwrap();
        pb.fill(0x00000000);
        let (min_x, min_y, max_x, max_y) = find_non_transparent_bbox(&pb);
        assert_eq!((min_x, min_y, max_x, max_y), (0, 0, 9, 9));
    }

    #[test]
    fn test_decode_rgb24_png_via_cairo() {
        let surf = cairo::ImageSurface::create(cairo::Format::Rgb24, 16, 16).unwrap();
        let ctx = cairo::Context::new(&surf).unwrap();
        ctx.set_source_rgb(0.8, 0.2, 0.4);
        ctx.paint().unwrap();
        let mut png_bytes = Vec::new();
        surf.write_to_png(&mut png_bytes).unwrap();

        let pb = decode_png_bytes_to_pixbuf(&png_bytes, 16).expect("Rgb24 PNG must decode via cairo fast path");
        assert_eq!(pb.width(), 16);
        assert_eq!(pb.height(), 16);
        assert!(pb.has_alpha());
        let px = pb.read_pixel_bytes();
        let stride = pb.rowstride() as usize;
        let offset = 8 * stride + 8 * 4;
        assert!(px.as_ref()[offset] > 180, "Red channel must decode accurately");
        assert_eq!(px.as_ref()[offset + 3], 255, "Opaque alpha expected");
    }

    #[test]
    fn test_load_file_pixbuf_fast_rejects_oversize_file() {
        let temp_dir = TestTempDir::new("oversize_file");
        let huge_file = temp_dir.join("huge.png");
        {
            let f = std::fs::File::create(&huge_file).unwrap();
            f.set_len(MAX_ICON_FILE_BYTES + 1024).unwrap();
        }
        let res = load_file_pixbuf_fast(&huge_file, 32);
        assert!(
            res.is_none(),
            "Oversized icon file (> 4MB) must be rejected without falling through"
        );
    }

    #[test]
    fn test_has_png_file_header_and_crop_preserves_alpha() {
        let temp_dir = TestTempDir::new("png_hdr");
        let png_path = temp_dir.join("a.png");
        let surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 8, 8).unwrap();
        let mut png_bytes = Vec::new();
        surf.write_to_png(&mut png_bytes).unwrap();
        std::fs::write(&png_path, &png_bytes).unwrap();

        let svg_path = temp_dir.join("b.svg");
        std::fs::write(
            &svg_path,
            b"<svg xmlns='http://www.w3.org/2000/svg' width='16' height='16'/>",
        )
        .unwrap();

        assert!(has_png_file_header(&png_path));
        assert!(!has_png_file_header(&svg_path));

        // Non-transparent corner crop via subpixbuf yields target dimensions cleanly.
        let pb = Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, true, 8, 32, 32).unwrap();
        pb.fill(0x00000000);
        let dot = Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, true, 8, 8, 8).unwrap();
        dot.fill(0xff0000ff);
        dot.copy_area(4, 4, 4, 4, &pb, 20, 20);
        let norm = normalize_pixbuf_to_size(pb, 24);
        assert_eq!((norm.width(), norm.height()), (24, 24));
    }

    #[test]
    fn test_has_valid_image_magic_handles_multibyte_utf8_at_512_boundary() {
        // UTF-8 BOM + <svg>
        let mut bom_svg = Vec::from("\u{feff}<svg width='16' height='16'/>");
        assert!(has_valid_image_magic(&bom_svg));

        // 512-byte cutoff lands mid-multibyte char inside leading XML comment
        let mut pad_svg = String::from("<?xml version='1.0'?><!-- ");
        while pad_svg.len() < 511 {
            pad_svg.push('a');
        }
        pad_svg.push('é'); // 2 bytes: starts at 511, ends at 513 -> &[..512] splits 'é'!
        pad_svg.push_str(" --><svg/>");
        bom_svg = pad_svg.into_bytes();
        assert!(has_valid_image_magic(&bom_svg));
    }

    #[test]
    fn test_decode_png_rejects_oversized_ihdr_dimensions_before_alloc() {
        // Minimal PNG signature + IHDR chunk claiming 32768x32768 without allocating a 4GB Cairo surface.
        let mut fake_png = Vec::new();
        fake_png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        fake_png.extend_from_slice(&13u32.to_be_bytes());
        fake_png.extend_from_slice(b"IHDR");
        fake_png.extend_from_slice(&32768u32.to_be_bytes());
        fake_png.extend_from_slice(&32768u32.to_be_bytes());
        fake_png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
        assert!(decode_png_bytes_to_pixbuf(&fake_png, 32).is_none());
    }

    #[test]
    fn test_fallback_executable_pixbuf_handles_zero_size() {
        let pb = fallback_executable_pixbuf(0).expect("fallback must succeed");
        assert_eq!((pb.width(), pb.height()), (32, 32));
    }

    #[test]
    fn test_normalized_icon_cache_hit_and_invalidation_on_file_change() {
        let temp_dir = TestTempDir::new("pixbuf_cache");
        let icon_path = temp_dir.join("app.png");

        let write_solid = |r: f64, g: f64, b: f64, dim: i32| {
            let surf = cairo::ImageSurface::create(cairo::Format::ARgb32, dim, dim).unwrap();
            let ctx = cairo::Context::new(&surf).unwrap();
            ctx.set_source_rgba(r, g, b, 1.0);
            ctx.paint().unwrap();
            let mut f = std::fs::File::create(&icon_path).unwrap();
            surf.write_to_png(&mut f).unwrap();
        };

        let center_offset = (12 * 24 + 12) * 4;

        write_solid(1.0, 0.0, 0.0, 24);
        let pb1 = load_normalized_file_pixbuf_cached(&icon_path, 24).expect("first load");
        assert_eq!(pb1.read_pixel_bytes().as_ref()[center_offset], 255); // Red

        // Second load hits cache
        let pb2 = load_normalized_file_pixbuf_cached(&icon_path, 24).expect("cached load");
        assert_eq!(pb2.read_pixel_bytes().as_ref()[center_offset], 255);

        // Overwrite with blue at different dimensions -> invalidates by (len, mtime)
        write_solid(0.0, 0.0, 1.0, 40);
        let pb3 = load_normalized_file_pixbuf_cached(&icon_path, 24).expect("reloaded after change");
        let px = pb3.read_pixel_bytes();
        assert_eq!(
            px.as_ref()[center_offset + 2],
            255,
            "Expected blue channel after file change"
        );
    }
}
