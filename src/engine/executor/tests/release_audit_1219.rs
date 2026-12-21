use super::*;
use crate::engine::api::QueryEngine;

fn rows(engine: &StorageQueryEngine, sql: &str) -> Vec<Vec<String>> {
    let QueryResponse::ResultSet(result) = engine.execute(sql).unwrap().materialize().unwrap()
    else {
        panic!("expected result set: {sql}");
    };
    result
        .rows
        .into_iter()
        .map(|row| row.iter().map(Value::to_display_string).collect())
        .collect()
}

fn fixture(sql: &[&str]) -> (tempfile::TempDir, StorageQueryEngine) {
    let dir = tempfile::Builder::new()
        .prefix("release-audit-1219-")
        .tempdir_in(crate::util::file::test_temp_dir())
        .unwrap();
    let engine = open_test_engine(dir.path());
    for statement in sql {
        engine.execute(statement).unwrap();
    }
    (dir, engine)
}

#[test]
fn row_constructor_join_equality_and_null_safe_equality() {
    let (_dir, engine) = fixture(&[
        "CREATE TABLE rc(a INT,b INT)",
        "INSERT INTO rc VALUES(1,1),(1,2),(2,1),(NULL,1)",
    ]);
    for (op, count) in [("=", "3"), ("<=>", "4")] {
        assert_eq!(
            rows(
                &engine,
                &format!("SELECT COUNT(*) FROM rc x JOIN rc y ON (x.a,x.b){op}(y.a,y.b)")
            ),
            vec![vec![count]]
        );
    }
    assert_eq!(
        rows(
            &engine,
            "SELECT COUNT(*) FROM rc x JOIN rc y ON (x.a,(x.b,x.a))<=>(y.a,(y.b,y.a))"
        ),
        vec![vec!["4"]]
    );
    assert_eq!(
        rows(
            &engine,
            "SELECT COUNT(*) FROM rc x LEFT JOIN rc y ON (x.a,x.b)=(y.a,y.b)"
        ),
        vec![vec!["4"]]
    );
    assert_eq!(
        engine
            .execute("SELECT * FROM rc x JOIN rc y ON (x.a,x.b)=(y.a,y.b,y.a)")
            .unwrap_err()
            .code(),
        1241
    );
}

#[test]
fn approximate_negative_integer_overflow_is_rejected() {
    let (_dir, engine) = fixture(&[]);
    for expression in [
        "-1e19|0",
        "BIT_COUNT(-1e19)",
        "ELT(-85870.82358e16,'a')",
        "~-1e19",
        "-1e19 << 1",
    ] {
        let error = engine.execute(&format!("SELECT {expression}")).unwrap_err();
        assert_eq!(error.code(), 1690, "{expression}");
    }
    assert_eq!(
        rows(
            &engine,
            "SELECT -1e0|0,BIT_COUNT(-1e0),-9223372036854775808e0|0"
        ),
        vec![vec!["18446744073709551615", "64", "9223372036854775808"]]
    );
}

#[test]
fn json_numeric_strings_keep_numeric_prefix() {
    let (_dir, engine) = fixture(&[]);
    assert_eq!(
        rows(
            &engine,
            r#"SELECT CAST(CAST('"1.5x"' AS JSON) AS DOUBLE),CAST(CAST('"1.5x"' AS JSON) AS DECIMAL(10,2)),CAST('"1.5x"' AS JSON)+0,CAST('"10x"' AS JSON) DIV 2"#
        ),
        vec![vec!["1.5", "1.50", "1.5", "5"]]
    );
}

