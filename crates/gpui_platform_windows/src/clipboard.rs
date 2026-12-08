use std::sync::LazyLock;

use anyhow::Result;
use itertools::Itertools;
use windows::Win32::{
    Foundation::{HANDLE, HGLOBAL},
    System::{
        DataExchange::{
            CloseClipboard, CountClipboardFormats, EmptyClipboard, EnumClipboardFormats,
            GetClipboardData, GetClipboardFormatNameW, OpenClipboard, RegisterClipboardFormatW,
            SetClipboardData,
        },
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
        Ole::{CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT},
    },
    UI::Shell::{DragQueryFileW, HDROP},
};
use windows::core::{Owned, PCWSTR};

use gpui::{
    ClipboardEntry, ClipboardItem, ClipboardString, ExternalPaths, Image, ImageFormat, hash,
};

const DRAGDROP_GET_FILES_COUNT: u32 = 0xFFFFFFFF;

static CLIPBOARD_HASH_FORMAT: LazyLock<u32> =
    LazyLock::new(|| register_clipboard_format(windows::core::w!("GPUI internal text hash")));
static CLIPBOARD_METADATA_FORMAT: LazyLock<u32> =
    LazyLock::new(|| register_clipboard_format(windows::core::w!("GPUI internal metadata")));
static CLIPBOARD_SVG_FORMAT: LazyLock<u32> =
    LazyLock::new(|| register_clipboard_format(windows::core::w!("image/svg+xml")));
static CLIPBOARD_GIF_FORMAT: LazyLock<u32> =
    LazyLock::new(|| register_clipboard_format(windows::core::w!("GIF")));
static CLIPBOARD_GIF_MIME_FORMAT: LazyLock<u32> =
    LazyLock::new(|| register_clipboard_format(windows::core::w!("image/gif")));
static CLIPBOARD_PNG_FORMAT: LazyLock<u32> =
    LazyLock::new(|| register_clipboard_format(windows::core::w!("PNG")));
static CLIPBOARD_PNG_MIME_FORMAT: LazyLock<u32> =
    LazyLock::new(|| register_clipboard_format(windows::core::w!("image/png")));
static CLIPBOARD_JPG_FORMAT: LazyLock<u32> =
    LazyLock::new(|| register_clipboard_format(windows::core::w!("JFIF")));
static CLIPBOARD_JPG_MIME_FORMAT: LazyLock<u32> =
    LazyLock::new(|| register_clipboard_format(windows::core::w!("image/jpeg")));
static CLIPBOARD_WEBP_MIME_FORMAT: LazyLock<u32> =
    LazyLock::new(|| register_clipboard_format(windows::core::w!("image/webp")));

/// Image clipboard formats ordered from highest fidelity / smallest payload
/// (compressed native formats like PNG) down to uncompressed DIB fallbacks.
static IMAGE_FORMAT_PRIORITY: LazyLock<Vec<(u32, ImageFormat)>> = LazyLock::new(|| {
    vec![
        (*CLIPBOARD_PNG_FORMAT, ImageFormat::Png),
        (*CLIPBOARD_PNG_MIME_FORMAT, ImageFormat::Png),
        (*CLIPBOARD_JPG_FORMAT, ImageFormat::Jpeg),
        (*CLIPBOARD_JPG_MIME_FORMAT, ImageFormat::Jpeg),
        (*CLIPBOARD_WEBP_MIME_FORMAT, ImageFormat::Webp),
        (*CLIPBOARD_GIF_FORMAT, ImageFormat::Gif),
        (*CLIPBOARD_GIF_MIME_FORMAT, ImageFormat::Gif),
        (*CLIPBOARD_SVG_FORMAT, ImageFormat::Svg),
        (CF_DIBV5.0 as u32, ImageFormat::Bmp),
        (CF_DIB.0 as u32, ImageFormat::Bmp),
    ]
});

fn register_clipboard_format(format: PCWSTR) -> u32 {
    let ret = unsafe { RegisterClipboardFormatW(format) };
    if ret == 0 {
        panic!(
            "Error when registering clipboard format: {}",
            std::io::Error::last_os_error()
        );
    }
    log::debug!(
        "Registered clipboard format {} as {}",
        unsafe { format.display() },
        ret
    );
    ret
}

fn get_clipboard_data(format: u32) -> Option<LockedGlobal> {
    let global = HGLOBAL(unsafe { GetClipboardData(format).ok() }?.0);
    LockedGlobal::lock(global)
}

