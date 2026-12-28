//! Pure zstd envelope codec for CAS objects.
//!
//! New CAS objects are wrapped in a fixed 17-byte header followed by payload:
//!
//! ```text
//! magic      8 bytes  b"UNFOBJ01"
//! tag        1 byte   0 = zstd-compressed, 2 = verbatim
//! orig_size  8 bytes  little-endian original byte length
//! payload    remaining bytes
//! ```
//!
//! This module is pure: it never touches the filesystem or SQLite.

use crate::error::CasError;
use crate::types::ContentHash;

/// Envelope magic bytes.
pub const MAGIC: &[u8; 8] = b"UNFOBJ01";
/// Tag for zstd-compressed payload.
pub const TAG_ZSTD: u8 = 0;
/// Tag for raw payload stored when compression would not shrink it.
pub const TAG_VERBATIM: u8 = 2;
/// Envelope header length: magic (8) + tag (1) + original size (8).
pub const HEADER_SIZE: usize = 17;
/// zstd compression level used for new objects.
pub const ZSTD_LEVEL: i32 = 3;

const TAG_OFFSET: usize = MAGIC.len();
const SIZE_OFFSET: usize = TAG_OFFSET + 1;

/// Encodes data into a zstd envelope.
///
/// Uses the zstd tag only when the compressed envelope is strictly smaller
/// than the verbatim envelope. If compression fails, the payload is stored
/// verbatim.
pub fn encode_object(data: &[u8]) -> Vec<u8> {
    let compressed = zstd::bulk::compress(data, ZSTD_LEVEL)
        .ok()
        .filter(|bytes| bytes.len() < data.len());
    let (tag, payload) = match compressed.as_deref() {
        Some(bytes) => (TAG_ZSTD, bytes),
        None => (TAG_VERBATIM, data),
    };

    let mut envelope = Vec::with_capacity(HEADER_SIZE + payload.len());
    envelope.extend_from_slice(MAGIC);
    envelope.push(tag);
    envelope.extend_from_slice(&(data.len() as u64).to_le_bytes());
    envelope.extend_from_slice(payload);
    envelope
}

/// Decodes and verifies an envelope against its expected BLAKE3 hash.
///
/// Validates the header, decodes the payload within the declared size limit,
/// checks the decoded length, and verifies the content hash before returning
/// any bytes.
pub fn decode_object(expected_hash: &ContentHash, bytes: &[u8]) -> Result<Vec<u8>, CasError> {
    let (tag, orig_size, payload) = parse_header(bytes)?;
    let decoded = decode_payload(tag, orig_size, payload)?;
    verify_hash(expected_hash, &decoded)?;
    Ok(decoded)
}

fn parse_header(bytes: &[u8]) -> Result<(u8, usize, &[u8]), CasError> {
    if bytes.len() < HEADER_SIZE {
        return Err(CasError::IntegrityFailure(format!(
            "envelope too short: {} bytes, need at least {}",
            bytes.len(),
            HEADER_SIZE
        )));
    }
    if &bytes[..MAGIC.len()] != MAGIC {
        return Err(CasError::IntegrityFailure(format!(
            "invalid envelope magic: {:02x?}",
            &bytes[..MAGIC.len()]
        )));
    }
    let tag = bytes[TAG_OFFSET];
    let mut size_bytes = [0u8; 8];
    size_bytes.copy_from_slice(&bytes[SIZE_OFFSET..HEADER_SIZE]);
    let declared = u64::from_le_bytes(size_bytes);
    let orig_size = usize::try_from(declared).map_err(|_| {
        CasError::IntegrityFailure(format!(
            "declared size {declared} does not fit in address space"
        ))
    })?;
    Ok((tag, orig_size, &bytes[HEADER_SIZE..]))
}

fn decode_payload(tag: u8, orig_size: usize, payload: &[u8]) -> Result<Vec<u8>, CasError> {
    match tag {
        TAG_VERBATIM => {
            if payload.len() != orig_size {
                return Err(size_mismatch(orig_size, payload.len()));
            }
            Ok(payload.to_vec())
        }
        TAG_ZSTD => {
            let decoded = zstd::bulk::decompress(payload, orig_size).map_err(|err| {
                CasError::IntegrityFailure(format!("zstd decompression failed: {err}"))
            })?;
            if decoded.len() != orig_size {
                return Err(size_mismatch(orig_size, decoded.len()));
            }
            Ok(decoded)
        }
        _ => Err(CasError::IntegrityFailure(format!(
            "unsupported envelope tag: {tag}"
        ))),
    }
}

fn size_mismatch(declared: usize, actual: usize) -> CasError {
    CasError::IntegrityFailure(format!(
        "declared size {declared} does not match decoded size {actual}"
    ))
}

