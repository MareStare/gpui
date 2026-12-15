use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};

use anyhow::{Context as _, Result};
use gpui_util::ResultExt;
use gpui_util::collections::FxHashMap;
use itertools::Itertools;
use parking_lot::Mutex;
use windows::Win32::{
    Foundation::{HANDLE, HGLOBAL},
    System::{
        DataExchange::{
            CloseClipboard, CountClipboardFormats, EmptyClipboard, EnumClipboardFormats,
            GetClipboardData, GetClipboardFormatNameW, GetClipboardSequenceNumber, OpenClipboard,
            RegisterClipboardFormatW, SetClipboardData,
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

/// The size of the `BITMAPFILEHEADER` of a BMP file. A DIB is a BMP file without it.
const BMP_FILE_HEADER_SIZE: usize = 14;
/// The size of a `BITMAPV5HEADER`.
const BITMAP_V5_HEADER_SIZE: u32 = 124;

static CLIPBOARD_HASH_FORMAT: LazyLock<u32> =
    LazyLock::new(|| register_clipboard_format(windows::core::w!("GPUI internal text hash")));
static CLIPBOARD_METADATA_FORMAT: LazyLock<u32> =
    LazyLock::new(|| register_clipboard_format(windows::core::w!("GPUI internal metadata")));
static CLIPBOARD_SVG_FORMAT: LazyLock<u32> =
    LazyLock::new(|| register_clipboard_format(windows::core::w!("image/svg+xml")));
static CLIPBOARD_GIF_FORMAT: LazyLock<u32> =
    LazyLock::new(|| register_clipboard_format(windows::core::w!("GIF")));
static CLIPBOARD_PNG_FORMAT: LazyLock<u32> =
    LazyLock::new(|| register_clipboard_format(windows::core::w!("PNG")));
static CLIPBOARD_JPG_FORMAT: LazyLock<u32> =
    LazyLock::new(|| register_clipboard_format(windows::core::w!("JFIF")));

static IMAGE_FORMATS_MAP: LazyLock<FxHashMap<u32, ImageFormat>> = LazyLock::new(|| {
    let mut map = FxHashMap::default();
    map.insert(*CLIPBOARD_PNG_FORMAT, ImageFormat::Png);
    map.insert(*CLIPBOARD_GIF_FORMAT, ImageFormat::Gif);
    map.insert(*CLIPBOARD_JPG_FORMAT, ImageFormat::Jpeg);
    map.insert(*CLIPBOARD_SVG_FORMAT, ImageFormat::Svg);
    map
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

/// The clipboard of the process. Windows lets one thread at a time open the
/// clipboard, so each access of the process goes through this one lock.
///
/// The writes reach the clipboard in the order of their calls. A write
/// copies its data with no lock, and holds the lock only to put the data
/// on the clipboard. A write that finds a newer write there puts nothing,
/// also when the newer write comes from another app.
#[derive(Clone, Default)]
pub(crate) struct Clipboard(Arc<ClipboardState>);

#[derive(Default)]
struct ClipboardState {
    /// The count of the writes that started.
    writes: AtomicU64,
    /// The newest write on the clipboard. Its lock guards each access to
    /// the clipboard.
    newest: Mutex<NewestWrite>,
}

#[derive(Default)]
struct NewestWrite {
    number: u64,
    /// The sequence number of the clipboard after the write.
    sequence: u32,
}

impl Clipboard {
    pub(crate) fn write(&self, item: &ClipboardItem) -> Result<()> {
        self.start_write().finish(item)
    }

    pub(crate) fn read(&self) -> Option<ClipboardItem> {
        let _lock = self.0.newest.lock();
        read_from_clipboard()
    }

    /// Starts a write: gives it its place in the order of the writes.
    pub(crate) fn start_write(&self) -> PendingWrite {
        PendingWrite {
            clipboard: self.clone(),
            number: self.0.writes.fetch_add(1, Ordering::Relaxed) + 1,
            // SAFETY: the call has no preconditions.
            sequence: unsafe { GetClipboardSequenceNumber() },
        }
    }
}

/// A write that has its place in the order of the writes.
pub(crate) struct PendingWrite {
    clipboard: Clipboard,
    number: u64,
    /// The sequence number of the clipboard when the write started.
    sequence: u32,
}

impl PendingWrite {
    /// Copies the data of `item` into global memory, then puts it on the
    /// clipboard, unless a newer write is there.
    pub(crate) fn finish(self, item: &ClipboardItem) -> Result<()> {
        let data = ClipboardData::of(item)?;
        let mut newest = self.clipboard.0.newest.lock();
        if newest.number > self.number {
            return Ok(());
        }
        // Each change of the clipboard counts up its sequence number. A
        // change since the start of this write and after the newest write
        // of the process comes from another app.
        // SAFETY: the call has no preconditions.
        let sequence = unsafe { GetClipboardSequenceNumber() };
        if sequence != self.sequence && sequence != newest.sequence {
            return Ok(());
        }
        {
            let clipboard = ClipboardGuard::open()?;
            data.put(&clipboard)?;
        }
        *newest = NewestWrite {
            number: self.number,
            // SAFETY: the call has no preconditions.
            sequence: unsafe { GetClipboardSequenceNumber() },
        };
        Ok(())
    }
}

/// The formats of a clipboard item, each copied into global memory.
#[derive(Default)]
struct ClipboardData(Vec<(u32, Owned<HGLOBAL>)>);

impl ClipboardData {
    fn of(item: &ClipboardItem) -> Result<Self> {
        let mut data = Self::default();
        let has_png = item.entries().iter().any(
            |entry| matches!(entry, ClipboardEntry::Image(image) if image.format == ImageFormat::Png),
        );
        for entry in item.entries() {
            match entry {
                ClipboardEntry::String(string) => write_string(&mut data, string)?,
                ClipboardEntry::Image(image) => write_image(&mut data, image, has_png)?,
                ClipboardEntry::ExternalPaths(_) => {}
            }
        }
        Ok(data)
    }

    fn add<T>(&mut self, data: &[T], format: u32) -> Result<()> {
        // SAFETY: the block holds `size_of_val(data)` bytes, and the copy
        // writes as many to it while it is locked.
        unsafe {
            let global = Owned::new(GlobalAlloc(GMEM_MOVEABLE, std::mem::size_of_val(data))?);
            let ptr = GlobalLock(*global);
            anyhow::ensure!(!ptr.is_null(), "GlobalLock returned null");
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as _, data.len());
            GlobalUnlock(*global).ok();
            self.0.push((format, global));
        }
        Ok(())
    }

    /// Puts the formats on the open clipboard in place of its contents.
    fn put(self, _open: &ClipboardGuard) -> Result<()> {
        // SAFETY: the clipboard is open.
        unsafe { EmptyClipboard()? };
        for (format, global) in self.0 {
            // SAFETY: the clipboard is open and `global` is an unlocked
            // block that the process owns.
            unsafe { SetClipboardData(format, Some(HANDLE(global.0)))? };
            // The system owns the block once `SetClipboardData` succeeds.
            std::mem::forget(global);
        }
        Ok(())
    }
}

fn read_from_clipboard() -> Option<ClipboardItem> {
    let _clip = ClipboardGuard::open().log_err()?;

    let mut entries = Vec::new();
    let mut have_text = false;
    let mut have_image = false;
    let mut have_files = false;

    let count = unsafe { CountClipboardFormats() };
    let mut format = 0;
    for _ in 0..count {
        format = unsafe { EnumClipboardFormats(format) };

        if !have_text && format == CF_UNICODETEXT.0 as u32 {
            if let Some(entry) = read_string() {
                entries.push(entry);
                have_text = true;
            }
        } else if !have_image && is_image_format(format) {
            if let Some(entry) = read_image(format) {
                entries.push(entry);
                have_image = true;
            }
        } else if !have_files && format == CF_HDROP.0 as u32 {
            if let Some(entry) = read_files() {
                entries.push(entry);
                have_files = true;
            }
        }
    }

    if entries.is_empty() {
        log_unsupported_clipboard_formats();
        return None;
    }
    Some(ClipboardItem { entries })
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

fn is_image_format(format: u32) -> bool {
    IMAGE_FORMATS_MAP.contains_key(&format) || format == CF_DIB.0 as u32
}

fn write_string(data: &mut ClipboardData, item: &ClipboardString) -> Result<()> {
    // CF_UNICODETEXT is null-terminated, so replace embedded NUL characters with spaces.
    let text = item.text.replace('\0', " ").replace("\r\n", "\n");
    // Windows applications expect CRLF line endings in CF_UNICODETEXT.
    let wide: Vec<u16> = text
        .replace('\n', "\r\n")
        .encode_utf16()
        .chain(Some(0))
        .collect_vec();
    data.add(&wide, CF_UNICODETEXT.0 as u32)?;

    if let Some(metadata) = item.metadata.as_ref() {
        let hash_bytes = ClipboardString::text_hash(&text).to_ne_bytes();
        data.add(&hash_bytes, *CLIPBOARD_HASH_FORMAT)?;

        let wide: Vec<u16> = metadata.encode_utf16().chain(Some(0)).collect_vec();
        data.add(&wide, *CLIPBOARD_METADATA_FORMAT)?;
    }
    Ok(())
}

/// `has_png` tells that the clipboard item has a PNG image.
fn write_image(data: &mut ClipboardData, item: &Image, has_png: bool) -> Result<()> {
    if item.format == ImageFormat::Bmp {
        write_dib(data, item.bytes())?;
    }
    let native_format = match item.format {
        ImageFormat::Svg => Some(*CLIPBOARD_SVG_FORMAT),
        ImageFormat::Gif => Some(*CLIPBOARD_GIF_FORMAT),
        ImageFormat::Png => Some(*CLIPBOARD_PNG_FORMAT),
        ImageFormat::Jpeg => Some(*CLIPBOARD_JPG_FORMAT),
        _ => None,
    };
    if let Some(format) = native_format {
        data.add(item.bytes(), format)?;
    }

    // Also provide a PNG copy for broad compatibility.
    // SVG can't be rasterized by the image crate, so skip it.
    if item.format != ImageFormat::Svg && !has_png {
        if let Some(png_bytes) = convert_to_png(item.bytes(), item.format) {
            data.add(&png_bytes, *CLIPBOARD_PNG_FORMAT)?;
        }
    }
    Ok(())
}

/// Writes a BMP file as a DIB. Windows makes the other DIB formats from it.
fn write_dib(data: &mut ClipboardData, bmp: &[u8]) -> Result<()> {
    let (_, dib) = bmp
        .split_at_checked(BMP_FILE_HEADER_SIZE)
        .context("the BMP file has no header")?;
    let (header_size, _) = dib
        .split_first_chunk()
        .context("the BMP file has no DIB header")?;
    let format = match u32::from_le_bytes(*header_size) {
        BITMAP_V5_HEADER_SIZE => CF_DIBV5,
        _ => CF_DIB,
    };
    data.add(dib, format.0 as u32)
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

fn read_image(format: u32) -> Option<ClipboardEntry> {
    let locked = get_clipboard_data(format)?;
    let (bytes, image_format) = if format == CF_DIB.0 as u32 {
        (convert_dib_to_bmp(locked.as_bytes())?, ImageFormat::Bmp)
    } else {
        let image_format = *IMAGE_FORMATS_MAP.get(&format)?;
        (locked.as_bytes().to_vec(), image_format)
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
    let bit_count = u16::from_le_bytes(dib[14..16].try_into().ok()?);
    let compression = u32::from_le_bytes(dib[16..20].try_into().ok()?);

    let color_table_size = if bit_count <= 8 {
        let colors_used = u32::from_le_bytes(dib[32..36].try_into().ok()?);
        (if colors_used == 0 {
            1u32 << bit_count
        } else {
            colors_used
        }) * 4
    } else if compression == 3 {
        12 // BI_BITFIELDS
    } else {
        0
    };

    let pixel_offset = 14 + header_size + color_table_size;
    let file_size = 14 + dib.len() as u32;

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
    fn open() -> Result<Self> {
        unsafe { OpenClipboard(None) }.context("Failed to open clipboard")?;
        Ok(Self)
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
pub(crate) fn read_dib_header_size(format: u32) -> Option<u32> {
    let _clip = ClipboardGuard::open().ok()?;
    let locked = get_clipboard_data(format)?;
    Some(u32::from_le_bytes(*locked.as_bytes().first_chunk()?))
}

#[cfg(test)]
pub(crate) fn read_raw_clipboard_text() -> Option<String> {
    let _clip = ClipboardGuard::open().ok()?;
    get_clipboard_string(CF_UNICODETEXT.0 as u32)
}