pub(crate) fn write_to_clipboard(item: ClipboardItem) {
    let Some(_clip) = ClipboardGuard::open() else {
        return;
    };

    let result: Result<()> = (|| {
        unsafe { EmptyClipboard()? };
        for entry in item.entries() {
            match entry {
                ClipboardEntry::String(string) => write_string(string)?,
                ClipboardEntry::Image(image) => write_image(image)?,
                ClipboardEntry::ExternalPaths(_) => {}
            }
        }
        Ok(())
    })();

    if let Err(e) = result {
        log::error!("Failed to write to clipboard: {e}");
    }
}

pub(crate) fn read_from_clipboard() -> Option<ClipboardItem> {
    let _clip = ClipboardGuard::open()?;

    let count = unsafe { CountClipboardFormats() };
    let mut available_formats = Vec::with_capacity(count.max(0) as usize);
    let mut format = 0;
    for _ in 0..count {
        format = unsafe { EnumClipboardFormats(format) };
        if format == 0 {
            break;
        }
        available_formats.push(format);
    }

    let mut entries = Vec::new();

    if available_formats.contains(&(CF_UNICODETEXT.0 as u32)) {
        if let Some(entry) = read_string() {
            entries.push(entry);
        }
    }

    for (img_format_id, image_format) in
        select_preferred_image_formats(&available_formats, &IMAGE_FORMAT_PRIORITY)
    {
        if let Some(entry) = read_image(img_format_id, image_format) {
            entries.push(entry);
            break;
        }
    }

    if available_formats.contains(&(CF_HDROP.0 as u32)) {
        if let Some(entry) = read_files() {
            entries.push(entry);
        }
    }

    if entries.is_empty() {
        log_unsupported_clipboard_formats();
        return None;
    }
    Some(ClipboardItem { entries })
}

fn select_preferred_image_formats(
    available: &[u32],
    priority: &[(u32, ImageFormat)],
) -> Vec<(u32, ImageFormat)> {
    priority
        .iter()
        .copied()
        .filter(|(format_id, _)| available.contains(format_id))
        .collect()
}

pub(crate) fn with_file_names<F>(hdrop: HDROP, mut f: F)
where
    F: FnMut(String),
{
    let file_count = unsafe { DragQueryFileW(hdrop, DRAGDROP_GET_FILES_COUNT, None) };
    for file_index in 0..file_count {
        let filename_length = unsafe { DragQueryFileW(hdrop, file_index, None) } as usize;
        let mut buffer = vec![0u16; filename_length + 1];
        let ret = unsafe { DragQueryFileW(hdrop, file_index, Some(buffer.as_mut_slice())) };
        if ret == 0 {
            log::error!("unable to read file name of dragged file");
            continue;
        }
        match String::from_utf16(&buffer[0..filename_length]) {
            Ok(file_name) => f(file_name),
            Err(e) => log::error!("dragged file name is not UTF-16: {}", e),
        }
    }
}

fn set_clipboard_bytes<T>(data: &[T], format: u32) -> Result<()> {
    unsafe {
        let global = Owned::new(GlobalAlloc(GMEM_MOVEABLE, std::mem::size_of_val(data))?);
        let ptr = GlobalLock(*global);
        anyhow::ensure!(!ptr.is_null(), "GlobalLock returned null");
        std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as _, data.len());
        GlobalUnlock(*global).ok();
        SetClipboardData(format, Some(HANDLE(global.0)))?;
        // SetClipboardData succeeded — the system now owns the memory.
        std::mem::forget(global);
    }
    Ok(())
}

fn get_clipboard_string(format: u32) -> Option<String> {
    let locked = get_clipboard_data(format)?;
    let bytes = locked.as_bytes();
    let words_len = bytes.len() / std::mem::size_of::<u16>();
    if words_len == 0 {
        return Some(String::new());
    }
    let slice = unsafe { std::slice::from_raw_parts(bytes.as_ptr() as *const u16, words_len) };
    let actual_len = slice.iter().position(|&c| c == 0).unwrap_or(words_len);
    Some(String::from_utf16_lossy(&slice[..actual_len]))
}

