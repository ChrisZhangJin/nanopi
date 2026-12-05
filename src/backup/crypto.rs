//! Password-based authenticated encryption for backup bundles.
//!
//! Everything comes from `ring` (already in the tree for TLS and memory
//! digests): PBKDF2-HMAC-SHA256 derives a 256-bit key from the password
//! and a random salt, and AES-256-GCM seals the payload. The plaintext
//! header (format, KDF parameters, salt, nonce) is bound to the
//! ciphertext as associated data, so tampering with any of it — e.g.
//! lowering the iteration count — fails authentication.
//!
//! The header is untrusted on import: its size and every KDF parameter
//! are bounded before any key derivation runs, so a crafted file cannot
//! make nanopi spin on a billion PBKDF2 rounds or allocate a huge salt.
//!
//! File layout:
//!
//! ```text
//! MAGIC (14 bytes) | header length (u32 BE) | header JSON | ciphertext ‖ tag
//! ```
//!
//! **Versions.** Version 1 seals the payload as is. Version 2 (written
//! today) seals `plain length (u64 BE) ‖ raw DEFLATE(plain)` and says so
//! in the header (`"compression": "deflate"`), which is part of the
//! authenticated data. Both are read. Decompression only happens after
//! authentication, into a buffer preallocated to the stated length, which
//! is checked against the caller's limit first — a bundle cannot inflate
//! past it.
//!
//! **Compress-then-encrypt** leaks the compressed length. That is only an
//! oracle when an attacker can mix chosen data with a secret and observe
//! many resulting sizes (CRIME/BREACH). A backup is a one-shot, offline,
//! password-sealed file built from the user's own data, so there is no
//! such feedback loop.

use std::num::NonZeroU32;

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use ring::{aead, pbkdf2, rand::{SecureRandom, SystemRandom}};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

pub(crate) const MAGIC: &[u8] = b"NANOPI-BACKUP\n";
pub(crate) const DEFAULT_ITERATIONS: u32 = 600_000;
/// Lower bound accepted on import (and the floor for tests).
pub(crate) const MIN_ITERATIONS: u32 = 100_000;
/// Upper bound accepted on import: a few seconds on slow hardware.
pub(crate) const MAX_ITERATIONS: u32 = 5_000_000;
const MAX_HEADER: usize = 1024;
const SALT_LEN: usize = 16;
pub(crate) const MIN_PASSWORD_CHARS: usize = 8;
pub(crate) const MAX_PASSWORD_BYTES: usize = 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    format: String,
    version: u32,
    kdf: String,
    iterations: u32,
    salt: String,
    cipher: String,
    nonce: String,
    /// Absent in version 1; `"deflate"` in version 2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compression: Option<String>,
}

const FORMAT: &str = "nanopi-backup";
/// Uncompressed payload (still read).
const VERSION_PLAIN: u32 = 1;
/// `u64 BE length ‖ raw DEFLATE` payload (written).
const VERSION: u32 = 2;
const COMPRESSION: &str = "deflate";
const LEN_PREFIX: usize = 8;
const KDF: &str = "pbkdf2-hmac-sha256";
const CIPHER: &str = "aes-256-gcm";

/// Fixed, content-free error: never says *why* authentication failed.
pub(crate) const OPEN_FAILED: &str = "cannot decrypt backup: wrong password or corrupted/tampered file";

pub(crate) fn check_password(password: &str) -> Result<(), String> {
    if password.chars().count() < MIN_PASSWORD_CHARS {
        return Err(format!("password must be at least {MIN_PASSWORD_CHARS} characters"));
    }
    if password.len() > MAX_PASSWORD_BYTES {
        return Err("password is too long".into());
    }
    Ok(())
}

