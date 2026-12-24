#!/usr/bin/env python3
"""Check that transactional reads never miss rows or return stale versions.

Every row exists for the whole run and carries a version that only grows, so
no reference server is needed. A committed version is recorded after COMMIT
returns. Any READ COMMITTED statement started later must return exactly one
row with at least that version, whatever its access path. REPEATABLE READ
transactions must keep returning the version of their first read.
"""
import argparse
import collections
import json
import os
from pathlib import Path
import random
import socket
import subprocess
import threading
import time

import pymysql

MODE = os.environ.get('DIAG_MODE', 'all')

PASSWORD = "freshness-only"
COLUMNS = "id, serial_number, testing_times, version, state, note"


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def connect(port, autocommit=False):
    return pymysql.connect(host="127.0.0.1", port=port, user="root", password=PASSWORD,
                           database="test", autocommit=autocommit, ssl_disabled=True,
                           connect_timeout=10, read_timeout=60)


def start(binary, output, port):
    env = {key: value for key, value in os.environ.items() if not key.startswith("WB_")}
    env.update({k[5:]: v for k, v in os.environ.items() if k.startswith('DIAG_WB_')}); env.update(WB_ROOT_PASSWORD=PASSWORD, WB_MEMORY_TARGET="512M")
    log = (output / "server.log").open("w")
    server = subprocess.Popen([str(binary), "--host", "127.0.0.1", "--port", str(port),
                               "--data-dir", str(output / "data")],
                              env=env, stdout=log, stderr=subprocess.STDOUT)
    deadline = time.monotonic() + 90
    while time.monotonic() < deadline:
        if server.poll() is not None:
            break
        try:
            connect(port).close()
            return server
        except (pymysql.Error, OSError):
            time.sleep(0.2)
    server.kill()
    raise RuntimeError(f"server did not start; see {output / 'server.log'}")


def serial(row):
    return f"SN{row:06d}"


# Each path returns (id, version) for one row through a different plan.
READS = {
    "primary": ("SELECT id, version FROM c_model WHERE id = %s", lambda row: (row,)),
    "secondary": ("SELECT id, version FROM c_model WHERE serial_number = %s AND testing_times = %s",
                  lambda row: (serial(row), 1)),
    "covering": ("SELECT id, version FROM c_model FORCE INDEX (k_state) WHERE state IN (0, 1, 2) AND id = %s",
                 lambda row: (row,)),
    "join": ("SELECT m.id, m.version FROM c_model m JOIN c_login l ON m.serial_number = l.serial_number"
             " WHERE l.id = %s", lambda row: (row,)),
    "derived": ("SELECT d.id, d.version FROM (SELECT id, serial_number, MAX(version) AS version"
                " FROM c_model GROUP BY id, serial_number) d WHERE d.serial_number = %s",
                lambda row: (serial(row),)),
}


