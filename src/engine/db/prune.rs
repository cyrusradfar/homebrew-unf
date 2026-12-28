//! Shared prune classification and snapshot deletion queries.
//!
//! One CTE classifies every snapshot row as kept or expired. The dry-run
//! count and the real delete both use that same classification, so the
//! preview, gate, and deletion can never disagree about what survives.
//!
//! For each `file_path`, rows are ranked by `(timestamp DESC, id DESC)`.
//! A row is kept when its timestamp is at or after the cutoff, or when it is
//! the newest non-delete anchor and the file's latest row is either not a
//! delete or is a delete at or after the cutoff. Old deleted paths expire
//! completely.

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection};

use crate::error::DbError;

/// SQL CTE that classifies every snapshot row with `kept = 1` or `kept = 0`.
///
/// `?1` is the RFC 3339 cutoff timestamp. `non_delete_rank` orders non-delete
/// rows before delete rows per file, newest first, so rank 1 is the newest
/// non-delete anchor. `latest_event_type` and `latest_timestamp` describe the
/// newest row for the file under `(timestamp DESC, id DESC)`.
const CLASSIFY_SQL: &str = r#"
WITH ranked AS (
    SELECT
        id,
        event_type,
        timestamp,
        ROW_NUMBER() OVER (
            PARTITION BY file_path
            ORDER BY CASE WHEN event_type = 'delete' THEN 1 ELSE 0 END,
                     timestamp DESC,
                     id DESC
        ) AS non_delete_rank,
        FIRST_VALUE(event_type) OVER (
            PARTITION BY file_path
            ORDER BY timestamp DESC, id DESC
        ) AS latest_event_type,
        FIRST_VALUE(timestamp) OVER (
            PARTITION BY file_path
            ORDER BY timestamp DESC, id DESC
        ) AS latest_timestamp
    FROM snapshots
),
classified AS (
    SELECT
        id,
        CASE
            WHEN timestamp >= ?1 THEN 1
            WHEN event_type <> 'delete'
                 AND non_delete_rank = 1
                 AND (latest_event_type <> 'delete' OR latest_timestamp >= ?1)
            THEN 1
            ELSE 0
        END AS kept
    FROM ranked
)
"#;

/// Counts snapshots that a prune at `cutoff` would remove.
///
/// Keeps the newest non-delete anchor for current files and for files with a
/// delete at or after `cutoff`; everything else older than `cutoff` expires.
///
/// # Errors
/// Returns `DbError::Sqlite` if the query fails.
pub fn count_snapshots_before(conn: &Connection, cutoff: DateTime<Utc>) -> Result<u64, DbError> {
    let cutoff_str = cutoff.to_rfc3339();
    let sql = format!("{CLASSIFY_SQL} SELECT COUNT(*) FROM classified WHERE kept = 0");
    let count: i64 = conn.query_row(&sql, params![cutoff_str], |row| row.get(0))?;
    Ok(count as u64)
}

/// Deletes snapshots that a prune at `cutoff` removes, in one transaction.
///
/// Returns the number of rows deleted. The keep set is the same one used by
/// [`count_snapshots_before`], so dry-run and real runs agree exactly.
///
/// # Errors
/// Returns `DbError::Sqlite` if the transaction or delete fails.
pub fn delete_snapshots_before(conn: &Connection, cutoff: DateTime<Utc>) -> Result<u64, DbError> {
    let cutoff_str = cutoff.to_rfc3339();
    let tx = conn.unchecked_transaction()?;
    let sql = format!(
        "{CLASSIFY_SQL} DELETE FROM snapshots \
         WHERE id IN (SELECT id FROM classified WHERE kept = 0)"
    );
    let deleted = tx.execute(&sql, params![cutoff_str])?;
    tx.commit()?;
    Ok(deleted as u64)
}
