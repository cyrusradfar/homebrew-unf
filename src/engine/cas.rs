//! Content-Addressable Storage (CAS) implementation.
//!
//! Provides a flat-file object store using BLAKE3 hashing for content
//! deduplication. Objects are stored immutably and addressed by their
//! content hash.
//!
//! ## Storage Layout
//!
//! New objects are written as compressed envelopes under `objects/zst/`:
//!
//! ```text
//! {store_path}/
//!   ab/
//!     cd1234567890...        (legacy raw, read-only compatibility)
//!   zst/
//!     ab/
//!       cd1234567890...      (new compressed envelopes)
//! ```
//!
//! This follows the SUPER principle: pure hashing functions have no side
//! effects, while I/O functions explicitly interact with the filesystem.

use std::collections::HashSet;
use std::path::Path;

use blake3;

use crate::error::CasError;
use crate::types::ContentHash;

#[path = "cas_gc.rs"]
mod cas_gc;
#[path = "cas_store.rs"]
mod cas_store;

/// Computes the BLAKE3 hash of the given data.
///
/// This is a pure function: same input always produces the same output,
/// with no side effects.
///
/// # Arguments
///
/// * `data` - The bytes to hash
///
/// # Returns
///
/// A `ContentHash` containing the 64-character hex digest.
///
/// # Examples
///
/// ```
/// use unfudged::engine::cas::hash_content;
///
/// let data = b"hello world";
/// let hash1 = hash_content(data);
/// let hash2 = hash_content(data);
/// assert_eq!(hash1, hash2); // Deterministic
/// ```
pub fn hash_content(data: &[u8]) -> ContentHash {
    let hash = blake3::hash(data);
    ContentHash(hash.to_hex().to_string())
}

/// Verifies that data matches the expected content hash.
///
/// This is a pure function that performs hash comparison without side effects.
///
/// # Arguments
///
/// * `data` - The bytes to verify
/// * `expected` - The hash to verify against
///
/// # Returns
///
/// `true` if the hash of `data` matches `expected`, `false` otherwise.
///
/// # Examples
///
/// ```
/// use unfudged::engine::cas::{hash_content, verify_hash};
///
/// let data = b"hello world";
/// let hash = hash_content(data);
/// assert!(verify_hash(data, &hash));
/// assert!(!verify_hash(b"goodbye", &hash));
/// ```
pub fn verify_hash(data: &[u8], expected: &ContentHash) -> bool {
    let actual = hash_content(data);
    actual == *expected
}

/// Counts the number of lines in a byte slice.
///
/// Empty content returns 0. Content with no newlines returns 1.
/// Trailing newline does not add an extra line.
pub fn count_lines(data: &[u8]) -> u64 {
    if data.is_empty() {
        return 0;
    }
    let count = data.iter().filter(|&&b| b == b'\n').count() as u64;
    if data.last() == Some(&b'\n') {
        count
    } else {
        count + 1
    }
}

/// Statistics from a CAS garbage collection run.
#[derive(Debug, Clone, Default)]
pub struct GcStats {
    /// Number of unreferenced objects deleted.
    pub objects_removed: u64,
    /// Total bytes freed by deleting unreferenced objects.
    pub bytes_freed: u64,
}

/// Checks if an object exists in either the compressed or legacy layout.
///
/// # Arguments
///
/// * `store_path` - Root directory of the object store
/// * `hash` - The content hash to check
///
/// # Returns
///
/// `true` if the object exists, `false` otherwise.
///
/// # Examples
///
/// ```no_run
/// use std::path::Path;
/// use unfudged::engine::cas::{object_exists, hash_content};
/// use unfudged::types::ContentHash;
///
/// let store = Path::new(".unfudged/objects");
/// let hash = ContentHash("ab1234567890".to_string());
/// if object_exists(store, &hash) {
///     println!("Object already stored");
/// }
/// ```
pub fn object_exists(store_path: &Path, hash: &ContentHash) -> bool {
    cas_store::object_exists(store_path, hash)
}