#[test]
fn json_dirty_prefix_cast_preserves_precision_and_diagnostics() {
    let (_dir, engine) = fixture(&["CREATE TABLE json_values(d DECIMAL(30,3))"]);
    assert_eq!(
        rows(
            &engine,
            r#"SELECT CAST(CAST('"12345678901234567890.123x"' AS JSON) AS DECIMAL(30,3))"#
        ),
        vec![vec!["12345678901234567890.123"]]
    );
    assert_eq!(
        rows(
            &engine,
            r#"SELECT JSON_VALUE('"1.5x"','$' RETURNING DOUBLE),JSON_VALUE('"1.5x"','$' RETURNING DECIMAL(10,2))"#
        ),
        vec![vec!["NULL", "NULL"]]
    );
    let mut session = SessionContext::default();
    engine
        .execute_with_session(
            &mut session,
            r#"SELECT CAST(CAST('"1.5x"' AS JSON) AS DOUBLE)"#,
        )
        .unwrap()
        .materialize()
        .unwrap();
    assert!(session
        .warnings
        .iter()
        .any(|warning| warning.code() == 3156));
    assert_eq!(
        engine
            .execute_with_session(
                &mut session,
                r#"INSERT INTO json_values VALUES(CAST(CAST('"1.5x"' AS JSON) AS DECIMAL(30,3)))"#
            )
            .unwrap_err()
            .code(),
        3156
    );
    assert_eq!(
        rows(&engine, "SELECT COUNT(*) FROM json_values"),
        vec![vec!["0"]]
    );
}

#[test]
fn mbr_overlaps_supports_mixed_degenerate_boxes() {
    let (_dir, engine) = fixture(&[]);
    assert_eq!(rows(&engine,"SELECT MBROVERLAPS(ST_GEOMFROMTEXT('LINESTRING(5 -5,5 15)'),ST_GEOMFROMTEXT('POLYGON((0 0,10 0,10 10,0 10,0 0))')),MBROVERLAPS(ST_GEOMFROMTEXT('LINESTRING(0 0,10 0)'),ST_GEOMFROMTEXT('LINESTRING(5 -5,5 5)'))"),vec![vec!["1","1"]]);
}

#[test]
fn procedure_sql_statements_advance_the_statement_clock() {
    let (_dir, engine) = fixture(&[
        "CREATE TABLE clock_log(a DATETIME(6),b DATETIME(6))",
        "CREATE PROCEDURE clock_steps() BEGIN INSERT INTO clock_log VALUES(NOW(6),UTC_TIMESTAMP(6)); DO SLEEP(0.05); INSERT INTO clock_log VALUES(NOW(6),UTC_TIMESTAMP(6)); END",
    ]);
    engine.execute("CALL clock_steps()").unwrap();
    assert_eq!(rows(&engine,"SELECT TIMESTAMPDIFF(MICROSECOND,MIN(a),MAX(a))>=40000,TIMESTAMPDIFF(MICROSECOND,MIN(b),MAX(b))>=40000 FROM clock_log"), vec![vec!["1","1"]]);
}

#[test]
fn fulltext_negative_weight_never_adds_candidates() {
    let (_dir, engine) = fixture(&[
        "CREATE TABLE ft(id INT PRIMARY KEY,body TEXT,FULLTEXT(body))",
        "INSERT INTO ft VALUES(1,'beta other'),(2,'alpha other'),(3,'beta alpha other')",
    ]);
    for query in ["+beta ~alpha", "beta ~alpha"] {
        assert_eq!(rows(&engine,&format!("SELECT id FROM ft WHERE MATCH(body) AGAINST('{query}' IN BOOLEAN MODE) ORDER BY id")),vec![vec!["1"],vec!["3"]]);
    }
    assert!(rows(
        &engine,
        "SELECT id FROM ft WHERE MATCH(body) AGAINST('~alpha' IN BOOLEAN MODE)"
    )
    .is_empty());
}

#[test]
fn fulltext_combining_marks_are_word_continuations() {
    let (_dir, engine) = fixture(&[
        "CREATE TABLE ft(id INT PRIMARY KEY,body TEXT,FULLTEXT(body))",
        "INSERT INTO ft VALUES(1,'İstanbul'),(2,'i̇stanbul'),(3,'istanbul'),(4,'ȧbc')",
    ]);
    for query in ["istanbul", "İstanbul", "i̇stanbul"] {
        assert_eq!(
            rows(
                &engine,
                &format!("SELECT id FROM ft WHERE MATCH(body) AGAINST('{query}') ORDER BY id")
            ),
            vec![vec!["1"], vec!["2"], vec!["3"]]
        );
    }
    assert_eq!(
        rows(
            &engine,
            "SELECT id FROM ft WHERE MATCH(body) AGAINST('abc')"
        ),
        vec![vec!["4"]]
    );
}

