#!/usr/bin/env python3
"""ci/notices.py: the third-party notices the release archives ship, and the checks that keep them true.

    ci/notices.py [--root DIR] check              the committed notices against Cargo.lock and rust-toolchain.toml; offline
    ci/notices.py [--root DIR] links              the crates cargo links into what is shipped, on every released host, are the
                                                  listed ones, both ways; needs cargo, which may fetch crates; builds nothing
    ci/notices.py [--root DIR] members LIB --target TRIPLE
                                                  the crates inside a built runtime archive against the listed ones; offline
    ci/notices.py [--root DIR] archive FILE... [--partial]
                                                  release archives carry the notices, and a runtime they describe; offline.
                                                  --partial: a local archive may lack start-file notices or the
                                                  freestanding runtime, and warns if built with different Rust libraries.
                                                  WOLF_NOTICES_REQUIRE=1 always checks strictly.
    ci/notices.py start-files --out FILE          the notices of the C start files this Linux machine's `cc` links in
    ci/notices.py [--root DIR] write              regenerate (needs the network, cargo and the pinned Rust toolchain)

WHAT THE FILES COVER. A wolf program links libwolf_rt.a, which holds wolf's runtime, the crates it depends on, and Rust's
prebuilt standard library with the crates inside that. RUNTIME-NOTICES lists those parts with every licence file each one
ships; THIRD-PARTY-NOTICES adds the crates linked into `wolf` and its C importer. parts.json is the same list for machines.

THE HOLE THIS CLOSES. Rust ships COPYRIGHT-library.html for its standard library. In 1.97.1 that file never names addr2line,
object, memchr, miniz_oxide, adler2 or compiler_builtins, nor LLVM's compiler-rt, whose objects are all members of the
library. So the parts are taken from the archive's members, never from that file alone: RUNTIME_CRATES names every crate a
runtime may hold, and `members` refuses a library that holds anything else, lacks one, or was built from other versions.

THE PIN is the Rust version, wolf_rt's own dependencies in Cargo.lock and, inside parts.json, the part of Rust's library
lockfile the runtime uses. A version bump of the workspace, or of a crate no shipped program can reach, moves nothing. The
lockfile does not say which crates are for tests alone, so `check` cannot see one become a shipped one: `links` asks cargo.

The crate reading, the closure and the rendering began as notices.py of paxage's package build scripts (paxage commit
dd5f26665e44b5f53ccc79482de0da64f4bc1d28).

Prints one PASS line, or a REFUSED line for each problem and exits 1; 2 is a usage error."""
import argparse
import hashlib
import io
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tarfile
import urllib.request

try:
    import tomllib
except ModuleNotFoundError as error:
    if error.name != "tomllib":
        raise
    print("notices: REFUSED Python 3.11 or newer with tomllib is required", file=sys.stderr)
    raise SystemExit(2) from None

ROOT = Path(__file__).resolve().parents[1]
NOTICES = "crates/wolf_rt/notices"
RUNTIME_FILE, COMPILER_FILE, START_FILE = "RUNTIME-NOTICES", "THIRD-PARTY-NOTICES", "START-FILE-NOTICES"
LINK_FILE = "LINK-FILE-NOTICES"  # musl and its unwinder, in the musl archive (xtask dist-rt --link-files)
CRATES_IO = "registry+https://github.com/rust-lang/crates.io-index"
LICENCE_FILE = re.compile(r"(?i)^(licen[cs]e|copying|copyright|notice|unlicense)([-._].*)?$")
HOSTS = ("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu", "aarch64-apple-darwin", "x86_64-pc-windows-msvc")
MUSL = "x86_64-unknown-linux-musl"  # the runtime alone is released for it
SHIPPED = ("wolf_driver", "wolf_cimport")

