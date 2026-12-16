use std::thread;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use windows::Win32::Foundation::{HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
const CF_UNICODETEXT: u32 = 13;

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
        let mut length = 0usize;
        let words = pointer as *const u16;
        while *words.add(length) != 0 && length < 16 * 1024 * 1024 {
            length += 1;
        }
        let slice = std::slice::from_raw_parts(words, length);
        let text = String::from_utf16_lossy(slice);
        let _ = GlobalUnlock(global);
        Ok(Some(text))
    })
}

pub fn write_text(text: &str) -> Result<()> {
    let mut units: Vec<u16> = text.encode_utf16().collect();
    units.push(0);
    let bytes = units.len() * std::mem::size_of::<u16>();
    with_clipboard(|| unsafe {
        EmptyClipboard().context("EmptyClipboard")?;
        let global = GlobalAlloc(GMEM_MOVEABLE, bytes).context("GlobalAlloc clipboard text")?;
        let pointer = GlobalLock(global);
        if pointer.is_null() {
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
