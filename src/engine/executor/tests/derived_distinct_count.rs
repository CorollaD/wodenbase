use super::*;
use crate::engine::executor::vec::config::{with_vec_mode, VecMode};

fn result(engine: &StorageQueryEngine, sql: &str) -> ResultSet {
    let QueryResponse::ResultSet(set) = engine
        .execute(sql)
        .and_then(QueryResponse::materialize)
        .unwrap_or_else(|err| panic!("{sql}: {err:?}"))
    else {
        panic!("expected a result set for {sql}");
    };
    set
}

fn check_count(engine: &StorageQueryEngine, sql: &str, n: i64) {
    let set = result(engine, sql);
    assert_eq!(set.rows, vec![vec![Value::Int(n)]], "{sql}");
    assert_eq!(set.columns[0].column_type, ColumnType::LongLong, "{sql}");
}

fn plan(engine: &StorageQueryEngine, sql: &str) -> String {
    result(engine, &format!("EXPLAIN ANALYZE {sql}")).rows[0][0].to_display_string()
}

#[test]
fn distinct_count_elides_unique_progressions_and_preserves_labels() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    let sql = "select count(value) from (select distinct generate_series value from generate_series(1,10000000) )";
    let tree = plan(&engine, &sql.replace("10000000", "100000"));
    assert!(
        tree.contains("aggregate_mode=exact_series") && !tree.contains("CTE scan"),
        "{tree}"
    );
    check_count(&engine, sql, 10_000_000);
    assert_eq!(result(&engine, sql).columns[0].name, "count(value)");
    for (sql,n) in [
        ("SELECT COUNT(s.x) FROM (SELECT DISTINCT g.n x FROM generate_series(10,-4,-3) g(n)) s",5),
        ("SELECT COUNT(x) FROM (SELECT DISTINCT n x FROM generate_series(0.01,1.00,0.03) g(n)) d",34),
        ("SELECT COUNT(x) FROM (SELECT DISTINCT n x FROM generate_series(2,1) g(n)) d",0),
        ("SELECT COUNT(x) FROM (SELECT DISTINCT n x FROM generate_series(NULL,10) g(n)) d",0),
        ("SELECT COUNT(x) FROM (SELECT DISTINCT n x FROM generate_series(1,100) g(n) WHERE n%2=1) d",50),
        ("SELECT COUNT(x) FROM (SELECT DISTINCT p x FROM generate_series(1,101) WITH ORDINALITY g(n,p)) d",101),
        ("SELECT COUNT(x) FROM (SELECT DISTINCT n%3 x FROM generate_series(1,101) g(n)) d",3),
    ] {
        check_count(&engine,sql,n);
    }
    assert!(engine
        .execute("SELECT COUNT(x) FROM (SELECT DISTINCT n x FROM generate_series(1,10,0) g(n)) d")
        .is_err());
}

#[test]
fn distinct_count_preserves_nulls_collations_and_boundaries() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    engine.execute("CREATE TABLE dc(k BIGINT, v VARCHAR(20) COLLATE utf8mb4_general_ci, b VARBINARY(8), a DECIMAL(12,2))").unwrap();
    engine.execute("INSERT INTO dc VALUES (1,'A','A',1.25),(1,'a','a',1.25),(2,'B','B',-1.25),(NULL,NULL,NULL,NULL),(NULL,NULL,NULL,NULL)").unwrap();
    let sql = "SELECT COUNT(d.x) AS total FROM (SELECT DISTINCT t.k AS x FROM dc t WHERE k IS NULL OR k > 0) d";
    let tree = plan(&engine, sql);
    assert!(
        !tree.contains("CTE scan") && !tree.contains("-> Distinct"),
        "{tree}"
    );
    assert_eq!(result(&engine, sql).columns[0].name, "total");
    for mode in [VecMode::On, VecMode::Off] {
        with_vec_mode(mode, || {
            for (query,n) in [
                (sql,2),
                ("SELECT COUNT(v) FROM (SELECT DISTINCT v FROM dc) d",2),
                ("SELECT COUNT(b) FROM (SELECT DISTINCT b FROM dc) d",3),
                ("SELECT COUNT(a) FROM (SELECT DISTINCT a FROM dc) d",2),
                ("SELECT COUNT(k) FROM (SELECT DISTINCT k FROM dc WHERE k IS NULL) d",0),
                ("SELECT COUNT(k) FROM (SELECT DISTINCT k FROM dc WHERE k>5) d",0),
                ("SELECT COUNT(*) FROM (SELECT DISTINCT k FROM dc) d",3),
                ("SELECT COUNT(*) FROM (SELECT DISTINCT k,b FROM dc) d",4),
                ("SELECT COUNT(k) FROM (SELECT DISTINCT k,b FROM dc) d",3),
                ("SELECT COUNT(k) FROM (SELECT DISTINCT k FROM dc ORDER BY k DESC LIMIT 1 OFFSET 1) d",1),
                ("SELECT COUNT(k) FROM (SELECT DISTINCT k FROM dc) d WHERE k=1",1),
                ("SELECT COUNT(1) FROM (SELECT DISTINCT k FROM dc) d",3),
                ("SELECT COUNT(COALESCE(k,0)) FROM (SELECT DISTINCT k FROM dc) d",3),
                ("SELECT COUNT(k) FROM (SELECT DISTINCT k FROM dc GROUP BY k HAVING COUNT(*)>1) d",1),
                ("SELECT COUNT(x) FROM (SELECT DISTINCT k FROM dc) d(x)",2),
            ] { check_count(&engine,query,n); }
        });
    }
    assert!(engine
        .execute("SELECT COUNT(d.bad) FROM (SELECT DISTINCT k FROM dc) d")
        .is_err());
    let tree = plan(
        &engine,
        "SELECT COUNT(*) FROM (SELECT DISTINCT k,b FROM dc) d",
    );
    assert!(
        tree.contains("Distinct") && !tree.contains("CTE scan"),
        "{tree}"
    );
}

#[test]
fn distinct_count_prepared_rebinds_each_execution() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    engine.execute_with_session(&mut session,
        "PREPARE dc FROM 'SELECT COUNT(x) AS total FROM (SELECT DISTINCT n x FROM generate_series(?, ?, ?) g(n)) d'").unwrap();
    for (start, stop, step, count) in [(1, 101, 3, 34), (9, -1, -2, 6), (5, 1, 1, 0)] {
        for (key, value) in [("start", start), ("stop", stop), ("step", step)] {
            engine
                .execute_with_session(&mut session, &format!("SET @{key}={value}"))
                .unwrap();
        }
        let QueryResponse::ResultSet(set) = engine
            .execute_with_session(&mut session, "EXECUTE dc USING @start, @stop, @step")
            .and_then(QueryResponse::materialize)
            .unwrap()
        else {
            panic!("expected a count")
        };
        assert_eq!(set.columns[0].name, "total");
        assert_eq!(set.rows, vec![vec![Value::Int(count)]]);
    }
}