fn derive(password: &str, salt: &[u8], iterations: u32) -> Result<aead::LessSafeKey, String> {
    let iterations = NonZeroU32::new(iterations).ok_or("invalid iteration count")?;
    let mut key = Zeroizing::new([0u8; 32]);
    pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA256, iterations, salt, password.as_bytes(), key.as_mut());
    let unbound = aead::UnboundKey::new(&aead::AES_256_GCM, key.as_ref()).map_err(|_| "cannot create cipher key")?;
    Ok(aead::LessSafeKey::new(unbound))
}

fn aad(header: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(MAGIC.len() + 4 + header.len());
    v.extend_from_slice(MAGIC);
    v.extend_from_slice(&(header.len() as u32).to_be_bytes());
    v.extend_from_slice(header);
    v
}

/// Largest sealed file a payload of `plain_len` bytes can produce: the
/// DEFLATE output buffer bound, the length prefix, header and tag.
pub(crate) fn sealed_bound(plain_len: usize) -> usize {
    deflate_bound(plain_len) + LEN_PREFIX + MAGIC.len() + 4 + MAX_HEADER + aead::AES_256_GCM.tag_len()
}

fn deflate_bound(n: usize) -> usize {
    // Stored blocks cost 5 bytes per ≤64 KiB; this is far above that.
    n + n / 8 + 4096
}

/// `plain length (u64 BE) ‖ raw DEFLATE(plain)`, in a wiped buffer that
/// is allocated once (no reallocation copies of the plaintext).
pub(crate) fn compress(plain: &[u8]) -> Result<Zeroizing<Vec<u8>>, String> {
    use miniz_oxide::deflate::core::{compress as deflate, create_comp_flags_from_zip_params, CompressorOxide, TDEFLFlush, TDEFLStatus};
    let mut out = Zeroizing::new(vec![0u8; LEN_PREFIX + deflate_bound(plain.len())]);
    out[..LEN_PREFIX].copy_from_slice(&(plain.len() as u64).to_be_bytes());
    // Level 6, negative window bits = raw DEFLATE (no zlib wrapper).
    let mut c = CompressorOxide::new(create_comp_flags_from_zip_params(6, -15, 0));
    let (status, read, written) = deflate(&mut c, plain, &mut out[LEN_PREFIX..], TDEFLFlush::Finish);
    if status != TDEFLStatus::Done || read != plain.len() {
        return Err("cannot compress backup".into());
    }
    out.truncate(LEN_PREFIX + written);
    Ok(out)
}

/// Inverse of [`compress`]. The stated length is bounded by `max_plain`
/// before anything is allocated, and the stream must fill it exactly.
fn decompress(packed: &[u8], max_plain: usize) -> Result<Zeroizing<Vec<u8>>, String> {
    use miniz_oxide::inflate::core::{decompress as inflate, inflate_flags, DecompressorOxide};
    use miniz_oxide::inflate::TINFLStatus;
    let malformed = || "backup contents are malformed".to_string();
    let len_bytes: [u8; LEN_PREFIX] = packed.get(..LEN_PREFIX).ok_or_else(malformed)?.try_into().unwrap();
    let len = u64::from_be_bytes(len_bytes);
    if len > max_plain as u64 {
        return Err("backup contents exceed the size limit".into());
    }
    let len = len as usize;
    let mut out = Zeroizing::new(vec![0u8; len]);
    let mut d = Box::<DecompressorOxide>::default();
    let stream = &packed[LEN_PREFIX..];
    let (status, read, written) = inflate(&mut d, stream, &mut out, 0, inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF);
    if status != TINFLStatus::Done || read != stream.len() || written != len {
        return Err(malformed());
    }
    Ok(out)
}

/// Compress, then encrypt `plain` with a key derived from `password`.
#[cfg(test)]
pub(crate) fn seal(plain: &[u8], password: &str, iterations: u32) -> Result<Vec<u8>, String> {
    seal_packed(&compress(plain)?, password, iterations)
}

/// Encrypt the output of [`compress`] (a version 2 file).
pub(crate) fn seal_packed(packed: &[u8], password: &str, iterations: u32) -> Result<Vec<u8>, String> {
    seal_version(packed, password, iterations, VERSION)
}

