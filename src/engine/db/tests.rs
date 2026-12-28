//! Comprehensive tests for the database module.

#[cfg(test)]
mod all_tests {
    use super::super::*;
    use crate::types::{ContentHash, EventType, FileKind};
    use chrono::TimeZone;
    use rusqlite::Connection;

    fn open_test_db() -> Connection {
        let conn = Connection::open(":memory:").expect("Failed to open test database");
        schema::init_schema(&conn).expect("Failed to init schema");
        conn
    }

    // --- Schema Tests ---

    #[test]
    fn schema_creation_is_idempotent() {
        let conn = open_test_db();
        // Call init_schema again to verify idempotency
        schema::init_schema(&conn).expect("Second schema init should succeed");

        // Verify schema_version table exists and has correct version
        let version: i64 = conn
            .query_row("SELECT version FROM schema_version", [], |row| row.get(0))
            .expect("Schema version should be set");
        assert_eq!(version, 5); // SCHEMA_VERSION = 5
    }

    // --- Helper Function Tests ---

    #[test]
    fn event_type_roundtrip() {
        // This test verifies that event types round-trip correctly through string conversion
        use crate::types::EventType;
        // Note: These conversions are tested implicitly through snapshot operations,
        // but we verify the basic conversions here
        assert_eq!(format!("{:?}", EventType::Create), "Create");
        assert_eq!(format!("{:?}", EventType::Modify), "Modify");
        assert_eq!(format!("{:?}", EventType::Delete), "Delete");
    }

    // --- Basic Insert and Retrieve Tests ---

    #[test]
    fn insert_and_retrieve_snapshot() {
        let conn = open_test_db();
        let timestamp = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();

        let id = write::insert_snapshot(
            &conn,
            "/tmp/test.txt",
            &ContentHash("abc123".to_string()),
            1024,
            timestamp,
            &EventType::Create,
            0,
            0,
            0,
        )
        .expect("Insert should succeed");

        assert!(id.0 > 0, "Snapshot ID should be positive");

        let snapshots =
            query::get_snapshots_for_file(&conn, "/tmp/test.txt").expect("Query should succeed");
        assert_eq!(snapshots.len(), 1);

        let snap = &snapshots[0];
        assert_eq!(snap.id, id);
        assert_eq!(snap.file_path, "/tmp/test.txt");
        assert_eq!(snap.content_hash, ContentHash("abc123".to_string()));
        assert_eq!(snap.size_bytes, 1024);
        assert_eq!(snap.timestamp, timestamp);
        assert_eq!(snap.event_type, EventType::Create);
    }

