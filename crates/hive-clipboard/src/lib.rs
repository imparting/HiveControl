use std::thread;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use windows::Win32::Foundation::{HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
const CF_UNICODETEXT: u32 = 13;

/// Hard ceiling on clipboard text, in UTF-16 code units. The control
/// channel's largest frame is 1 MiB, and this cap keeps even a maximally
/// escaped JSON encoding of the text comfortably below it. Anything
/// larger is a reported sync error, never a connection failure.
pub const MAX_CLIPBOARD_TEXT_UNITS: usize = 256 * 1024;

pub fn sequence() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

pub fn read_text() -> Result<Option<String>> {
    with_clipboard(|| unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT).is_err() {
            return Ok(None);
        }
        let handle =
            GetClipboardData(CF_UNICODETEXT).context("GetClipboardData(CF_UNICODETEXT)")?;
        if handle.0.is_null() {
            return Ok(None);
        }
        let global = HGLOBAL(handle.0);
        let pointer = GlobalLock(global);
        if pointer.is_null() {
            bail!("GlobalLock failed for clipboard text");
        }
        // Bound every read by the allocation's real size. The previous
        // loop dereferenced `words.add(length)` before checking its own
        // length cap, so a clipboard owner that omitted the terminating
        // NUL caused an out-of-bounds read (UB).
        let byte_size = GlobalSize(global);
        let available_units =
            (byte_size / std::mem::size_of::<u16>()).min(MAX_CLIPBOARD_TEXT_UNITS + 1);
        let words = pointer as *const u16;
        let slice = std::slice::from_raw_parts(words, available_units);
        let result = match bounded_nul_len(slice) {
            Some(length) => Ok(Some(String::from_utf16_lossy(&slice[..length]))),
            None if available_units > MAX_CLIPBOARD_TEXT_UNITS => {
                bail!("clipboard text exceeds the {MAX_CLIPBOARD_TEXT_UNITS}-unit limit")
            }
            None => bail!("clipboard text is not NUL-terminated within its allocation"),
        };
        let _ = GlobalUnlock(global);
        result
    })
}

/// Finds the NUL terminator within an already size-bounded slice. Pure
/// and panic-free by construction: it can never read past `units`.
fn bounded_nul_len(units: &[u16]) -> Option<usize> {
    units.iter().position(|unit| *unit == 0)
}

pub fn write_text(text: &str) -> Result<()> {
    if text.encode_utf16().count() > MAX_CLIPBOARD_TEXT_UNITS {
        bail!("clipboard text exceeds the {MAX_CLIPBOARD_TEXT_UNITS}-unit limit");
    }
    let mut units: Vec<u16> = text.encode_utf16().collect();
    units.push(0);
    let bytes = units.len() * std::mem::size_of::<u16>();
    with_clipboard(|| unsafe {
        EmptyClipboard().context("EmptyClipboard")?;
        let global = GlobalAlloc(GMEM_MOVEABLE, bytes).context("GlobalAlloc clipboard text")?;
        let pointer = GlobalLock(global);
        if pointer.is_null() {
            let _ = windows::Win32::Foundation::GlobalFree(global);
            bail!("GlobalLock failed for clipboard write");
        }
        std::ptr::copy_nonoverlapping(units.as_ptr() as *const u8, pointer as *mut u8, bytes);
        let _ = GlobalUnlock(global);
        let result = SetClipboardData(CF_UNICODETEXT, HANDLE(global.0));
        if result.is_err() {
            let _ = windows::Win32::Foundation::GlobalFree(global);
        }
        result.context("SetClipboardData(CF_UNICODETEXT)")?;
        Ok(())
    })
}

pub fn normalize_text(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn with_clipboard<T>(operation: impl Fn() -> Result<T>) -> Result<T> {
    for attempt in 0..20 {
        if unsafe { OpenClipboard(None) }.is_ok() {
            let result = operation();
            let _ = unsafe { CloseClipboard() };
            return result;
        }
        if attempt + 1 < 20 {
            thread::sleep(Duration::from_millis(5));
        }
    }
    bail!("clipboard is busy")
}

#[cfg(test)]
mod tests {
    use super::bounded_nul_len;

    #[test]
    fn bounded_nul_len_never_reads_past_the_slice() {
        // No terminator at all: must report None rather than scan on.
        assert_eq!(bounded_nul_len(&[b'a' as u16, b'b' as u16]), None);
        assert_eq!(bounded_nul_len(&[]), None);
        assert_eq!(bounded_nul_len(&[b'a' as u16, 0, b'b' as u16]), Some(1));
        assert_eq!(bounded_nul_len(&[0]), Some(0));
    }
}
