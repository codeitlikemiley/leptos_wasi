//! Cryptographic primitives with optional `lean-wasmtime-host` hardware
//! acceleration (`lean:crypto/v1`) and pure-Rust fallback for Spin,
//! Cloudflare Workers, WASIX, and `wasmtime serve`.

use std::fmt;

/// Error returned by [`crate::crypto`] operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CryptoError {
    /// Key length is invalid for the requested algorithm.
    BadKey,
    /// Caller output buffer was too small.
    BufferTooSmall,
    /// Authentication tag, decryption, or PKCS#7 padding check failed.
    AuthFailed,
    /// Input exceeds the maximum supported buffer size.
    InputTooLarge,
    /// Guest linear memory pointer/length was out of bounds.
    OutOfBounds,
}

impl fmt::Display for CryptoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadKey => f.write_str("invalid cryptographic key"),
            Self::BufferTooSmall => f.write_str("output buffer too small"),
            Self::AuthFailed => {
                f.write_str("authentication or decryption failed")
            }
            Self::InputTooLarge => f.write_str("cryptographic input too large"),
            Self::OutOfBounds => f.write_str("guest memory out of bounds"),
        }
    }
}

impl std::error::Error for CryptoError {}

#[cfg(all(target_arch = "wasm32", feature = "host-crypto"))]
mod backend {
    use super::CryptoError;

    #[link(wasm_import_module = "lean:crypto/v1")]
    unsafe extern "C" {
        fn sha256(data_ptr: u32, data_len: u32, out_ptr: u32) -> u32;
        fn hmac_sha256(
            key_ptr: u32,
            key_len: u32,
            data_ptr: u32,
            data_len: u32,
            out_ptr: u32,
        ) -> u32;
        fn hmac_sha256_verify(
            key_ptr: u32,
            key_len: u32,
            data_ptr: u32,
            data_len: u32,
            tag_ptr: u32,
            tag_len: u32,
        ) -> u32;
        fn aes_256_gcm_seal(
            key_ptr: u32,
            nonce_ptr: u32,
            aad_ptr: u32,
            aad_len: u32,
            pt_ptr: u32,
            pt_len: u32,
            out_ptr: u32,
            out_cap: u32,
            out_len_ptr: u32,
        ) -> u32;
        fn aes_256_gcm_open(
            key_ptr: u32,
            nonce_ptr: u32,
            aad_ptr: u32,
            aad_len: u32,
            ct_ptr: u32,
            ct_len: u32,
            out_ptr: u32,
            out_cap: u32,
            out_len_ptr: u32,
        ) -> u32;
        fn aes_256_cbc_encrypt(
            key_ptr: u32,
            iv_ptr: u32,
            pt_ptr: u32,
            pt_len: u32,
            out_ptr: u32,
            out_cap: u32,
            out_len_ptr: u32,
        ) -> u32;
        fn aes_256_cbc_decrypt(
            key_ptr: u32,
            iv_ptr: u32,
            ct_ptr: u32,
            ct_len: u32,
            out_ptr: u32,
            out_cap: u32,
            out_len_ptr: u32,
        ) -> u32;
    }

    fn status_to_err(code: u32) -> Result<(), CryptoError> {
        match code {
            0 => Ok(()),
            1 => Err(CryptoError::BadKey),
            3 => Err(CryptoError::BufferTooSmall),
            4 => Err(CryptoError::AuthFailed),
            5 => Err(CryptoError::InputTooLarge),
            _ => Err(CryptoError::OutOfBounds),
        }
    }

    fn ptr_u32(ptr: *const u8) -> u32 {
        u32::try_from(ptr.addr()).expect("wasm32 pointers fit in u32")
    }

    fn mut_ptr_u32(ptr: *mut u8) -> u32 {
        u32::try_from(ptr.addr()).expect("wasm32 pointers fit in u32")
    }

    fn len_u32(len: usize) -> Result<u32, CryptoError> {
        u32::try_from(len).map_err(|_| CryptoError::InputTooLarge)
    }

    pub(super) fn sha256_impl(data: &[u8]) -> [u8; 32] {
        if let Ok(len) = len_u32(data.len()) {
            let mut out = [0_u8; 32];
            // SAFETY: pointers and lengths refer to valid wasm32 linear memory slices.
            let rc = unsafe {
                sha256(
                    ptr_u32(data.as_ptr()),
                    len,
                    mut_ptr_u32(out.as_mut_ptr()),
                )
            };
            if rc == 0 {
                return out;
            }
        }
        portable_sha256(data)
    }

