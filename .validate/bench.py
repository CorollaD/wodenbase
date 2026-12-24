"""Interleaved A/B of server binaries: identical client, data and queries."""
import json, os, pathlib, socket, statistics, subprocess, sys, time
import pymysql
out = pathlib.Path(sys.argv[1]); out.mkdir(parents=True)
bins = {n: pathlib.Path(p) for n, p in (a.split('=') for a in sys.argv[2:])}
client = bins['base'] / 'sql_bench'
Q = {'point': ('SELECT v,pad FROM b WHERE id=777', 4, 15000),
     'agg': ('SELECT g,COUNT(*),SUM(v),AVG(d) FROM b GROUP BY g', 1, 25),
     'expr': ("SELECT SUM(CASE WHEN pad LIKE '%7a%' THEN LENGTH(CONCAT(pad,g)) ELSE v%7 END) FROM b", 1, 12),
     'join': ('SELECT COUNT(*),SUM(x.v) FROM b x JOIN b y ON x.id=y.v WHERE y.g<20', 1, 12),
     'sort': ('SELECT id FROM b ORDER BY pad,d LIMIT 50', 1, 12)}
res = {n: {q: [] for q in Q} for n in bins}
def serve(name, n):
    with socket.socket() as s: s.bind(('127.0.0.1', 0)); port = s.getsockname()[1]
    env = dict(os.environ, WB_ROOT_PASSWORD='root', WB_MEMORY_TARGET='2G')
    p = subprocess.Popen([bins[name] / 'wodenbase', '--host', '127.0.0.1', '--port', str(port), '--data-dir', out / f'd{n}', '--ssl-mode', 'disabled'], env=env, stdout=open(out / f'{n}.log', 'w'), stderr=subprocess.STDOUT)
    for _ in range(300):
        try: return p, port, pymysql.connect(host='127.0.0.1', port=port, user='root', password='root', database='test', autocommit=True)
        except Exception: time.sleep(.2)
    raise SystemExit('no start')
rounds = [list(bins), list(bins)[::-1]] * 3
n = 0
for order in rounds:
    for name in order:
        n += 1; p, port, c = serve(name, n); cur = c.cursor()
        cur.execute('CREATE TABLE b(id INT PRIMARY KEY,v INT,g INT,d DECIMAL(10,2),pad VARCHAR(64))')
        cur.execute("INSERT INTO b SELECT n,(n*7919)%200000,n%100,(n%9973)/7,MD5(n) FROM generate_series(1,200000) s(n)")
        for q, (sql, threads, it) in Q.items():
            cur.execute(sql); cur.fetchall()
            t = time.perf_counter()
            subprocess.run([client, '--host', '127.0.0.1', '--port', str(port), '--user', 'root', '--password', 'root', '--database', 'test', '--sql', sql, '--threads', str(threads), '--iterations', str(it), '--warmup', '0'], check=True, capture_output=True)
            res[name][q].append(time.perf_counter() - t)
        c.close(); p.terminate(); p.wait(60)
lines = ['| query | ' + ' | '.join(f'{n} median s (min-max)' for n in bins) + ' |', '|' + '---|' * (len(bins) + 1)]
for q in Q:
    lines.append(f'| {q} | ' + ' | '.join(f"{statistics.median(res[n][q]):.3f} ({min(res[n][q]):.3f}-{max(res[n][q]):.3f})" for n in bins) + ' |')
print('\n'.join(lines)); print(json.dumps(res))
open(os.environ.get('GITHUB_STEP_SUMMARY', os.devnull), 'a').write('\n'.join(lines) + '\n')