# Every crate whose objects a runtime archive holds, by member name: std's own tree, std's crates.io crates, wolf_rt's.
IN_TREE = ("alloc", "core", "panic_unwind", "rustc_std_workspace_alloc", "rustc_std_workspace_core", "std", "std_detect", "unwind")
STD_UNIX = ("addr2line", "adler2", "cfg_if", "gimli", "hashbrown", "libc", "memchr", "miniz_oxide", "object", "rustc_demangle")
STD_WINDOWS = ("cfg_if", "hashbrown", "rustc_demangle")
RUNTIME_CRATES = {
    "unix": {*IN_TREE, *STD_UNIX, "compiler_builtins", "wolf_rt"},
    "windows": {*IN_TREE, *STD_WINDOWS, "compiler_builtins", "windows_link", "wolf_rt"},
    "none": {"core", "compiler_builtins", "wolf_rt_none"},
}
STD_NAMES = {"cfg_if": "cfg-if", "rustc_demangle": "rustc-demangle"}
CRATE_OBJECT = re.compile(r"^([A-Za-z0-9_]+)-[0-9a-f]{8,}\..*rcgu\.o$")
# compiler-rt's C and assembly objects, as compiler_builtins' build script names them (a full path on Windows).
COMPILER_RT_OBJECT = re.compile(r"^(?:.*[\\/])?[0-9a-f]{16}-[A-Za-z0-9_]+\.o$")
IMPORT_OBJECT = re.compile(r"(?i)^[a-z0-9_.-]+\.dll$")

BAR = b"=" * 100 + b"\n"
INTRO = {
    RUNTIME_FILE: """NOTICES FOR THE WOLF RUNTIME

A program built with wolf links wolf's runtime library, and with it the parts listed here, each under its own licence.
Every licence file a part ships is reproduced below; each distinct text appears once, with the parts it belongs to.
Parts marked (unix) are not in the Windows runtime.

wolf's own runtime and standard library are GPL-3.0-or-later with the wolf Runtime Library Exception; their texts are the
files LICENSE and LICENSE-EXCEPTION of wolf's releases, not this one.

Not covered here: the C start files. On Linux the system's C compiler also links a few small objects of glibc and GCC into
a program (Scrt1.o, crti.o, crtbeginS.o, crtendS.o, crtn.o). They come from the machine that links the program, so their
notices do too. glibc itself and libgcc_s are loaded from the running system and are not part of the program.
""",
    COMPILER_FILE: """THIRD-PARTY NOTICES FOR THE WOLF COMPILER

wolf and its C importer contain the parts listed here, each under its own licence. The parts of the wolf runtime come
first, then the compiler's own dependencies: the crates linked on any of the four hosts wolf is released for. Every licence
file a part ships is reproduced below; each distinct text appears once, with the parts it belongs to.
""",
}


class Refused(Exception):
    pass


def sha(data):
    return hashlib.sha256(data).hexdigest()


# ---------------------------------------------------------------- the lockfile

def lock_packages(text):
    return tomllib.loads(text)["package"]


def lock_closure(packages, roots):
    """The crates.io packages reachable from the workspace members ROOTS: sorted 'name version checksum' lines. The lockfile
    does not say which edges are for tests or builds, so this may hold more than is linked, never less."""
    by_name = {}
    for p in packages:
        by_name.setdefault(p["name"], []).append(p)

    def find(dep):
        name, _, rest = dep.partition(" ")
        version = rest.split(" ")[0]
        found = [p for p in by_name.get(name, []) if not version or p["version"] == version]
        if len(found) != 1:
            raise Refused(f"Cargo.lock names {dep!r} {len(found)} times")
        return found[0]
    seen, stack = {}, [find(r) for r in roots]
    while stack:
        p = stack.pop()
        if (p["name"], p["version"]) not in seen:
            seen[p["name"], p["version"]] = p
            stack += [find(d) for d in p.get("dependencies", [])]
    return sorted(f'{p["name"]} {p["version"]} {p.get("checksum", "none")}' for p in seen.values() if "source" in p)


def rust_channel(root):
    return tomllib.loads((root / "rust-toolchain.toml").read_text())["toolchain"]["channel"]


def pins(root):
    packages = lock_packages((root / "Cargo.lock").read_text())
    return {"wolf_rt": lock_closure(packages, ["wolf_rt"]), "the compiler": lock_closure(packages, SHIPPED)}


# ---------------------------------------------------------------- the files

def label(part):
    return f'{part["name"]} {part["version"]}'