#[test]
fn workload_preparation_does_not_inherit_previous_view_dependencies() {
    let (_dir, engine) = fixture(&["CREATE TABLE wl(id INT PRIMARY KEY,v INT)"]);
    let mut session = SessionContext::default();
    let sql = "SELECT v FROM wl WHERE id=?";
    let parsed = engine.prepare_cached(&mut session, sql, 1).unwrap();
    crate::engine::cache::record_plan_object_dep(Arc::from("test.dropped_view"), 1, 1);
    let prepared = engine
        .prepare_execution(&mut session, sql, Some(&parsed), &[Value::Int(1)])
        .unwrap()
        .unwrap();
    assert!(engine.prepared_execution_is_current(&prepared));
}

#[test]
fn security_views_do_not_share_definer_rls_plans() {
    let (_dir, engine) = fixture(&[
        "CREATE TABLE docs(id INT PRIMARY KEY,tenant INT,secret VARCHAR(20))",
        "INSERT INTO docs VALUES(1,1,'one'),(2,2,'two')",
        "ALTER TABLE docs ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p_tenant ON docs USING(tenant=CAST(RLS_CONTEXT('tenant_id') AS UNSIGNED))",
        "CREATE OR REPLACE SQL SECURITY DEFINER VIEW v_admin AS SELECT * FROM docs",
        "CREATE OR REPLACE SQL SECURITY INVOKER VIEW v_user AS SELECT * FROM docs",
        "CREATE USER audit_viewer",
        "GRANT SELECT ON test.* TO audit_viewer",
        "GRANT RLS_CONTEXT_ADMIN ON *.* TO audit_viewer",
    ]);
    let query = |session: &mut SessionContext, sql: &str| {
        let QueryResponse::ResultSet(result) = engine
            .execute_with_session(session, sql)
            .unwrap()
            .materialize()
            .unwrap()
        else {
            panic!()
        };
        result.rows
    };
    let user = |id| SessionContext {
        user: "audit_viewer".into(),
        login_user: "audit_viewer".into(),
        authenticated_as: crate::engine::auth::AccountKey::new("audit_viewer", "%"),
        connection_id: id,
        ..SessionContext::default()
    };
    let mut session = user(121901);
    assert_eq!(
        query(&mut session, "SELECT COUNT(*) FROM v_admin"),
        vec![vec![Value::Int(2)]]
    );
    assert_eq!(
        query(&mut session, "SELECT COUNT(*) FROM v_user"),
        vec![vec![Value::Int(0)]]
    );
    let mut other = user(121902);
    assert_eq!(
        query(&mut other, "SELECT COUNT(*) FROM v_user"),
        vec![vec![Value::Int(0)]]
    );
    engine
        .execute_with_session(&mut session, "SET RLS CONTEXT 'tenant_id'='1'")
        .unwrap();
    assert_eq!(
        query(&mut session, "SELECT COUNT(*) FROM v_user"),
        vec![vec![Value::Int(1)]]
    );
    assert_eq!(
        query(&mut session, "SELECT COUNT(*) FROM v_admin"),
        vec![vec![Value::Int(2)]]
    );
}

#[test]
fn mysql80_audit_false_positives_retain_existing_semantics() {
    let (_dir, engine) = fixture(&["CREATE TABLE t(g INT,v INT)"]);
    assert!(rows(
        &engine,
        "SELECT g,COUNT(*),SUM(v),GROUPING(g) FROM t GROUP BY g WITH ROLLUP"
    )
    .is_empty());
    assert_eq!(
        rows(
            &engine,
            "SELECT CAST(1/3 AS DECIMAL(10,9)),(1/3)=0.3333,10/(1/3)"
        ),
        vec![vec!["0.333333333", "0", "30.0000"]]
    );
    assert_eq!(
        rows(
            &engine,
            "SELECT ADDTIME('2024-02-29','00:00:01'),SUBTIME('2024-12-31',420626)"
        ),
        vec![vec!["00:20:25", "-41:46:02"]]
    );
}

