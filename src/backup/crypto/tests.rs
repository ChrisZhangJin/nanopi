use super::*;

const PW: &str = "correct horse battery";
const LIMIT: usize = 1 << 20;

#[test]
fn round_trip_and_wrong_password() {
    let sealed = seal(b"hello", PW, MIN_ITERATIONS).unwrap();
    assert!(sealed.starts_with(MAGIC));
    assert!(!sealed.windows(5).any(|w| w == b"hello"));
    assert_eq!(open(&sealed, PW, LIMIT).unwrap().as_slice(), b"hello");
    assert_eq!(
        open(&sealed, "wrong password!", LIMIT).unwrap_err(),
        OPEN_FAILED
    );
}

#[test]
fn tampered_header_or_body_fails_authentication() {
    let sealed = seal(b"payload", PW, MIN_ITERATIONS).unwrap();
    let mut body = sealed.clone();
    *body.last_mut().unwrap() ^= 1;
    assert_eq!(open(&body, PW, LIMIT).unwrap_err(), OPEN_FAILED);
    // Raising the iteration count in the header keeps it in range but
    // breaks the AAD binding.
    let raised = rewrite_header(&sealed, |h| {
        h.replacen("\"iterations\":100000", "\"iterations\":100001", 1)
    });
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
    let crafted = rewrite_header(&sealed, |h| {
        h.replacen("\"iterations\":100000", "\"iterations\":999999999", 1)
    });
    assert!(open(&crafted, PW, LIMIT)
        .unwrap_err()
        .contains("iteration count"));
    let mut long = MAGIC.to_vec();
    long.extend_from_slice(&(u32::MAX).to_be_bytes());
    assert_eq!(open(&long, PW, LIMIT).unwrap_err(), "invalid backup header");
    assert_eq!(
        open(b"garbage", PW, LIMIT).unwrap_err(),
        "not a nanopi backup file"
    );
}

#[test]
fn compressed_payload_round_trips_shrinks_and_is_bounded() {
    let plain = b"profile = \"work\"\n".repeat(4096);
    let sealed = seal(&plain, PW, MIN_ITERATIONS).unwrap();
    assert!(sealed.len() < plain.len() / 4, "repetitive data compresses");
    assert!(sealed.len() <= sealed_bound(plain.len()));
    assert_eq!(
        open(&sealed, PW, plain.len()).unwrap().as_slice(),
        plain.as_slice()
    );
    // The stated length is checked before any allocation or inflation.
    assert!(open(&sealed, PW, plain.len() - 1)
        .unwrap_err()
        .contains("size limit"));
    // Incompressible data stays within the preallocated bound.
    let noise: Vec<u8> = (0..200_000u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    let sealed = seal(&noise, PW, MIN_ITERATIONS).unwrap();
    assert!(sealed.len() <= sealed_bound(noise.len()));
    assert_eq!(
        open(&sealed, PW, LIMIT).unwrap().as_slice(),
        noise.as_slice()
    );
    assert_eq!(
        open(&seal(b"", PW, MIN_ITERATIONS).unwrap(), PW, LIMIT)
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn version_one_files_still_open_and_compression_flag_is_authenticated() {
    let v1 = seal_v1(b"legacy", PW, MIN_ITERATIONS).unwrap();
    assert_eq!(open(&v1, PW, LIMIT).unwrap().as_slice(), b"legacy");
    assert!(open(&v1, PW, 3).unwrap_err().contains("size limit"));
    // Claiming compression on a v1 file (or stripping it from v2)
    // is refused before key derivation…
    let claimed = rewrite_header(&v1, |h| h.replacen("}", ",\"compression\":\"deflate\"}", 1));
    assert!(open(&claimed, PW, LIMIT)
        .unwrap_err()
        .contains("compression"));
    let v2 = seal(b"modern", PW, MIN_ITERATIONS).unwrap();
    let stripped = rewrite_header(&v2, |h| h.replacen(",\"compression\":\"deflate\"", "", 1));
    assert!(open(&stripped, PW, LIMIT)
        .unwrap_err()
        .contains("compression"));
    // …and a consistent downgrade to v1 breaks authentication.
    let downgraded = rewrite_header(&v2, |h| {
        h.replacen("\"version\":2", "\"version\":1", 1).replacen(
            ",\"compression\":\"deflate\"",
            "",
            1,
        )
    });
    assert_eq!(open(&downgraded, PW, LIMIT).unwrap_err(), OPEN_FAILED);
    let future = rewrite_header(&v2, |h| h.replacen("\"version\":2", "\"version\":3", 1));
    assert!(open(&future, PW, LIMIT).unwrap_err().contains("version 3"));
}

#[test]
fn malformed_compressed_streams_are_refused() {
    assert!(decompress(b"short", LIMIT).is_err());
    let mut packed = compress(b"hello world").unwrap();
    packed[..LEN_PREFIX].copy_from_slice(&20u64.to_be_bytes());
    assert!(
        decompress(&packed, LIMIT).is_err(),
        "stated length must match"
    );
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