/// Stores an object in the CAS using the compressed layout.
///
/// Writes the encoded data under `objects/zst/<prefix>/<suffix>`. If the
/// object already exists in either layout, this is a no-op.
///
/// # Arguments
///
/// * `store_path` - Root directory of the object store
/// * `hash` - The content hash (should match `hash_content(data)`)
/// * `data` - The bytes to store
///
/// # Errors
///
/// Returns `CasError::Io` if directory creation or file writing fails.
///
/// # Examples
///
/// ```no_run
/// use std::path::Path;
/// use unfudged::engine::cas::{hash_content, store_object};
///
/// let data = b"hello world";
/// let hash = hash_content(data);
/// let store = Path::new(".unfudged/objects");
/// store_object(store, &hash, data).expect("Failed to store object");
/// ```
pub fn store_object(store_path: &Path, hash: &ContentHash, data: &[u8]) -> Result<(), CasError> {
    cas_store::store_object(store_path, hash, data)
}

/// Loads an object from the CAS, decompressing and verifying it.
///
/// Checks the compressed layout first. If it is missing, reads the legacy raw
/// layout and verifies its BLAKE3 hash. Corrupt objects are hard errors and
/// never fall back to unverified bytes.
///
/// # Errors
///
/// * `CasError::ObjectNotFound` if the object does not exist in either layout
/// * `CasError::IntegrityFailure` if envelope or content-hash verification fails
/// * `CasError::Io` if reading the file fails
///
/// # Examples
///
/// ```no_run
/// use std::path::Path;
/// use unfudged::engine::cas::{hash_content, store_object, load_object};
///
/// let data = b"hello world";
/// let hash = hash_content(data);
/// let store = Path::new(".unfudged/objects");
///
/// store_object(store, &hash, data).expect("Failed to store");
/// let loaded = load_object(store, &hash).expect("Failed to load");
/// assert_eq!(data, &loaded[..]);
/// ```
pub fn load_object(store_path: &Path, hash: &ContentHash) -> Result<Vec<u8>, CasError> {
    cas_store::load_object(store_path, hash)
}

/// Lists all object hashes across both layouts.
///
/// Returns the sorted union of full hash strings (prefix + remainder) found
/// under the compressed and legacy layouts. Returns an empty vec if the store
/// directory does not exist.
///
/// # Errors
///
/// Returns `CasError::Io` if directory traversal fails.
///
/// # Examples
///
/// ```no_run
/// use std::path::Path;
/// use unfudged::engine::cas::list_all_objects;
///
/// let store = Path::new(".unfudged/objects");
/// let all_objects = list_all_objects(store).expect("Failed to list objects");
/// println!("Found {} objects", all_objects.len());
/// ```
pub fn list_all_objects(store_path: &Path) -> Result<Vec<String>, CasError> {
    cas_gc::list_all_objects(store_path)
}

/// Deletes an object from both layouts.
///
/// Returns the total size in bytes freed. If the object does not exist,
/// returns 0 (idempotent). Removes empty prefix directories after deletion.
///
/// # Errors
///
/// Returns `CasError::Io` if deletion fails.
///
/// # Examples
///
/// ```no_run
/// use std::path::Path;
/// use unfudged::engine::cas::{hash_content, store_object, delete_object};
///
/// let data = b"temporary data";
/// let hash = hash_content(data);
/// let store = Path::new(".unfudged/objects");
///
/// store_object(store, &hash, data).expect("Failed to store");
/// let freed = delete_object(store, &hash.0).expect("Failed to delete");
/// println!("Freed {} bytes", freed);
/// ```
pub fn delete_object(store_path: &Path, hash: &str) -> Result<u64, CasError> {
    cas_gc::delete_object(store_path, hash)
}

