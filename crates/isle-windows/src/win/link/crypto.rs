// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 the K-Isle authors

//! The link's sealing, by Windows' own cryptography (CNG): HMAC-SHA256 to make keys, AES-256-GCM to seal frames,
//! and DPAPI to keep a phone's secret on disk for this user alone.

use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    BCRYPT_AES_GCM_ALG_HANDLE, BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO,
    BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO_VERSION, BCRYPT_FLAGS, BCRYPT_HMAC_SHA256_ALG_HANDLE,
    BCRYPT_KEY_HANDLE, BCryptDecrypt, BCryptDestroyKey, BCryptEncrypt,
    BCryptGenerateSymmetricKey, BCryptHash, CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN,
    CryptProtectData, CryptUnprotectData,
};
use windows::core::PCWSTR;

use crate::link::{TAG, nonce};

pub fn hmac(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    let status = unsafe { BCryptHash(BCRYPT_HMAC_SHA256_ALG_HANDLE, Some(key), data, &mut out) };
    // Never a key of zeros: a failure here is Windows' cryptography gone, and the link with it.
    assert!(status.is_ok(), "HMAC failed");
    out
}

/// One way's key, and the count of frames sealed (or opened) with it.
pub struct Way {
    key: BCRYPT_KEY_HANDLE,
    count: u64,
}

// The key handle is used by one thread at a time.
unsafe impl Send for Way {}

impl Drop for Way {
    fn drop(&mut self) {
        unsafe {
            let _ = BCryptDestroyKey(self.key);
        }
    }
}

impl Way {
    pub fn new(key: &[u8; 32]) -> Option<Self> {
        let mut handle = BCRYPT_KEY_HANDLE::default();
        let status = unsafe {
            BCryptGenerateSymmetricKey(BCRYPT_AES_GCM_ALG_HANDLE, &mut handle, None, key, 0)
        };
        status.is_ok().then_some(Self {
            key: handle,
            count: 0,
        })
    }

    fn info(nonce: &mut [u8; 12], tag: &mut [u8]) -> BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO {
        BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO {
            cbSize: size_of::<BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO>() as u32,
            dwInfoVersion: BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO_VERSION,
            pbNonce: nonce.as_mut_ptr(),
            cbNonce: 12,
            pbTag: tag.as_mut_ptr(),
            cbTag: TAG as u32,
            ..Default::default()
        }
    }

    /// `plain` sealed: its bytes, then the tag.
    pub fn seal(&mut self, plain: &[u8]) -> Option<Vec<u8>> {
        let mut nonce = nonce(self.count);
        let mut tag = [0u8; TAG];
        let info = Self::info(&mut nonce, &mut tag);
        let mut out = vec![0u8; plain.len()];
        let mut written = 0u32;
        let status = unsafe {
            BCryptEncrypt(
                self.key,
                Some(plain),
                Some((&raw const info).cast()),
                None,
                Some(&mut out),
                &mut written,
                BCRYPT_FLAGS(0),
            )
        };
        if !status.is_ok() {
            return None;
        }
        self.count += 1;
        out.truncate(written as usize);
        out.extend_from_slice(&tag);
        Some(out)
    }

    /// A sealed frame opened; nothing if it was not sealed with this key, as the next in turn.
    pub fn open(&mut self, sealed: &[u8]) -> Option<Vec<u8>> {
        if sealed.len() < TAG {
            return None;
        }
        let (body, tag) = sealed.split_at(sealed.len() - TAG);
        let mut tag = tag.to_vec();
        let mut nonce = nonce(self.count);
        let info = Self::info(&mut nonce, &mut tag);
        let mut out = vec![0u8; body.len()];
        let mut written = 0u32;
        let status = unsafe {
            BCryptDecrypt(
                self.key,
                Some(body),
                Some((&raw const info).cast()),
                None,
                Some(&mut out),
                &mut written,
                BCRYPT_FLAGS(0),
            )
        };
        if !status.is_ok() {
            return None;
        }
        self.count += 1;
        out.truncate(written as usize);
        Some(out)
    }
}

/// `bytes` sealed for this Windows user alone (DPAPI).
pub fn protect(bytes: &[u8]) -> Option<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptProtectData(
            &input,
            PCWSTR::null(),
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
        .ok()?;
        Some(take(output))
    }
}

pub fn unprotect(bytes: &[u8]) -> Option<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptUnprotectData(
            &input,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
        .ok()?;
        Some(take(output))
    }
}

/// DPAPI's output copied out, and given back to Windows.
unsafe fn take(blob: CRYPT_INTEGER_BLOB) -> Vec<u8> {
    unsafe {
        let bytes = std::slice::from_raw_parts(blob.pbData, blob.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(blob.pbData.cast())));
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_is_sha256s() {
        // RFC 4231, test case 2.
        let out = hmac(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            crate::share::session::hex(&out),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn sealed_frames_open_in_turn_only() {
        let key = [7u8; 32];
        let (mut sender, mut receiver) = (Way::new(&key).unwrap(), Way::new(&key).unwrap());
        let first = sender.seal(b"hello").unwrap();
        let second = sender.seal(b"again").unwrap();
        assert_eq!(first.len(), 5 + TAG);
        assert_ne!(first[..5], second[..5]);
        assert_eq!(receiver.open(&first).unwrap(), b"hello");
        let mut tampered = second.clone();
        tampered[0] ^= 1;
        assert!(Way::new(&key).unwrap().open(&tampered).is_none());
        assert_eq!(receiver.open(&second).unwrap(), b"again");
        // Out of turn: a replay is refused.
        assert!(receiver.open(&first).is_none());
    }

    #[test]
    fn protected_comes_back() {
        let sealed = protect(b"secret").unwrap();
        assert_ne!(sealed, b"secret");
        assert_eq!(unprotect(&sealed).unwrap(), b"secret");
    }
}
