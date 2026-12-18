//! Image decoding for the preview.
//!
//! Common formats (PNG, JPEG, GIF, BMP, WebP, ICO) go through the `image`
//! crate. Everything else Windows can open (TIFF, HEIC/HEIF, AVIF, JPEG XR,
//! camera RAW, ...) goes through the Windows Imaging Component (WIC), the same
//! decoders the Photos app uses, so nothing extra has to be shipped. Both
//! paths turn photos upright using their EXIF orientation.

use eframe::egui;
use std::path::Path;

/// Formats decoded by the `image` crate.
const CRATE_EXT: &[&str] = &["png", "jpg", "jpeg", "jpe", "jfif", "gif", "bmp", "webp", "ico"];
/// Extra formats handed to Windows' decoders. (HEIC/AVIF need the free
/// "HEIF/AV1 Image Extensions" from the Store, which most PCs already have.)
const WIC_EXT: &[&str] = &[
    "tif", "tiff", "heic", "heif", "hif", "avif", "jxr", "wdp", "hdp", "dds", "dng", "cr2", "cr3", "nef", "nrw", "arw", "orf", "rw2",
    "raf", "pef", "srw",
];

pub fn is_image(p: &Path) -> bool {
    let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    CRATE_EXT.contains(&ext.as_str()) || WIC_EXT.contains(&ext.as_str())
}

/// Decodes `p`, upright, scaled down so neither side exceeds `max_side`.
/// Returns the image and the original (upright) size in pixels.
pub fn decode(p: &Path, max_side: u32) -> Result<(egui::ColorImage, (u32, u32)), String> {
    let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if CRATE_EXT.contains(&ext.as_str()) {
        match decode_with_crate(p, max_side) {
            Ok(r) => return Ok(r),
            // Wrong extension or an odd variant: let Windows have a go.
            Err(e) => return decode_with_wic(p, max_side).map_err(|_| e),
        }
    }
    decode_with_wic(p, max_side)
}

fn decode_with_crate(p: &Path, max_side: u32) -> Result<(egui::ColorImage, (u32, u32)), String> {
    use image::ImageDecoder;
    let reader = image::ImageReader::open(p)
        .map_err(|e| e.to_string())?
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let mut decoder = reader.into_decoder().map_err(|e| format!("Cannot decode image: {e}"))?;
    let orientation = decoder.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = image::DynamicImage::from_decoder(decoder).map_err(|e| format!("Cannot decode image: {e}"))?;
    img.apply_orientation(orientation);
    let orig = (img.width(), img.height());
    if img.width() > max_side || img.height() > max_side {
        img = img.thumbnail(max_side, max_side);
    }
    let rgba = img.to_rgba8();
    let size = [rgba.width() as usize, rgba.height() as usize];
    Ok((egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()), orig))
}

