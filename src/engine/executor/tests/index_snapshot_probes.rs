//! A writer that moves or deletes an index key removes it from the B-tree at
//! once. Older snapshots still own the row under that key, so every index
//! probe must merge retired keys and must not confuse them with the row's
//! new key. Regression for rows missing from transactional reads (#431).

use super::support::execute_materialized;
use super::*;
use crate::engine::executor::select::plan::INLJ_PROBE_BLOOM_BUILDS;
use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
use std::sync::atomic::Ordering;

const ROWS: i64 = 300;

fn open_fixture() -> (tempfile::TempDir, StorageQueryEngine) {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute(
            "CREATE TABLE m (id INT PRIMARY KEY, sn VARCHAR(16) NOT NULL, seq INT NOT NULL, \
             tenant INT NOT NULL, state INT NOT NULL, v INT NOT NULL, \
             UNIQUE KEY k_sn (sn, seq), KEY k_state (state, id), KEY k_tenant (tenant, state, id))",
        )
        .unwrap();
    engine
        .execute("CREATE TABLE l (id INT PRIMARY KEY, sn VARCHAR(16) NOT NULL)")
        .unwrap();
    engine
        .execute("CREATE TABLE states (state INT PRIMARY KEY)")
        .unwrap();
    let rows = |value: &dyn Fn(i64) -> String| (1..=ROWS).map(value).collect::<Vec<_>>().join(",");
    engine
        .execute(&format!(
            "INSERT INTO m VALUES {}",
            rows(&|id| format!("({id},'SN{id:04}',1,1,1,{id})"))
        ))
        .unwrap();
    engine
        .execute(&format!(
            "INSERT INTO l VALUES {}",
            rows(&|id| format!("({id},'SN{id:04}')"))
        ))
        .unwrap();
    engine
        .execute("INSERT INTO states VALUES (0),(1),(2)")
        .unwrap();
    engine.execute("ANALYZE TABLE m, l, states").unwrap();
    (dir, engine)
}

fn rows(engine: &StorageQueryEngine, session: &mut SessionContext, sql: &str) -> Vec<Vec<Value>> {
    let QueryResponse::ResultSet(result) = execute_materialized(engine, session, sql).unwrap()
    else {
        panic!("expected result set for {sql}");
    };
    let mut rows = result.rows;
    rows.sort_by_key(|row| format!("{row:?}"));
    rows
}

/// Each statement commits; the snapshot must keep its first result.
fn assert_snapshot_is_stable(
    engine: &StorageQueryEngine,
    sql: &str,
    plan: &str,
    expected_rows: usize,
) {
    let explain = format!(
        "{:?}",
        rows(
            engine,
            &mut SessionContext::default(),
            &format!("EXPLAIN FORMAT=TREE {sql}")
        )
    );
    assert!(explain.contains(plan), "expected {plan}: {explain}");
    let mut reader = SessionContext::default();
    for command in [
        "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ",
        "START TRANSACTION WITH CONSISTENT SNAPSHOT",
    ] {
        engine.execute_with_session(&mut reader, command).unwrap();
    }
    let baseline = rows(engine, &mut reader, sql);
    assert_eq!(baseline.len(), expected_rows, "{sql}");
    for command in [
        // The new key is probed before the one the snapshot sees.
        "UPDATE m SET state = 0",
        "UPDATE m SET state = 2, v = v + 1000 WHERE id <= 20",
        // Row 8 takes over the join key that the snapshot sees on row 7.
        "UPDATE m SET sn = 'moved' WHERE id = 7",
        "UPDATE m SET sn = 'SN0007' WHERE id = 8",
        // The same key returns under another physical row.
        "DELETE FROM m WHERE id = 9",
        "INSERT INTO m VALUES (9, 'SN0009', 1, 1, 0, 9)",
        "DELETE FROM m WHERE id BETWEEN 7 AND 12",
    ] {
        engine.execute(command).unwrap();
        assert_eq!(
            rows(engine, &mut reader, sql),
            baseline,
            "after {command}: {sql}"
        );
    }
}

/// The scalar and batch executors read covering indexes separately.
fn assert_covering_read_is_stable(sql: &str, plan: &str, expected_rows: usize) {
    for mode in [VecMode::Off, VecMode::On] {
        let (_dir, engine) = open_fixture();
        with_vec_mode(mode, || {
            assert_snapshot_is_stable(&engine, sql, plan, expected_rows)
        });
    }
}

#[test]
fn covering_multi_lookup_keeps_rows_whose_key_moved() {
    assert_covering_read_is_stable(
        "SELECT id, state FROM m FORCE INDEX (k_state) WHERE state IN (0, 1, 2) AND id = 7",
        "Index multi lookup",
        1,
    );
}

#[test]
fn covering_in_subquery_lookup_keeps_rows_whose_key_moved() {
    assert_covering_read_is_stable(
        "SELECT state, id FROM m FORCE INDEX (k_tenant) \
         WHERE tenant = 1 AND id <= 12 AND state IN (SELECT state FROM states)",
        "with IN subquery",
        12,
    );
}

#[test]
fn covering_range_scan_keeps_rows_whose_key_moved() {
    for order in [
        "",
        " ORDER BY state DESC, id DESC",
        " ORDER BY state, id LIMIT 300",
    ] {
        assert_covering_read_is_stable(
            &format!(
                "SELECT id, state FROM m FORCE INDEX (k_state) WHERE state BETWEEN 0 AND 2{order}"
            ),
            "using k_state",
            ROWS as usize,
        );
    }
}

#[test]
fn per_row_index_join_keeps_rows_whose_key_was_retired() {
    for id in [7, 8, 9] {
        let (_dir, engine) = open_fixture();
        assert_snapshot_is_stable(
            &engine,
            &format!("SELECT m.id, m.v FROM m JOIN l ON m.sn = l.sn WHERE l.id = {id}"),
            "Index nested loop join",
            1,
        );
    }
}

#[test]
fn batched_index_join_does_not_prune_retired_keys_with_its_bloom() {
    let _guard = test_env_lock();
    with_test_env(
        &[
            ("WB_INLJ_BATCH_MIN_LEFT_ROWS", Some("8")),
            ("WB_INLJ_OUTER_PARALLEL_THRESHOLD", Some("100000")),
            ("WB_INLJ_PROBE_BLOOM", Some("on")),
            ("WB_INLJ_PROBE_BLOOM_MIN_KEYS", Some("8")),
        ],
        || {
            let (_dir, engine) = open_fixture();
            let before = INLJ_PROBE_BLOOM_BUILDS.load(Ordering::Relaxed);
            assert_snapshot_is_stable(
                &engine,
                "SELECT /*+ NO_HASH_JOIN(l, m) */ l.id, m.id, m.v \
                 FROM l STRAIGHT_JOIN m FORCE INDEX (k_sn) ON m.sn = l.sn WHERE l.id <= 40",
                "Index nested loop join",
                40,
            );
            assert!(INLJ_PROBE_BLOOM_BUILDS.load(Ordering::Relaxed) > before);
        },
    );
}