def render(name, parts, texts):
    """One notices file: the introduction, the parts, then each distinct text once. TEXTS: digest -> bytes."""
    order, owners = [], {}
    for p in parts:
        for f in p["files"]:
            if f["sha256"] not in owners:
                order.append(f["sha256"])
            owners.setdefault(f["sha256"], []).append(f'{label(p)} ({f["name"]})')
    out = io.BytesIO()
    out.write(INTRO[name].encode() + b"\nPARTS\n\n")
    for p in parts:
        numbers = ", ".join(str(order.index(f["sha256"]) + 1) for f in p["files"])
        where = " (unix)" if p.get("on") == "unix" else ""
        out.write(f'  {label(p)}: {p["licence"]}{where}\n      from {p["source"]}\n      texts {numbers}\n'.encode())
    for i, d in enumerate(order, 1):
        out.write(b"\n" + BAR + f"Text {i}, {len(texts[d])} bytes, sha256 {d}\n".encode())
        for o in owners[d]:
            out.write(f"  {o}\n".encode())
        out.write(BAR + texts[d])
        if not texts[d].endswith(b"\n"):
            out.write(b"\n")
    return out.getvalue()


def texts_of(data):
    """The texts of a rendered file, by the digest of their own bytes (an edited text is found under another digest)."""
    out, at = {}, 0
    head = re.compile(re.escape(BAR) + rb"Text \d+, (\d+) bytes, sha256 [0-9a-f]{64}\n(?:  [^\n]*\n)+" + re.escape(BAR))
    while m := head.search(data, at):
        at = m.end() + int(m[1])
        out[sha(data[m.end():at])] = data[m.end():at]
    return out


def load(root):
    parts = json.loads((root / NOTICES / "parts.json").read_text())
    if parts.get("format") != "wolf-notices-1":
        raise Refused("parts.json is not in the format this tool writes")
    return parts


def file_parts(parts):
    return {RUNTIME_FILE: parts["runtime"], COMPILER_FILE: parts["runtime"] + parts["compiler"]}


def check(root):
    parts, bad = load(root), []
    channel = rust_channel(root)
    if channel != parts["rust"]["version"]:
        bad.append(f'rust-toolchain.toml says {channel}, the notices are of Rust {parts["rust"]["version"]}')
    for what, now in pins(root).items():
        was = parts["pins"][what]
        for line in sorted(set(now) - set(was)):
            bad.append(f"{what} now depends on {line}, which the notices do not list")
        for line in sorted(set(was) - set(now)):
            bad.append(f"{what} no longer depends on {line}, which the notices list")
    for name, listed in file_parts(parts).items():
        data = (root / NOTICES / name).read_bytes()
        texts = texts_of(data)
        lost = sorted({f'{label(p)} ({f["name"]})' for p in listed for f in p["files"] if f["sha256"] not in texts})
        if lost:
            bad.append(f'{name} lacks the text of {", ".join(lost)}')
        elif any(not p["files"] for p in listed) or render(name, listed, texts) != data:
            bad.append(f"{name} is not what parts.json renders")
    if bad:
        raise Refused(*bad, "regenerate with `python3 ci/notices.py write` and review the difference")
    return f'{len(parts["runtime"])} runtime parts, {len(parts["compiler"])} compiler parts, Rust {channel}'


# ---------------------------------------------------------------- what a library holds

def member_names(data):
    """The member names of an ar archive: the GNU, BSD and COFF spellings of a long name."""
    if data[:8] != b"!<arch>\n":
        raise Refused("not an ar archive")
    i, longs, out = 8, b"", []
    while i + 60 <= len(data):
        name, size, at = data[i:i + 16].rstrip(), int(data[i + 48:i + 58]), i + 60
        if name == b"//":
            longs = data[at:at + size]
        elif name in (b"/", b"/SYM64/"):
            pass
        elif name.startswith(b"#1/"):
            n = data[at:at + int(name[3:])].rstrip(b"\0").decode()
            if not n.startswith("__.SYMDEF"):
                out.append(n)
        elif name[:1] == b"/" and name[1:].isdigit():
            out.append(re.compile(rb"[^\0\n]*").match(longs, int(name[1:]))[0].removesuffix(b"/").decode())
        else:
            out.append(name.removesuffix(b"/").decode())
        i = at + size + (size & 1)
    return out


def family(target):
    return "none" if target.endswith("-none") else "windows" if "-windows-" in target else "unix"