fn verify_hash(expected: &ContentHash, decoded: &[u8]) -> Result<(), CasError> {
    let actual = blake3::hash(decoded);
    let actual_hex = actual.to_hex();
    if actual_hex.as_str() != expected.0 {
        return Err(CasError::IntegrityFailure(format!(
            "content hash mismatch: expected {}, got {actual_hex}",
            expected.0
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash_of(data: &[u8]) -> ContentHash {
        ContentHash(blake3::hash(data).to_hex().to_string())
    }

    fn assert_integrity(result: Result<Vec<u8>, CasError>, needle: &str) {
        match result {
            Err(CasError::IntegrityFailure(message)) => {
                assert!(
                    message.contains(needle),
                    "message {message:?} missing {needle:?}"
                );
            }
            other => {
                panic!("expected IntegrityFailure containing {needle:?}, got {other:?}")
            }
        }
    }

    fn round_trip(data: &[u8]) {
        let envelope = encode_object(data);
        let hash = hash_of(data);
        let decoded = decode_object(&hash, &envelope).expect("decode should succeed");
        assert_eq!(decoded, data);
    }

    fn pseudo_random(len: usize) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(len);
        let mut counter: u64 = 0;
        while bytes.len() < len {
            let block = blake3::hash(&counter.to_le_bytes());
            bytes.extend_from_slice(block.as_bytes());
            counter += 1;
        }
        bytes.truncate(len);
        bytes
    }

    fn write_declared_size(envelope: &mut [u8], size: u64) {
        envelope[SIZE_OFFSET..HEADER_SIZE].copy_from_slice(&size.to_le_bytes());
    }

    #[test]
    fn header_constants_match_format() {
        assert_eq!(MAGIC, b"UNFOBJ01");
        assert_eq!(MAGIC.len(), 8);
        assert_eq!(TAG_ZSTD, 0);
        assert_eq!(TAG_VERBATIM, 2);
        assert_eq!(HEADER_SIZE, 17);
        assert_eq!(ZSTD_LEVEL, 3);
    }

    #[test]
    fn envelope_header_has_expected_fields() {
        let data = b"header check";
        let envelope = encode_object(data);
        assert_eq!(&envelope[..MAGIC.len()], MAGIC);
        let tag = envelope[TAG_OFFSET];
        assert!(tag == TAG_ZSTD || tag == TAG_VERBATIM);
        let mut size_bytes = [0u8; 8];
        size_bytes.copy_from_slice(&envelope[SIZE_OFFSET..HEADER_SIZE]);
        assert_eq!(u64::from_le_bytes(size_bytes), data.len() as u64);
    }

    #[test]
    fn round_trips_empty_input() {
        round_trip(b"");
        let envelope = encode_object(b"");
        assert_eq!(envelope[TAG_OFFSET], TAG_VERBATIM);
        assert_eq!(envelope.len(), HEADER_SIZE);
    }

    #[test]
    fn round_trips_single_bytes() {
        for byte in 0..=u8::MAX {
            round_trip(&[byte]);
        }
    }

    #[test]
    fn round_trips_text() {
        round_trip(b"hello world\nthis is a text file\n");
        round_trip(&b"repeated line\n".repeat(500));
    }

    #[test]
    fn round_trips_binary_like_bytes() {
        let mut data = Vec::new();
        for _ in 0..8 {
            data.extend(0..=u8::MAX);
        }
        round_trip(&data);
    }

    #[test]
    fn round_trips_incompressible_random_bytes() {
        round_trip(&pseudo_random(4096));
    }

    #[test]
    fn round_trips_large_inputs() {
        let mut text = Vec::with_capacity(250_000);
        for index in 0..10_000 {
            text.extend_from_slice(format!("record {index}: value = {}\n", index % 97).as_bytes());
        }
        round_trip(&text);
        round_trip(&pseudo_random(65_536));
    }

    #[test]
    fn incompressible_input_uses_verbatim_tag_without_growth() {
        for len in [1, 16, 1024, 4096] {
            let data = pseudo_random(len);
            let envelope = encode_object(&data);
            assert_eq!(envelope[TAG_OFFSET], TAG_VERBATIM, "len {len}");
            assert_eq!(envelope.len(), HEADER_SIZE + data.len(), "len {len}");
            let decoded =
                decode_object(&hash_of(&data), &envelope).expect("verbatim decode should pass");
            assert_eq!(decoded, data);
        }
    }

    #[test]
    fn compressible_text_uses_zstd_and_shrinks() {
        let data = b"the quick brown fox jumps over the lazy dog\n".repeat(200);
        let envelope = encode_object(&data);
        assert_eq!(envelope[TAG_OFFSET], TAG_ZSTD);
        assert!(envelope.len() < data.len());
        assert!(envelope.len() < HEADER_SIZE + data.len());
        let decoded = decode_object(&hash_of(&data), &envelope).expect("zstd decode should pass");
        assert_eq!(decoded, data);
    }

    #[test]
    fn repeated_text_compression_ratio_is_high() {
        let data = b"UNFUDGED baseline scan compression ratio fixture line\n".repeat(2000);
        let envelope = encode_object(&data);
        assert_eq!(envelope[TAG_OFFSET], TAG_ZSTD);
        assert!(
            envelope.len() * 10 < data.len(),
            "expected at least 10x smaller, got {} from {}",
            envelope.len(),
            data.len()
        );
    }

    #[test]
    fn corrupt_magic_returns_integrity_failure() {
        let data = pseudo_random(64);
        let mut envelope = encode_object(&data);
        envelope[0] ^= 0xff;
        assert_integrity(decode_object(&hash_of(&data), &envelope), "magic");
    }

    #[test]
    fn corrupt_tag_returns_integrity_failure() {
        let data = pseudo_random(64);
        for bad_tag in [1u8, 3, 42, 255] {
            let mut envelope = encode_object(&data);
            envelope[TAG_OFFSET] = bad_tag;
            assert_integrity(decode_object(&hash_of(&data), &envelope), "tag");
        }
    }

    #[test]
    fn corrupt_declared_size_on_verbatim_returns_integrity_failure() {
        let data = pseudo_random(64);
        let base = encode_object(&data);
        assert_eq!(base[TAG_OFFSET], TAG_VERBATIM);
        for bad_size in [63u64, 65, 0, u64::MAX] {
            let mut envelope = base.clone();
            write_declared_size(&mut envelope, bad_size);
            assert_integrity(decode_object(&hash_of(&data), &envelope), "declared size");
        }
    }

    #[test]
    fn corrupt_declared_size_on_zstd_returns_integrity_failure() {
        let data = b"zstd declared-size mismatch fixture\n".repeat(50);
        let base = encode_object(&data);
        assert_eq!(base[TAG_OFFSET], TAG_ZSTD);
        let mut larger = base.clone();
        write_declared_size(&mut larger, data.len() as u64 + 1);
        assert_integrity(decode_object(&hash_of(&data), &larger), "declared size");
        let mut smaller = base.clone();
        write_declared_size(&mut smaller, data.len() as u64 - 1);
        assert_integrity(
            decode_object(&hash_of(&data), &smaller),
            "zstd decompression failed",
        );
        let mut huge = base;
        write_declared_size(&mut huge, u64::MAX);
        assert_integrity(decode_object(&hash_of(&data), &huge), "declared size");
    }

    #[test]
    fn truncated_header_returns_integrity_failure() {
        let data = b"truncated header fixture";
        let envelope = encode_object(data);
        for len in 0..HEADER_SIZE {
            assert_integrity(decode_object(&hash_of(data), &envelope[..len]), "too short");
        }
    }

    #[test]
    fn truncated_verbatim_payload_returns_integrity_failure() {
        let data = pseudo_random(64);
        let mut envelope = encode_object(&data);
        assert_eq!(envelope[TAG_OFFSET], TAG_VERBATIM);
        envelope.pop();
        assert_integrity(decode_object(&hash_of(&data), &envelope), "declared size");
    }

    #[test]
    fn truncated_zstd_payload_returns_integrity_failure() {
        let data = b"zstd truncated payload fixture\n".repeat(50);
        let envelope = encode_object(&data);
        assert_eq!(envelope[TAG_OFFSET], TAG_ZSTD);
        let truncated = &envelope[..HEADER_SIZE + 1];
        assert_integrity(
            decode_object(&hash_of(&data), truncated),
            "zstd decompression failed",
        );
    }

    #[test]
    fn wrong_expected_hash_returns_integrity_failure() {
        let zstd_data = b"wrong hash zstd fixture\n".repeat(20);
        let zstd_envelope = encode_object(&zstd_data);
        assert_eq!(zstd_envelope[TAG_OFFSET], TAG_ZSTD);
        assert_integrity(
            decode_object(&hash_of(b"different content"), &zstd_envelope),
            "hash mismatch",
        );

        let raw_data = pseudo_random(64);
        let raw_envelope = encode_object(&raw_data);
        assert_eq!(raw_envelope[TAG_OFFSET], TAG_VERBATIM);
        assert_integrity(
            decode_object(&hash_of(b"different content"), &raw_envelope),
            "hash mismatch",
        );
    }

    #[test]
    fn tampered_verbatim_payload_same_size_fails_hash() {
        let data = pseudo_random(64);
        let expected = hash_of(&data);
        let mut envelope = encode_object(&data);
        assert_eq!(envelope[TAG_OFFSET], TAG_VERBATIM);
        envelope[HEADER_SIZE] ^= 0xff;
        assert_integrity(decode_object(&expected, &envelope), "hash mismatch");
    }

    #[test]
    fn corrupt_zstd_payload_returns_integrity_failure() {
        let data = b"zstd corrupted payload fixture\n".repeat(50);
        let expected = hash_of(&data);
        let mut envelope = encode_object(&data);
        assert_eq!(envelope[TAG_OFFSET], TAG_ZSTD);
        for byte in &mut envelope[HEADER_SIZE..] {
            *byte ^= 0x5a;
        }
        match decode_object(&expected, &envelope) {
            Err(CasError::IntegrityFailure(message)) => {
                assert!(
                    message.contains("zstd decompression failed")
                        || message.contains("hash mismatch")
                        || message.contains("declared size"),
                    "unexpected integrity message: {message:?}"
                );
            }
            other => panic!("expected IntegrityFailure, got {other:?}"),
        }
    }
}