#[test]
fn geometry_string_parameters_round_trip_through_insert_and_spatial_scans() {
    use crate::mysql::protocol::StmtParamValue;
    let (_dir, engine) = fixture(&[
        "CREATE TABLE shapes(id INT PRIMARY KEY,g GEOMETRY NOT NULL SRID 0,SPATIAL INDEX(g))",
        "INSERT INTO shapes VALUES(1,ST_GEOMFROMTEXT('POLYGON((0 0,10 0,10 10,0 10,0 0))'))",
    ]);
    let QueryResponse::ResultSet(result) = engine
        .execute("SELECT ST_GEOMFROMTEXT('POINT(5 5)')")
        .unwrap()
        .materialize()
        .unwrap()
    else {
        panic!()
    };
    let Value::Geometry(bytes) = &result.rows[0][0] else {
        panic!()
    };
    assert!(std::str::from_utf8(bytes).is_ok());
    let value =
        crate::mysql::session::stmt_param_to_value_for_test(&StmtParamValue::Bytes(bytes.clone()));
    let mut session = SessionContext::default();
    let execute = |session: &mut SessionContext, sql: &str| {
        let mut parsed = parse_statement(sql).unwrap();
        crate::parser::number_statement_placeholders(&mut parsed, &mut 0);
        QueryEngine::execute_parsed_with_params(
            &engine,
            session,
            sql,
            Arc::new(parsed),
            vec![value.clone()],
            Arc::from(sql),
        )
        .unwrap()
        .materialize()
        .unwrap()
    };
    for index in ["FORCE INDEX(g)", "IGNORE INDEX(g)"] {
        let sql = format!("SELECT id FROM shapes {index} WHERE MBRINTERSECTS(g,?)");
        let QueryResponse::ResultSet(result) = execute(&mut session, &sql) else {
            panic!()
        };
        assert_eq!(result.rows, vec![vec![Value::Int(1)]]);
    }
    execute(&mut session, "INSERT INTO shapes VALUES(2,?)");
    // A client can label raw geometry bytes as a character parameter. Preserve
    // its original octets even when the connection charset is not UTF-8.
    let mut negative_bytes = bytes.clone();
    negative_bytes[16] |= 0x80;
    let latin_text = crate::charset::decode_bytes("latin1", &negative_bytes).unwrap();
    engine
        .execute_with_session(&mut session, "SET NAMES latin1")
        .unwrap();
    let sql = "INSERT INTO shapes VALUES(3,?)";
    let parsed = engine.prepare_cached(&mut session, sql, 1).unwrap();
    QueryEngine::execute_parsed_with_params(
        &engine,
        &mut session,
        sql,
        parsed,
        vec![Value::String(latin_text)],
        Arc::from(sql),
    )
    .unwrap();
    assert_eq!(
        rows(&engine, "SELECT ST_ASTEXT(g) FROM shapes WHERE id=3"),
        vec![vec!["POINT(-5 5)"]]
    );
    assert_eq!(
        rows(&engine, "SELECT ST_ASTEXT(g) FROM shapes WHERE id=2"),
        vec![vec!["POINT(5 5)"]]
    );
}

