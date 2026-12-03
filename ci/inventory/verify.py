#!/usr/bin/env python3
"""Recognize exact red-baseline outcomes; never bless a failed prerequisite."""
import re
import sys
from pathlib import Path

OPS = ("cursor_open", "cursor_next", "cursor_close", "lstat_component", "open_component", "read_link_component")
SURFACE = {f"inventory_{op}_{kind}" for op in OPS for kind in ("signature", "capability_comptime")}
CONTROLS = {
    "fs_cursor_from_owned_directory", "fs_cursor_borrowed_record_before_filter",
    "fs_cursor_admission_before_name_copy", "fs_cursor_scan_records_before_filter",
    "fs_cursor_backend_failure_is_sticky_io", "fs_cursor_close_error_is_reported",
}
DRIVER = {
    "fs_directory_entry_and_byte_limit_one_past", "fs_cursor_independent_offsets",
    "fs_cursor_raw_names", "fs_cursor_shape_refusals_and_live_ceiling",
    "fs_descriptor_parent_replacement_metadata_truth", "fs_readlink_max_plus_one",
    "fs_cursor_kinds_are_no_follow", "fs_cursor_registry_churn",
    "fs_cursor_fixture_admission_reporting",
}
BUILTINS = {"fs_dir_cursor_open", "fs_dir_cursor_next", "fs_dir_cursor_close", "fs_lstat_component", "fs_open_component", "fs_read_link_component"}


def check(mode, text, status, tier):
    problems = []
    expected = {"surface": SURFACE, "controls": CONTROLS, "driver": DRIVER,
                "dry": {"fs_directory_entry_and_byte_limit_one_past"},
                "memory": {"fs_directory_admission_before_allocation"}}[mode]
    actual = set(re.findall(r"\bFAIL ((?:fs_|inventory_)\w+)", text))
    if status != 101:
        problems.append(f"expected cargo exit 101, got {status}")
    if actual != expected:
        problems.append(f"failure-set difference {sorted(actual ^ expected)}")
    if re.search(r"\bSKIP(?:\s|:)", text):
        problems.append("a red baseline may not hide a skip")
    if "could not compile" in text:
        problems.append("Rust test executable failed to compile")
    if mode in ("driver", "dry", "memory"):
        codes = set(re.findall(r"error\[(E\d+)\]", text))
        names = set(re.findall(r"nothing named `([^`]+)` is in scope", text))
        if codes != {"E0301"} or not names or not names <= BUILTINS:
            problems.append(f"wrong unresolved-name cause: codes={sorted(codes)} names={sorted(names)}")
    if mode == "driver" and f"PASS fs_existing_info_metadata_truth tiers={tier}" not in text:
        problems.append("existing metadata truth did not execute successfully")
    if mode == "memory":
        for lane in ("native", "release"):
            if not re.search(rf"REPORT fs_directory_admission_before_allocation {lane}: the whole listing grew [0-9]+ KiB", text):
                problems.append(f"missing {lane} whole-list positive control")
            for size in (2000, 40000):
                for program in ("base", "legacy"):
                    if not re.search(rf"REPORT fs_directory_admission_before_allocation {program} {lane} n={size} VmHWM=[0-9]+ KiB", text):
                        problems.append(f"missing {program}/{lane}/{size} peak")
    return problems, expected


def main():
    if len(sys.argv) != 5:
        raise SystemExit("usage: verify.py MODE LOG CARGO_EXIT TIER")
    mode, path, status, tier = sys.argv[1:]
    if mode not in ("surface", "controls", "driver", "dry", "memory"):
        raise SystemExit("unknown verification mode")
    problems, expected = check(mode, Path(path).read_text(errors="replace"), int(status), tier)
    if problems:
        for problem in problems:
            print(f"INVALID-RED {mode} {problem}")
        return 1
    for row in sorted(expected):
        print(f"FAIL {row} expected-baseline tier={tier}")
    print(f"EXPECTED-RED exact mode={mode} tier={tier} rows={len(expected)} cargo_exit={status}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