class Checker:
    def __init__(self, port, rows, seed):
        self.port, self.rows, self.seed = port, rows, seed
        self.committed = [0] * (rows + 1)
        self.stop = threading.Event()
        self.lock = threading.Lock()
        self.counts = collections.Counter()
        self.failures = []
        self.errors = []

    def fail(self, **detail):
        with self.lock:
            self.failures.append(detail)
            if len(self.failures) >= 50:
                self.stop.set()

    def guarded(self, target, number):
        try:
            target(number)
        except Exception as error:  # A dead worker would hide missing coverage.
            with self.lock:
                self.errors.append(f"{target.__name__}-{number}: {error!r}")
            self.stop.set()

    def writer(self, number, writers):
        # Writers own disjoint rows, so each version sequence has one author.
        rng = random.Random(self.seed * 1000 + number)
        owned = [row for row in range(1, self.rows + 1) if row % writers == number]
        conn = connect(self.port)
        with conn, conn.cursor() as cur:
            while not self.stop.is_set():
                batch = rng.sample(owned, min(len(owned), rng.choice((1, 1, 2, 5))))
                rollback = MODE != 'norollback' and rng.random() < 0.15
                for row in batch:
                    version = self.committed[row] + 1
                    note = 'x' * (10 if MODE == 'smallnote' else rng.choice((0, 10, 400, 3000)))
                    if MODE == 'deletes' or (MODE != 'updates' and rng.random() < 0.2):
                        cur.execute("DELETE FROM c_model WHERE id = %s", (row,))
                        cur.execute(f"INSERT INTO c_model ({COLUMNS}) VALUES (%s, %s, 1, %s, %s, %s)",
                                    (row, serial(row), version, version % 3, note))
                    else:
                        matched = cur.execute(
                            "UPDATE c_model SET version = %s, state = %s, note = %s"
                            " WHERE serial_number = %s AND testing_times = 1",
                            (version, version % 3, note, serial(row)))
                        if matched != 1:
                            self.fail(kind="update_count", row=row, matched=matched, version=version)
                if rollback:
                    conn.rollback()
                    self.counts["rollbacks"] += 1
                    continue
                conn.commit()
                for row in batch:
                    self.committed[row] += 1
                self.counts["commits"] += 1

    def read(self, cur, path, row):
        sql, arguments = READS[path]
        floor = self.committed[row]
        cur.execute(sql, arguments(row))
        result = cur.fetchall()
        self.counts["reads_" + path] += 1
        if len(result) != 1 or result[0][0] != row:
            again = []
            for _ in range(3):
                cur.execute(sql, arguments(row)); again.append(len(cur.fetchall()))
            cur.execute("SELECT @@transaction_isolation"); iso = cur.fetchone()[0]
            cur.execute("SELECT id,version FROM c_model WHERE id=%s", (row,)); pk = cur.fetchall()
            self.fail(kind="row_count", path=path, row=row, floor=floor, result=result, again=again, iso=iso, pk=pk)
            return None, floor
        return result[0][1], floor

    def committed_reader(self, number):
        rng = random.Random(self.seed * 2000 + number)
        conn = connect(self.port)
        with conn, conn.cursor() as cur:
            cur.execute("SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
            conn.commit()
            while not self.stop.is_set():
                seen = {}
                for _ in range(rng.randint(1, 12)):
                    row = rng.randint(1, min(self.rows, 40))
                    path = rng.choice(list(READS))
                    version, floor = self.read(cur, path, row)
                    if version is not None:
                        floor = max(floor, seen.get(row, 0))
                        if version < floor:
                            self.fail(kind="stale", path=path, row=row, floor=floor, version=version)
                        seen[row] = version
                conn.commit()

    def repeatable_reader(self, number):
        rng = random.Random(self.seed * 3000 + number)
        conn = connect(self.port)
        with conn, conn.cursor() as cur:
            cur.execute("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")
            conn.commit()
            while not self.stop.is_set():
                row = rng.randint(1, min(self.rows, 40))
                first, floor = self.read(cur, "primary", row)
                if first is not None and first < floor:
                    self.fail(kind="stale_snapshot", row=row, floor=floor, version=first)
                for _ in range(rng.randint(1, 6)):
                    path = rng.choice(list(READS))
                    version, _ = self.read(cur, path, row)
                    if version is not None and version != first:
                        self.fail(kind="unstable_snapshot", path=path, row=row, first=first, version=version)
                conn.commit()


def prepare(port, rows):
    conn = connect(port, autocommit=True)
    with conn, conn.cursor() as cur:
        cur.execute("CREATE TABLE c_model (id INT PRIMARY KEY, serial_number VARCHAR(32) NOT NULL,"
                    " testing_times INT NOT NULL, version INT NOT NULL, state INT NOT NULL, note TEXT,"
                    " UNIQUE KEY k_serial (serial_number, testing_times), KEY k_state (state, id, version))")
        cur.execute("CREATE TABLE c_login (id INT PRIMARY KEY, serial_number VARCHAR(32) NOT NULL)")
        cur.executemany(f"INSERT INTO c_model ({COLUMNS}) VALUES (%s, %s, 1, 0, 0, '')",
                        [(row, serial(row)) for row in range(1, rows + 1)])
        cur.executemany("INSERT INTO c_login VALUES (%s, %s)",
                        [(row, serial(row)) for row in range(1, rows + 1)])


def plans(port):
    conn = connect(port)
    with conn, conn.cursor() as cur:
        for name, (sql, arguments) in READS.items():
            cur.execute("EXPLAIN FORMAT=TREE " + sql, arguments(7))
            print(name, cur.fetchall()[0][0], flush=True)


def run(port, rows, seconds, writers, readers, seed):
    checker = Checker(port, rows, seed)
    # Every writer needs rows, and the readers' hot set covers all of them.
    def writer(number):
        checker.writer(number, writers)
    threads = [threading.Thread(target=checker.guarded, args=(target, number))
               for target, count in ((writer, writers), (checker.committed_reader, readers),
                                     (checker.repeatable_reader, max(1, readers // 2)))
               for number in range(count)]
    for thread in threads:
        thread.start()
    checker.stop.wait(seconds)
    checker.stop.set()
    for thread in threads:
        thread.join()
    required = ["commits", "rollbacks", *("reads_" + path for path in READS)]
    missing = [name for name in required if not checker.counts[name]]
    return {"seed": seed, "counts": dict(checker.counts), "failures": checker.failures,
            "errors": checker.errors, "uncovered": missing,
            "passed": not (checker.failures or checker.errors or missing)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path, help="new directory for data and results")
    parser.add_argument("--seconds", type=float, default=30)
    parser.add_argument("--rows", type=int, default=200)
    parser.add_argument("--writers", type=int, default=4)
    parser.add_argument("--readers", type=int, default=6)
    parser.add_argument("--seed", type=int, default=431)
    args = parser.parse_args()
    args.output.mkdir(parents=True)
    port = free_port()
    server = start(args.binary.resolve(), args.output.resolve(), port)
    try:
        prepare(port, args.rows)
        plans(args_port := port)
        result = run(port, args.rows, args.seconds, args.writers, args.readers, args.seed)
    finally:
        server.terminate()
        try:
            server.wait(timeout=60)
        except subprocess.TimeoutExpired:
            server.kill()
            server.wait()
    (args.output / "result.json").write_text(json.dumps(result, indent=2) + "\n")
    print(MODE, result['counts'], result['errors'])
    print('SUMMARY', MODE, dict(collections.Counter((f['kind'], f.get('path'), f.get('iso'), tuple(f.get('again', ()))) for f in result['failures'])))
    for f in result['failures'][:12]: print(f)
    raise SystemExit(0 if result["passed"] else 1)


if __name__ == "__main__":
    main()