/// Garbage-collects CAS objects not referenced by any snapshot.
///
/// Walks both layouts and deletes every object whose hash is not in
/// `referenced`. If `dry_run` is true, counts what would be deleted without
/// deleting it.
///
/// # Errors
///
/// Returns `CasError::Io` if object traversal or deletion fails.
///
/// # Examples
///
/// ```no_run
/// use std::collections::HashSet;
/// use std::path::Path;
/// use unfudged::engine::cas::gc_unreferenced;
///
/// let store = Path::new(".unfudged/objects");
/// let mut referenced = HashSet::new();
/// referenced.insert("abcd1234...".to_string());
///
/// let stats = gc_unreferenced(store, &referenced, false)
///     .expect("GC failed");
/// println!("Removed {} objects, freed {} bytes",
///     stats.objects_removed, stats.bytes_freed);
/// ```
pub fn gc_unreferenced(
    store_path: &Path,
    referenced: &HashSet<String>,
    dry_run: bool,
) -> Result<GcStats, CasError> {
    cas_gc::gc_unreferenced(store_path, referenced, dry_run)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;

    use crate::engine::codec;

    fn legacy_path(store: &Path, hash: &ContentHash) -> PathBuf {
        cas_store::layout_paths(store, &hash.0)
            .expect("valid test hash")
            .0
    }

    fn compressed_path(store: &Path, hash: &ContentHash) -> PathBuf {
        cas_store::layout_paths(store, &hash.0)
            .expect("valid test hash")
            .1
    }

    fn write_legacy(store: &Path, hash: &ContentHash, data: &[u8]) {
        let path = legacy_path(store, hash);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create legacy prefix");
        }
        fs::write(path, data).expect("write legacy object");
    }

    fn assert_integrity(result: Result<Vec<u8>, CasError>, needle: &str) {
        match result {
            Err(CasError::IntegrityFailure(message)) => {
                assert!(
                    message.contains(needle),
                    "message {message:?} missing {needle:?}"
                );
            }
            other => panic!("expected IntegrityFailure containing {needle:?}, got {other:?}"),
        }
    }

    #[test]
    fn hash_content_is_deterministic() {
        let data = b"hello world";
        let hash1 = hash_content(data);
        let hash2 = hash_content(data);
        assert_eq!(hash1, hash2);
    }

    #[test]
    fn hash_content_produces_64_hex_chars() {
        let data = b"test";
        let hash = hash_content(data);
        assert_eq!(hash.0.len(), 64);
        assert!(hash.0.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn hash_content_differs_for_different_input() {
        let hash1 = hash_content(b"hello");
        let hash2 = hash_content(b"world");
        assert_ne!(hash1, hash2);
    }

    #[test]
    fn verify_hash_accepts_matching_data() {
        let data = b"test data";
        let hash = hash_content(data);
        assert!(verify_hash(data, &hash));
    }

    #[test]
    fn verify_hash_rejects_mismatched_data() {
        let hash = hash_content(b"original");
        assert!(!verify_hash(b"modified", &hash));
    }

    #[test]
    fn layout_paths_use_two_char_prefix_and_zst_subtree() {
        let store = Path::new("/tmp/store");
        let hash = "abcdef1234567890";
        let (legacy, compressed) = cas_store::layout_paths(store, hash).expect("valid hex hash");
        assert_eq!(legacy, Path::new("/tmp/store/ab/cdef1234567890"));
        assert_eq!(compressed, Path::new("/tmp/store/zst/ab/cdef1234567890"));
    }

    #[test]
    fn layout_paths_reject_invalid_hash() {
        let store = Path::new("/tmp/store");
        assert!(cas_store::layout_paths(store, "ab").is_none());
        assert!(cas_store::layout_paths(store, "zz/cd").is_none());
    }

    #[test]
    fn object_exists_returns_false_for_missing() {
        let store = TempDir::new().expect("Failed to create temp dir");
        let hash = ContentHash("ff".repeat(32));
        assert!(!object_exists(store.path(), &hash));
    }

    #[test]
    fn store_and_load_roundtrip() {
        let store = TempDir::new().expect("Failed to create temp dir");
        let data = b"roundtrip test data";
        let hash = hash_content(data);

        store_object(store.path(), &hash, data).expect("Failed to store");
        let loaded = load_object(store.path(), &hash).expect("Failed to load");

        assert_eq!(data, &loaded[..]);
    }

    #[test]
    fn new_store_writes_only_compressed_layout() {
        let store = TempDir::new().expect("Failed to create temp dir");
        let data = b"compressed layout test";
        let hash = hash_content(data);

        store_object(store.path(), &hash, data).expect("Failed to store");

        let compressed = compressed_path(store.path(), &hash);
        let legacy = legacy_path(store.path(), &hash);
        assert!(compressed.exists(), "compressed path must exist");
        assert!(
            !legacy.exists(),
            "legacy raw path must stay absent for new writes"
        );
        let bytes = fs::read(&compressed).expect("read envelope");
        assert_eq!(&bytes[..codec::MAGIC.len()], codec::MAGIC);
        assert_eq!(load_object(store.path(), &hash).expect("load"), data);
    }

    #[test]
    fn store_object_is_idempotent() {
        let store = TempDir::new().expect("Failed to create temp dir");
        let data = b"idempotent test";
        let hash = hash_content(data);

        store_object(store.path(), &hash, data).expect("First store failed");
        let first = fs::read(compressed_path(store.path(), &hash)).expect("read");
        store_object(store.path(), &hash, data).expect("Second store failed");
        let second = fs::read(compressed_path(store.path(), &hash)).expect("read");

        assert_eq!(first, second);
        assert_eq!(list_all_objects(store.path()).expect("list").len(), 1);
        assert_eq!(load_object(store.path(), &hash).expect("load"), data);
    }

    #[test]
    fn object_exists_returns_true_after_store() {
        let store = TempDir::new().expect("Failed to create temp dir");
        let data = b"existence test";
        let hash = hash_content(data);

        assert!(!object_exists(store.path(), &hash));
        store_object(store.path(), &hash, data).expect("Failed to store");
        assert!(object_exists(store.path(), &hash));
    }

    #[test]
    fn load_nonexistent_object_returns_error() {
        let store = TempDir::new().expect("Failed to create temp dir");
        let hash = ContentHash("ee".repeat(32));

        match load_object(store.path(), &hash) {
            Err(CasError::ObjectNotFound(h)) => assert_eq!(h, hash.to_string()),
            other => panic!("expected ObjectNotFound, got {other:?}"),
        }
    }

    #[test]
    fn deduplication_same_content_same_hash() {
        let store = TempDir::new().expect("Failed to create temp dir");
        let data = b"duplicate content";
        let hash = hash_content(data);

        store_object(store.path(), &hash, data).expect("First store failed");
        store_object(store.path(), &hash, data).expect("Second store failed");

        let compressed = compressed_path(store.path(), &hash);
        assert!(compressed.exists());
        assert!(!legacy_path(store.path(), &hash).exists());
        let all_files = list_all_objects(store.path()).expect("list");
        assert_eq!(all_files, vec![hash.0.clone()]);
        let loaded = load_object(store.path(), &hash).expect("Failed to load");
        assert_eq!(data, &loaded[..]);
    }

    #[test]
    fn store_creates_parent_directories() {
        let store = TempDir::new().expect("Failed to create temp dir");
        let data = b"nested directory test";
        let hash = hash_content(data);

        store_object(store.path(), &hash, data).expect("Failed to store");

        let path = compressed_path(store.path(), &hash);
        assert!(path.exists());
        assert!(path.parent().expect("No parent dir").exists());
    }

    #[test]
    fn legacy_raw_fixture_still_loads() {
        let store = TempDir::new().expect("Failed to create temp dir");
        let data = b"legacy raw object bytes";
        let hash = hash_content(data);
        write_legacy(store.path(), &hash, data);

        assert!(object_exists(store.path(), &hash));
        assert_eq!(
            list_all_objects(store.path()).expect("list"),
            vec![hash.0.clone()]
        );
        assert_eq!(load_object(store.path(), &hash).expect("load legacy"), data);
    }

    #[test]
    fn store_skips_existing_legacy_object_without_duplicate() {
        let store = TempDir::new().expect("Failed to create temp dir");
        let data = b"already legacy";
        let hash = hash_content(data);
        write_legacy(store.path(), &hash, data);

        store_object(store.path(), &hash, data).expect("skip legacy store");

        assert!(legacy_path(store.path(), &hash).exists());
        assert!(
            !compressed_path(store.path(), &hash).exists(),
            "must not duplicate existing legacy object into zst"
        );
        assert_eq!(load_object(store.path(), &hash).expect("load"), data);
    }

    #[test]
    fn mixed_store_loads_compressed_and_legacy_objects() {
        let store = TempDir::new().expect("Failed to create temp dir");
        let legacy_data = b"old raw content";
        let compressed_data = b"new compressed content";
        let legacy_hash = hash_content(legacy_data);
        let compressed_hash = hash_content(compressed_data);
        write_legacy(store.path(), &legacy_hash, legacy_data);
        store_object(store.path(), &compressed_hash, compressed_data).expect("store");

        assert!(legacy_path(store.path(), &legacy_hash).exists());
        assert!(!compressed_path(store.path(), &legacy_hash).exists());
        assert!(compressed_path(store.path(), &compressed_hash).exists());
        assert!(!legacy_path(store.path(), &compressed_hash).exists());
        assert_eq!(
            load_object(store.path(), &legacy_hash).expect("load legacy"),
            legacy_data
        );
        assert_eq!(
            load_object(store.path(), &compressed_hash).expect("load compressed"),
            compressed_data
        );
    }

    #[test]
    fn verify_hash_after_load() {
        let store = TempDir::new().expect("Failed to create temp dir");
        let data = b"verify after load";
        let hash = hash_content(data);

        store_object(store.path(), &hash, data).expect("Failed to store");
        let loaded = load_object(store.path(), &hash).expect("Failed to load");
        assert!(verify_hash(&loaded, &hash));
    }

    #[test]
    fn corrupted_compressed_object_returns_integrity_failure_without_fallback() {
        let store = TempDir::new().expect("Failed to create temp dir");
        let data = b"corrupt compressed fixture\n".repeat(20);
        let hash = hash_content(&data);
        store_object(store.path(), &hash, &data).expect("store");
        let compressed = compressed_path(store.path(), &hash);
        let valid_legacy = legacy_path(store.path(), &hash);
        fs::create_dir_all(valid_legacy.parent().expect("parent")).expect("mkdir");
        fs::write(&valid_legacy, &data).expect("write valid legacy copy");

        fs::write(&compressed, b"not an envelope").expect("corrupt compressed");
        assert_integrity(load_object(store.path(), &hash), "envelope too short");

        let mut truncated = codec::encode_object(&data);
        truncated.truncate(codec::HEADER_SIZE + 2);
        fs::write(&compressed, truncated).expect("write truncated envelope");
        assert_integrity(
            load_object(store.path(), &hash),
            "zstd decompression failed",
        );
    }

    #[test]
    fn compressed_wrong_expected_hash_returns_integrity_failure() {
        let store = TempDir::new().expect("Failed to create temp dir");
        let data = b"wrong expected hash fixture\n".repeat(10);
        let stored_hash = hash_content(&data);
        store_object(store.path(), &stored_hash, &data).expect("store");
        let wrong_hash = hash_content(b"different content");
        fs::create_dir_all(
            compressed_path(store.path(), &wrong_hash)
                .parent()
                .expect("parent"),
        )
        .expect("mkdir");
        fs::copy(
            compressed_path(store.path(), &stored_hash),
            compressed_path(store.path(), &wrong_hash),
        )
        .expect("copy envelope");
        assert_integrity(load_object(store.path(), &wrong_hash), "hash mismatch");
    }

    #[test]
    fn legacy_raw_hash_mismatch_returns_integrity_failure() {
        let store = TempDir::new().expect("Failed to create temp dir");
        let data = b"expected legacy content";
        let hash = hash_content(data);
        fs::create_dir_all(legacy_path(store.path(), &hash).parent().expect("parent"))
            .expect("mkdir");
        fs::write(legacy_path(store.path(), &hash), b"tampered bytes").expect("write");

        assert_integrity(load_object(store.path(), &hash), "hash mismatch");
    }

    #[test]
    fn list_all_objects_empty_store() {
        let store = TempDir::new().expect("Failed to create temp dir");
        let missing = store.path().join("missing");
        assert_eq!(
            list_all_objects(store.path()).expect("list"),
            Vec::<String>::new()
        );
        assert_eq!(
            list_all_objects(&missing).expect("missing list"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn list_all_objects_finds_stored_objects_sorted() {
        let store = TempDir::new().expect("Failed to create temp dir");
        let data1 = b"first object";
        let data2 = b"second object";
        let data3 = b"third object";
        let hash1 = hash_content(data1);
        let hash2 = hash_content(data2);
        let hash3 = hash_content(data3);

        store_object(store.path(), &hash1, data1).expect("store 1");
        store_object(store.path(), &hash2, data2).expect("store 2");
        store_object(store.path(), &hash3, data3).expect("store 3");

        let mut expected = vec![hash1.0.clone(), hash2.0.clone(), hash3.0.clone()];
        expected.sort();
        assert_eq!(list_all_objects(store.path()).expect("list"), expected);
    }

    #[test]
    fn list_all_objects_returns_sorted_union_of_both_layouts() {
        let store = TempDir::new().expect("Failed to create temp dir");
        let legacy_data = b"legacy side";
        let compressed_data = b"compressed side";
        let legacy_hash = hash_content(legacy_data);
        let compressed_hash = hash_content(compressed_data);
        write_legacy(store.path(), &legacy_hash, legacy_data);
        store_object(store.path(), &compressed_hash, compressed_data).expect("store");
        write_legacy(store.path(), &compressed_hash, compressed_data);

        let mut expected = vec![legacy_hash.0.clone(), compressed_hash.0.clone()];
        expected.sort();
        assert_eq!(list_all_objects(store.path()).expect("list"), expected);
    }

    #[test]
    fn list_all_objects_ignores_nested_non_prefix_dirs_safely() {
        let store = TempDir::new().expect("Failed to create temp dir");
        let stored_data = b"stored object";
        let legacy_data = b"legacy object";
        let stored_hash = hash_content(stored_data);
        let legacy_hash = hash_content(legacy_data);
        store_object(store.path(), &stored_hash, stored_data).expect("store");
        write_legacy(store.path(), &legacy_hash, legacy_data);

        fs::write(store.path().join("advisory-fixture"), b"x").expect("root file");
        fs::create_dir_all(store.path().join("junk/nested")).expect("junk dir");
        fs::write(store.path().join("junk/nested/file"), b"x").expect("junk file");
        let legacy_prefix = legacy_path(store.path(), &legacy_hash)
            .parent()
            .expect("prefix")
            .to_path_buf();
        fs::create_dir_all(legacy_prefix.join("nested")).expect("nested prefix dir");
        fs::write(legacy_prefix.join("nested/file"), b"x").expect("nested file");
        let zst = store.path().join("zst");
        fs::create_dir_all(zst.join("zz")).expect("non-hex zst dir");
        fs::write(zst.join("zz/file"), b"x").expect("non-hex zst file");

        let mut expected = vec![stored_hash.0.clone(), legacy_hash.0.clone()];
        expected.sort();
        assert_eq!(list_all_objects(store.path()).expect("list"), expected);
    }

    #[test]
    fn delete_object_removes_file_and_cleans_dirs() {
        let store = TempDir::new().expect("Failed to create temp dir");
        let data = b"delete me";
        let hash = hash_content(data);

        store_object(store.path(), &hash, data).expect("Failed to store");
        assert!(object_exists(store.path(), &hash));

        let freed = delete_object(store.path(), &hash.0).expect("Failed to delete");
        assert!(freed > 0);
        assert!(!object_exists(store.path(), &hash));
        assert!(!compressed_path(store.path(), &hash).exists());
        assert!(!compressed_path(store.path(), &hash)
            .parent()
            .expect("prefix")
            .exists());
        assert!(
            !store.path().join("zst").exists(),
            "empty zst dir is cleaned"
        );
    }

    #[test]
    fn delete_object_nonexistent_returns_zero() {
        let store = TempDir::new().expect("Failed to create temp dir");
        let hash = ContentHash("aa".repeat(32));
        assert_eq!(delete_object(store.path(), &hash.0).expect("delete"), 0);
        assert_eq!(delete_object(store.path(), "bad").expect("invalid"), 0);
    }

    #[test]
    fn delete_object_removes_both_layouts_and_returns_total_bytes() {
        let store = TempDir::new().expect("Failed to create temp dir");
        let data = b"dual copy deletion";
        let hash = hash_content(data);
        store_object(store.path(), &hash, data).expect("store compressed");
        write_legacy(store.path(), &hash, data);
        let raw_size = data.len() as u64;
        let envelope_size = fs::metadata(compressed_path(store.path(), &hash))
            .expect("metadata")
            .len();

        let freed = delete_object(store.path(), &hash.0).expect("delete dual");

        assert_eq!(freed, raw_size + envelope_size);
        assert!(!legacy_path(store.path(), &hash).exists());
        assert!(!compressed_path(store.path(), &hash).exists());
        assert!(!store.path().join("zst").exists());
        assert_eq!(delete_object(store.path(), &hash.0).expect("idempotent"), 0);
    }

    #[test]
    fn delete_object_cleans_legacy_prefix_dir() {
        let store = TempDir::new().expect("Failed to create temp dir");
        let data = b"legacy cleanup";
        let hash = hash_content(data);
        write_legacy(store.path(), &hash, data);
        let prefix_dir = legacy_path(store.path(), &hash)
            .parent()
            .expect("prefix")
            .to_path_buf();
        assert!(prefix_dir.exists());

        delete_object(store.path(), &hash.0).expect("delete legacy");

        assert!(!prefix_dir.exists());
    }

    #[test]
    fn gc_unreferenced_removes_orphans() {
        let store = TempDir::new().expect("Failed to create temp dir");
        let data1 = b"keep this one";
        let data2 = b"delete this";
        let data3 = b"delete this too";
        let hash1 = hash_content(data1);
        let hash2 = hash_content(data2);
        let hash3 = hash_content(data3);
        store_object(store.path(), &hash1, data1).expect("store");
        store_object(store.path(), &hash2, data2).expect("store");
        store_object(store.path(), &hash3, data3).expect("store");

        let mut referenced = HashSet::new();
        referenced.insert(hash1.0.clone());
        let stats = gc_unreferenced(store.path(), &referenced, false).expect("GC failed");

        assert_eq!(stats.objects_removed, 2);
        assert!(stats.bytes_freed > 0);
        assert!(object_exists(store.path(), &hash1));
        assert!(!object_exists(store.path(), &hash2));
        assert!(!object_exists(store.path(), &hash3));
    }

    #[test]
    fn gc_unreferenced_dry_run_deletes_nothing() {
        let store = TempDir::new().expect("Failed to create temp dir");
        let data1 = b"keep this one";
        let data2 = b"should not delete";
        let data3 = b"should not delete either";
        let hash1 = hash_content(data1);
        let hash2 = hash_content(data2);
        let hash3 = hash_content(data3);
        store_object(store.path(), &hash1, data1).expect("store");
        store_object(store.path(), &hash2, data2).expect("store");
        store_object(store.path(), &hash3, data3).expect("store");

        let mut referenced = HashSet::new();
        referenced.insert(hash1.0.clone());
        let stats = gc_unreferenced(store.path(), &referenced, true).expect("GC failed");

        assert_eq!(stats.objects_removed, 2);
        assert!(stats.bytes_freed > 0);
        assert!(object_exists(store.path(), &hash1));
        assert!(object_exists(store.path(), &hash2));
        assert!(object_exists(store.path(), &hash3));
    }

    struct BothLayoutGcFixture {
        store: TempDir,
        keep_compressed: &'static [u8],
        keep_legacy: &'static [u8],
        keep_compressed_hash: ContentHash,
        keep_legacy_hash: ContentHash,
        drop_compressed_hash: ContentHash,
        drop_legacy_hash: ContentHash,
        expected_bytes: u64,
    }

    fn setup_both_layout_gc_fixture() -> BothLayoutGcFixture {
        let store = TempDir::new().expect("Failed to create temp dir");
        let keep_compressed = b"keep compressed anchor";
        let keep_legacy = b"keep legacy anchor";
        let drop_compressed = b"drop compressed orphan";
        let drop_legacy = b"drop legacy orphan";
        let keep_compressed_hash = hash_content(keep_compressed);
        let keep_legacy_hash = hash_content(keep_legacy);
        let drop_compressed_hash = hash_content(drop_compressed);
        let drop_legacy_hash = hash_content(drop_legacy);
        store_object(store.path(), &keep_compressed_hash, keep_compressed).expect("store");
        write_legacy(store.path(), &keep_legacy_hash, keep_legacy);
        store_object(store.path(), &drop_compressed_hash, drop_compressed).expect("store");
        write_legacy(store.path(), &drop_legacy_hash, drop_legacy);
        let expected_bytes = fs::metadata(compressed_path(store.path(), &drop_compressed_hash))
            .expect("metadata")
            .len()
            + drop_legacy.len() as u64;
        BothLayoutGcFixture {
            store,
            keep_compressed,
            keep_legacy,
            keep_compressed_hash,
            keep_legacy_hash,
            drop_compressed_hash,
            drop_legacy_hash,
            expected_bytes,
        }
    }

    fn assert_gc_orphans_present(fixture: &BothLayoutGcFixture) {
        assert!(object_exists(
            fixture.store.path(),
            &fixture.drop_compressed_hash
        ));
        assert!(object_exists(
            fixture.store.path(),
            &fixture.drop_legacy_hash
        ));
    }

    fn assert_gc_anchors_survive(fixture: &BothLayoutGcFixture) {
        assert!(object_exists(
            fixture.store.path(),
            &fixture.keep_compressed_hash
        ));
        assert!(object_exists(
            fixture.store.path(),
            &fixture.keep_legacy_hash
        ));
        assert_eq!(
            load_object(fixture.store.path(), &fixture.keep_compressed_hash)
                .expect("load compressed"),
            fixture.keep_compressed
        );
        assert_eq!(
            load_object(fixture.store.path(), &fixture.keep_legacy_hash).expect("load legacy"),
            fixture.keep_legacy
        );
    }

    #[test]
    fn gc_unreferenced_handles_both_layouts_with_dry_run_parity() {
        let fixture = setup_both_layout_gc_fixture();
        let mut referenced = HashSet::new();
        referenced.insert(fixture.keep_compressed_hash.0.clone());
        referenced.insert(fixture.keep_legacy_hash.0.clone());

        let dry = gc_unreferenced(fixture.store.path(), &referenced, true).expect("dry GC");
        assert_eq!(dry.objects_removed, 2);
        assert_eq!(dry.bytes_freed, fixture.expected_bytes);
        assert_gc_orphans_present(&fixture);

        let real = gc_unreferenced(fixture.store.path(), &referenced, false).expect("real GC");
        assert_eq!(real.objects_removed, dry.objects_removed);
        assert_eq!(real.bytes_freed, dry.bytes_freed);
        assert_gc_anchors_survive(&fixture);
        assert!(!object_exists(
            fixture.store.path(),
            &fixture.drop_compressed_hash
        ));
        assert!(!object_exists(
            fixture.store.path(),
            &fixture.drop_legacy_hash
        ));
    }

    #[test]
    fn gc_unreferenced_removes_dual_copy_and_counts_both_bytes() {
        let store = TempDir::new().expect("Failed to create temp dir");
        let data = b"dual copy orphan";
        let hash = hash_content(data);
        store_object(store.path(), &hash, data).expect("store compressed");
        write_legacy(store.path(), &hash, data);
        let expected_bytes = fs::metadata(compressed_path(store.path(), &hash))
            .expect("metadata")
            .len()
            + data.len() as u64;
        let referenced = HashSet::new();

        let dry = gc_unreferenced(store.path(), &referenced, true).expect("dry GC");
        assert_eq!(dry.objects_removed, 1);
        assert_eq!(dry.bytes_freed, expected_bytes);
        let real = gc_unreferenced(store.path(), &referenced, false).expect("real GC");
        assert_eq!(real.objects_removed, 1);
        assert_eq!(real.bytes_freed, expected_bytes);
        assert!(!legacy_path(store.path(), &hash).exists());
        assert!(!compressed_path(store.path(), &hash).exists());
    }

    #[test]
    fn compressible_fixture_is_smaller_on_disk_than_raw_content() {
        let store = TempDir::new().expect("Failed to create temp dir");
        let data = b"the quick brown fox jumps over the lazy dog\n".repeat(500);
        let hash = hash_content(&data);

        store_object(store.path(), &hash, &data).expect("store compressed");

        let on_disk = fs::metadata(compressed_path(store.path(), &hash))
            .expect("metadata")
            .len();
        assert!(
            on_disk < data.len() as u64,
            "expected compressed object {on_disk} < raw {}",
            data.len()
        );
        assert_eq!(load_object(store.path(), &hash).expect("load"), data);
    }

    #[test]
    fn count_lines_empty() {
        assert_eq!(count_lines(b""), 0);
    }

    #[test]
    fn count_lines_single_no_newline() {
        assert_eq!(count_lines(b"hello"), 1);
    }

    #[test]
    fn count_lines_single_with_newline() {
        assert_eq!(count_lines(b"hello\n"), 1);
    }

    #[test]
    fn count_lines_multi_no_trailing() {
        assert_eq!(count_lines(b"line1\nline2\nline3"), 3);
    }

    #[test]
    fn count_lines_multi_with_trailing() {
        assert_eq!(count_lines(b"line1\nline2\nline3\n"), 3);
    }

    #[test]
    fn count_lines_only_newlines() {
        assert_eq!(count_lines(b"\n\n\n"), 3);
    }
}
