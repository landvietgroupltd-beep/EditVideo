// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! API keys as the settings file keeps them.
//!
//! On Windows a key is sealed with DPAPI, so the file holds nothing another
//! user or a copied settings file can read; elsewhere it is kept as typed.
//! The stored text says which: `dpapi:<base64>` or `plain:<key>`. Text with
//! neither prefix is a key an older build saved, and reads as it is.

const DPAPI: &str = "dpapi:";
const PLAIN: &str = "plain:";

/// `plain` as it is to be stored.
pub fn protect(plain: &str) -> String {
    #[cfg(windows)]
    if let Some(sealed) = sys::seal(plain.as_bytes()) {
        return format!("{DPAPI}{}", encode(&sealed));
    }
    format!("{PLAIN}{plain}")
}

/// Overwrites `bytes` with zeros so decrypted key material does not linger in
/// freed buffers.
fn zero(bytes: &mut [u8]) {
    for b in bytes {
        // SAFETY: `b` is a valid mutable reference to an initialized `u8`.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// The key `stored` holds, or `None` when it was sealed for another user or
/// machine, or is damaged.
pub fn unprotect(stored: &str) -> Option<String> {
    if let Some(text) = stored.strip_prefix(DPAPI) {
        let sealed = decode(text)?;
        #[cfg(windows)]
        {
            let plain = sys::open(&sealed)?;
            return match String::from_utf8(plain) {
                Ok(s) => Some(s),
                Err(e) => {
                    let mut bytes = e.into_bytes();
                    zero(&mut bytes);
                    None
                }
            };
        }
        #[cfg(not(windows))]
        {
            let _ = sealed;
            return None;
        }
    }
    Some(stored.strip_prefix(PLAIN).unwrap_or(stored).to_owned())
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

#[cfg_attr(not(windows), allow(dead_code))]
fn encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn decode(text: &str) -> Option<Vec<u8>> {
    let text = text.trim_end_matches('=');
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut bits, mut have) = (0u32, 0);
    for c in text.bytes() {
        let value = ALPHABET.iter().position(|a| *a == c)? as u32;
        bits = bits << 6 | value;
        have += 6;
        if have >= 8 {
            have -= 8;
            out.push((bits >> have) as u8);
            bits &= (1 << have) - 1;
        }
    }
    Some(out)
}

#[cfg(windows)]
mod sys {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CryptProtectData, CryptUnprotectData,
    };

    fn run(
        bytes: &[u8],
        call: unsafe fn(*const CRYPT_INTEGER_BLOB, *mut CRYPT_INTEGER_BLOB) -> i32,
    ) -> Option<Vec<u8>> {
        let input = CRYPT_INTEGER_BLOB {
            cbData: u32::try_from(bytes.len()).ok()?,
            pbData: bytes.as_ptr().cast_mut(),
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        // SAFETY: `input` points at `bytes`, which outlives the call; on
        // success `output` is memory the system allocated, copied out and
        // freed below.
        unsafe {
            if call(&input, &mut output) == 0 || output.pbData.is_null() {
                return None;
            }
            let slice = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
            let copy = slice.to_vec();
            super::zero(slice);
            LocalFree(output.pbData.cast());
            Some(copy)
        }
    }

    pub fn seal(bytes: &[u8]) -> Option<Vec<u8>> {
        run(bytes, |input, output| unsafe {
            CryptProtectData(
                input,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                output,
            )
        })
    }

    pub fn open(bytes: &[u8]) -> Option<Vec<u8>> {
        run(bytes, |input, output| unsafe {
            CryptUnprotectData(
                input,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                output,
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_protected_key_reads_back() {
        let stored = protect("sk_abc");
        assert_ne!(stored, "sk_abc");
        #[cfg(windows)]
        assert!(stored.starts_with("dpapi:") && !stored.contains("sk_abc"));
        assert_eq!(unprotect(&stored).as_deref(), Some("sk_abc"));
        assert_eq!(unprotect(&protect("")).as_deref(), Some(""));
    }

    #[test]
    fn a_key_from_an_older_file_reads_as_it_is() {
        assert_eq!(unprotect("sk_old").as_deref(), Some("sk_old"));
    }

    #[test]
    fn a_damaged_sealed_key_is_nothing() {
        assert_eq!(unprotect("dpapi:!!!"), None);
        #[cfg(windows)]
        assert_eq!(unprotect("dpapi:AAAA"), None);
    }

    #[test]
    fn base64_round_trips_every_length() {
        for len in 0..10u8 {
            let bytes: Vec<u8> = (0..len).map(|i| i.wrapping_mul(97)).collect();
            assert_eq!(decode(&encode(&bytes)).unwrap(), bytes);
        }
        assert_eq!(encode(b"Man"), "TWFu");
        assert_eq!(encode(b"Ma"), "TWE=");
    }

    #[test]
    fn zero_overwrites_every_byte() {
        let mut buf = b"secret-api-key".to_vec();
        zero(&mut buf);
        assert!(buf.iter().all(|&b| b == 0));
    }
}