#[test]
fn procedure_loop_conditions_advance_but_functions_share_caller_clock() {
    let (_dir, engine) = fixture(&[
        "CREATE PROCEDURE timed_loop() BEGIN SET @iterations=0; SET @begin_time=NOW(6); WHILE TIMESTAMPDIFF(MICROSECOND,@begin_time,NOW(6))<50000 AND @iterations<10 DO SET @iterations=@iterations+1; DO SLEEP(0.02); END WHILE; END",
        "CREATE FUNCTION function_clock() RETURNS DATETIME(6) BEGIN DO SLEEP(0.02); RETURN NOW(6); END",
    ]);
    let mut session = SessionContext::default();
    engine
        .execute_with_session(&mut session, "CALL timed_loop()")
        .unwrap();
    let QueryResponse::ResultSet(result) = engine
        .execute_with_session(&mut session, "SELECT @iterations<10")
        .unwrap()
        .materialize()
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(result.rows, vec![vec![Value::Int(1)]]);
    assert_eq!(
        rows(&engine, "SELECT NOW(6)=function_clock(),NOW(6)=NOW(6)"),
        vec![vec!["1", "1"]]
    );
}

#[test]
fn bulk_hnsw_keeps_nearest_neighbors_in_separated_clusters_after_rebuild() {
    let dir = tempfile::Builder::new()
        .prefix("release-audit-1219-hnsw-")
        .tempdir_in(crate::util::file::test_temp_dir())
        .unwrap();
    let engine = open_relaxed_test_engine(dir.path());
    engine
        .execute("CREATE TABLE clusters(id INT PRIMARY KEY,v VECTOR(8) NOT NULL)")
        .unwrap();
    let mut seed = 0x1219_2026_7a81_91d3_u64;
    let mut random = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        ((seed >> 40) as u32) as f32 / (1u32 << 24) as f32
    };
    for start in (0..4096).step_by(256) {
        let values = (start..start + 256)
            .map(|id| {
                let v = (0..8)
                    .map(|_| {
                        let local = random();
                        let coordinate = if id < 2048 {
                            local * 2.0 - 1.0
                        } else {
                            1000.5 + local
                        };
                        coordinate.to_string()
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                format!("({id},TO_VECTOR('[{v}]'))")
            })
            .collect::<Vec<_>>()
            .join(",");
        engine
            .execute(&format!("INSERT INTO clusters VALUES{values}"))
            .unwrap();
    }
    engine
        .execute(
            "CREATE INDEX ann ON clusters(v) USING HNSW WITH(metric=l2,m=16,ef_construction=200)",
        )
        .unwrap();
    let probes = (0..16)
        .map(|probe| {
            (0..8)
                .map(|_| {
                    {
                        let local = random();
                        if probe < 8 {
                            local * 1.8 - 0.9
                        } else {
                            1000.6 + local * 0.8
                        }
                    }
                    .to_string()
                })
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect::<Vec<_>>();
    let mut session = SessionContext::default();
    for sql in [
        "SET SESSION wb_hnsw_brute_threshold=0",
        "SET SESSION wb_hnsw_brute_filter_rows=0",
    ] {
        engine.execute_with_session(&mut session, sql).unwrap();
    }
    let query = |session: &mut SessionContext, sql: &str| {
        let QueryResponse::ResultSet(result) = engine
            .execute_with_session(session, sql)
            .unwrap()
            .materialize()
            .unwrap()
        else {
            panic!()
        };
        result.rows
    };
    for rebuild in [false, true] {
        if rebuild {
            engine
                .execute("ALTER TABLE clusters ALTER INDEX ann REBUILD")
                .unwrap();
        }
        let mut hits = 0;
        for probe in &probes {
            let tail =
                format!("FROM clusters ORDER BY L2_DISTANCE(v,TO_VECTOR('[{probe}]')) LIMIT 10");
            let sql = format!("SELECT id {tail}");
            let plan = query(&mut session, &format!("EXPLAIN {sql}"));
            assert!(
                plan.iter().flatten().any(|value| value
                    .to_display_string()
                    .contains("Using vector index (HNSW)")),
                "{plan:?}"
            );
            let ann = query(&mut session, &sql);
            let exact = query(
                &mut session,
                &format!("SELECT /*+ NO_VECTOR_INDEX */ id {tail}"),
            );
            assert_eq!(ann.len(), 10);
            hits += ann.iter().filter(|row| exact.contains(row)).count();
        }
        assert!(hits >= 152, "recall={hits}/160 rebuild={rebuild}");
    }
}