fn write_string(item: &ClipboardString) -> Result<()> {
    // CF_UNICODETEXT is null-terminated, so replace embedded NUL characters with spaces.
    let text = item.text.replace('\0', " ").replace("\r\n", "\n");
    // Windows applications expect CRLF line endings in CF_UNICODETEXT.
    let wide: Vec<u16> = text
        .replace('\n', "\r\n")
        .encode_utf16()
        .chain(Some(0))
        .collect_vec();
    set_clipboard_bytes(&wide, CF_UNICODETEXT.0 as u32)?;

    if let Some(metadata) = item.metadata.as_ref() {
        let hash_bytes = ClipboardString::text_hash(&text).to_ne_bytes();
        set_clipboard_bytes(&hash_bytes, *CLIPBOARD_HASH_FORMAT)?;

        let wide: Vec<u16> = metadata.encode_utf16().chain(Some(0)).collect_vec();
        set_clipboard_bytes(&wide, *CLIPBOARD_METADATA_FORMAT)?;
    }
    Ok(())
}

fn write_image(item: &Image) -> Result<()> {
    let native_format = match item.format {
        ImageFormat::Svg => Some(*CLIPBOARD_SVG_FORMAT),
        ImageFormat::Gif => Some(*CLIPBOARD_GIF_FORMAT),
        ImageFormat::Png => Some(*CLIPBOARD_PNG_FORMAT),
        ImageFormat::Jpeg => Some(*CLIPBOARD_JPG_FORMAT),
        _ => None,
    };
    if let Some(format) = native_format {
        set_clipboard_bytes(item.bytes(), format)?;
    }

    // Also provide a PNG copy for broad compatibility.
    // SVG can't be rasterized by the image crate, so skip it.
    if item.format != ImageFormat::Svg && native_format != Some(*CLIPBOARD_PNG_FORMAT) {
        if let Some(png_bytes) = convert_to_png(item.bytes(), item.format) {
            set_clipboard_bytes(&png_bytes, *CLIPBOARD_PNG_FORMAT)?;
        }
    }
    Ok(())
}

fn convert_to_png(bytes: &[u8], format: ImageFormat) -> Option<Vec<u8>> {
    let img_format = gpui_to_image_format(format)?;
    let image = image::load_from_memory_with_format(bytes, img_format)
        .map_err(|e| log::warn!("Failed to decode image for PNG conversion: {e}"))
        .ok()?;
    let mut buf = Vec::new();
    image
        .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
        .map_err(|e| log::warn!("Failed to encode PNG: {e}"))
        .ok()?;
    Some(buf)
}

fn read_string() -> Option<ClipboardEntry> {
    // Normalize to LF so that apps the same line endings on every platform.
    let text = get_clipboard_string(CF_UNICODETEXT.0 as u32)?.replace("\r\n", "\n");
    let metadata = read_clipboard_metadata(&text);
    Some(ClipboardEntry::String(ClipboardString { text, metadata }))
}

fn read_clipboard_metadata(text: &str) -> Option<String> {
    let locked = get_clipboard_data(*CLIPBOARD_HASH_FORMAT)?;
    let hash_bytes: [u8; 8] = locked.as_bytes().get(..8)?.try_into().ok()?;
    let hash = u64::from_ne_bytes(hash_bytes);
    if hash != ClipboardString::text_hash(text) {
        return None;
    }
    get_clipboard_string(*CLIPBOARD_METADATA_FORMAT)
}

fn read_image(format: u32, image_format: ImageFormat) -> Option<ClipboardEntry> {
    let locked = get_clipboard_data(format)?;
    let raw = locked.as_bytes();
    if raw.is_empty() {
        return None;
    }

    let bytes = if format == CF_DIB.0 as u32 || format == CF_DIBV5.0 as u32 {
        convert_dib_to_bmp(raw)?
    } else {
        raw.to_vec()
    };
    let id = hash(&bytes);
    Some(ClipboardEntry::Image(Image {
        format: image_format,
        bytes,
        id,
    }))
}

fn read_files() -> Option<ClipboardEntry> {
    let locked = get_clipboard_data(CF_HDROP.0 as u32)?;
    let hdrop = HDROP(locked.ptr as *mut _);
    let mut filenames = Vec::new();
    with_file_names(hdrop, |name| filenames.push(std::path::PathBuf::from(name)));
    if filenames.is_empty() {
        return None;
    }
    Some(ClipboardEntry::ExternalPaths(ExternalPaths(
        filenames.into(),
    )))
}