def members(parts, data, target):
    want, have, bad = RUNTIME_CRATES[family(target)], set(), []
    for n in member_names(data):
        if m := CRATE_OBJECT.match(n):
            have.add(m[1])
        elif not COMPILER_RT_OBJECT.match(n) and not (family(target) == "windows" and IMPORT_OBJECT.match(n)):
            bad.append(f"holds {n}, which belongs to no listed part")
    bad += [f"holds the crate {c}, which the notices do not list" for c in sorted(have - want)]
    bad += [f"lacks the crate {c}, which the notices list" for c in sorted(want - have)]
    listed = {f'{p["name"]}-{p["version"]}' for p in parts["runtime"]}
    for p in sorted(set(re.findall(rb"/rust/deps/([A-Za-z0-9_-]+-\d+\.\d+\.\d+)/", data))):
        if p.decode() not in listed:
            bad.append(f"was built from {p.decode()}, which the notices do not list")
    for c in sorted(set(re.findall(rb"/rustc/([0-9a-f]{40})/", data))):
        if c.decode() != parts["rust"]["commit"]:
            bad.append(f'was built by rustc {c.decode()}, the notices are of {parts["rust"]["commit"]}')
    own = "wolf_rt_none" if family(target) == "none" else "wolf_rt"
    return bad, len(have), own in have


def members_command(root, lib, target):
    bad, n, _ = members(load(root), Path(lib).read_bytes(), target)
    if bad:
        raise Refused(*(f"{Path(lib).name} for {target} {b}" for b in bad))
    return f"{Path(lib).name} for {target}: {n} crates, all listed"


def archive(root, path, partial):
    parts, bad = load(root), []
    m = re.fullmatch(r"(wolf-rt|wolf)-\d+\.\d+\.\d+[^/]*?-((?:x86_64|aarch64)-[a-z0-9_]+-[a-z0-9_-]+)\.tar\.gz", path.name)
    if not m:
        raise Refused(f"{path.name} is not named like a wolf release archive")
    kind, target = m.groups()
    top = path.name.removesuffix(".tar.gz")
    lib = "wolf_rt.lib" if family(target) == "windows" else "libwolf_rt.a"
    libs = [(lib, target)] + ([("libwolf_rt_none.a", "x86_64-unknown-none")] if kind == "wolf" else [])
    names = [RUNTIME_FILE] + ([COMPILER_FILE] if kind == "wolf" else [])
    needs_start = kind == "wolf" and target.endswith("-linux-gnu")
    with tarfile.open(path) as t:
        held = {x.name.removeprefix("./"): x for x in t.getmembers() if x.isfile()}

        def read(name):
            x = held.get(f"{top}/{name}")
            return t.extractfile(x).read() if x else None
        for name in names:
            data = read(name)
            if data is None:
                bad.append(f"{path.name} holds no {name}")
            elif data != (root / NOTICES / name).read_bytes():
                bad.append(f"{path.name}: its {name} is not the committed one")
        if needs_start and b"Scrt1.o" not in (read(START_FILE) or b""):
            if partial and read(START_FILE) is None:
                print(f"notices: SKIP {path.name} holds no {START_FILE} (allowed here, never in a release)")
            else:
                bad.append(f"{path.name} holds no {START_FILE}")
        rust_differs = False
        if read("libc.a") is not None and b"musl" not in (read(LINK_FILE) or b""):
            bad.append(f"{path.name} holds musl's libc.a and no {LINK_FILE}")
        for name, of in libs:
            data = read(name)
            if data is None and partial and of.endswith("-none"):
                print(f"notices: SKIP {path.name} holds no {name} (allowed here, never in a release)")
            elif data is None:
                bad.append(f"{path.name} holds no {name}")
            else:
                differences, _, has_wolf = members(parts, data, of)
                if partial and has_wolf:
                    rust_differs |= bool(differences)
                else:
                    bad += [f"{path.name}: {name} {b}" for b in differences]
        if rust_differs and not bad:
            print(f"notices: WARN {path.name}: the bundled notices describe the official release's rustc "
                  f"{parts['rust']['commit']} and its runtime; this local build uses its own Rust libraries.", file=sys.stderr)
    return bad


def archive_command(root, files, partial):
    if not files:
        raise Refused("no archive to check")
    bad = [b for f in files for b in archive(root, Path(f), partial)]
    if bad:
        raise Refused(*bad)
    return f'{len(files)} archive(s) carry the notices: {", ".join(Path(f).name for f in files)}'


# ---------------------------------------------------------------- the C start files of a Linux machine

START_OBJECTS = ("Scrt1.o", "crti.o", "crtbeginS.o", "crtendS.o", "crtn.o")