/// A version 1 (uncompressed) file, as nanopi 0.18.1 wrote them before
/// compression — for compatibility tests.
#[cfg(test)]
pub(crate) fn seal_v1(plain: &[u8], password: &str, iterations: u32) -> Result<Vec<u8>, String> {
    seal_version(plain, password, iterations, VERSION_PLAIN)
}

fn seal_version(payload: &[u8], password: &str, iterations: u32, version: u32) -> Result<Vec<u8>, String> {
    check_password(password)?;
    if !(MIN_ITERATIONS..=MAX_ITERATIONS).contains(&iterations) {
        return Err("iteration count out of range".into());
    }
    let rng = SystemRandom::new();
    let mut salt = [0u8; SALT_LEN];
    let mut nonce = [0u8; aead::NONCE_LEN];
    rng.fill(&mut salt).map_err(|_| "no system randomness")?;
    rng.fill(&mut nonce).map_err(|_| "no system randomness")?;
    let header = serde_json::to_vec(&Header {
        format: FORMAT.into(),
        version,
        kdf: KDF.into(),
        iterations,
        salt: B64.encode(salt),
        cipher: CIPHER.into(),
        nonce: B64.encode(nonce),
        compression: (version == VERSION).then(|| COMPRESSION.into()),
    })
    .map_err(|_| "cannot encode header")?;
    let key = derive(password, &salt, iterations)?;
    let mut buf = Zeroizing::new(Vec::with_capacity(payload.len() + aead::AES_256_GCM.tag_len()));
    buf.extend_from_slice(payload);
    key.seal_in_place_append_tag(aead::Nonce::assume_unique_for_key(nonce), aead::Aad::from(aad(&header)), &mut *buf)
        .map_err(|_| "encryption failed")?;
    let mut out = aad(&header);
    out.extend_from_slice(&buf);
    Ok(out)
}

/// Authenticate, decrypt and (version 2) decompress a bundle into at most
/// `max_plain` bytes. The returned buffer is wiped on drop.
#[cfg(test)]
pub(crate) fn open(data: &[u8], password: &str, max_plain: usize) -> Result<Zeroizing<Vec<u8>>, String> {
    open_with(data, password, max_plain, &mut |_| {})
}