    pub(super) fn hmac_sha256_impl(key: &[u8], data: &[u8]) -> [u8; 32] {
        if let (Ok(klen), Ok(dlen)) = (len_u32(key.len()), len_u32(data.len()))
        {
            let mut out = [0_u8; 32];
            // SAFETY: pointers and lengths refer to valid wasm32 linear memory slices.
            let rc = unsafe {
                hmac_sha256(
                    ptr_u32(key.as_ptr()),
                    klen,
                    ptr_u32(data.as_ptr()),
                    dlen,
                    mut_ptr_u32(out.as_mut_ptr()),
                )
            };
            if rc == 0 {
                return out;
            }
        }
        portable_hmac_sha256(key, data)
    }

    pub(super) fn hmac_sha256_verify_impl(
        key: &[u8],
        data: &[u8],
        tag: &[u8],
    ) -> bool {
        if let (Ok(klen), Ok(dlen), Ok(tlen)) =
            (len_u32(key.len()), len_u32(data.len()), len_u32(tag.len()))
        {
            // SAFETY: pointers and lengths refer to valid wasm32 linear memory slices.
            let rc = unsafe {
                hmac_sha256_verify(
                    ptr_u32(key.as_ptr()),
                    klen,
                    ptr_u32(data.as_ptr()),
                    dlen,
                    ptr_u32(tag.as_ptr()),
                    tlen,
                )
            };
            if rc == 0 {
                return true;
            }
            if rc == 3 {
                return false;
            }
        }
        portable_hmac_sha256_verify(key, data, tag)
    }

    fn portable_sha256(data: &[u8]) -> [u8; 32] {
        use sha2::{Digest as _, Sha256};
        let mut h = Sha256::new();
        h.update(data);
        h.finalize().into()
    }

    fn portable_hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
        use hmac::{Hmac, Mac};
        use sha2::Sha256;
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key)
            .expect("HMAC accepts any key length");
        mac.update(data);
        mac.finalize().into_bytes().into()
    }

    fn portable_hmac_sha256_verify(
        key: &[u8],
        data: &[u8],
        tag: &[u8],
    ) -> bool {
        use hmac::{Hmac, Mac};
        use sha2::Sha256;
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key)
            .expect("HMAC accepts any key length");
        mac.update(data);
        mac.verify_slice(tag).is_ok()
    }

    pub(super) fn aes_256_gcm_seal_impl(
        key: &[u8; 32],
        nonce: &[u8; 12],
        aad: &[u8],
        plaintext: &[u8],
    ) -> Result<Vec<u8>, CryptoError> {
        let alen = len_u32(aad.len())?;
        let plen = len_u32(plaintext.len())?;
        let cap = plaintext
            .len()
            .checked_add(16)
            .ok_or(CryptoError::InputTooLarge)?;
        let cap_u32 = len_u32(cap)?;
        let mut out = vec![0_u8; cap];
        let mut out_len = 0_u32;
        // SAFETY: all pointers/lengths refer to valid slices and a stack u32.
        let rc = unsafe {
            aes_256_gcm_seal(
                ptr_u32(key.as_ptr()),
                ptr_u32(nonce.as_ptr()),
                ptr_u32(aad.as_ptr()),
                alen,
                ptr_u32(plaintext.as_ptr()),
                plen,
                mut_ptr_u32(out.as_mut_ptr()),
                cap_u32,
                u32::try_from(std::ptr::from_mut(&mut out_len).addr())
                    .expect("wasm32 pointers fit in u32"),
            )
        };
        status_to_err(rc)?;
        out.truncate(
            usize::try_from(out_len).map_err(|_| CryptoError::OutOfBounds)?,
        );
        Ok(out)
    }

    pub(super) fn aes_256_gcm_open_impl(
        key: &[u8; 32],
        nonce: &[u8; 12],
        aad: &[u8],
        ciphertext_and_tag: &[u8],
    ) -> Result<Vec<u8>, CryptoError> {
        let plain_cap = ciphertext_and_tag
            .len()
            .checked_sub(16)
            .ok_or(CryptoError::AuthFailed)?;
        let alen = len_u32(aad.len())?;
        let clen = len_u32(ciphertext_and_tag.len())?;
        let cap_u32 = len_u32(plain_cap)?;
        let mut out = vec![0_u8; plain_cap];
        let mut out_len = 0_u32;
        // SAFETY: all pointers/lengths refer to valid slices and a stack u32.
        let rc = unsafe {
            aes_256_gcm_open(
                ptr_u32(key.as_ptr()),
                ptr_u32(nonce.as_ptr()),
                ptr_u32(aad.as_ptr()),
                alen,
                ptr_u32(ciphertext_and_tag.as_ptr()),
                clen,
                mut_ptr_u32(out.as_mut_ptr()),
                cap_u32,
                u32::try_from(std::ptr::from_mut(&mut out_len).addr())
                    .expect("wasm32 pointers fit in u32"),
            )
        };
        status_to_err(rc)?;
        out.truncate(
            usize::try_from(out_len).map_err(|_| CryptoError::OutOfBounds)?,
        );
        Ok(out)
    }

    pub(super) fn aes_256_cbc_encrypt_impl(
        key: &[u8; 32],
        iv: &[u8; 16],
        plaintext: &[u8],
    ) -> Result<Vec<u8>, CryptoError> {
        let plen = len_u32(plaintext.len())?;
        let cap = (plaintext.len() / 16 + 1)
            .checked_mul(16)
            .ok_or(CryptoError::InputTooLarge)?;
        let cap_u32 = len_u32(cap)?;
        let mut out = vec![0_u8; cap];
        let mut out_len = 0_u32;
        // SAFETY: all pointers/lengths refer to valid slices and a stack u32.
        let rc = unsafe {
            aes_256_cbc_encrypt(
                ptr_u32(key.as_ptr()),
                ptr_u32(iv.as_ptr()),
                ptr_u32(plaintext.as_ptr()),
                plen,
                mut_ptr_u32(out.as_mut_ptr()),
                cap_u32,
                u32::try_from(std::ptr::from_mut(&mut out_len).addr())
                    .expect("wasm32 pointers fit in u32"),
            )
        };
        status_to_err(rc)?;
        out.truncate(
            usize::try_from(out_len).map_err(|_| CryptoError::OutOfBounds)?,
        );
        Ok(out)
    }

    pub(super) fn aes_256_cbc_decrypt_impl(
        key: &[u8; 32],
        iv: &[u8; 16],
        ciphertext: &[u8],
    ) -> Result<Vec<u8>, CryptoError> {
        let clen = len_u32(ciphertext.len())?;
        let mut out = vec![0_u8; ciphertext.len()];
        let mut out_len = 0_u32;
        // SAFETY: all pointers/lengths refer to valid slices and a stack u32.
        let rc = unsafe {
            aes_256_cbc_decrypt(
                ptr_u32(key.as_ptr()),
                ptr_u32(iv.as_ptr()),
                ptr_u32(ciphertext.as_ptr()),
                clen,
                mut_ptr_u32(out.as_mut_ptr()),
                clen,
                u32::try_from(std::ptr::from_mut(&mut out_len).addr())
                    .expect("wasm32 pointers fit in u32"),
            )
        };
        status_to_err(rc)?;
        out.truncate(
            usize::try_from(out_len).map_err(|_| CryptoError::OutOfBounds)?,
        );
        Ok(out)
    }
}

