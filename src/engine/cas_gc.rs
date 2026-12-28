//! Listing, deletion, and garbage collection across both CAS layouts.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use crate::error::CasError;

use super::cas_store;
use super::GcStats;

/// Lists all object hashes in both layouts, sorted and deduplicated.
///
/// Nested non-prefix directories are ignored safely, including the `zst`
/// subtree when walking the legacy root.
pub(super) fn list_all_objects(store_path: &Path) -> Result<Vec<String>, CasError> {
    let mut hashes = BTreeSet::new();
    collect_layout(store_path, &mut hashes)?;
    collect_layout(&store_path.join(cas_store::ZST_DIR), &mut hashes)?;
    Ok(hashes.into_iter().collect())
}

fn collect_layout(root: &Path, hashes: &mut BTreeSet<String>) -> Result<(), CasError> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    for entry in entries {
        let entry = entry?;
        let Some(prefix) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !is_hash_prefix(&prefix) || !entry.path().is_dir() {
            continue;
        }
        collect_prefix_entries(&entry.path(), &prefix, hashes)?;
    }
    Ok(())
}

fn collect_prefix_entries(
    prefix_dir: &Path,
    prefix: &str,
    hashes: &mut BTreeSet<String>,
) -> Result<(), CasError> {
    for entry in fs::read_dir(prefix_dir)? {
        let entry = entry?;
        if entry.path().is_dir() {
            continue;
        }
        let Some(suffix) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if is_hex_name(&suffix) {
            hashes.insert(format!("{prefix}{suffix}"));
        }
    }
    Ok(())
}

fn is_hash_prefix(name: &str) -> bool {
    name.len() == 2 && is_hex_name(name)
}

fn is_hex_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Deletes an object from both layouts and cleans emptied directories.
pub(super) fn delete_object(store_path: &Path, hash: &str) -> Result<u64, CasError> {
    let Some((legacy, compressed)) = cas_store::layout_paths(store_path, hash) else {
        return Ok(0);
    };
    let legacy_freed = remove_if_present(&legacy, store_path)?;
    let compressed_freed = remove_if_present(&compressed, store_path)?;
    Ok(legacy_freed + compressed_freed)
}

fn remove_if_present(path: &Path, store_path: &Path) -> Result<u64, CasError> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err.into()),
    };
    let size = metadata.len();
    fs::remove_file(path)?;
    cleanup_empty_dirs(path.parent(), store_path);
    Ok(size)
}

fn cleanup_empty_dirs(mut current: Option<&Path>, stop_at: &Path) {
    while let Some(dir) = current {
        if dir == stop_at || fs::remove_dir(dir).is_err() {
            break;
        }
        current = dir.parent();
    }
}

/// Removes unreferenced objects from both layouts.
pub(super) fn gc_unreferenced(
    store_path: &Path,
    referenced: &HashSet<String>,
    dry_run: bool,
) -> Result<GcStats, CasError> {
    let all_objects = list_all_objects(store_path)?;
    let mut stats = GcStats::default();
    for hash in &all_objects {
        if referenced.contains(hash) {
            continue;
        }
        stats.objects_removed += 1;
        stats.bytes_freed += if dry_run {
            object_bytes(store_path, hash)?
        } else {
            delete_object(store_path, hash)?
        };
    }
    Ok(stats)
}

fn object_bytes(store_path: &Path, hash: &str) -> Result<u64, CasError> {
    let Some((legacy, compressed)) = cas_store::layout_paths(store_path, hash) else {
        return Ok(0);
    };
    let legacy_size = cas_store::file_size_if_exists(&legacy)?;
    let compressed_size = cas_store::file_size_if_exists(&compressed)?;
    Ok(legacy_size + compressed_size)
}