def run(*argv, cwd=None):
    r = subprocess.run(argv, cwd=cwd, capture_output=True, text=True)
    if r.returncode:
        raise Refused(f'`{" ".join(argv)}` failed: {(r.stderr or r.stdout).strip()}')
    return r.stdout.strip()


def start_notices(owned, common):
    """The start files' notices. OWNED: (package, version, its start files, its copyright file's text). COMMON: the name of a
    common licence such a file points to -> its text (`GPL` and `GPL-3` are one text under two names)."""
    out = ("NOTICES FOR THE C START FILES\n\n"
           "The programs in this archive contain these objects of the system they were linked on, and may contain code from two static\n"
           "libraries of the same packages, libgcc.a and libc_nonshared.a. glibc itself and libgcc_s are loaded from the running system\n"
           "and are not included.\n\n")
    texts, names = [], set()
    for package, version, objects, data in sorted(owned):
        out += f'  {package} {version}: {", ".join(objects)}\n'
        texts.append((f"{package} {version}, its copyright file", data))
        names |= set(re.findall(r"/usr/share/common-licenses/([A-Za-z0-9.-]*[A-Za-z0-9])", data))
    same = {}
    for name in sorted(names):
        same.setdefault(common(name), []).append(name)
    texts += [(f'the common licence {" = ".join(n)}', t) for t, n in same.items()]
    bar = BAR.decode()
    return out + "".join(f"\n{bar}{title}\n{bar}{data.rstrip()}\n" for title, data in texts)


def start_files(out):
    """The copyright files of the packages that own the start files `cc` would link, as this Debian or Ubuntu system
    installs them, with the common licences they point to."""
    owners = {}
    for o in START_OBJECTS:
        path = run("cc", f"-print-file-name={o}")
        if not os.path.isabs(path):
            raise Refused(f"cc finds no {o}")
        owned = run("dpkg", "-S", os.path.realpath(path)).splitlines()[0]
        owners.setdefault(owned.split(":")[0], []).append(o)
    Path(out).write_text(start_notices(
        [(p, run("dpkg-query", "-W", "-f=${Version}", p), objects,
          Path(f"/usr/share/doc/{p}/copyright").read_text(errors="replace")) for p, objects in owners.items()],
        lambda name: Path("/usr/share/common-licenses", name).read_text(errors="replace")))
    return f'{START_FILE}: {", ".join(sorted(owners))}'


# ---------------------------------------------------------------- write

def fetch(url):
    with urllib.request.urlopen(urllib.request.Request(url, headers={"User-Agent": "wolf-notices"}), timeout=120) as r:
        return r.read()


class Writer:
    def __init__(self):
        self.texts = {}

    def part(self, name, version, licence, source, files, on=None):
        out = {"name": name, "version": version, "licence": licence, "source": source, "files": []}
        for f, data in files:
            self.texts[sha(data)] = data
            out["files"].append({"name": f, "sha256": sha(data)})
        if on:
            out["on"] = on
        return out

    def crate(self, name, version, checksum, standard, on=None):
        """A crates.io crate, held to its lockfile checksum: every licence file at its top level and its `license-file`. A
        crate that ships none gets the standard text of each licence it names, after a line that says so."""
        blob = fetch(f"https://static.crates.io/crates/{name}/{name}-{version}.crate")
        if sha(blob) != checksum:
            raise Refused(f"crate {name} {version} is {sha(blob)}, its lockfile says {checksum}")
        top = f"{name}-{version}/"
        with tarfile.open(fileobj=io.BytesIO(blob)) as t:
            held = {x.name[len(top):]: x for x in t.getmembers() if x.isfile() and x.name.startswith(top)}
            package = tomllib.loads(t.extractfile(held["Cargo.toml"]).read().decode())["package"]
            wanted = {f for f in held if "/" not in f and LICENCE_FILE.match(f)}
            wanted |= {f for f in [package.get("license-file", "").removeprefix("./")] if f in held}
            files = [(f, t.extractfile(held[f]).read()) for f in sorted(wanted)]
        licence = package.get("license") or "see its licence file"
        if not files:
            ids = [w for w in re.split(r"[\s()/]+", licence) if w and w not in ("AND", "OR", "WITH")]
            lost = [i for i in ids if i not in standard]
            if lost or not ids:
                raise Refused(f"crate {name} {version} ships no licence file, and there is no standard text of {lost or licence}")
            who = ", ".join(package.get("authors", [])) or "its manifest names none"
            line = f"{name} {version} ships no licence file. Its manifest says {licence}; its authors: {who}.\n"
            files = [("its manifest", line.encode())] + [(f"the standard text of {i}", standard[i]) for i in ids]
        return self.part(name, version, licence, f"crates.io, sha256 {checksum}", files, on)