#[cfg(not(all(target_arch = "wasm32", feature = "host-crypto")))]
mod backend {
    use aes::Aes256;
    use aes::cipher::{
        BlockDecryptMut, BlockEncryptMut, KeyIvInit, block_padding::Pkcs7,
    };
    use aes_gcm::aead::{Aead, KeyInit, Payload};
    use aes_gcm::{Aes256Gcm, Nonce};
    use hmac::{Hmac, Mac};
    use sha2::{Digest, Sha256};

    use super::CryptoError;

    type HmacSha256 = Hmac<Sha256>;
    type Aes256CbcEnc = cbc::Encryptor<Aes256>;
    type Aes256CbcDec = cbc::Decryptor<Aes256>;

    pub(super) fn sha256_impl(data: &[u8]) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(data);
        hasher.finalize().into()
    }

    pub(super) fn hmac_sha256_impl(key: &[u8], data: &[u8]) -> [u8; 32] {
        let mut mac = <HmacSha256 as Mac>::new_from_slice(key)
            .expect("HMAC accepts keys of any length");
        mac.update(data);
        mac.finalize().into_bytes().into()
    }

    pub(super) fn hmac_sha256_verify_impl(
        key: &[u8],
        data: &[u8],
        tag: &[u8],
    ) -> bool {
        let mut mac = <HmacSha256 as Mac>::new_from_slice(key)
            .expect("HMAC accepts keys of any length");
        mac.update(data);
        mac.verify_slice(tag).is_ok()
    }

    pub(super) fn aes_256_gcm_seal_impl(
        key: &[u8; 32],
        nonce: &[u8; 12],
        aad: &[u8],
        plaintext: &[u8],
    ) -> Result<Vec<u8>, CryptoError> {
        let cipher = Aes256Gcm::new(key.into());
        cipher
            .encrypt(
                Nonce::from_slice(nonce),
                Payload {
                    msg: plaintext,
                    aad,
                },
            )
            .map_err(|_| CryptoError::AuthFailed)
    }

    pub(super) fn aes_256_gcm_open_impl(
        key: &[u8; 32],
        nonce: &[u8; 12],
        aad: &[u8],
        ciphertext_and_tag: &[u8],
    ) -> Result<Vec<u8>, CryptoError> {
        let cipher = Aes256Gcm::new(key.into());
        cipher
            .decrypt(
                Nonce::from_slice(nonce),
                Payload {
                    msg: ciphertext_and_tag,
                    aad,
                },
            )
            .map_err(|_| CryptoError::AuthFailed)
    }

    pub(super) fn aes_256_cbc_encrypt_impl(
        key: &[u8; 32],
        iv: &[u8; 16],
        plaintext: &[u8],
    ) -> Result<Vec<u8>, CryptoError> {
        let enc = Aes256CbcEnc::new_from_slices(key, iv)
            .map_err(|_| CryptoError::BadKey)?;
        Ok(enc.encrypt_padded_vec_mut::<Pkcs7>(plaintext))
    }

    pub(super) fn aes_256_cbc_decrypt_impl(
        key: &[u8; 32],
        iv: &[u8; 16],
        ciphertext: &[u8],
    ) -> Result<Vec<u8>, CryptoError> {
        if ciphertext.is_empty() || !ciphertext.len().is_multiple_of(16) {
            return Err(CryptoError::AuthFailed);
        }
        let dec = Aes256CbcDec::new_from_slices(key, iv)
            .map_err(|_| CryptoError::BadKey)?;
        dec.decrypt_padded_vec_mut::<Pkcs7>(ciphertext)
            .map_err(|_| CryptoError::AuthFailed)
    }
}