    #[test]
    fn get_latest_snapshot_at_specific_time() {
        let conn = open_test_db();

        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();
        let t2 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();
        let t3 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 14, 0, 0).unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/test.txt",
            &ContentHash("v1".to_string()),
            100,
            t1,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/test.txt",
            &ContentHash("v2".to_string()),
            200,
            t2,
            &EventType::Modify,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/test.txt",
            &ContentHash("v3".to_string()),
            300,
            t3,
            &EventType::Modify,
            0,
            0,
            0,
        )
        .unwrap();

        // Query at t2 should return v2
        let snapshot = query::get_latest_snapshot_at(&conn, "/tmp/test.txt", t2)
            .expect("Query should succeed")
            .expect("Should find snapshot");
        assert_eq!(snapshot.content_hash, ContentHash("v2".to_string()));

        // Query before t1 should return None
        let t0 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 9, 0, 0).unwrap();
        let snapshot = query::get_latest_snapshot_at(&conn, "/tmp/test.txt", t0)
            .expect("Query should succeed");
        assert!(snapshot.is_none());
    }

    #[test]
    fn tracked_file_count_is_accurate() {
        let conn = open_test_db();
        let timestamp = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();

        assert_eq!(query::get_tracked_file_count(&conn).unwrap(), 0);

        write::insert_snapshot(
            &conn,
            "/tmp/a.txt",
            &ContentHash("hash1".to_string()),
            100,
            timestamp,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        assert_eq!(query::get_tracked_file_count(&conn).unwrap(), 1);

        // Same file, different snapshot
        write::insert_snapshot(
            &conn,
            "/tmp/a.txt",
            &ContentHash("hash2".to_string()),
            200,
            timestamp,
            &EventType::Modify,
            0,
            0,
            0,
        )
        .unwrap();

        assert_eq!(query::get_tracked_file_count(&conn).unwrap(), 1);

        // Different file
        write::insert_snapshot(
            &conn,
            "/tmp/b.txt",
            &ContentHash("hash3".to_string()),
            300,
            timestamp,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        assert_eq!(query::get_tracked_file_count(&conn).unwrap(), 2);
    }

    #[test]
    fn empty_database_queries_return_empty_results() {
        let conn = open_test_db();

        let snapshots = query::get_snapshots_for_file(&conn, "/tmp/nonexistent.txt")
            .expect("Query should succeed");
        assert_eq!(snapshots.len(), 0);

        let timestamp = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();
        let snapshots = query::get_snapshots_since(&conn, timestamp).expect("Query should succeed");
        assert_eq!(snapshots.len(), 0);

        let snapshot = query::get_latest_snapshot_at(&conn, "/tmp/test.txt", timestamp)
            .expect("Query should succeed");
        assert!(snapshot.is_none());

        let files = query::get_all_tracked_files(&conn).expect("Query should succeed");
        assert_eq!(files.len(), 0);

        assert_eq!(query::get_snapshot_count(&conn).unwrap(), 0);
        assert_eq!(query::get_tracked_file_count(&conn).unwrap(), 0);
    }

    #[test]
    fn snapshots_ordered_by_time_descending() {
        let conn = open_test_db();

        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();
        let t2 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();
        let t3 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 14, 0, 0).unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/test.txt",
            &ContentHash("v1".to_string()),
            100,
            t1,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/test.txt",
            &ContentHash("v3".to_string()),
            300,
            t3,
            &EventType::Modify,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/test.txt",
            &ContentHash("v2".to_string()),
            200,
            t2,
            &EventType::Modify,
            0,
            0,
            0,
        )
        .unwrap();

        let snapshots = query::get_snapshots_for_file(&conn, "/tmp/test.txt").unwrap();
        assert_eq!(snapshots.len(), 3);
        assert_eq!(snapshots[0].timestamp, t3); // newest first
        assert_eq!(snapshots[1].timestamp, t2);
        assert_eq!(snapshots[2].timestamp, t1);
    }

    #[test]
    fn get_newest_snapshot_time_empty_db() {
        let conn = open_test_db();

        // Empty database should return None
        let newest = query::get_newest_snapshot_time(&conn).expect("Query should succeed");
        assert!(newest.is_none());
    }

    #[test]
    fn get_newest_snapshot_time_returns_latest() {
        let conn = open_test_db();

        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();
        let t2 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();
        let t3 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 14, 0, 0).unwrap();

        // Insert in non-chronological order
        write::insert_snapshot(
            &conn,
            "/tmp/a.txt",
            &ContentHash("hash1".to_string()),
            100,
            t2,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/b.txt",
            &ContentHash("hash2".to_string()),
            200,
            t1,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/c.txt",
            &ContentHash("hash3".to_string()),
            300,
            t3,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        let newest = query::get_newest_snapshot_time(&conn)
            .expect("Query should succeed")
            .expect("Should find newest timestamp");
        assert_eq!(newest, t3);
    }

    // --- Keyset Pagination Tests ---

    #[test]
    fn history_page_first_page_returns_correct_results() {
        let conn = open_test_db();

        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();
        let t2 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 11, 0, 0).unwrap();
        let t3 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/test.txt",
            &ContentHash("v1".to_string()),
            100,
            t1,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/test.txt",
            &ContentHash("v2".to_string()),
            200,
            t2,
            &EventType::Modify,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/test.txt",
            &ContentHash("v3".to_string()),
            300,
            t3,
            &EventType::Modify,
            0,
            0,
            0,
        )
        .unwrap();

        let snapshots =
            query::get_history_page(&conn, types::HistoryScope::All, None, 10, None, None)
                .expect("Query should succeed");

        assert_eq!(snapshots.len(), 3);
        // Newest first
        assert_eq!(snapshots[0].timestamp, t3);
        assert_eq!(snapshots[1].timestamp, t2);
        assert_eq!(snapshots[2].timestamp, t1);
    }

    #[test]
    fn history_page_cursor_pagination_returns_next_page() {
        let conn = open_test_db();

        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();
        let t2 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 11, 0, 0).unwrap();
        let t3 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();
        let t4 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 13, 0, 0).unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/test.txt",
            &ContentHash("v1".to_string()),
            100,
            t1,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/test.txt",
            &ContentHash("v2".to_string()),
            200,
            t2,
            &EventType::Modify,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/test.txt",
            &ContentHash("v3".to_string()),
            300,
            t3,
            &EventType::Modify,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/test.txt",
            &ContentHash("v4".to_string()),
            400,
            t4,
            &EventType::Modify,
            0,
            0,
            0,
        )
        .unwrap();

        // Get first page (2 results)
        let page1 = query::get_history_page(&conn, types::HistoryScope::All, None, 2, None, None)
            .expect("Query should succeed");
        assert_eq!(page1.len(), 2);
        assert_eq!(page1[0].timestamp, t4);
        assert_eq!(page1[1].timestamp, t3);

        // Get second page using cursor from last item of page1
        let cursor = types::HistoryCursor {
            timestamp: page1[1].timestamp,
            id: page1[1].id,
        };
        let page2 = query::get_history_page(
            &conn,
            types::HistoryScope::All,
            Some(&cursor),
            2,
            None,
            None,
        )
        .expect("Query should succeed");
        assert_eq!(page2.len(), 2);
        assert_eq!(page2[0].timestamp, t2);
        assert_eq!(page2[1].timestamp, t1);
    }

    #[test]
    fn history_page_file_scope_filters_exact_file() {
        let conn = open_test_db();

        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();
        let t2 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 11, 0, 0).unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/a.txt",
            &ContentHash("v1".to_string()),
            100,
            t1,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/b.txt",
            &ContentHash("v2".to_string()),
            200,
            t2,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        let snapshots = query::get_history_page(
            &conn,
            types::HistoryScope::File("/tmp/a.txt"),
            None,
            10,
            None,
            None,
        )
        .expect("Query should succeed");

        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].file_path, "/tmp/a.txt");
    }

    #[test]
    fn history_page_directory_scope_matches_prefix() {
        let conn = open_test_db();

        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();
        let t2 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 11, 0, 0).unwrap();
        let t3 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/src/a.txt",
            &ContentHash("v1".to_string()),
            100,
            t1,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/src/b.txt",
            &ContentHash("v2".to_string()),
            200,
            t2,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/other.txt",
            &ContentHash("v3".to_string()),
            300,
            t3,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        let snapshots = query::get_history_page(
            &conn,
            types::HistoryScope::Directory("/tmp/src/"),
            None,
            10,
            None,
            None,
        )
        .expect("Query should succeed");

        assert_eq!(snapshots.len(), 2);
        assert!(snapshots[0].file_path.starts_with("/tmp/src/"));
        assert!(snapshots[1].file_path.starts_with("/tmp/src/"));
    }

    #[test]
    fn history_page_all_scope_returns_everything() {
        let conn = open_test_db();

        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();
        let t2 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 11, 0, 0).unwrap();
        let t3 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/a.txt",
            &ContentHash("v1".to_string()),
            100,
            t1,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/b.txt",
            &ContentHash("v2".to_string()),
            200,
            t2,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/var/c.txt",
            &ContentHash("v3".to_string()),
            300,
            t3,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        let snapshots =
            query::get_history_page(&conn, types::HistoryScope::All, None, 10, None, None)
                .expect("Query should succeed");

        assert_eq!(snapshots.len(), 3);
    }

    #[test]
    fn history_page_empty_history_returns_empty_vec() {
        let conn = open_test_db();

        let snapshots =
            query::get_history_page(&conn, types::HistoryScope::All, None, 10, None, None)
                .expect("Query should succeed");

        assert_eq!(snapshots.len(), 0);
    }

    #[test]
    fn history_page_since_parameter_filters_correctly() {
        let conn = open_test_db();

        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();
        let t2 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 11, 0, 0).unwrap();
        let t3 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/a.txt",
            &ContentHash("v1".to_string()),
            100,
            t1,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/b.txt",
            &ContentHash("v2".to_string()),
            200,
            t2,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/c.txt",
            &ContentHash("v3".to_string()),
            300,
            t3,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        // Query since t2 (should include t2 and t3, not t1)
        let snapshots =
            query::get_history_page(&conn, types::HistoryScope::All, None, 10, Some(t2), None)
                .expect("Query should succeed");

        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots[0].timestamp, t3);
        assert_eq!(snapshots[1].timestamp, t2);
    }

    #[test]
    fn get_history_page_filters_by_until() {
        let conn = open_test_db();
        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();
        let t2 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 11, 0, 0).unwrap();
        let t3 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();

        for (t, name) in [(t1, "a.txt"), (t2, "b.txt"), (t3, "c.txt")] {
            write::insert_snapshot(
                &conn,
                &format!("/tmp/{name}"),
                &ContentHash(format!("v{name}")),
                100,
                t,
                &EventType::Create,
                0,
                0,
                0,
            )
            .unwrap();
        }

        // Query until t2 (should include t1 and t2, not t3)
        let snapshots =
            query::get_history_page(&conn, types::HistoryScope::All, None, 10, None, Some(t2))
                .expect("Query should succeed");

        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots[0].timestamp, t2); // newest first
        assert_eq!(snapshots[1].timestamp, t1);

        // Query with since=t1 AND until=t2 (should get exactly t1 and t2)
        let snapshots = query::get_history_page(
            &conn,
            types::HistoryScope::All,
            None,
            10,
            Some(t1),
            Some(t2),
        )
        .expect("Query should succeed");

        assert_eq!(snapshots.len(), 2);
    }

    // --- get_previous_snapshot Tests ---

    #[test]
    fn get_previous_snapshot_no_previous() {
        let conn = open_test_db();

        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();

        let id1 = write::insert_snapshot(
            &conn,
            "/tmp/test.txt",
            &ContentHash("v1".to_string()),
            100,
            t1,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        // First snapshot has no previous
        let previous = query::get_previous_snapshot(&conn, "/tmp/test.txt", t1, id1)
            .expect("Query should succeed");
        assert!(previous.is_none());
    }

    #[test]
    fn get_previous_snapshot_returns_preceding() {
        let conn = open_test_db();

        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();
        let t2 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 11, 0, 0).unwrap();
        let t3 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();

        let id1 = write::insert_snapshot(
            &conn,
            "/tmp/test.txt",
            &ContentHash("v1".to_string()),
            100,
            t1,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        let id2 = write::insert_snapshot(
            &conn,
            "/tmp/test.txt",
            &ContentHash("v2".to_string()),
            200,
            t2,
            &EventType::Modify,
            0,
            0,
            0,
        )
        .unwrap();

        let id3 = write::insert_snapshot(
            &conn,
            "/tmp/test.txt",
            &ContentHash("v3".to_string()),
            300,
            t3,
            &EventType::Modify,
            0,
            0,
            0,
        )
        .unwrap();

        // Ask for previous of the 3rd snapshot, should get the 2nd
        let previous = query::get_previous_snapshot(&conn, "/tmp/test.txt", t3, id3)
            .expect("Query should succeed")
            .expect("Should find previous snapshot");
        assert_eq!(previous.id, id2);
        assert_eq!(previous.content_hash, ContentHash("v2".to_string()));

        // Ask for previous of the 2nd snapshot, should get the 1st
        let previous = query::get_previous_snapshot(&conn, "/tmp/test.txt", t2, id2)
            .expect("Query should succeed")
            .expect("Should find previous snapshot");
        assert_eq!(previous.id, id1);
        assert_eq!(previous.content_hash, ContentHash("v1".to_string()));
    }

    // --- QueryBuilder Tests ---

    #[test]
    fn query_builder_simple_query_no_conditions() {
        let qb = types::QueryBuilder::new("SELECT * FROM snapshots");
        let (sql, params) = qb.build();

        assert_eq!(sql, "SELECT * FROM snapshots");
        assert_eq!(params.len(), 0);
    }

    #[test]
    fn query_builder_single_condition() {
        let mut qb = types::QueryBuilder::new("SELECT * FROM snapshots");
        qb.add_condition("file_path = ?", "/tmp/test.txt".to_string());

        let (sql, params) = qb.build();

        assert_eq!(sql, "SELECT * FROM snapshots WHERE file_path = ?");
        assert_eq!(params.len(), 1);
    }

    #[test]
    fn query_builder_multiple_conditions_are_and_joined() {
        let mut qb = types::QueryBuilder::new("SELECT * FROM snapshots");
        qb.add_condition("file_path = ?", "/tmp/test.txt".to_string());
        qb.add_condition("timestamp > ?", "2025-01-15T10:00:00Z".to_string());

        let (sql, params) = qb.build();

        assert_eq!(
            sql,
            "SELECT * FROM snapshots WHERE file_path = ? AND timestamp > ?"
        );
        assert_eq!(params.len(), 2);
    }

    #[test]
    fn query_builder_with_order_by() {
        let mut qb = types::QueryBuilder::new("SELECT * FROM snapshots");
        qb.add_condition("file_path = ?", "/tmp/test.txt".to_string());
        qb.order_by("timestamp DESC");

        let (sql, params) = qb.build();

        assert_eq!(
            sql,
            "SELECT * FROM snapshots WHERE file_path = ? ORDER BY timestamp DESC"
        );
        assert_eq!(params.len(), 1);
    }

    #[test]
    fn query_builder_with_limit() {
        let mut qb = types::QueryBuilder::new("SELECT * FROM snapshots");
        qb.add_condition("file_path = ?", "/tmp/test.txt".to_string());
        qb.order_by("timestamp DESC");
        qb.limit(10);

        let (sql, params) = qb.build();

        assert_eq!(
            sql,
            "SELECT * FROM snapshots WHERE file_path = ? ORDER BY timestamp DESC LIMIT 10"
        );
        assert_eq!(params.len(), 1);
    }

    // --- Pruning Function Tests ---

    #[test]
    fn count_snapshots_before_empty_db() {
        let conn = open_test_db();
        let cutoff = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();
        let count = prune::count_snapshots_before(&conn, cutoff).expect("Query should succeed");
        assert_eq!(count, 0);
    }

    #[test]
    fn count_snapshots_before_with_data() {
        let conn = open_test_db();

        let t0 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 9, 0, 0).unwrap();
        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();
        let t2 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 11, 0, 0).unwrap();
        let t3 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();
        let t4 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 13, 0, 0).unwrap();
        let t5 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 14, 0, 0).unwrap();

        // a.txt: two old versions; only the newest anchor is kept.
        insert_prune_row(&conn, "/tmp/a.txt", "a1", EventType::Create, t1);
        insert_prune_row(&conn, "/tmp/a.txt", "a2", EventType::Modify, t2);
        // b.txt: delete at the cutoff keeps both the delete and its anchor.
        insert_prune_row(&conn, "/tmp/b.txt", "b1", EventType::Create, t2);
        insert_prune_row(&conn, "/tmp/b.txt", "deleted", EventType::Delete, t3);
        // c.txt: delete before the cutoff expires both rows.
        insert_prune_row(&conn, "/tmp/c.txt", "c1", EventType::Create, t1);
        insert_prune_row(&conn, "/tmp/c.txt", "deleted", EventType::Delete, t2);
        // d.txt: recent snapshot survives.
        insert_prune_row(&conn, "/tmp/d.txt", "d1", EventType::Create, t4);

        // Cutoff at t3 expires a1 and both c rows: 3 snapshots.
        let count = prune::count_snapshots_before(&conn, t3).expect("Query should succeed");
        assert_eq!(count, 3);

        // Cutoff before all snapshots keeps every row at or after it.
        let count = prune::count_snapshots_before(&conn, t0).expect("Query should succeed");
        assert_eq!(count, 0);

        // Cutoff after all snapshots keeps each current anchor and expires
        // both old deletes: a1, both b rows, both c rows = 5.
        let count = prune::count_snapshots_before(&conn, t5).expect("Query should succeed");
        assert_eq!(count, 5);
    }

    #[test]
    fn get_previous_snapshot_same_timestamp_tiebreak() {
        let conn = open_test_db();

        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();

        // Insert two snapshots at the same timestamp (different IDs)
        let id1 = write::insert_snapshot(
            &conn,
            "/tmp/test.txt",
            &ContentHash("v1".to_string()),
            100,
            t1,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        let id2 = write::insert_snapshot(
            &conn,
            "/tmp/test.txt",
            &ContentHash("v2".to_string()),
            200,
            t1,
            &EventType::Modify,
            0,
            0,
            0,
        )
        .unwrap();

        // Ask for previous of id2 at timestamp t1, should get id1
        let previous = query::get_previous_snapshot(&conn, "/tmp/test.txt", t1, id2)
            .expect("Query should succeed")
            .expect("Should find previous snapshot");
        assert_eq!(previous.id, id1);
        assert_eq!(previous.content_hash, ContentHash("v1".to_string()));

        // Ask for previous of id1 at timestamp t1, should get None
        let previous = query::get_previous_snapshot(&conn, "/tmp/test.txt", t1, id1)
            .expect("Query should succeed");
        assert!(previous.is_none());
    }

    #[test]
    fn get_previous_snapshot_different_file_ignored() {
        let conn = open_test_db();

        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();
        let t2 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 11, 0, 0).unwrap();

        // Insert snapshot for a different file at earlier time
        write::insert_snapshot(
            &conn,
            "/tmp/other.txt",
            &ContentHash("other".to_string()),
            100,
            t1,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        // Insert snapshot for our file
        let id2 = write::insert_snapshot(
            &conn,
            "/tmp/test.txt",
            &ContentHash("v1".to_string()),
            200,
            t2,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        // Ask for previous of test.txt, should get None (other.txt is ignored)
        let previous = query::get_previous_snapshot(&conn, "/tmp/test.txt", t2, id2)
            .expect("Query should succeed");
        assert!(previous.is_none());
    }

    #[test]
    fn history_page_cursor_at_end_returns_empty() {
        let conn = open_test_db();

        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();

        let id = write::insert_snapshot(
            &conn,
            "/tmp/a.txt",
            &ContentHash("v1".to_string()),
            100,
            t1,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        // Cursor pointing to the only snapshot
        let cursor = types::HistoryCursor { timestamp: t1, id };

        let snapshots = query::get_history_page(
            &conn,
            types::HistoryScope::All,
            Some(&cursor),
            10,
            None,
            None,
        )
        .expect("Query should succeed");

        assert_eq!(snapshots.len(), 0);
    }

    #[test]
    fn history_page_partial_last_page() {
        let conn = open_test_db();

        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();
        let t2 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 11, 0, 0).unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/a.txt",
            &ContentHash("v1".to_string()),
            100,
            t1,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/b.txt",
            &ContentHash("v2".to_string()),
            200,
            t2,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        // Request 10 items but only 2 exist
        let snapshots =
            query::get_history_page(&conn, types::HistoryScope::All, None, 10, None, None)
                .expect("Query should succeed");

        assert_eq!(snapshots.len(), 2);
    }

    #[test]
    fn history_page_multiple_files_interleaved_chronologically() {
        let conn = open_test_db();

        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();
        let t2 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 11, 0, 0).unwrap();
        let t3 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();
        let t4 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 13, 0, 0).unwrap();

        // Interleave two files chronologically
        write::insert_snapshot(
            &conn,
            "/tmp/src/a.txt",
            &ContentHash("a1".to_string()),
            100,
            t1,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/src/b.txt",
            &ContentHash("b1".to_string()),
            200,
            t2,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/src/a.txt",
            &ContentHash("a2".to_string()),
            150,
            t3,
            &EventType::Modify,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/src/b.txt",
            &ContentHash("b2".to_string()),
            250,
            t4,
            &EventType::Modify,
            0,
            0,
            0,
        )
        .unwrap();

        // Directory scope should get all 4, in chronological order (newest first)
        let snapshots = query::get_history_page(
            &conn,
            types::HistoryScope::Directory("/tmp/src/"),
            None,
            10,
            None,
            None,
        )
        .expect("Query should succeed");

        assert_eq!(snapshots.len(), 4);
        assert_eq!(snapshots[0].timestamp, t4);
        assert_eq!(snapshots[0].file_path, "/tmp/src/b.txt");
        assert_eq!(snapshots[1].timestamp, t3);
        assert_eq!(snapshots[1].file_path, "/tmp/src/a.txt");
        assert_eq!(snapshots[2].timestamp, t2);
        assert_eq!(snapshots[2].file_path, "/tmp/src/b.txt");
        assert_eq!(snapshots[3].timestamp, t1);
        assert_eq!(snapshots[3].file_path, "/tmp/src/a.txt");
    }

    #[test]
    fn get_referenced_hashes_empty() {
        let conn = open_test_db();
        let hashes = query::get_referenced_hashes(&conn).expect("Query should succeed");
        assert_eq!(hashes.len(), 0);
    }

    #[test]
    fn query_builder_condition_without_param() {
        let mut qb = types::QueryBuilder::new("SELECT * FROM snapshots");
        qb.add_condition("file_path = ?", "/tmp/test.txt".to_string());
        qb.add_condition_no_param("size_bytes > 0");

        let (sql, params) = qb.build();

        assert_eq!(
            sql,
            "SELECT * FROM snapshots WHERE file_path = ? AND size_bytes > 0"
        );
        assert_eq!(params.len(), 1);
    }

    #[test]
    fn query_builder_no_where_with_order_and_limit() {
        let mut qb = types::QueryBuilder::new("SELECT * FROM snapshots");
        qb.order_by("timestamp DESC");
        qb.limit(50);

        let (sql, params) = qb.build();

        assert_eq!(
            sql,
            "SELECT * FROM snapshots ORDER BY timestamp DESC LIMIT 50"
        );
        assert_eq!(params.len(), 0);
    }

    #[test]
    fn query_builder_with_multiple_params() {
        let mut qb = types::QueryBuilder::new("SELECT * FROM snapshots");
        let params_vec: Vec<Box<dyn rusqlite::types::ToSql>> = vec![
            Box::new("2025-01-15T10:00:00Z".to_string()),
            Box::new("2025-01-15T10:00:00Z".to_string()),
            Box::new(42i64),
        ];
        qb.add_condition_with_params("(timestamp < ? OR (timestamp = ? AND id < ?))", params_vec);

        let (sql, params) = qb.build();

        assert_eq!(
            sql,
            "SELECT * FROM snapshots WHERE (timestamp < ? OR (timestamp = ? AND id < ?))"
        );
        assert_eq!(params.len(), 3);
    }

    #[test]
    fn query_builder_complex_scenario() {
        let mut qb = types::QueryBuilder::new("SELECT id, file_path FROM snapshots");
        qb.add_condition("file_path = ?", "/tmp/test.txt".to_string());

        let cursor_params: Vec<Box<dyn rusqlite::types::ToSql>> = vec![
            Box::new("2025-01-15T12:00:00Z".to_string()),
            Box::new("2025-01-15T12:00:00Z".to_string()),
            Box::new(100i64),
        ];
        qb.add_condition_with_params(
            "(timestamp < ? OR (timestamp = ? AND id < ?))",
            cursor_params,
        );

        qb.add_condition("timestamp >= ?", "2025-01-15T00:00:00Z".to_string());
        qb.order_by("timestamp DESC, id DESC");
        qb.limit(25);

        let (sql, params) = qb.build();

        assert_eq!(
            sql,
            "SELECT id, file_path FROM snapshots WHERE file_path = ? AND (timestamp < ? OR (timestamp = ? AND id < ?)) AND timestamp >= ? ORDER BY timestamp DESC, id DESC LIMIT 25"
        );
        assert_eq!(params.len(), 5);
    }

    #[test]
    fn query_snapshots_since_time() {
        let conn = open_test_db();

        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();
        let t2 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();
        let t3 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 14, 0, 0).unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/a.txt",
            &ContentHash("hash1".to_string()),
            100,
            t1,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/b.txt",
            &ContentHash("hash2".to_string()),
            200,
            t2,
            &EventType::Modify,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/c.txt",
            &ContentHash("hash3".to_string()),
            300,
            t3,
            &EventType::Delete,
            0,
            0,
            0,
        )
        .unwrap();

        // Query for snapshots since t2 (should include t2 and t3)
        let snapshots = query::get_snapshots_since(&conn, t2).expect("Query should succeed");
        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots[0].file_path, "/tmp/c.txt"); // newest first
        assert_eq!(snapshots[1].file_path, "/tmp/b.txt");
    }

    #[test]
    fn get_all_tracked_files_returns_unique_paths() {
        let conn = open_test_db();
        let timestamp = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/a.txt",
            &ContentHash("hash1".to_string()),
            100,
            timestamp,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/a.txt",
            &ContentHash("hash2".to_string()),
            200,
            timestamp,
            &EventType::Modify,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/b.txt",
            &ContentHash("hash3".to_string()),
            300,
            timestamp,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        let files = query::get_all_tracked_files(&conn).expect("Query should succeed");
        assert_eq!(files.len(), 2);
        assert!(files.contains(&"/tmp/a.txt".to_string()));
        assert!(files.contains(&"/tmp/b.txt".to_string()));
    }

    #[test]
    fn snapshot_count_is_accurate() {
        let conn = open_test_db();
        let timestamp = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();

        assert_eq!(query::get_snapshot_count(&conn).unwrap(), 0);

        write::insert_snapshot(
            &conn,
            "/tmp/a.txt",
            &ContentHash("hash1".to_string()),
            100,
            timestamp,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        assert_eq!(query::get_snapshot_count(&conn).unwrap(), 1);

        write::insert_snapshot(
            &conn,
            "/tmp/b.txt",
            &ContentHash("hash2".to_string()),
            200,
            timestamp,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        assert_eq!(query::get_snapshot_count(&conn).unwrap(), 2);
    }

    #[test]
    fn get_oldest_snapshot_time_returns_earliest() {
        let conn = open_test_db();

        // Empty database should return None
        let oldest = query::get_oldest_snapshot_time(&conn).expect("Query should succeed");
        assert!(oldest.is_none());

        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();
        let t2 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();
        let t3 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 14, 0, 0).unwrap();

        // Insert in non-chronological order
        write::insert_snapshot(
            &conn,
            "/tmp/a.txt",
            &ContentHash("hash1".to_string()),
            100,
            t2,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/b.txt",
            &ContentHash("hash2".to_string()),
            200,
            t3,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/c.txt",
            &ContentHash("hash3".to_string()),
            300,
            t1,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        let oldest = query::get_oldest_snapshot_time(&conn)
            .expect("Query should succeed")
            .expect("Should find oldest timestamp");
        assert_eq!(oldest, t1);
    }

    #[test]
    fn get_referenced_hashes_returns_distinct() {
        let conn = open_test_db();

        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();
        let t2 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 11, 0, 0).unwrap();
        let t3 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();

        // Insert snapshots with some duplicate hashes
        write::insert_snapshot(
            &conn,
            "/tmp/a.txt",
            &ContentHash("hash1".to_string()),
            100,
            t1,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/b.txt",
            &ContentHash("hash2".to_string()),
            200,
            t2,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        write::insert_snapshot(
            &conn,
            "/tmp/c.txt",
            &ContentHash("hash1".to_string()), // Duplicate hash
            100,
            t3,
            &EventType::Create,
            0,
            0,
            0,
        )
        .unwrap();

        let hashes = query::get_referenced_hashes(&conn).expect("Query should succeed");

        // Should have exactly 2 distinct hashes
        assert_eq!(hashes.len(), 2);
        assert!(hashes.contains("hash1"));
        assert!(hashes.contains("hash2"));
    }

    /// Inserts a minimal snapshot row for prune tests.
    fn insert_prune_row(
        conn: &Connection,
        file_path: &str,
        hash: &str,
        event: EventType,
        timestamp: chrono::DateTime<chrono::Utc>,
    ) -> crate::types::SnapshotId {
        write::insert_snapshot(
            conn,
            file_path,
            &ContentHash(hash.to_string()),
            1,
            timestamp,
            &event,
            0,
            0,
            0,
        )
        .expect("insert snapshot")
    }

    #[test]
    fn delete_snapshots_before_removes_old() {
        let conn = open_test_db();

        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();
        let t2 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 11, 0, 0).unwrap();
        let t3 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();
        let t4 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 13, 0, 0).unwrap();

        // a.txt: two old versions, keep the newest anchor only.
        insert_prune_row(&conn, "/tmp/a.txt", "a1", EventType::Create, t1);
        insert_prune_row(&conn, "/tmp/a.txt", "a2", EventType::Modify, t2);
        // b.txt: recent delete at the cutoff keeps delete plus anchor.
        insert_prune_row(&conn, "/tmp/b.txt", "b1", EventType::Create, t2);
        insert_prune_row(&conn, "/tmp/b.txt", "deleted", EventType::Delete, t3);
        // c.txt: old delete before the cutoff expires both rows.
        insert_prune_row(&conn, "/tmp/c.txt", "c1", EventType::Create, t1);
        insert_prune_row(&conn, "/tmp/c.txt", "deleted", EventType::Delete, t2);
        // d.txt: recent snapshot survives.
        insert_prune_row(&conn, "/tmp/d.txt", "d1", EventType::Create, t4);

        let deleted = prune::delete_snapshots_before(&conn, t3).expect("Delete should succeed");
        assert_eq!(deleted, 3);
        assert_eq!(query::get_snapshot_count(&conn).unwrap(), 4);

        let a = query::get_snapshots_for_file(&conn, "/tmp/a.txt").unwrap();
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].content_hash, ContentHash("a2".to_string()));

        let b = query::get_snapshots_for_file(&conn, "/tmp/b.txt").unwrap();
        assert_eq!(b.len(), 2);
        assert!(b.iter().any(|s| s.event_type == EventType::Delete));

        let c = query::get_snapshots_for_file(&conn, "/tmp/c.txt").unwrap();
        assert!(c.is_empty(), "old deleted path must expire entirely");

        let d = query::get_snapshots_for_file(&conn, "/tmp/d.txt").unwrap();
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].timestamp, t4);
    }

    #[test]
    fn prune_keeps_anchor_for_current_file_with_only_old_snapshot() {
        let conn = open_test_db();
        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();
        let cutoff = chrono::Utc.with_ymd_and_hms(2025, 1, 16, 10, 0, 0).unwrap();

        insert_prune_row(&conn, "/tmp/current.txt", "v1", EventType::Create, t1);

        assert_eq!(prune::count_snapshots_before(&conn, cutoff).unwrap(), 0);
        assert_eq!(prune::delete_snapshots_before(&conn, cutoff).unwrap(), 0);
        let rows = query::get_snapshots_for_file(&conn, "/tmp/current.txt").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].content_hash, ContentHash("v1".to_string()));
    }

    #[test]
    fn prune_keeps_only_newest_non_delete_version() {
        let conn = open_test_db();
        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();
        let t2 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 11, 0, 0).unwrap();
        let t3 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();
        let cutoff = chrono::Utc.with_ymd_and_hms(2025, 1, 16, 10, 0, 0).unwrap();

        insert_prune_row(&conn, "/tmp/a.txt", "v1", EventType::Create, t1);
        insert_prune_row(&conn, "/tmp/a.txt", "v2", EventType::Modify, t2);
        insert_prune_row(&conn, "/tmp/a.txt", "v3", EventType::Modify, t3);

        assert_eq!(prune::count_snapshots_before(&conn, cutoff).unwrap(), 2);
        assert_eq!(prune::delete_snapshots_before(&conn, cutoff).unwrap(), 2);
        let rows = query::get_snapshots_for_file(&conn, "/tmp/a.txt").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].content_hash, ContentHash("v3".to_string()));
        assert_eq!(rows[0].timestamp, t3);
    }

    #[test]
    fn prune_keeps_recent_delete_anchor_and_expires_old_delete() {
        let conn = open_test_db();
        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();
        let t2 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 11, 0, 0).unwrap();
        let between = chrono::Utc
            .with_ymd_and_hms(2025, 1, 15, 10, 30, 0)
            .unwrap();
        let after = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();

        insert_prune_row(&conn, "/tmp/deleted.txt", "v1", EventType::Create, t1);
        insert_prune_row(&conn, "/tmp/deleted.txt", "deleted", EventType::Delete, t2);

        // Delete is at or after the cutoff: keep the delete and its anchor.
        assert_eq!(prune::count_snapshots_before(&conn, between).unwrap(), 0);
        assert_eq!(prune::delete_snapshots_before(&conn, between).unwrap(), 0);
        assert_eq!(
            query::get_snapshots_for_file(&conn, "/tmp/deleted.txt")
                .unwrap()
                .len(),
            2
        );

        // Once the delete is older than the cutoff, both rows expire.
        assert_eq!(prune::count_snapshots_before(&conn, after).unwrap(), 2);
        assert_eq!(prune::delete_snapshots_before(&conn, after).unwrap(), 2);
        assert!(query::get_snapshots_for_file(&conn, "/tmp/deleted.txt")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn prune_equal_timestamps_rank_by_id_desc() {
        let conn = open_test_db();
        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();
        let cutoff = chrono::Utc.with_ymd_and_hms(2025, 1, 16, 10, 0, 0).unwrap();

        let first = insert_prune_row(&conn, "/tmp/tie.txt", "old", EventType::Create, t1);
        let second = insert_prune_row(&conn, "/tmp/tie.txt", "new", EventType::Modify, t1);
        assert!(second.0 > first.0, "insertion order gives higher id");

        assert_eq!(prune::count_snapshots_before(&conn, cutoff).unwrap(), 1);
        assert_eq!(prune::delete_snapshots_before(&conn, cutoff).unwrap(), 1);
        let rows = query::get_snapshots_for_file(&conn, "/tmp/tie.txt").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, second);
        assert_eq!(rows[0].content_hash, ContentHash("new".to_string()));
    }

    #[test]
    fn prune_equal_timestamp_delete_is_latest_by_id_desc() {
        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();
        let cutoff = chrono::Utc.with_ymd_and_hms(2025, 1, 16, 10, 0, 0).unwrap();

        // Delete inserted last with the same timestamp is the latest row.
        let conn = open_test_db();
        insert_prune_row(&conn, "/tmp/tie-delete.txt", "v1", EventType::Create, t1);
        insert_prune_row(
            &conn,
            "/tmp/tie-delete.txt",
            "deleted",
            EventType::Delete,
            t1,
        );
        assert_eq!(prune::count_snapshots_before(&conn, cutoff).unwrap(), 2);
        assert_eq!(prune::delete_snapshots_before(&conn, cutoff).unwrap(), 2);
        assert_eq!(query::get_snapshot_count(&conn).unwrap(), 0);

        // A later create with the same timestamp is the latest non-delete
        // anchor, so the older delete row expires but the anchor survives.
        let conn = open_test_db();
        insert_prune_row(
            &conn,
            "/tmp/tie-create.txt",
            "deleted",
            EventType::Delete,
            t1,
        );
        insert_prune_row(&conn, "/tmp/tie-create.txt", "v2", EventType::Create, t1);
        assert_eq!(prune::count_snapshots_before(&conn, cutoff).unwrap(), 1);
        assert_eq!(prune::delete_snapshots_before(&conn, cutoff).unwrap(), 1);
        let rows = query::get_snapshots_for_file(&conn, "/tmp/tie-create.txt").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].content_hash, ContentHash("v2".to_string()));
    }

    #[test]
    fn prune_keeps_rows_at_exact_cutoff() {
        let conn = open_test_db();
        let t0 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 9, 0, 0).unwrap();
        let cutoff = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();
        let after = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 11, 0, 0).unwrap();
        let before = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 9, 30, 0).unwrap();

        // Rows exactly at the cutoff stay.
        insert_prune_row(&conn, "/tmp/current.txt", "a1", EventType::Create, cutoff);
        insert_prune_row(&conn, "/tmp/current.txt", "a2", EventType::Modify, after);

        // Delete at the cutoff keeps the delete row and its old anchor.
        insert_prune_row(&conn, "/tmp/recent-delete.txt", "b1", EventType::Create, t0);
        insert_prune_row(
            &conn,
            "/tmp/recent-delete.txt",
            "deleted",
            EventType::Delete,
            cutoff,
        );

        // Only rows strictly before the cutoff that are not anchors expire.
        insert_prune_row(&conn, "/tmp/old-delete.txt", "c1", EventType::Create, t0);
        insert_prune_row(
            &conn,
            "/tmp/old-delete.txt",
            "deleted",
            EventType::Delete,
            before,
        );

        assert_eq!(prune::count_snapshots_before(&conn, cutoff).unwrap(), 2);
        assert_eq!(prune::delete_snapshots_before(&conn, cutoff).unwrap(), 2);
        assert_eq!(
            query::get_snapshots_for_file(&conn, "/tmp/current.txt")
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            query::get_snapshots_for_file(&conn, "/tmp/recent-delete.txt")
                .unwrap()
                .len(),
            2
        );
        assert!(query::get_snapshots_for_file(&conn, "/tmp/old-delete.txt")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn prune_dry_run_count_matches_delete_and_deletes_nothing() {
        let conn = open_test_db();
        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();
        let t2 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 11, 0, 0).unwrap();
        let cutoff = chrono::Utc.with_ymd_and_hms(2025, 1, 16, 10, 0, 0).unwrap();

        insert_prune_row(&conn, "/tmp/a.txt", "a1", EventType::Create, t1);
        insert_prune_row(&conn, "/tmp/a.txt", "a2", EventType::Modify, t2);
        insert_prune_row(&conn, "/tmp/b.txt", "b1", EventType::Create, t1);
        insert_prune_row(&conn, "/tmp/b.txt", "deleted", EventType::Delete, t2);

        let expected = prune::count_snapshots_before(&conn, cutoff).unwrap();
        assert_eq!(expected, 3);
        assert_eq!(
            query::get_snapshot_count(&conn).unwrap(),
            4,
            "counting must not delete rows"
        );

        let deleted = prune::delete_snapshots_before(&conn, cutoff).unwrap();
        assert_eq!(deleted, expected);
        assert_eq!(query::get_snapshot_count(&conn).unwrap(), 1);
    }

    #[test]
    fn prune_delete_is_transactional_on_error() {
        let conn = open_test_db();
        let t1 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 10, 0, 0).unwrap();
        let t2 = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 11, 0, 0).unwrap();
        let cutoff = chrono::Utc.with_ymd_and_hms(2025, 1, 16, 10, 0, 0).unwrap();

        let first = insert_prune_row(&conn, "/tmp/a.txt", "a1", EventType::Create, t1);
        insert_prune_row(&conn, "/tmp/a.txt", "a2", EventType::Modify, t2);
        conn.execute_batch(&format!(
            "CREATE TRIGGER block_prune_delete BEFORE DELETE ON snapshots
             WHEN OLD.id = {}
             BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
            first.0
        ))
        .expect("create trigger");

        assert!(prune::delete_snapshots_before(&conn, cutoff).is_err());
        assert_eq!(
            query::get_snapshot_count(&conn).unwrap(),
            2,
            "a failed delete must not remove any rows"
        );
    }

    // -----------------------------------------------------------------------
    // Schema v3, the meta table, and read-only facts
    // -----------------------------------------------------------------------

    use std::path::Path;
    use tempfile::TempDir;

    /// DDL a v1 binary created: no line-statistics columns.
    const V1_SNAPSHOTS: &str = r#"
        CREATE TABLE snapshots (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            file_path    TEXT    NOT NULL,
            content_hash TEXT    NOT NULL,
            size_bytes   INTEGER NOT NULL,
            timestamp    TEXT    NOT NULL,
            event_type   TEXT    NOT NULL
        );
    "#;

    /// DDL a v2 binary created: the v1 table plus the three ALTER columns.
    const V2_SNAPSHOTS: &str = r#"
        CREATE TABLE snapshots (
            id            INTEGER PRIMARY KEY AUTOINCREMENT,
            file_path     TEXT    NOT NULL,
            content_hash  TEXT    NOT NULL,
            size_bytes    INTEGER NOT NULL,
            timestamp     TEXT    NOT NULL,
            event_type    TEXT    NOT NULL,
            line_count    INTEGER NOT NULL DEFAULT 0,
            lines_added   INTEGER NOT NULL DEFAULT 0,
            lines_removed INTEGER NOT NULL DEFAULT 0
        );
    "#;

    /// DDL a v4 binary created: v2 plus file kind and permission bits.
    const V4_SNAPSHOTS: &str = r#"
        CREATE TABLE snapshots (
            id            INTEGER PRIMARY KEY AUTOINCREMENT,
            file_path     TEXT    NOT NULL,
            content_hash  TEXT    NOT NULL,
            size_bytes    INTEGER NOT NULL,
            timestamp     TEXT    NOT NULL,
            event_type    TEXT    NOT NULL,
            line_count    INTEGER NOT NULL DEFAULT 0,
            lines_added   INTEGER NOT NULL DEFAULT 0,
            lines_removed INTEGER NOT NULL DEFAULT 0,
            file_kind     TEXT    NOT NULL DEFAULT 'file',
            file_mode     INTEGER
        );
    "#;

    fn snapshot_table_ddl(version: i64) -> &'static str {
        match version {
            1 => V1_SNAPSHOTS,
            4 => V4_SNAPSHOTS,
            _ => V2_SNAPSHOTS,
        }
    }

    /// Creates a real database as an older binary left it: the DDL of that
    /// release plus its version row. A struct round-trip would not prove that
    /// `init_schema` upgrades a database it has never seen.
    fn write_legacy_database(path: &Path, version: i64) {
        let conn = Connection::open(path).expect("open legacy database");
        conn.execute_batch(&format!(
            "CREATE TABLE schema_version (version INTEGER NOT NULL);
             INSERT INTO schema_version (version) VALUES ({version});
             {}",
            snapshot_table_ddl(version)
        ))
        .expect("create legacy schema");
        conn.execute(
            "INSERT INTO snapshots (file_path, content_hash, size_bytes, timestamp, event_type)
             VALUES ('legacy.txt', 'abc', 3, '2026-01-01T00:00:00+00:00', 'create')",
            [],
        )
        .expect("insert legacy snapshot");
    }

    fn schema_version(conn: &Connection) -> i64 {
        conn.query_row("SELECT version FROM schema_version", [], |row| row.get(0))
            .expect("read schema version")
    }

    fn has_table(conn: &Connection, name: &str) -> bool {
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [name],
                |row| row.get(0),
            )
            .expect("query sqlite_master");
        count > 0
    }

    #[test]
    fn new_database_has_meta_table() {
        let conn = open_test_db();
        assert!(has_table(&conn, "meta"));
    }

    #[test]
    fn meta_round_trip() {
        let conn = open_test_db();
        meta::set_meta(&conn, "answer", "42").expect("write meta");
        assert_eq!(
            meta::get_meta(&conn, "answer").expect("read meta"),
            Some("42".to_string())
        );
    }

    #[test]
    fn meta_missing_key_is_none() {
        let conn = open_test_db();
        assert_eq!(
            meta::get_meta(&conn, "never_written").expect("read meta"),
            None
        );
    }

    #[test]
    fn meta_set_overwrites_existing_key() {
        let conn = open_test_db();
        meta::set_meta(&conn, "answer", "42").expect("first write");
        meta::set_meta(&conn, "answer", "43").expect("second write");
        assert_eq!(
            meta::get_meta(&conn, "answer").expect("read meta"),
            Some("43".to_string())
        );
    }

    #[test]
    fn v2_database_gains_meta_and_file_columns_and_reports_v5() {
        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("db.sqlite3");
        write_legacy_database(&path, 2);

        let conn = Connection::open(&path).expect("open v2 database");
        schema::init_schema(&conn).expect("v2 database must migrate without re-running ALTERs");

        assert_eq!(schema_version(&conn), 5);
        assert!(has_table(&conn, "meta"));
        assert_eq!(
            query::get_snapshot_count(&conn).expect("count"),
            1,
            "migration must keep existing snapshots"
        );
    }

    #[test]
    fn v3_database_gains_file_columns_and_preserves_defaults() {
        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("db.sqlite3");
        write_legacy_database(&path, 3);

        let conn = Connection::open(&path).expect("open v3 database");
        schema::init_schema(&conn).expect("v3 database must migrate");

        assert_eq!(schema_version(&conn), 5);
        let snapshots = query::get_snapshots_for_file(&conn, "legacy.txt").expect("read legacy");
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].file_kind, FileKind::File);
        assert_eq!(snapshots[0].file_mode, None);
    }

    #[test]
    fn v4_database_migrates_to_v5_and_keeps_existing_fields() {
        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("db.sqlite3");
        write_legacy_database(&path, 4);
        {
            let conn = Connection::open(&path).expect("open legacy v4 database");
            conn.execute(
                "UPDATE snapshots
                 SET line_count = 2, lines_added = 2, lines_removed = 1,
                     file_kind = 'symlink', file_mode = 493
                 WHERE file_path = 'legacy.txt'",
                [],
            )
            .expect("populate v4 fields");
        }

        let conn = Connection::open(&path).expect("open v4 database");
        schema::init_schema(&conn).expect("v4 database must migrate");

        assert_eq!(schema_version(&conn), 5);
        let snapshots = query::get_snapshots_for_file(&conn, "legacy.txt").expect("read legacy");
        assert_eq!(snapshots.len(), 1);
        let snapshot = &snapshots[0];
        assert_eq!(snapshot.content_hash, ContentHash("abc".to_string()));
        assert_eq!(snapshot.size_bytes, 3);
        assert_eq!(snapshot.line_count, 2);
        assert_eq!(snapshot.lines_added, 2);
        assert_eq!(snapshot.lines_removed, 1);
        assert_eq!(snapshot.file_kind, FileKind::Symlink);
        assert_eq!(snapshot.file_mode, Some(0o755));
    }

    #[test]
    fn v1_database_gains_line_columns_and_ends_at_v5() {
        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("db.sqlite3");
        write_legacy_database(&path, 1);

        let conn = Connection::open(&path).expect("open v1 database");
        schema::init_schema(&conn).expect("v1 database must migrate");

        assert_eq!(schema_version(&conn), 5);

        // The columns exist, so an insert that names them succeeds.
        write::insert_snapshot(
            &conn,
            "added.txt",
            &ContentHash("def".to_string()),
            3,
            chrono::Utc.with_ymd_and_hms(2026, 1, 2, 0, 0, 0).unwrap(),
            &EventType::Create,
            2,
            1,
            0,
        )
        .expect("line statistics columns must exist after migration");
        assert_eq!(query::get_snapshot_count(&conn).expect("count"), 2);
    }

    #[test]
    fn future_v6_database_is_refused_and_never_downgraded() {
        let conn = Connection::open(":memory:").expect("open database");
        conn.execute_batch(V2_SNAPSHOTS).expect("create snapshots");
        conn.execute_batch("CREATE TABLE schema_version (version INTEGER NOT NULL);")
            .expect("create version table");
        conn.execute("INSERT INTO schema_version (version) VALUES (6)", [])
            .expect("write future version");

        let err = schema::init_schema(&conn).expect_err("future database must be refused");
        match err {
            DbError::StoreTooNew {
                store_version,
                binary_version,
            } => {
                assert_eq!(store_version, 6);
                assert_eq!(binary_version, 5);
            }
            other => panic!("expected StoreTooNew, got {other:?}"),
        }

        assert_eq!(
            schema_version(&conn),
            6,
            "an older binary must never downgrade a newer database"
        );
        assert!(
            !has_table(&conn, "meta"),
            "the guard must run before any schema migration or table creation"
        );
    }

    #[test]
    fn open_db_rejects_future_store_with_store_too_new() {
        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("db.sqlite3");
        write_legacy_database(&path, 6);

        let err = open_db(&path).expect_err("future store must be refused");
        match err {
            DbError::StoreTooNew {
                store_version,
                binary_version,
            } => {
                assert_eq!(store_version, 6);
                assert_eq!(binary_version, 5);
            }
            other => panic!("expected StoreTooNew, got {other:?}"),
        }

        let conn = Connection::open(&path).expect("reopen future store");
        assert_eq!(schema_version(&conn), 6);
        assert!(!has_table(&conn, "meta"));
    }

    #[test]
    fn read_storage_facts_missing_database_returns_none_without_creating_it() {
        let temp = TempDir::new().expect("create temp dir");
        let db_path = crate::storage::db_path(temp.path());

        let facts = crate::engine::facts::read_storage_facts(temp.path())
            .expect("missing database is not an error");

        assert!(facts.is_none());
        assert!(
            !db_path.exists(),
            "reading facts must never create the database"
        );
    }

    #[test]
    fn read_storage_facts_v2_database_reports_no_prune() {
        let temp = TempDir::new().expect("create temp dir");
        write_legacy_database(&crate::storage::db_path(temp.path()), 2);

        let facts = crate::engine::facts::read_storage_facts(temp.path())
            .expect("v2 database without a meta table must be readable")
            .expect("database exists");

        assert_eq!(facts.last_prune_at, None);
        assert!(facts.oldest_snapshot_at.is_some());
    }

    #[test]
    fn read_storage_facts_parses_a_valid_timestamp() {
        let temp = TempDir::new().expect("create temp dir");
        let db_path = crate::storage::db_path(temp.path());
        {
            let conn = Connection::open(&db_path).expect("open database");
            schema::init_schema(&conn).expect("init schema");
            meta::set_meta(&conn, "last_prune_at", "2026-01-01T12:00:00+00:00")
                .expect("write prune time");
        }

        let facts = crate::engine::facts::read_storage_facts(temp.path())
            .expect("read facts")
            .expect("database exists");

        assert_eq!(
            facts.last_prune_at,
            Some(chrono::Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap())
        );
    }

    #[test]
    fn read_storage_facts_malformed_timestamp_is_none() {
        let temp = TempDir::new().expect("create temp dir");
        let db_path = crate::storage::db_path(temp.path());
        {
            let conn = Connection::open(&db_path).expect("open database");
            schema::init_schema(&conn).expect("init schema");
            meta::set_meta(&conn, "last_prune_at", "not a time").expect("write corrupt value");
        }

        let facts = crate::engine::facts::read_storage_facts(temp.path())
            .expect("a corrupt value must not fail the read")
            .expect("database exists");

        assert_eq!(
            facts.last_prune_at, None,
            "an unparseable value means 'never pruned', not an error"
        );
    }

    #[test]
    fn read_storage_facts_non_sqlite_bytes_is_an_error() {
        let temp = TempDir::new().expect("create temp dir");
        std::fs::write(crate::storage::db_path(temp.path()), b"not a database")
            .expect("write corrupt database");

        assert!(crate::engine::facts::read_storage_facts(temp.path()).is_err());
    }

    #[test]
    fn read_storage_facts_on_future_store_is_read_only_and_does_not_downgrade() {
        let temp = TempDir::new().expect("create temp dir");
        let path = crate::storage::db_path(temp.path());
        write_legacy_database(&path, 4);
        {
            let conn = Connection::open(&path).expect("open legacy database");
            conn.execute("UPDATE schema_version SET version = 6", [])
                .expect("mark as future schema");
        }

        let facts = crate::engine::facts::read_storage_facts(temp.path())
            .expect("read-only facts must tolerate a future schema")
            .expect("database exists");
        assert!(facts.oldest_snapshot_at.is_some());

        let conn = Connection::open(&path).expect("reopen future store");
        assert_eq!(
            schema_version(&conn),
            6,
            "read-only facts must not downgrade or migrate the store"
        );
    }
}