def linked_crates(root, host, roots=None):
    """The crates.io crates cargo links into ROOTS (the shipped programs) for HOST: normal dependencies with the features a build
    of those packages alone turns on, without proc-macro crates and what only they need. Resolves, never builds."""
    roots = roots or SHIPPED
    argv = ["cargo", "tree", "--locked", "--color", "never", "--target", host, "--edges", "normal,no-proc-macro", "--prefix", "none",
            "--no-dedupe", "--format", "{p}"]
    out, own = set(), set()
    for line in filter(None, run(*argv, *(x for r in roots for x in ("--package", r)), cwd=root).splitlines()):
        m = re.fullmatch(r"(\S+) v(\S+)(?: \((.+)\))?", line)
        if not m or m[3] and not os.path.isabs(m[3]):
            raise Refused(f"cargo tree names {line!r}, which is neither a crates.io crate nor a workspace member")
        (own.add(m[1]) if m[3] else out.add((m[1], m[2])))
    if lost := set(roots) - own:
        raise Refused(f'cargo tree for {host} does not answer for {", ".join(sorted(lost))}')
    return out


def links(root):
    """What cargo links against what the notices list, both ways: the lockfile holds test-only crates too, so `check` cannot see
    one become a shipped one."""
    parts, bad, counts = load(root), [], []
    runtime = {tuple(line.split(" ")[:2]) for line in parts["pins"]["wolf_rt"]}
    compiler = runtime | {(p["name"], p["version"]) for p in parts["compiler"]}
    for what, roots, hosts, listed in (("the compiler", SHIPPED, HOSTS, compiler), ("the runtime", ("wolf_rt",), (*HOSTS, MUSL), runtime)):
        reached = {}
        for host in hosts:
            for c in linked_crates(root, host, roots):
                reached.setdefault(c, []).append(host)
        bad += [f'{what} links {n} {v} on {", ".join(reached[n, v])}, which the notices do not list' for n, v in sorted(set(reached) - listed)]
        bad += [f"the notices list {n} {v}, which {what} links on no released host" for n, v in sorted(listed - set(reached))]
        counts.append(f"{what} {len(reached)} crates on {len(hosts)} targets")
    if bad:
        raise Refused(*bad, "regenerate with `python3 ci/notices.py write` and review the difference")
    return ", ".join(counts)


