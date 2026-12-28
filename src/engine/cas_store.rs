//! Filesystem layout and read/write operations for CAS objects.
//!
//! New objects live under `objects/zst/<prefix>/<suffix>` wrapped in the zstd
//! envelope from [`crate::engine::codec`]. Legacy raw objects at
//! `objects/<prefix>/<suffix>` stay readable and are never rewritten.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::error::CasError;
use crate::types::ContentHash;

use crate::engine::codec;

use super::verify_hash;

/// Subdirectory for compressed zstd envelopes.
pub(super) const ZST_DIR: &str = "zst";

/// Returns the legacy raw and compressed paths for a hash string.
///
/// `None` when the hash is not a non-empty hexadecimal string.
pub(super) fn layout_paths(store_path: &Path, hash: &str) -> Option<(PathBuf, PathBuf)> {
    if !is_hex_hash(hash) {
        return None;
    }
    let prefix = &hash[..2];
    let suffix = &hash[2..];
    let legacy = store_path.join(prefix).join(suffix);
    let compressed = store_path.join(ZST_DIR).join(prefix).join(suffix);
    Some((legacy, compressed))
}

/// Checks whether an object exists in either layout.
pub(super) fn object_exists(store_path: &Path, hash: &ContentHash) -> bool {
    let Some((legacy, compressed)) = layout_paths(store_path, &hash.0) else {
        return false;
    };
    compressed.exists() || legacy.exists()
}

/// Stores an encoded object under the compressed layout.
///
/// Skips the write when the hash already exists in either layout.
pub(super) fn store_object(
    store_path: &Path,
    hash: &ContentHash,
    data: &[u8],
) -> Result<(), CasError> {
    if object_exists(store_path, hash) {
        return Ok(());
    }
    let Some((_, compressed)) = layout_paths(store_path, &hash.0) else {
        return Err(invalid_hash(&hash.0));
    };
    if let Some(parent) = compressed.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&compressed, codec::encode_object(data))?;
    Ok(())
}

/// Loads an object, preferring the compressed layout over the legacy layout.
///
/// A present compressed object is decoded and verified; corruption is a hard
/// integrity error with no fallback to legacy bytes. Missing compressed
/// objects fall back to the legacy raw path, which is hash-verified.
pub(super) fn load_object(store_path: &Path, hash: &ContentHash) -> Result<Vec<u8>, CasError> {
    let Some((legacy, compressed)) = layout_paths(store_path, &hash.0) else {
        return Err(CasError::ObjectNotFound(hash.to_string()));
    };
    if let Some(bytes) = read_optional(&compressed)? {
        return codec::decode_object(hash, &bytes);
    }
    let Some(bytes) = read_optional(&legacy)? else {
        return Err(CasError::ObjectNotFound(hash.to_string()));
    };
    if !verify_hash(&bytes, hash) {
        return Err(CasError::IntegrityFailure(format!(
            "legacy object hash mismatch: expected {}, got {}",
            hash.0,
            super::hash_content(&bytes).0
        )));
    }
    Ok(bytes)
}

/// Returns file size in bytes, treating a missing path as zero.
pub(super) fn file_size_if_exists(path: &Path) -> Result<u64, CasError> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(metadata.len()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(0),
        Err(err) => Err(err.into()),
    }
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, CasError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn is_hex_hash(hash: &str) -> bool {
    hash.len() >= 3 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn invalid_hash(hash: &str) -> CasError {
    CasError::IntegrityFailure(format!("invalid content hash: {hash}"))
}
