#!/usr/bin/env python3
"""Build public Wolf programs twice in release mode and compare: once as users
do, and once with the compiler's own checks after every optimiser pass.

    python3 -I ci/verify-each.py --wolf target/release/wolf --work DIR [NAME...]
    python3 -I ci/verify-each.py --list

`WOLF_VERIFY_EACH_PASS=1` makes the mid-end verify the program after each pass
and compare the answers its passes remember with the slow way of finding them.
The compiler users run checks once, at the end, and a wrong remembered answer
can pass that check. Debug builds have these checks on, so `cargo test` covers
the corpus. This covers programs too large for that.

ci/verify-each.json names each program's repository, commit and entry files,
and the std commit every build uses. For each entry the two builds must agree
on the exit status, on the messages and on every byte of LLVM IR. An entry that
does not build at all is a failure too: a list that builds nothing proves
nothing. Lines about a slow build's progress are left out, because the checked
build is slower.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[1]
LIST = ROOT / "ci/verify-each.json"
PROGRESS = re.compile(rb"^wolf build: (still in .+ of .+ \(\d+ s\)|finished \S+ in [0-9.]+s.*)\n?", re.M)


def messages(raw, out):
    """A build's messages without its own output path and progress lines."""
    return PROGRESS.sub(b"", raw.replace(str(out).encode(), b"OUT"))


def fetch(repository, rev, into):
    """`repository` at exactly `rev`."""
    if not (into / ".git").exists():
        into.mkdir(parents=True, exist_ok=True)
        subprocess.run(["git", "init", "-q", str(into)], check=True)
        for attempt in range(3):
            got = subprocess.run(["git", "-C", str(into), "fetch", "-q", "--depth", "1", repository, rev])
            if got.returncode == 0:
                break
            time.sleep(10 * (attempt + 1))
        else:
            raise SystemExit(f"verify-each: cannot fetch {rev} from {repository}")
        subprocess.run(["git", "-C", str(into), "checkout", "-q", "FETCH_HEAD"], check=True)
    have = subprocess.run(["git", "-C", str(into), "rev-parse", "HEAD"], check=True, capture_output=True, text=True).stdout.strip()
    if have != rev:
        raise SystemExit(f"verify-each: {into} is at {have}, not {rev}")


def build(wolf, tree, entry, std, work, each, limit):
    """One release build: what it answered, and how long it took."""
    out = work / "out.ll"
    out.unlink(missing_ok=True)
    env = dict(os.environ, WOLF_STD=str(std), WOLF_VERIFY_EACH_PASS="1" if each else "0")
    start = time.monotonic()
    try:
        got = subprocess.run([str(wolf), "build", "--release", "--no-cache", "--emit=llvm-ir", entry, "-o", str(out)],
                             cwd=tree, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=limit)
    except subprocess.TimeoutExpired:
        return ("no answer in %d s" % limit, b"", None), limit
    ir = hashlib.sha256(out.read_bytes()).hexdigest() if out.exists() else None
    return (got.returncode, messages(got.stdout + got.stderr, out), ir), time.monotonic() - start


def compare(name, entry, plain, each):
    """The reasons this entry fails; none when the two builds agree."""
    why = []
    if plain[0] != 0 or plain[2] is None:
        why.append(f"the plain build answered {plain[0]}: {plain[1][:400].decode(errors='replace')}")
    if plain[0] != each[0]:
        why.append(f"exit {plain[0]} plain, {each[0]} checked: {each[1][:1500].decode(errors='replace')}")
    elif plain[1] != each[1]:
        why.append(f"the messages differ: {each[1][:1500].decode(errors='replace')}")
    if plain[2] != each[2]:
        why.append(f"the LLVM IR differs: {plain[2]} plain, {each[2]} checked")
    return [f"FAIL {name} {entry}: {w}" for w in why]


def main(argv):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--wolf", type=Path)
    ap.add_argument("--work", type=Path)
    ap.add_argument("--limit", type=int, default=2400, help="seconds one build may take")
    ap.add_argument("--list", action="store_true")
    ap.add_argument("names", nargs="*")
    a = ap.parse_args(argv)
    plan = json.loads(LIST.read_text())
    programs = {p["name"]: p for p in plan["programs"]}
    if a.list:
        print("\n".join(f"{n} {e}" for n, p in programs.items() for e in p["entries"]))
        return 0
    if not a.wolf or not a.work:
        ap.error("--wolf and --work are required")
    unknown = [n for n in a.names if n not in programs]
    if unknown:
        ap.error("unknown program: " + " ".join(unknown))
    wolf, work = a.wolf.resolve(), a.work.resolve()
    std = work / "std"
    fetch(plan["std"]["repository"], plan["std"]["rev"], std)
    failed = ran = 0
    for name in a.names or programs:
        program = programs[name]
        tree = work / name
        fetch(program["repository"], program["rev"], tree)
        for place, other in program.get("beside", {}).items():
            fetch(other["repository"], other["rev"], tree / place)
        for entry in program["entries"]:
            plain, a_s = build(wolf, tree, entry, std / "std", work, False, a.limit)
            each, b_s = build(wolf, tree, entry, std / "std", work, True, a.limit)
            why = compare(name, entry, plain, each)
            ran += 1
            failed += bool(why)
            print("\n".join(why) if why else f"PASS {name} {entry} ({a_s:.0f} s plain, {b_s:.0f} s checked, IR {plain[2][:16]})", flush=True)
    print(f"verify-each: {ran} entries, {failed} failed")
    return failed != 0 or ran == 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