/// [`open`], reporting the decrypt and decompress steps as they start.
pub(crate) fn open_with(
    data: &[u8],
    password: &str,
    max_plain: usize,
    progress: &mut dyn FnMut(super::Phase),
) -> Result<Zeroizing<Vec<u8>>, String> {
    let rest = data.strip_prefix(MAGIC).ok_or("not a nanopi backup file")?;
    let len_bytes: [u8; 4] = rest.get(..4).ok_or("truncated backup header")?.try_into().unwrap();
    let len = u32::from_be_bytes(len_bytes) as usize;
    if len == 0 || len > MAX_HEADER {
        return Err("invalid backup header".into());
    }
    let header_bytes = rest.get(4..4 + len).ok_or("truncated backup header")?;
    let body = &rest[4 + len..];
    let header: Header = serde_json::from_slice(header_bytes).map_err(|_| "invalid backup header")?;
    if header.format != FORMAT {
        return Err("not a nanopi backup file".into());
    }
    let compressed = match (header.version, header.compression.as_deref()) {
        (VERSION_PLAIN, None) => false,
        (VERSION, Some(COMPRESSION)) => true,
        (VERSION_PLAIN | VERSION, _) => return Err("unsupported backup compression".into()),
        (v, _) => return Err(format!("unsupported backup format version {v} (this nanopi reads versions {VERSION_PLAIN}–{VERSION})")),
    };
    if header.kdf != KDF || header.cipher != CIPHER {
        return Err("unsupported backup encryption parameters".into());
    }
    if !(MIN_ITERATIONS..=MAX_ITERATIONS).contains(&header.iterations) {
        return Err("backup KDF iteration count is outside the accepted range".into());
    }
    let salt = B64.decode(header.salt.as_bytes()).map_err(|_| "invalid backup header")?;
    if !(SALT_LEN..=64).contains(&salt.len()) {
        return Err("invalid backup header".into());
    }
    let nonce: [u8; aead::NONCE_LEN] = B64
        .decode(header.nonce.as_bytes())
        .ok()
        .and_then(|n| n.try_into().ok())
        .ok_or("invalid backup header")?;
    if body.len() < aead::AES_256_GCM.tag_len() {
        return Err(OPEN_FAILED.into());
    }
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(OPEN_FAILED.into());
    }
    progress(super::Phase::Decrypting { bytes: body.len() });
    let key = derive(password, &salt, header.iterations)?;
    let mut buf = Zeroizing::new(body.to_vec());
    let plain_len = key
        .open_in_place(aead::Nonce::assume_unique_for_key(nonce), aead::Aad::from(aad(header_bytes)), buf.as_mut_slice())
        .map_err(|_| OPEN_FAILED)?
        .len();
    buf.truncate(plain_len);
    if compressed {
        progress(super::Phase::Decompressing { bytes: buf.len() });
        decompress(&buf, max_plain)
    } else if buf.len() > max_plain {
        Err("backup contents exceed the size limit".into())
    } else {
        Ok(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PW: &str = "correct horse battery";
    const LIMIT: usize = 1 << 20;

    #[test]
    fn round_trip_and_wrong_password() {
        let sealed = seal(b"hello", PW, MIN_ITERATIONS).unwrap();
        assert!(sealed.starts_with(MAGIC));
        assert!(!sealed.windows(5).any(|w| w == b"hello"));
        assert_eq!(open(&sealed, PW, LIMIT).unwrap().as_slice(), b"hello");
        assert_eq!(open(&sealed, "wrong password!", LIMIT).unwrap_err(), OPEN_FAILED);
    }

    #[test]
    fn tampered_header_or_body_fails_authentication() {
        let sealed = seal(b"payload", PW, MIN_ITERATIONS).unwrap();
        let mut body = sealed.clone();
        *body.last_mut().unwrap() ^= 1;
        assert_eq!(open(&body, PW, LIMIT).unwrap_err(), OPEN_FAILED);
        // Raising the iteration count in the header keeps it in range but
        // breaks the AAD binding.
        let raised = rewrite_header(&sealed, |h| h.replacen("\"iterations\":100000", "\"iterations\":100001", 1));
        assert_eq!(open(&raised, PW, LIMIT).unwrap_err(), OPEN_FAILED);
    }

    /// Edit the header JSON and fix up its length prefix.
    fn rewrite_header(sealed: &[u8], edit: impl Fn(&str) -> String) -> Vec<u8> {
        let start = MAGIC.len() + 4;
        let len = u32::from_be_bytes(sealed[MAGIC.len()..start].try_into().unwrap()) as usize;
        let header = edit(std::str::from_utf8(&sealed[start..start + len]).unwrap());
        assert_ne!(header.as_bytes(), &sealed[start..start + len]);
        let mut out = MAGIC.to_vec();
        out.extend_from_slice(&(header.len() as u32).to_be_bytes());
        out.extend_from_slice(header.as_bytes());
        out.extend_from_slice(&sealed[start + len..]);
        out
    }

    #[test]
    fn untrusted_kdf_parameters_are_bounded_before_derivation() {
        let sealed = seal(b"x", PW, MIN_ITERATIONS).unwrap();
        let crafted = rewrite_header(&sealed, |h| h.replacen("\"iterations\":100000", "\"iterations\":999999999", 1));
        assert!(open(&crafted, PW, LIMIT).unwrap_err().contains("iteration count"));
        let mut long = MAGIC.to_vec();
        long.extend_from_slice(&(u32::MAX).to_be_bytes());
        assert_eq!(open(&long, PW, LIMIT).unwrap_err(), "invalid backup header");
        assert_eq!(open(b"garbage", PW, LIMIT).unwrap_err(), "not a nanopi backup file");
    }

    #[test]
    fn compressed_payload_round_trips_shrinks_and_is_bounded() {
        let plain = b"profile = \"work\"\n".repeat(4096);
        let sealed = seal(&plain, PW, MIN_ITERATIONS).unwrap();
        assert!(sealed.len() < plain.len() / 4, "repetitive data compresses");
        assert!(sealed.len() <= sealed_bound(plain.len()));
        assert_eq!(open(&sealed, PW, plain.len()).unwrap().as_slice(), plain.as_slice());
        // The stated length is checked before any allocation or inflation.
        assert!(open(&sealed, PW, plain.len() - 1).unwrap_err().contains("size limit"));
        // Incompressible data stays within the preallocated bound.
        let noise: Vec<u8> = (0..200_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        let sealed = seal(&noise, PW, MIN_ITERATIONS).unwrap();
        assert!(sealed.len() <= sealed_bound(noise.len()));
        assert_eq!(open(&sealed, PW, LIMIT).unwrap().as_slice(), noise.as_slice());
        assert_eq!(open(&seal(b"", PW, MIN_ITERATIONS).unwrap(), PW, LIMIT).unwrap().len(), 0);
    }

    #[test]
    fn version_one_files_still_open_and_compression_flag_is_authenticated() {
        let v1 = seal_v1(b"legacy", PW, MIN_ITERATIONS).unwrap();
        assert_eq!(open(&v1, PW, LIMIT).unwrap().as_slice(), b"legacy");
        assert!(open(&v1, PW, 3).unwrap_err().contains("size limit"));
        // Claiming compression on a v1 file (or stripping it from v2)
        // is refused before key derivation…
        let claimed = rewrite_header(&v1, |h| h.replacen("}", ",\"compression\":\"deflate\"}", 1));
        assert!(open(&claimed, PW, LIMIT).unwrap_err().contains("compression"));
        let v2 = seal(b"modern", PW, MIN_ITERATIONS).unwrap();
        let stripped = rewrite_header(&v2, |h| h.replacen(",\"compression\":\"deflate\"", "", 1));
        assert!(open(&stripped, PW, LIMIT).unwrap_err().contains("compression"));
        // …and a consistent downgrade to v1 breaks authentication.
        let downgraded = rewrite_header(&v2, |h| h.replacen("\"version\":2", "\"version\":1", 1).replacen(",\"compression\":\"deflate\"", "", 1));
        assert_eq!(open(&downgraded, PW, LIMIT).unwrap_err(), OPEN_FAILED);
        let future = rewrite_header(&v2, |h| h.replacen("\"version\":2", "\"version\":3", 1));
        assert!(open(&future, PW, LIMIT).unwrap_err().contains("version 3"));
    }

    #[test]
    fn malformed_compressed_streams_are_refused() {
        assert!(decompress(b"short", LIMIT).is_err());
        let mut packed = compress(b"hello world").unwrap();
        packed[..LEN_PREFIX].copy_from_slice(&20u64.to_be_bytes());
        assert!(decompress(&packed, LIMIT).is_err(), "stated length must match");
        let mut packed = compress(b"hello world").unwrap();
        packed.push(0);
        assert!(decompress(&packed, LIMIT).is_err(), "trailing bytes");
        let mut huge = u64::MAX.to_be_bytes().to_vec();
        huge.extend_from_slice(&[0; 16]);
        assert!(decompress(&huge, LIMIT).unwrap_err().contains("size limit"));
    }

    #[test]
    fn short_passwords_are_refused_for_sealing() {
        assert!(seal(b"x", "short", MIN_ITERATIONS).is_err());
    }
}