/// DIB is BMP without the 14-byte BITMAPFILEHEADER. Prepend one.
fn convert_dib_to_bmp(dib: &[u8]) -> Option<Vec<u8>> {
    if dib.len() < 40 {
        return None;
    }

    let header_size = u32::from_le_bytes(dib[0..4].try_into().ok()?);
    if header_size < 40 || dib.len() < header_size as usize {
        return None;
    }

    let bit_count = u16::from_le_bytes(dib[14..16].try_into().ok()?);
    let compression = u32::from_le_bytes(dib[16..20].try_into().ok()?);

    let color_table_size = if bit_count <= 8 {
        let colors_used = u32::from_le_bytes(dib[32..36].try_into().ok()?);
        let entries = if colors_used == 0 {
            1u32.checked_shl(bit_count as u32)?
        } else {
            colors_used
        };
        entries.checked_mul(4)?
    } else if header_size == 40 && compression == 3 {
        // BITMAPINFOHEADER stores 3 DWORD BI_BITFIELDS masks after the 40-byte header.
        // BITMAPV2/V3/V4/V5 headers (>= 52 bytes) already embed those masks in header_size.
        12
    } else if header_size == 40 && compression == 6 {
        // BI_ALPHABITFIELDS stores 4 DWORD masks after BITMAPINFOHEADER.
        16
    } else {
        0
    };

    let pixel_offset = 14u32
        .checked_add(header_size)?
        .checked_add(color_table_size)?;
    let file_size = u32::try_from(14usize.checked_add(dib.len())?).ok()?;
    if pixel_offset > file_size {
        return None;
    }

    let mut bmp = Vec::with_capacity(file_size as usize);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&file_size.to_le_bytes());
    bmp.extend_from_slice(&[0u8; 4]); // reserved
    bmp.extend_from_slice(&pixel_offset.to_le_bytes());
    bmp.extend_from_slice(dib);
    Some(bmp)
}

fn log_unsupported_clipboard_formats() {
    let count = unsafe { CountClipboardFormats() };
    let mut format = 0;
    for _ in 0..count {
        format = unsafe { EnumClipboardFormats(format) };
        let mut buffer = [0u16; 64];
        unsafe { GetClipboardFormatNameW(format, &mut buffer) };
        let format_name = String::from_utf16_lossy(&buffer);
        log::warn!(
            "Try to paste with unsupported clipboard format: {}, {}.",
            format,
            format_name
        );
    }
}

fn gpui_to_image_format(value: ImageFormat) -> Option<image::ImageFormat> {
    match value {
        ImageFormat::Png => Some(image::ImageFormat::Png),
        ImageFormat::Jpeg => Some(image::ImageFormat::Jpeg),
        ImageFormat::Webp => Some(image::ImageFormat::WebP),
        ImageFormat::Gif => Some(image::ImageFormat::Gif),
        ImageFormat::Bmp => Some(image::ImageFormat::Bmp),
        ImageFormat::Tiff => Some(image::ImageFormat::Tiff),
        other => {
            log::warn!("No image crate equivalent for format: {other:?}");
            None
        }
    }
}

struct ClipboardGuard;

impl ClipboardGuard {
    fn open() -> Option<Self> {
        match unsafe { OpenClipboard(None) } {
            Ok(()) => Some(Self),
            Err(e) => {
                log::error!("Failed to open clipboard: {e}");
                None
            }
        }
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        if let Err(e) = unsafe { CloseClipboard() } {
            log::error!("Failed to close clipboard: {e}");
        }
    }
}

struct LockedGlobal {
    global: HGLOBAL,
    ptr: *const u8,
    size: usize,
}

impl LockedGlobal {
    fn lock(global: HGLOBAL) -> Option<Self> {
        let size = unsafe { GlobalSize(global) };
        let ptr = unsafe { GlobalLock(global) };
        if ptr.is_null() {
            return None;
        }
        Some(Self {
            global,
            ptr: ptr as *const u8,
            size,
        })
    }

    fn as_bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.size) }
    }
}

impl Drop for LockedGlobal {
    fn drop(&mut self) {
        unsafe { GlobalUnlock(self.global).ok() };
    }
}