/// Computes SHA-256 over `data`.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    backend::sha256_impl(data)
}

/// Computes HMAC-SHA256 over `data` using `key`.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    backend::hmac_sha256_impl(key, data)
}

/// Verifies `tag` against HMAC-SHA256(`key`, `data`) in constant time.
pub fn hmac_sha256_verify(key: &[u8], data: &[u8], tag: &[u8]) -> bool {
    backend::hmac_sha256_verify_impl(key, data, tag)
}

/// Encrypts `plaintext` with AES-256-GCM, returning `ciphertext || 16-byte tag`.
///
/// # Errors
///
/// Returns [`CryptoError`] if encryption fails or input exceeds the host limit.
pub fn aes_256_gcm_seal(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    backend::aes_256_gcm_seal_impl(key, nonce, aad, plaintext)
}

/// Decrypts `ciphertext || 16-byte tag` with AES-256-GCM.
///
/// # Errors
///
/// Returns [`CryptoError::AuthFailed`] if authentication fails.
pub fn aes_256_gcm_open(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    ciphertext_and_tag: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    backend::aes_256_gcm_open_impl(key, nonce, aad, ciphertext_and_tag)
}

/// Encrypts `plaintext` with AES-256-CBC + PKCS#7 padding.
///
/// # Errors
///
/// Returns [`CryptoError`] if encryption fails.
pub fn aes_256_cbc_encrypt(
    key: &[u8; 32],
    iv: &[u8; 16],
    plaintext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    backend::aes_256_cbc_encrypt_impl(key, iv, plaintext)
}

/// Decrypts `ciphertext` with AES-256-CBC + PKCS#7 unpadding.
///
/// # Errors
///
/// Returns [`CryptoError::AuthFailed`] if ciphertext length or padding is invalid.
pub fn aes_256_cbc_decrypt(
    key: &[u8; 32],
    iv: &[u8; 16],
    ciphertext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    backend::aes_256_cbc_decrypt_impl(key, iv, ciphertext)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_and_hmac_work() {
        let digest = sha256(b"abc");
        assert_eq!(digest[0], 0xba);
        assert_eq!(digest[31], 0xad);
        let tag = hmac_sha256(b"k", b"msg");
        assert!(hmac_sha256_verify(b"k", b"msg", &tag));
        assert!(!hmac_sha256_verify(b"k", b"other", &tag));
    }

    #[test]
    fn aes_gcm_and_cbc_roundtrip() {
        let key = [0x11_u8; 32];
        let nonce = [0x22_u8; 12];
        let ct =
            aes_256_gcm_seal(&key, &nonce, b"aad", b"hello").expect("seal");
        assert_eq!(
            aes_256_gcm_open(&key, &nonce, b"aad", &ct).expect("open"),
            b"hello"
        );
        assert_eq!(
            aes_256_gcm_open(&key, &nonce, b"bad", &ct),
            Err(CryptoError::AuthFailed)
        );

        let iv = [0x33_u8; 16];
        let cbc_ct =
            aes_256_cbc_encrypt(&key, &iv, b"session-data").expect("cbc enc");
        assert_eq!(
            aes_256_cbc_decrypt(&key, &iv, &cbc_ct).expect("cbc dec"),
            b"session-data"
        );
    }
}
