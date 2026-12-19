use super::*;

fn result_rows(engine: &StorageQueryEngine, sql: &str) -> Vec<Vec<Value>> {
    let QueryResponse::ResultSet(result) = engine.execute(sql).unwrap().materialize().unwrap()
    else {
        panic!("expected rows: {sql}");
    };
    result.rows
}

#[test]
fn bulk_indexes_accept_repeated_integer_extremes_and_survive_reopen() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let open = || {
        StorageQueryEngine::open_with_storage_config_without_background_workers(
            dir.path(),
            StorageConfig {
                durability: crate::storage::DurabilityMode::Strict,
                ..memory_test_storage_config()
            },
        )
        .unwrap()
    };
    let engine = open();
    for (table, ty, extreme) in [
        ("signed_max", "BIGINT", "9223372036854775807"),
        ("signed_min", "BIGINT", "-9223372036854775808"),
        ("unsigned_max", "BIGINT UNSIGNED", "18446744073709551615"),
    ] {
        engine
            .execute(&format!(
                "CREATE TABLE {table}(id INT PRIMARY KEY,v {ty},w BIGINT)"
            ))
            .unwrap();
        let values = (1..=1800)
            .map(|id| format!("({id},{extreme},9223372036854775807)"))
            .collect::<Vec<_>>()
            .join(",");
        engine
            .execute(&format!("INSERT INTO {table} VALUES {values}"))
            .unwrap();
        engine
            .execute(&format!(
                "ALTER TABLE {table} ADD INDEX vi(v), ADD INDEX wi(w), ADD INDEX vwi(v,w)"
            ))
            .unwrap();
        engine
            .execute(&format!(
                "INSERT INTO {table} VALUES (1801,NULL,NULL),(1802,0,0)"
            ))
            .unwrap();
        let mut session = SessionContext::default();
        for sql in [
            "BEGIN".to_owned(),
            format!("UPDATE {table} SET v=1,w=1 WHERE id<=10"),
            "ROLLBACK".to_owned(),
        ] {
            engine.execute_with_session(&mut session, &sql).unwrap();
        }
        for predicate in [format!("v={extreme}"), "v IS NULL".into(), "v=0".into()] {
            for index in ["vi", "vwi"] {
                assert_eq!(
                    result_rows(&engine, &format!("SELECT id,v,w FROM {table} FORCE INDEX({index}) WHERE {predicate} ORDER BY id")),
                    result_rows(&engine, &format!("SELECT id,v,w FROM {table} IGNORE INDEX(vi,wi,vwi) WHERE {predicate} ORDER BY id"))
                );
            }
        }
    }
    drop(engine);
    let engine = open();
    for table in ["signed_max", "signed_min", "unsigned_max"] {
        for index in ["vi", "wi", "vwi"] {
            assert_eq!(
                result_rows(
                    &engine,
                    &format!("SELECT id,v,w FROM {table} FORCE INDEX({index}) ORDER BY id")
                ),
                result_rows(
                    &engine,
                    &format!("SELECT id,v,w FROM {table} IGNORE INDEX(vi,wi,vwi) ORDER BY id")
                )
            );
        }
        assert_eq!(
            result_rows(&engine, &format!("SELECT COUNT(*) FROM {table}")),
            vec![vec![Value::Int(1802)]]
        );
    }
}
