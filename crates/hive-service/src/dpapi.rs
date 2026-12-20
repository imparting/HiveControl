//! At-rest protection for stored secrets (Agent password, saved Host
//! connection passwords) using Windows DPAPI. Values are stored as
//! `dpapi1:` + hex(DPAPI blob). Machine-scope blobs can be unprotected by
//! the SYSTEM service, the elevated applier, and the interactive session
//! worker alike; user-scope blobs only by the owning user. Any failure
//! (non-Windows, DPAPI error) falls back to plaintext so behaviour never
//! regresses, and legacy plaintext values decode unchanged.

pub const PROTECTED_PREFIX: &str = "dpapi1:";

/// Protects `secret`. Returns `Some(PROTECTED_PREFIX + hex)` on success,
/// `None` when protection is unavailable (caller then stores plaintext).
#[cfg(windows)]
pub fn protect(secret: &str, local_machine: bool) -> Option<String> {
    use windows::Win32::Foundation::LocalFree;
    use windows::Win32::Security::Cryptography::{
        CryptProtectData, CRYPTPROTECT_LOCAL_MACHINE, CRYPT_INTEGER_BLOB,
    };
    if secret.is_empty() {
        return None;
    }
    let mut input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(secret.len()).ok()?,
        pbData: secret.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    let flags = if local_machine {
        CRYPTPROTECT_LOCAL_MACHINE
    } else {
        0
    };
    let ok = unsafe {
        CryptProtectData(
            &input,
            windows::core::PCWSTR::null(),
            None,
            None,
            None,
            flags,
            &mut output,
        )
        .is_ok()
    };
    input.pbData = std::ptr::null_mut();
    let _ = &input;
    if !ok || output.pbData.is_null() || output.cbData == 0 {
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) };
    let encoded = format!("{}{}", PROTECTED_PREFIX, hex_encode(bytes));
    unsafe {
        let _ = LocalFree(windows::Win32::Foundation::HLOCAL(
            output.pbData as *mut core::ffi::c_void,
        ));
    }
    Some(encoded)
}

#[cfg(not(windows))]
pub fn protect(_secret: &str, _local_machine: bool) -> Option<String> {
    None
}

#[cfg(windows)]
fn unprotect_bytes(blob: &[u8]) -> Option<Vec<u8>> {
    use windows::Win32::Foundation::LocalFree;
    use windows::Win32::Security::Cryptography::{CryptUnprotectData, CRYPT_INTEGER_BLOB};
    let mut input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(blob.len()).ok()?,
        pbData: blob.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    let ok = unsafe {
        CryptUnprotectData(
            &input,
            None,
            None,
            None,
            None,
            Default::default(),
            &mut output,
        )
        .is_ok()
    };
    input.pbData = std::ptr::null_mut();
    let _ = &input;
    if !ok || output.pbData.is_null() {
        return None;
    }
    let bytes =
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec();
    unsafe {
        let _ = LocalFree(windows::Win32::Foundation::HLOCAL(
            output.pbData as *mut core::ffi::c_void,
        ));
    }
    Some(bytes)
}

#[cfg(not(windows))]
fn unprotect_bytes(_blob: &[u8]) -> Option<Vec<u8>> {
    None
}

/// Decodes a stored secret: DPAPI blobs are unprotected, legacy plaintext
/// passes through, and undecodable blobs become empty (forcing a retype
/// rather than silently using corrupted text as the password).
pub fn decode_secret(stored: &str) -> String {
    match stored.strip_prefix(PROTECTED_PREFIX) {
        None => stored.to_owned(),
        Some(hex) => hex_decode(hex)
            .and_then(|blob| unprotect_bytes(&blob))
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .unwrap_or_default(),
    }
}

/// Encodes a secret for storage when DPAPI is available; otherwise leaves
/// it unchanged. Empty secrets stay empty.
pub fn encode_secret(secret: &str, local_machine: bool) -> String {
    if secret.is_empty() {
        return String::new();
    }
    protect(secret, local_machine).unwrap_or_else(|| secret.to_owned())
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn hex_decode(hex: &str) -> Option<Vec<u8>> {
    if hex.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    let bytes = hex.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hi = (bytes[i] as char).to_digit(16)?;
        let lo = (bytes[i + 1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
        i += 2;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trips() {
        assert_eq!(
            hex_decode(&hex_encode(&[0, 1, 15, 16, 255])).unwrap(),
            vec![0, 1, 15, 16, 255]
        );
        assert!(hex_decode("abc").is_none());
        assert!(hex_decode("zz").is_none());
    }

    #[test]
    fn plaintext_legacy_values_decode_unchanged() {
        assert_eq!(decode_secret("hunter2"), "hunter2");
        assert_eq!(decode_secret(""), "");
    }

    #[test]
    fn undecodable_blob_decodes_to_empty() {
        assert_eq!(decode_secret("dpapi1:nothex"), "");
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_round_trips_a_secret() {
        let encoded = encode_secret("correct horse battery staple", false);
        if let Some(blob) = encoded.strip_prefix(PROTECTED_PREFIX) {
            assert!(!blob.is_empty());
            assert_ne!(encoded, "correct horse battery staple");
            assert_eq!(decode_secret(&encoded), "correct horse battery staple");
        }
        // Machine-scope variant must also round-trip on this machine.
        let encoded = encode_secret("machine secret", true);
        if encoded.starts_with(PROTECTED_PREFIX) {
            assert_eq!(decode_secret(&encoded), "machine secret");
        }
    }
}
