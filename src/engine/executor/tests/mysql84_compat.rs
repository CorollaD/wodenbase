use super::support::{execute_materialized, query_one_row, result_rows};
use super::*;

#[test]
fn notes_are_suppressed_before_counting_and_truncation() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let mut s = SessionContext::default();
    let create = "CREATE TABLE IF NOT EXISTS n(i INT)";
    engine.execute_with_session(&mut s, create).unwrap();
    for enabled in [0, 1, 0] {
        engine
            .execute_with_session(&mut s, &format!("SET sql_notes={enabled}"))
            .unwrap();
        for limit in [0, 2] {
            engine
                .execute_with_session(&mut s, &format!("SET max_error_count={limit}"))
                .unwrap();
            engine.execute_with_session(&mut s, create).unwrap();
            assert_eq!(s.warning_count(), enabled);
            assert_eq!(s.warnings.len(), usize::from(enabled).min(limit));
        }
    }
    execute_materialized(&engine, &mut s, "SELECT CAST('abc' AS SIGNED)").unwrap();
    assert_eq!(s.warning_count(), 1);
    assert_eq!(s.warnings[0].level(), crate::error::ConditionLevel::Warning);
    assert!(engine
        .execute_with_session(&mut s, "CREATE TABLE n(i INT)")
        .is_err());
    assert_eq!(s.error_count(), 1);
}

#[test]
fn maintenance_aliases_share_execution_and_ddl_logging_policy() {
    let s = SessionContext::default();
    for option in ["", "LOCAL ", "NO_WRITE_TO_BINLOG "] {
        for tail in [
            "t, db.u",
            "t PARTITION (p0)",
            "t UPDATE HISTOGRAM ON c",
            "t DROP HISTOGRAM ON c",
        ] {
            let stmt = parse_statement(&format!("ANALYZE {option}TABLE {tail}")).unwrap();
            assert!(matches!(stmt, Statement::AnalyzeTable { .. }));
            assert_eq!(should_log_table_ddl(&s, &stmt), option.is_empty());
        }
        for tail in [
            "",
            " `a,b`, db.t",
            " db.t WITH READ LOCK",
            " db.t FOR EXPORT",
        ] {
            assert_eq!(
                parse_statement(&format!("FLUSH {option}TABLE{tail}")).unwrap(),
                parse_statement(&format!("FLUSH TABLES{tail}")).unwrap()
            );
        }
    }
    for sql in [
        "FLUSH TABLE a b",
        "ANALYZE LOCAL NO_WRITE_TO_BINLOG TABLE t",
    ] {
        assert!(!matches!(
            parse_statement(sql),
            Ok(Statement::FlushTables { .. } | Statement::AnalyzeTable { .. })
        ));
    }
}

#[test]
fn compression_is_transport_state_and_session_only() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let mut s = SessionContext::default();
    for enabled in [true, false] {
        s.protocol_compressed = enabled;
        s = s.fresh_after_connection_reset();
        let expected = if enabled { "ON" } else { "OFF" };
        for query in [
            "SHOW STATUS LIKE 'compression'",
            "SHOW SESSION STATUS LIKE 'Compres%'",
        ] {
            let rows = result_rows(execute_materialized(&engine, &mut s, query).unwrap());
            assert!(rows
                .iter()
                .any(|row| row[0].to_display_string() == "Compression"
                    && row[1].to_display_string() == expected));
        }
        let global =
            execute_materialized(&engine, &mut s, "SHOW GLOBAL STATUS LIKE 'Compression'").unwrap();
        assert!(result_rows(global).is_empty());
    }
}

#[test]
fn untyped_arithmetic_binds_double_without_changing_integer_arithmetic() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let mut s = SessionContext::default();
    engine
        .execute_with_session(&mut s, "PREPARE p FROM 'SELECT ? + ?, ?'")
        .unwrap();
    for (left, right, sum) in [("20", "22", 42.0), ("1.25", "0.75", 2.0), ("40", "2", 42.0)] {
        engine
            .execute_with_session(&mut s, &format!("SET @a={left}, @b={right}, @s='中文'"))
            .unwrap();
        let rs = execute_materialized(&engine, &mut s, "EXECUTE p USING @a,@b,@s").unwrap();
        let QueryResponse::ResultSet(rs) = rs else {
            panic!("expected rows")
        };
        assert_eq!(rs.columns[0].column_type, crate::types::ColumnType::Double);
        assert_eq!(rs.rows[0][0], Value::Double(sum));
    }
    engine
        .execute_with_session(&mut s, "PREPARE d FROM 'SELECT ? DIV ?'")
        .unwrap();
    engine
        .execute_with_session(&mut s, "SET @a=9007199254740993, @b=1")
        .unwrap();
    let div = execute_materialized(&engine, &mut s, "EXECUTE d USING @a,@b").unwrap();
    assert_eq!(
        result_rows(div)[0][0].to_display_string(),
        "9007199254740993"
    );
    assert_eq!(
        query_one_row(&engine, "SELECT 9007199254740992 + 1")[0].to_display_string(),
        "9007199254740993"
    );
}

#[test]
fn quote_and_charset_names_have_text_collations() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let row = query_one_row(&engine, "SELECT CHARSET(QUOTE(CHAR(0))), CHARSET(QUOTE(_latin1'a')), CHARSET(CHARSET(_binary'a')),COLLATION(COLLATION(_binary'a')),HEX(QUOTE(CHAR(0))),CHARSET(_binary'a')");
    assert_eq!(
        row.iter().map(Value::to_display_string).collect::<Vec<_>>(),
        [
            "utf8mb4",
            "latin1",
            "utf8mb3",
            "utf8mb3_general_ci",
            "275C3027",
            "binary"
        ]
    );
}

#[test]
fn tree_keeps_fused_lookup_measurements_on_the_projection() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE t(id INT PRIMARY KEY,n INT,INDEX ix(n))")
        .unwrap();
    engine
        .execute("INSERT INTO t VALUES(1,10),(2,20),(3,30)")
        .unwrap();
    let tree =
        query_one_row(&engine, "EXPLAIN ANALYZE SELECT * FROM t WHERE id=1")[0].to_display_string();
    assert!(
        tree.contains("actual time=") && tree.contains(" rows=1 loops=1"),
        "{tree}"
    );
    assert!(!tree.contains("Distinct"), "{tree}");
    for line in tree
        .lines()
        .filter(|line| line.contains("included in operator"))
    {
        assert!(!line.contains("actual time="), "{tree}");
    }
}
