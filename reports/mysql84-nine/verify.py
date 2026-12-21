"""Run against idle localhost instances with the mysql-compatible v0.2.0 venv."""
import json
import sys
import tomllib
import uuid
from pathlib import Path

from mysql_compat.context import Context
from mysql_compat.db import Endpoint, error_info
from mysql_compat.hooks_security import _account, _conn, _grant
from mysql_compat.hooks_replication import _position


def check(cfg, name):
    endpoint = Endpoint(name, cfg[name], cfg["run"])
    if endpoint.settings["host"] != "127.0.0.1":
        raise ValueError("Isolated localhost instances only")
    ctx = Context(endpoint, "mc_nine_" + uuid.uuid4().hex[:10], cfg["run"])
    q = ctx.query
    result = {}
    try:
        ctx.start()
        result["version"] = q("SELECT VERSION(),@@log_bin")[0]
        assert result["version"][1] == 1
        q("CREATE TABLE t(id INT PRIMARY KEY, n INT, INDEX ix(n))")
        q("INSERT INTO t VALUES (1,10),(2,20),(3,30)")
        q("CREATE TABLE u(id INT PRIMARY KEY)")
        q("FLUSH TABLE t,u")
        q(f"FLUSH LOCAL TABLE `{ctx.schema}`.`t`")
        assert q("SELECT COUNT(*) FROM t") == [(3,)]

        actor, password = _account(ctx)
        receiver, _ = _account(ctx, suffix="v")
        table = f"`{ctx.schema}`.t"
        _grant(ctx, "SELECT", table, actor)
        _conn(ctx, actor, password)
        before = q("SHOW GRANTS FOR %s@%s", (receiver, "%"))
        result["denied"] = {}
        grant = f"GRANT SELECT ON {table} TO %s@%s"
        for sql, params, expected in [
            (grant, (receiver, "%"), 1142),
            (f"REVOKE SELECT ON {table} FROM %s@%s", (receiver, "%"), 1142),
            (f"GRANT SELECT ON `{ctx.schema}`.* TO %s@%s", (receiver, "%"), 1044),
            (f"FLUSH TABLE {table}", None, 1227),
            (f"FLUSH TABLES {table}", None, 1227),
            (f"ANALYZE LOCAL TABLE {table}", None, 1142),
        ]:
            try:
                q(sql, params, session="restricted")
            except Exception as exc:
                code, _ = error_info(exc)
                assert code == expected, (name, sql, code)
                result["denied"][ctx.redact(sql)] = code
            else:
                raise AssertionError(f"Unexpected success: {sql}")
        assert before == q("SHOW GRANTS FOR %s@%s", (receiver, "%"))
        q(grant + " WITH GRANT OPTION", (actor, "%"))
        q(grant, (receiver, "%"), session="restricted")
        assert before != q("SHOW GRANTS FOR %s@%s", (receiver, "%"))
        result["diagnostics"] = []
        for flag in (0, 1, 0):
            q(f"SET sql_notes={flag}")
            with ctx.connection().cursor() as cur:
                cur.execute("CREATE TABLE IF NOT EXISTS t(id INT)")
                assert cur.warning_count == flag, cur.warning_count
            warnings = q("SHOW WARNINGS")
            assert len(warnings) == flag
            result["diagnostics"].append([flag, warnings])
        q("SELECT CAST('abc' AS SIGNED)")
        assert q("SHOW WARNINGS")[0][0] == "Warning"
        q("SET sql_notes=1")

        result["compression"] = []
        for enabled in (True, False):
            conn = ctx.connection(str(enabled), driver="mysql.connector", compress=enabled)
            expected = "ON" if enabled else "OFF"
            for reset in (False, True):
                if reset:
                    conn.cmd_reset_connection()
                with conn.cursor() as cur:
                    cur.execute("SELECT REPEAT('x',65536)")
                    assert cur.fetchone() == ("x" * 65536,)
                    for sql in ("SHOW SESSION STATUS LIKE 'Compression'", "SHOW STATUS",
                                "SELECT VARIABLE_NAME,VARIABLE_VALUE FROM performance_schema.session_status WHERE VARIABLE_NAME='Compression'"):
                        cur.execute(sql)
                        status = dict(cur.fetchall()).get("Compression")
                        assert status == expected, (name, sql, status, expected)
                    cur.execute("SHOW GLOBAL STATUS LIKE 'Compression'")
                    assert cur.fetchall() == []
                    result["compression"].append([enabled, reset, status])

        result["prepared"] = []
        con = ctx.connection("ps", driver="mysql.connector")
        with con.cursor(prepared=True) as ps:
            for a, b, total in [(20, 22, 42.0), (1.25, .75, 2.0), (None, 5, None), (42, 0, 42.0)]:
                ps.execute("SELECT %s + %s, %s", (a, b, "中文😀"))
                row = ps.fetchone()
                code = ps.description[0][1]
                assert row == (total, "中文😀") and code == 5, (name, row, code)
                result["prepared"].append([row, code])
            ps.execute("SELECT %s DIV %s", (9007199254740993, 1))
            result["integer_division"] = ps.fetchone()[0]
            assert result["integer_division"] == 9007199254740993
        assert q("SELECT 9007199254740992 + 1") == [(9007199254740993,)]
        with ctx.connection().cursor() as cur:
            cur.execute("SELECT QUOTE(CHAR(0)),QUOTE(NULL),CHARSET(_binary'a'),COLLATION(_binary'a'),_binary'a'")
            result["strings"] = [f.charsetnr for f in cur._result.fields]
            row = cur.fetchone()
            assert row == ("'\\0'", "NULL", "binary", "binary", b"a"), row
        assert q("SELECT CHARSET(QUOTE(_latin1'a')),CHARSET(QUOTE(_binary'a')),CHARSET(CHARSET(_binary'a'))") == [("latin1", "utf8mb4", "utf8mb3")]

        result["maintenance"] = []
        def maintenance(sql, logged):
            before = _position(ctx)
            rows = q(sql)
            after = _position(ctx)
            assert (before != after) == logged, (sql, before, after)
            assert rows and all(r[2].lower() == "status" and (r[3] == "OK" or "HISTOGRAM" in sql) for r in rows), rows
            result["maintenance"].append([sql, before, after])

        maintenance("ANALYZE LOCAL TABLE t,u", False)
        maintenance("ANALYZE NO_WRITE_TO_BINLOG TABLE t UPDATE HISTOGRAM ON n WITH 4 BUCKETS", False)
        assert q("SELECT COUNT(*) FROM information_schema.column_statistics WHERE schema_name=database() AND table_name='t' AND column_name='n'") == [(1,)]
        maintenance("ANALYZE LOCAL TABLE t DROP HISTOGRAM ON n", False)
        q("PREPARE a FROM 'ANALYZE NO_WRITE_TO_BINLOG TABLE t'")
        maintenance("EXECUTE a", False)
        q("DEALLOCATE PREPARE a")
        before = _position(ctx)
        rows = q("ANALYZE LOCAL TABLE absent")
        assert any(r[2].lower() == "error" for r in rows) and _position(ctx) == before
        maintenance("ANALYZE TABLE t", True)
        q("SET sql_log_bin=0")
        maintenance("ANALYZE TABLE t", False)
        q("SET sql_log_bin=1")
        q("START TRANSACTION")
        q("INSERT INTO u VALUES (1)")
        q("ANALYZE LOCAL TABLE t")
        q("ROLLBACK")
        assert q("SELECT * FROM u") == [(1,)]
        result["plans"] = {}
        for cond, n in [("id=1", 1), ("id=9", 0), ("id>=1", 3)]:
            sql = "SELECT * FROM t WHERE " + cond
            tree = q("EXPLAIN ANALYZE " + sql)[0][0]
            result["plans"][cond] = tree
            if name == "target":
                block = json.loads(q("EXPLAIN ANALYZE FORMAT=JSON " + sql)[0][0])["query_block"]
                assert block["execution"]["rows_total"] == n, block
                assert f"rows={n} loops=1" in tree and "actual time=" in tree, tree
        return result
    finally:
        ctx.close()
        assert not ctx.cleanup_errors, ctx.cleanup_errors


if __name__ == "__main__":
    config = tomllib.loads(Path(sys.argv[1]).read_text())
    for side in ("reference", "target"):
        print(json.dumps({side: check(config, side)}, ensure_ascii=False), flush=True)