def write(root):
    w, channel = Writer(), rust_channel(root)
    info = dict(x.split(": ", 1) for x in run("rustc", "-vV", cwd=root).splitlines() if ": " in x)
    if info["release"] != channel:
        raise Refused(f'rustc here is {info["release"]}, rust-toolchain.toml says {channel}')
    commit = info["commit-hash"]
    docs = Path(run("rustc", "--print", "sysroot", cwd=root)) / "share/doc/rust"

    def raw(repo, rev, path):
        return fetch(f"https://raw.githubusercontent.com/{repo}/{rev}/{path}")

    def submodule(path):
        return json.loads(fetch(f"https://api.github.com/repos/rust-lang/rust/contents/{path}?ref={commit}"))["sha"]
    library_lock = raw("rust-lang/rust", commit, "library/Cargo.lock").decode()
    library = {(p["name"], p["version"]): p for p in lock_packages(library_lock)}
    backtrace, llvm = submodule("library/backtrace"), submodule("src/llvm-project")
    standard = {i: (docs / "licenses" / f"{i}.txt").read_bytes()
                for i in ("MIT", "Apache-2.0", "LLVM-exception", "BSD-2-Clause", "Unicode-3.0")}
    rust = [("COPYRIGHT-library.html", (docs / "COPYRIGHT-library.html").read_bytes())]
    # The licences that file names for the library's own tree, and the licence files inside the tree.
    rust += [(f"licenses/{i}.txt", standard[i]) for i in ("Apache-2.0", "MIT", "BSD-2-Clause", "Unicode-3.0")]
    rust += [(f"library/{d}/{f}", raw("rust-lang/rust", commit, f"library/{d}/{f}"))
             for d in ("stdarch", "portable-simd") for f in ("LICENSE-APACHE", "LICENSE-MIT")]
    builtins = next(p for p in library.values() if p["name"] == "compiler_builtins")
    manifest = tomllib.loads(raw("rust-lang/rust", commit, "library/compiler-builtins/compiler-builtins/Cargo.toml").decode())
    tree = f"rust-lang/rust, commit {commit}"
    runtime = [
        w.part("Rust standard library", channel, "MIT OR Apache-2.0, with the exceptions its notice names", tree, rust),
        w.part("backtrace", backtrace[:12], "MIT OR Apache-2.0", f"rust-lang/backtrace-rs, commit {backtrace}",
               [(f, raw("rust-lang/backtrace-rs", backtrace, f)) for f in ("LICENSE-APACHE", "LICENSE-MIT")]),
        w.part("compiler_builtins", builtins["version"], manifest["package"]["license"], tree,
               [(f, raw("rust-lang/rust", commit, f"library/compiler-builtins/{f}")) for f in ("LICENSE.txt", "libm/LICENSE.txt")]),
        w.part("LLVM compiler-rt", llvm[:12], "Apache-2.0 WITH LLVM-exception, with the older terms its file keeps",
               f"rust-lang/llvm-project, commit {llvm}", [("compiler-rt/LICENSE.TXT", raw("rust-lang/llvm-project", llvm, "compiler-rt/LICENSE.TXT"))]),
    ]
    std_lock = []
    for member in STD_UNIX:
        name = STD_NAMES.get(member, member)
        found = [p for p in library.values() if p["name"] == name and "checksum" in p]
        if len(found) != 1:
            raise Refused(f"Rust's library lockfile names {name} {len(found)} times")
        std_lock.append(f'{name} {found[0]["version"]} {found[0]["checksum"]}')
        runtime.append(w.crate(name, found[0]["version"], found[0]["checksum"], standard, None if member in STD_WINDOWS else "unix"))
    now = pins(root)
    for line in now["wolf_rt"]:
        runtime.append(w.crate(*line.split(" "), standard, "unix"))
    checksums = {tuple(x.split(" ")[:2]): x.split(" ")[2] for x in now["the compiler"]}
    linked = sorted(set().union(*(linked_crates(root, h) for h in HOSTS)))
    compiler = [w.crate(n, v, checksums[n, v], standard) for n, v in linked if f"{n} {v} {checksums[n, v]}" not in now["wolf_rt"]]
    parts = {"format": "wolf-notices-1", "rust": {"version": channel, "commit": commit, "library_lock_sha256": sha(library_lock.encode())},
             "pins": {**now, "rust's library": std_lock}, "runtime": runtime, "compiler": compiler}
    (root / NOTICES).mkdir(parents=True, exist_ok=True)
    for name, listed in file_parts(parts).items():
        (root / NOTICES / name).write_bytes(render(name, listed, w.texts))
    (root / NOTICES / "parts.json").write_text(json.dumps(parts, indent=1) + "\n")
    return "wrote " + check(root)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--root", type=Path, default=ROOT)
    sub = ap.add_subparsers(dest="action", required=True)
    sub.add_parser("check")
    sub.add_parser("links")
    sub.add_parser("write")
    p = sub.add_parser("members")
    p.add_argument("lib")
    p.add_argument("--target", required=True)
    p = sub.add_parser("archive")
    p.add_argument("files", nargs="*")
    p.add_argument("--partial", action="store_true")
    p = sub.add_parser("start-files")
    p.add_argument("--out", required=True)
    a = ap.parse_args()
    try:
        done = (check(a.root) if a.action == "check" else links(a.root) if a.action == "links" else write(a.root) if a.action == "write" else
                members_command(a.root, a.lib, a.target) if a.action == "members" else
                start_files(a.out) if a.action == "start-files" else
                archive_command(a.root, a.files, a.partial and os.environ.get("WOLF_NOTICES_REQUIRE") != "1"))
    except Refused as e:
        for line in e.args:
            print(f"notices: REFUSED {line}")
        return 1
    except (OSError, KeyError, ValueError, tarfile.TarError) as e:
        print(f"notices: REFUSED {type(e).__name__}: {e}")
        return 1
    print(f"notices: PASS {a.action}: {done}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
