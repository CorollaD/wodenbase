"""Repeat the unchanged mysql-compatible cases and supplemental driver checks."""
import json
import sys
import tomllib
from pathlib import Path

from mysql_compat.report import write_reports
from mysql_compat.runner import discover, run
from verify import check

FIXES = set("PRT_03 PRT_19 SES_36 SQL_106 SQL_109 SEC_17 OPS_08 OPS_37 OPS_41".split())
PREVIOUS_PASS = {"TX_04", "ADV_25"}
REVIEW = FIXES | PREVIOUS_PASS | set("""
PRT_45 TX_14 TX_33 BIN_03 BIN_04 BIN_15 BIN_16 BIN_23 BIN_44 BIN_45 BIN_46 BIN_47
OPS_12 OPS_16 OPS_25 OPS_32 OPS_43 META_15 META_22 META_42
""".split())
ADJACENT = (
    {f"PRT_{n:02}" for n in range(1, 51) if n != 20}
    | {f"SES_{n:02}" for n in range(1, 51)}
    | set("""
SQL_18 SQL_51 SQL_53 SQL_54 SQL_67 SQL_103 SQL_110 SQL_112 SQL_178 SQL_179
SQL_244 SQL_247 SQL_253 SQL_341 SQL_367 BIN_02 BIN_08 BIN_17 BIN_27 BIN_29
OPS_03 OPS_07 OPS_09 OPS_11 OPS_14 OPS_19 OPS_21 OPS_23 OPS_28 OPS_29 OPS_31
OPS_34 OPS_35 OPS_36 OPS_42
""".split())
) - REVIEW


def main(config, directory):
    if not __debug__:
        raise RuntimeError("Run with assertions enabled")
    cfg = tomllib.loads(config.read_text())
    sides = ("reference", "target")
    if any(cfg[k]["host"] != "127.0.0.1" for k in sides) or cfg["reference"]["port"] == cfg["target"]["port"]:
        raise ValueError("Use two distinct disposable localhost instances")
    directory.mkdir(parents=True, exist_ok=False)
    cases = discover()
    errors = []
    for label, ids in [("nine", FIXES), ("review", REVIEW), ("adjacent", ADJACENT)]:
        selected = [case for case in cases if case.id in ids]
        assert len(selected) == len(ids)
        report = run(cfg, selected, ["admin", "maintenance", "binlog", "external"])
        write_reports(report, directory / label)
        for row in report["results"]:
            if row["status"] == "FAIL" and row["id"] in REVIEW - FIXES - PREVIOUS_PASS:
                # Preserve the strict FAIL in the report. Only a clean oracle
                # and a completed target run count as a known difference.
                if row["target"] and not row["target"]["cleanup_errors"]:
                    continue
            if row["status"] != "PASS":
                errors.append((row["id"], row["status"]))
    probes = {k: check(cfg, k) for k in sides}
    (directory / "probes.json").write_text(json.dumps(probes, indent=2, ensure_ascii=False) + "\n")
    for field in ["strings", "compression", "prepared", "integer_division"]:
        assert probes["reference"][field] == probes["target"][field], field
    if errors:
        raise SystemExit(f"Unexpected results: {errors}")


if __name__ == "__main__":
    main(Path(sys.argv[1]), Path(sys.argv[2]))