#[cfg(windows)]
fn decode_with_wic(p: &Path, max_side: u32) -> Result<(egui::ColorImage, (u32, u32)), String> {
    use windows::Win32::Foundation::GENERIC_READ;
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
    use windows::core::{HSTRING, Interface};

    let run = || -> windows::core::Result<(egui::ColorImage, (u32, u32))> {
        // SAFETY: COM init for this (background) thread; calling it twice is harmless.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let decoder =
                factory.CreateDecoderFromFilename(&HSTRING::from(p.as_os_str()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)?;
            let frame = decoder.GetFrame(0)?;

            // Turn photos upright (EXIF orientation, via the format-neutral photo property).
            let transform = frame
                .GetMetadataQueryReader()
                .ok()
                .and_then(|q| {
                    let mut v = windows::Win32::System::Com::StructuredStorage::PROPVARIANT::default();
                    q.GetMetadataByName(windows::core::w!("System.Photo.Orientation"), &mut v).ok()?;
                    let inner = &v.Anonymous.Anonymous;
                    let o = (inner.vt == windows::Win32::System::Variant::VT_UI2).then(|| inner.Anonymous.uiVal);
                    // PROPVARIANT doesn't free itself on drop (windows 0.101+); a malformed file
                    // could hold a string or blob here.
                    let _ = windows::Win32::System::Com::StructuredStorage::PropVariantClear(&mut v);
                    o
                })
                .map(|o| match o {
                    2 => WICBitmapTransformFlipHorizontal,
                    3 => WICBitmapTransformRotate180,
                    4 => WICBitmapTransformFlipVertical,
                    5 => WICBitmapTransformOptions(WICBitmapTransformRotate90.0 | WICBitmapTransformFlipHorizontal.0),
                    6 => WICBitmapTransformRotate90,
                    7 => WICBitmapTransformOptions(WICBitmapTransformRotate270.0 | WICBitmapTransformFlipHorizontal.0),
                    8 => WICBitmapTransformRotate270,
                    _ => WICBitmapTransformRotate0,
                })
                .unwrap_or(WICBitmapTransformRotate0);
            let mut source: IWICBitmapSource = frame.cast()?;
            if transform != WICBitmapTransformRotate0 {
                let rot = factory.CreateBitmapFlipRotator()?;
                rot.Initialize(&source, transform)?;
                source = rot.cast()?;
            }

            let (mut w, mut h) = (0u32, 0u32);
            source.GetSize(&mut w, &mut h)?;
            let orig = (w, h);
            if w > max_side || h > max_side {
                let k = max_side as f64 / w.max(h) as f64;
                let (nw, nh) = (((w as f64 * k) as u32).max(1), ((h as f64 * k) as u32).max(1));
                let scaler = factory.CreateBitmapScaler()?;
                scaler.Initialize(&source, nw, nh, WICBitmapInterpolationModeFant)?;
                source = scaler.cast()?;
                (w, h) = (nw, nh);
            }
            let conv = factory.CreateFormatConverter()?;
            conv.Initialize(
                &source,
                &GUID_WICPixelFormat32bppRGBA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )?;
            let mut buf = vec![0u8; w as usize * h as usize * 4];
            conv.CopyPixels(std::ptr::null(), w * 4, &mut buf)?;
            Ok((egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &buf), orig))
        }
    };
    run().map_err(|e| {
        let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        if e.code().0 as u32 == 0x88982F50 {
            // WINCODEC_ERR_COMPONENTNOTFOUND: no decoder installed for this format.
            match ext.as_str() {
                "heic" | "heif" | "hif" => "Install “HEIF Image Extensions” from the Microsoft Store to preview HEIC photos".into(),
                "avif" => "Install “AV1 Video Extension” from the Microsoft Store to preview AVIF images".into(),
                _ => format!("Windows has no decoder for .{ext} files"),
            }
        } else {
            format!("Cannot decode image: {}", e.message())
        }
    })
}

#[cfg(not(windows))]
fn decode_with_wic(_p: &Path, _max_side: u32) -> Result<(egui::ColorImage, (u32, u32)), String> {
    Err("Unsupported image format".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("ff_img_{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d.join(name)
    }

    #[test]
    fn decodes_and_downscales_png() {
        let p = temp("wide.png");
        image::RgbaImage::from_pixel(400, 100, image::Rgba([10, 20, 30, 255]))
            .save(&p)
            .unwrap();
        let (img, orig) = decode(&p, 200).unwrap();
        assert_eq!(orig, (400, 100));
        assert_eq!(img.resolution(), [200, 50]);
    }

    /// TIFF isn't compiled into the `image` crate here, so this goes through Windows (WIC).
    #[cfg(windows)]
    #[test]
    fn decodes_tiff_through_windows() {
        let p = temp("photo.tiff");
        // Minimal uncompressed 2x1 RGB TIFF (little endian).
        let mut t: Vec<u8> = b"II*\0\x08\0\0\0".to_vec();
        let entries: [(u16, u16, u32, u32); 9] = [
            (256, 3, 1, 2),   // width
            (257, 3, 1, 1),   // height
            (258, 3, 1, 8),   // bits per sample (one value is accepted by WIC)
            (259, 3, 1, 1),   // no compression
            (262, 3, 1, 2),   // RGB
            (273, 4, 1, 122), // strip offset
            (277, 3, 1, 3),   // samples per pixel
            (278, 3, 1, 1),   // rows per strip
            (279, 4, 1, 6),   // strip byte count
        ];
        t.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for (tag, ty, n, v) in entries {
            t.extend_from_slice(&tag.to_le_bytes());
            t.extend_from_slice(&ty.to_le_bytes());
            t.extend_from_slice(&n.to_le_bytes());
            t.extend_from_slice(&v.to_le_bytes());
        }
        t.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(t.len(), 122);
        t.extend_from_slice(&[255, 0, 0, 0, 0, 255]); // red, blue
        std::fs::write(&p, &t).unwrap();
        let (img, orig) = decode(&p, 100).unwrap();
        assert_eq!(orig, (2, 1));
        assert_eq!(img.pixels()[0], egui::Color32::from_rgb(255, 0, 0));
        assert_eq!(img.pixels()[1], egui::Color32::from_rgb(0, 0, 255));
    }
}