#[cfg(test)]
pub(crate) fn read_raw_clipboard_text() -> Option<String> {
    let _clip = ClipboardGuard::open()?;
    get_clipboard_string(CF_UNICODETEXT.0 as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_preferred_image_format_order_prefers_png_over_dib() {
        let priority = vec![
            (49152, ImageFormat::Png),
            (49153, ImageFormat::Jpeg),
            (CF_DIBV5.0 as u32, ImageFormat::Bmp),
            (CF_DIB.0 as u32, ImageFormat::Bmp),
        ];

        // Windows often enumerates CF_DIB (8) before registered formats like PNG (49152).
        let enumerated = vec![CF_DIB.0 as u32, CF_DIBV5.0 as u32, 49152];
        let chosen = select_preferred_image_formats(&enumerated, &priority);
        assert_eq!(
            chosen,
            vec![
                (49152, ImageFormat::Png),
                (CF_DIBV5.0 as u32, ImageFormat::Bmp),
                (CF_DIB.0 as u32, ImageFormat::Bmp),
            ]
        );
    }

    #[test]
    fn test_convert_dib_to_bmp_handles_v5_bitfields_without_extra_offset() {
        // Minimal 1x1 32bpp BITMAPV5HEADER (124 bytes) with BI_BITFIELDS (3).
        let mut dib = vec![0u8; 124 + 4];
        dib[0..4].copy_from_slice(&124u32.to_le_bytes()); // biSize
        dib[4..8].copy_from_slice(&1i32.to_le_bytes()); // biWidth
        dib[8..12].copy_from_slice(&1i32.to_le_bytes()); // biHeight
        dib[12..14].copy_from_slice(&1u16.to_le_bytes()); // biPlanes
        dib[14..16].copy_from_slice(&32u16.to_le_bytes()); // biBitCount
        dib[16..20].copy_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
        dib[20..24].copy_from_slice(&4u32.to_le_bytes()); // biSizeImage
        // Embedded RGBA masks inside BITMAPV5HEADER (offsets 40..56)
        dib[40..44].copy_from_slice(&0x00FF0000u32.to_le_bytes()); // R
        dib[44..48].copy_from_slice(&0x0000FF00u32.to_le_bytes()); // G
        dib[48..52].copy_from_slice(&0x000000FFu32.to_le_bytes()); // B
        dib[52..56].copy_from_slice(&0xFF000000u32.to_le_bytes()); // A
        // Single BGRA pixel: R=0x11, G=0x22, B=0x33, A=0xFF
        dib[124..128].copy_from_slice(&[0x33, 0x22, 0x11, 0xFF]);

        let bmp = convert_dib_to_bmp(&dib).expect("V5 DIB should convert to BMP");
        let pixel_offset = u32::from_le_bytes(bmp[10..14].try_into().unwrap());
        assert_eq!(pixel_offset, 14 + 124);

        let decoded = image::load_from_memory_with_format(&bmp, image::ImageFormat::Bmp)
            .expect("V5 BMP should decode cleanly")
            .to_rgba8();
        assert_eq!(decoded.dimensions(), (1, 1));
        assert_eq!(decoded.get_pixel(0, 0).0, [0x11, 0x22, 0x33, 0xFF]);
    }

    #[test]
    fn test_convert_dib_to_bmp_handles_v1_bitfields_with_12_byte_masks() {
        // Minimal 1x1 32bpp BITMAPINFOHEADER (40 bytes) + 12-byte BI_BITFIELDS masks + 4-byte pixel.
        let mut dib = vec![0u8; 40 + 12 + 4];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&1i32.to_le_bytes());
        dib[8..12].copy_from_slice(&1i32.to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib[16..20].copy_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
        dib[20..24].copy_from_slice(&4u32.to_le_bytes());
        dib[40..44].copy_from_slice(&0x00FF0000u32.to_le_bytes());
        dib[44..48].copy_from_slice(&0x0000FF00u32.to_le_bytes());
        dib[48..52].copy_from_slice(&0x000000FFu32.to_le_bytes());
        dib[52..56].copy_from_slice(&[0x33, 0x22, 0x11, 0xFF]);

        let bmp = convert_dib_to_bmp(&dib).expect("V1 BI_BITFIELDS DIB should convert to BMP");
        let pixel_offset = u32::from_le_bytes(bmp[10..14].try_into().unwrap());
        assert_eq!(pixel_offset, 14 + 40 + 12);

        let decoded = image::load_from_memory_with_format(&bmp, image::ImageFormat::Bmp)
            .expect("V1 BI_BITFIELDS BMP should decode cleanly")
            .to_rgba8();
        assert_eq!(decoded.dimensions(), (1, 1));
        assert_eq!(decoded.get_pixel(0, 0).0[0..3], [0x11, 0x22, 0x33]);
    }
}
