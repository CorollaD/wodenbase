#!/usr/bin/env python3
"""Reject ambiguous zero-filled WAL damage without modifying acknowledged history.

Uses the existing WAL layout without changing its version. Tests incomplete new
frames and post-ACK zeroing of a final XA PREPARE. Rejection must preserve the
damaged file byte-for-byte. Only the private test fixture is then restored.
Requires PyMySQL and an explicitly supplied local server binary.
"""

import argparse
import json
import os
from pathlib import Path
import struct
import time
import zlib

from test_crash_recovery import Server, seed, sql, verify, write_after_recovery


def inject_frontier(root, written, pending, prepared):
    directory = root / "data" / "system" / "wal"
    segments = sorted(p for p in directory.glob("wal-*.log*")
                      if p.name.endswith((".log", ".log.pending")))
    path = segments[-1]
    data = path.read_bytes()
    offset, last_lsn = 64, 0
    magic = None
    last_offset = None
    while offset + 48 <= len(data) and any(data[offset:offset + 48]):
        header = data[offset:offset + 48]
        length = struct.unpack_from("<I", header, 4)[0]
        payload = data[offset + 48:offset + 48 + length]
        assert len(payload) == length
        assert zlib.crc32(header[:44] + payload) == struct.unpack_from("<I", header, 44)[0]
        magic = header[:4]
        last_offset = offset
        last_lsn = struct.unpack_from("<Q", header, 8)[0]
        offset += 48 + length
    assert magic and last_lsn, path
    if prepared:
        # This is a real fsynced XA PREPARE that the client acknowledged.
        # Post-ACK damage has exactly the same zero-tail shape as an append
        # interrupted before acknowledgement. A tail-only repair loses the XA.
        assert struct.unpack_from("<H", data, last_offset + 32)[0] == 19
        end = offset
        start = last_offset + 48 + 512
        assert end > start + 512
        with path.open("r+b") as wal:
            wal.seek(start)
            wal.write(bytes(end - start))
            wal.truncate(end + 8192)
            wal.flush()
            os.fsync(wal.fileno())
        return {"segment": str(path), "offset": last_offset, "written": 512,
                "lsn": last_lsn, "acknowledged_prepare": True}, data
    # Supported FullPageImage payload: path string, page ID, after-image bytes.
    name = b"objects/tables/999/999.heap"
    after = b"\xa5" * 16384
    payload = struct.pack("<I", len(name)) + name + struct.pack("<QI", 1, len(after)) + after
    header = bytearray(48)
    header[:4] = magic
    struct.pack_into("<IQQQHHQ", header, 4, len(payload), last_lsn + 1, 0, 0, 22, 0,
                     int(time.time() * 1_000_000))
    struct.pack_into("<I", header, 44, zlib.crc32(header[:44] + payload))
    frame = bytes(header) + payload
    assert written < len(frame) - 512
    with path.open("r+b") as wal:
        wal.truncate(offset)
        wal.seek(offset)
        wal.write(frame[:written])
        wal.truncate(offset + len(frame) + 8192)
        wal.flush()
        os.fsync(wal.fileno())
    if pending and not path.name.endswith(".pending"):
        target = path.with_name(path.name + ".pending")
        path.rename(target)
        path = target
    return {"segment": str(path), "offset": offset, "written": written,
            "lsn": last_lsn + 1, "acknowledged_prepare": False}, None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--buffering", type=int, choices=(0, 1), default=1)
    args = parser.parse_args()
    root = args.output.resolve()
    if not root.is_relative_to(Path("/tmp/mydb").resolve()):
        parser.error("output must be below /tmp/mydb")
    root.mkdir(parents=True, exist_ok=False)
    results = []
    for written, pending, prepared in [(48, False, False), (512, False, False),
                                       (4096, True, False), (512, False, True)]:
        artifact = root / ("acknowledged-prepare" if prepared else f"written-{written}")
        artifact.mkdir()
        server = Server(args.binary.resolve(), artifact, args.buffering)
        connection = None
        try:
            connection = server.start()
            expected = seed(connection, 120)
            before = verify(connection, expected)
            if prepared:
                sql(connection, "XA START 'ack_frontier'")
                sql(connection, "UPDATE t SET k=k+10000")
                sql(connection, "XA END 'ack_frontier'")
                sql(connection, "XA PREPARE 'ack_frontier'")
            server.kill()
            connection.close()
            connection = None
            result, original_prepare = inject_frontier(artifact, written, pending, prepared)
            damaged = Path(result["segment"])
            original_damage = damaged.read_bytes()
            for _ in range(2):
                try:
                    connection = server.start()
                except RuntimeError as error:
                    assert "frame checksum mismatch" in str(error), error
                else:
                    raise AssertionError("ambiguous WAL corruption was silently accepted")
                assert damaged.read_bytes() == original_damage, "rejection modified the source"
            # Restore only this test's known injected fault, including the
            # saved acknowledged frame. This is not a production salvage recipe.
            with damaged.open("r+b") as wal:
                if original_prepare is None:
                    wal.truncate(result["offset"])
                else:
                    wal.seek(0)
                    wal.write(original_prepare)
                    wal.truncate(len(original_prepare))
                wal.flush()
                os.fsync(wal.fileno())
            connection = server.start()
            if prepared:
                recovered = sql(connection, "XA RECOVER")
                assert any("ack_frontier" in str(row[-1]) for row in recovered), recovered
                sql(connection, "XA ROLLBACK 'ack_frontier'")
            assert verify(connection, expected) == before
            write_after_recovery(connection, expected)
            server.kill()
            connection.close()
            connection = None
            connection = server.start()
            result.update(status="passed", rejections=2, second_recovery_digest=verify(connection, expected))
            results.append(result)
            (root / "results.json").write_text(json.dumps(results, indent=2) + "\n")
            print(json.dumps(result), flush=True)
        finally:
            try:
                if connection:
                    connection.close()
            finally:
                server.close(abort=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
