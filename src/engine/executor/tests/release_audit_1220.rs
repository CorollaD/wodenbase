use super::*;

struct Db {
    engine: StorageQueryEngine,
    session: SessionContext,
    _dir: tempfile::TempDir,
}

impl Db {
    fn new(setup: &[&str]) -> Self {
        let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
        let engine = open_test_engine(dir.path());
        let mut db = Self {
            engine,
            session: SessionContext::default(),
            _dir: dir,
        };
        for sql in setup {
            db.run(sql);
        }
        db
    }
    #[track_caller]
    fn run(&mut self, sql: &str) -> QueryResponse {
        let result = support::execute_materialized(&self.engine, &mut self.session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        // Materializing a streaming SELECT transfers cursor warnings after
        // execute_with_session returns. Collect them like the wire protocol.
        self.session
            .warnings
            .append(&mut crate::engine::api::take_statement_warnings());
        result
    }
    #[track_caller]
    fn check(&mut self, sql: &str, expected: &[&str]) {
        let rows = support::result_rows(self.run(sql));
        let actual: Vec<_> = rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(Value::to_display_string)
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect();
        assert_eq!(actual, expected, "{sql}");
    }
    #[track_caller]
    fn error(&mut self, sql: &str, code: u16) {
        assert_eq!(
            support::execute_materialized(&self.engine, &mut self.session, sql)
                .unwrap_err()
                .code(),
            code,
            "{sql}"
        );
    }
}

const BLOB: &[&str] = &[
    "CREATE TABLE t(id INT PRIMARY KEY,b LONGBLOB)",
    "INSERT INTO t VALUES(1,'original')",
];
// SQL emitted by decode_session_sql for a bare, invalid utf8mb4 quoted literal.
const RAW: &str = "CONVERT_USING(X'6f6b82626164','utf8mb4',TRUE,'utf8mb4_0900_ai_ci',6)";
#[test]
fn blob_assignment() {
    let mut db = Db::new(BLOB);
    for rhs in [
        RAW.to_owned(),
        format!("CONCAT({RAW},'')"),
        format!("IF(1,{RAW},'z')"),
        "_binary X'6f6b82626164'".into(),
        "X'6f6b82626164'".into(),
    ] {
        db.run("UPDATE t SET b='original'");
        db.run(&format!("UPDATE t SET b={rhs} WHERE id=1"));
        db.check("SELECT HEX(b),b IS NULL FROM t", &["6F6B82626164|0"]);
    }
}

#[test]
fn blob_assignment_strict_text_failure_is_atomic() {
    let mut db = Db::new(BLOB);
    db.run("ALTER TABLE t ADD COLUMN v VARCHAR(32) DEFAULT 'original'");
    db.run("SET sql_mode='STRICT_TRANS_TABLES'");
    db.error(&format!("UPDATE t SET b={RAW},v={RAW} WHERE id=1"), 1366);
    db.check("SELECT HEX(b),v FROM t", &["6F726967696E616C|original"]);
}

#[test]
fn blob_lookup() {
    let mut db = Db::new(BLOB);
    db.run(&format!("INSERT INTO t VALUES(2,{RAW})"));
    db.check(&format!("SELECT id FROM t WHERE b={RAW}"), &["2"]);
    db.run(&format!("UPDATE t SET id=3 WHERE b={RAW}"));
    db.check("SELECT id FROM t WHERE b=X'6f6b82626164'", &["3"]);
    db.run(&format!("DELETE FROM t WHERE b={RAW}"));
    db.check("SELECT id FROM t", &["1"]);
}

#[test]
fn enum_set_logical_contexts() {
    let mut db = Db::new(&[
        "CREATE TABLE t(id INT PRIMARY KEY,flag ENUM('N','Y'),tag SET('a','b','c'))",
        "INSERT INTO t VALUES(1,'Y','a,c'),(2,'Y','b'),(3,'N',''),(4,NULL,NULL)",
    ]);
    db.check(
        "SELECT id FROM t WHERE tag OR flag ORDER BY id",
        &["1", "2", "3"],
    );
    db.check(
        "SELECT NOT tag,2 XOR tag,IF(tag,1,0),CASE WHEN flag THEN 1 ELSE 0 END FROM t ORDER BY id",
        &["0|0|1|1", "0|0|1|1", "1|1|0|1", "NULL|NULL|0|0"],
    );
    db.check(
        "SELECT a.id FROM t a JOIN t b ON a.id=b.id AND b.tag ORDER BY a.id",
        &["1", "2"],
    );
    db.run("UPDATE t SET flag='N' WHERE tag");
    db.check("SELECT flag FROM t ORDER BY id", &["N", "N", "N", "NULL"]);
    db.run("DELETE FROM t WHERE flag");
    db.check("SELECT id FROM t", &["4"]);
}

#[test]
fn enum_set_truth_distinguishes_declared_empty_and_error_zero() {
    let mut db = Db::new(&[
        "SET sql_mode=''",
        "CREATE TABLE t(id INT PRIMARY KEY,e ENUM('','0','x'),s SET('0','x'))",
        "INSERT INTO t VALUES (1,'','0'),(2,0,''),(3,'0','x'),(4,NULL,NULL)",
    ]);
    db.check("SELECT id FROM t WHERE e AND s ORDER BY id", &["1", "3"]);
    db.check(
        "SELECT id, NOT e, NOT s, e IS TRUE, s IS FALSE FROM t ORDER BY id",
        &["1|0|0|1|0", "2|1|1|0|1", "3|0|0|1|0", "4|NULL|NULL|0|0"],
    );
}

const DATES: &[&str] = &[
    "CREATE TABLE t(e DATE)",
    "INSERT INTO t VALUES ('2020-01-01'),('2019-05-05'),(NULL)",
];
#[test]
fn temporal_negative_decimal() {
    let mut db = Db::new(DATES);
    db.check("SELECT e=-3.7 FROM t ORDER BY e", &["NULL", "0", "0"]);
    db.check("SELECT COUNT(*) FROM t WHERE e>-3.7", &["2"]);
}

#[test]
fn temporal_in_literal() {
    let mut db = Db::new(DATES);
    db.check(
        "SELECT e FROM t WHERE e IN ('apple','2020-01-01')",
        &["2020-01-01"],
    );
    db.error("SELECT e FROM t WHERE e IN ('apple')", 1525);
}

#[test]
fn temporal_in_parameters() {
    let mut db = Db::new(DATES);
    db.run("SET @s='apple',@b='2020-01-01'");
    db.check(
        "SELECT e IN (@s,'2020-01-01') FROM t ORDER BY e",
        &["NULL", "0", "1"],
    );
    db.run("PREPARE p FROM 'SELECT e FROM t WHERE e NOT IN (?,?)'");
    db.check("EXECUTE p USING @s,@b", &["2019-05-05"]);
    assert!(db.session.warnings.iter().any(|w| w.code() == 1292));
    db.run("SET @s=NULL");
    db.check("EXECUTE p USING @s,@b", &[]);
}

#[test]
fn temporal_between() {
    let mut db = Db::new(DATES);
    db.check(
        "SELECT COUNT(*) FROM t WHERE e BETWEEN 'apple' AND '2021-01-01'",
        &["2"],
    );
    db.check(
        "SELECT COUNT(*) FROM t WHERE e BETWEEN '2018-01-01' AND 'apple'",
        &["0"],
    );
    db.run("PREPARE p FROM 'SELECT e BETWEEN ? AND ? FROM t ORDER BY e'");
    db.run("SET @a='apple',@b='2021-01-01'");
    db.check("EXECUTE p USING @a,@b", &["NULL", "1", "1"]);
    db.check("EXECUTE p USING @b,@a", &["NULL", "0", "0"]);
    db.run("SET @a=NULL");
    db.check("EXECUTE p USING @a,@b", &["NULL", "NULL", "NULL"]);
}

#[test]
fn temporal_projection_independent_of_filter() {
    let mut db = Db::new(&[
        "CREATE TABLE t(id INT PRIMARY KEY,dtt DATETIME,ts TIMESTAMP)",
        "INSERT INTO t VALUES (1,'2020-01-01','2020-01-01')",
    ]);
    for pred in ["id IN (1)", "id=1"] {
        db.check(
            &format!("SELECT dtt IN (IF(ts,'x','y')) FROM t WHERE {pred}"),
            &["0"],
        );
    }
}

#[test]
fn date_text_extract() {
    let mut db = Db::new(&[]);
    db.check(
        "SELECT EXTRACT(HOUR_MINUTE FROM '2024-05-06'),EXTRACT(HOUR_SECOND FROM '2024-05-06'),\
            EXTRACT(MINUTE_SECOND FROM '2024-05-06'),EXTRACT(HOUR_SECOND FROM '23:59:59')",
        &["0|0|0|235959"],
    );
    db.check("SELECT EXTRACT(HOUR_SECOND FROM '2024-05-06 12:34:56'), EXTRACT(HOUR_MINUTE FROM '-27:15:00'), EXTRACT(MINUTE_SECOND FROM NULL)", &["123456|-2715|NULL"]);
}

#[test]
fn json_datetime_arithmetic() {
    let mut db = Db::new(&[
        "CREATE TABLE t(j JSON)",
        "INSERT INTO t VALUES(CAST(CAST('2024-02-29 23:59:59' AS DATETIME) AS JSON))",
        "CREATE TABLE u(d DOUBLE)",
    ]);
    db.check("SELECT j+0=0,CAST(j AS DOUBLE)=0 FROM t", &["1|1"]);
    assert!(db.session.warnings.iter().any(|w| w.code() == 3156));
    db.check(r#"SELECT CAST('"5x"' AS JSON)+0=5"#, &["1"]);
    db.run("SET sql_mode='STRICT_TRANS_TABLES'");
    db.error("INSERT INTO u SELECT j+0 FROM t", 3156);
    db.check("SELECT COUNT(*) FROM u", &["0"]);
}

#[test]
fn json_negative() {
    let mut db = Db::new(&["CREATE TABLE t(j JSON)", "INSERT INTO t VALUES('1'),(NULL)"]);
    let QueryResponse::ResultSet(rows) = db.run("SELECT -j FROM t WHERE j IS NOT NULL") else {
        panic!("expected result")
    };
    assert_eq!(rows.columns[0].column_type, ColumnType::Double);
    assert_eq!(rows.rows, vec![vec![Value::Double(-1.0)]]);
    db.check(
        "SELECT -j=-1,-CAST(1 AS JSON)=-1 FROM t",
        &["1|1", "NULL|1"],
    );
}

#[test]
fn json_join() {
    let mut db = Db::new(&[
        "CREATE TABLE t(j JSON)",
        r#"INSERT INTO t VALUES('"abc"'),('1'),(NULL)"#,
        "CREATE TABLE u(v VARCHAR(20))",
        "INSERT INTO u VALUES('abc'),('abc'),('1'),(NULL)",
    ]);
    for index in [false, true] {
        if index {
            db.run("ALTER TABLE u ADD INDEX k(v)");
        }
        for sql in [
            "SELECT u.v FROM t JOIN u ON t.j=u.v",
            "SELECT u.v FROM t,u WHERE t.j=u.v",
            "SELECT u.v FROM u JOIN t ON u.v=t.j",
        ] {
            db.check(sql, &["abc", "abc"]);
        }
    }
}

#[test]
fn year_subquery() {
    let mut db = Db::new(&[
        "CREATE TABLE t(id INT PRIMARY KEY,vc VARCHAR(100),yr YEAR)",
        "INSERT INTO t VALUES (1,'2024',2024),(2,'2024x',2026),(3,'2026-01-01',NULL),\
            (4,'abc',2000),(5,'0',1955),(6,'',2155),(7,' ',1901),(8,'24',2024),\
            (9,'0000',2000),(10,'2000',2000)",
        "CREATE TABLE u(yr YEAR)",
        "INSERT INTO u SELECT yr FROM t",
    ]);
    db.check(
        "SELECT id,vc=yr FROM t WHERE id IN (1,2,8,10) ORDER BY id",
        &["1|1", "2|0", "8|0", "10|1"],
    );
    db.check(
        "SELECT COUNT(*) FROM t WHERE yr IN ('2024x','2030-01-01')",
        &["2"],
    );
    for sub in [
        "SELECT yr FROM t WHERE id>0",
        "SELECT yr FROM u",
        "SELECT DISTINCT yr FROM u",
    ] {
        db.check(
            &format!("SELECT id FROM t WHERE vc IN ({sub}) ORDER BY id"),
            &["1", "2", "3", "10"],
        );
        db.check(
            &format!("SELECT vc IN ({sub}) FROM t ORDER BY id"),
            &[
                "1", "1", "1", "NULL", "NULL", "NULL", "NULL", "NULL", "NULL", "1",
            ],
        );
    }
}

#[test]
fn if_static_string() {
    Db::new(&[]).check("SELECT 'zz'<IF(0,'abc',1),'zz'<IF(1,'1',1)", &["0|0"]);
}

#[test]
fn session_strcmp() {
    Db::new(&["SET NAMES utf8mb4 COLLATE utf8mb4_bin"])
        .check("SELECT STRCMP('a,b','AbC'),'a,b'>'AbC'", &["1|1"]);
}

#[test]
fn variable_collation() {
    let mut db = Db::new(&[]);
    for (source, dest, expected) in [
        ("utf8mb4_0900_ai_ci", "utf8mb4_bin", "1|1|1"),
        ("utf8mb4_bin", "utf8mb4_0900_ai_ci", "0|0|0"),
    ] {
        db.run(&format!("SET NAMES utf8mb4 COLLATE {source}"));
        db.run("SET @v='a'");
        db.run(&format!("SET NAMES utf8mb4 COLLATE {dest}"));
        db.check("SELECT @v='A',@v LIKE 'A',@v IN ('A','B')", &[expected]);
    }
}

#[test]
fn variable_assignment_retains_source_collation() {
    let mut db = Db::new(&[
        "SET NAMES utf8mb4 COLLATE utf8mb4_0900_ai_ci",
        "CREATE TABLE t(v VARCHAR(10) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin)",
        "INSERT INTO t VALUES ('a')",
        "SELECT v INTO @v FROM t",
        "SET @w=@v",
    ]);
    db.check("SELECT @v='A',@w='A',COLLATION(@v)", &["0|0|utf8mb4_bin"]);
    db.run("SET @v='a'");
    db.check("SELECT @v='A',@w='A'", &["1|0"]);
}

#[test]
fn json_type_collation() {
    Db::new(&[]).check(
        "SELECT COLLATION(JSON_TYPE('{}')),JSON_TYPE('{}') < 'a'",
        &["utf8mb4_bin|1"],
    );
}

#[test]
fn join_collation() {
    let mut db = Db::new(&[
        "CREATE TABLE t(v VARCHAR(10) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin)",
        "CREATE TABLE u(v VARCHAR(10) CHARACTER SET latin1 COLLATE latin1_bin)",
        "INSERT INTO t VALUES('a')",
        "INSERT INTO u VALUES('A')",
    ]);
    for from in ["t JOIN u ON", "t,u WHERE"] {
        db.error(
            &format!("SELECT t.v FROM {from} t.v=u.v COLLATE utf8mb4_0900_ai_ci"),
            1253,
        );
    }
}

#[test]
fn grouped_window() {
    let mut db = Db::new(&[
        "SET sql_mode='ONLY_FULL_GROUP_BY'",
        "CREATE TABLE t(a INT)",
        "INSERT INTO t VALUES(1),(1),(2)",
    ]);
    db.check(
        "SELECT a+1, COUNT(*) OVER (ORDER BY a+1) FROM t GROUP BY a+1",
        &["2|1", "3|2"],
    );
    db.check(
        "SELECT a+1 AS b, COUNT(*) OVER (ORDER BY t.a+1) FROM t GROUP BY b",
        &["2|1", "3|2"],
    );
    db.check(
        "SELECT a+1, COUNT(*) OVER (ORDER BY A+1) FROM t GROUP BY a+1",
        &["2|1", "3|2"],
    );
    db.check(
        "SELECT a AS x, COUNT(*) OVER (ORDER BY a) FROM t GROUP BY x",
        &["1|1", "2|2"],
    );
    db.check(
        "SELECT a+1,COUNT(*) OVER (PARTITION BY a+1) FROM t GROUP BY a+1 ORDER BY a+1",
        &["2|1", "3|1"],
    );
    db.error(
        "SELECT a AS x, COUNT(*) OVER (ORDER BY x) FROM t GROUP BY a",
        1054,
    );
}
