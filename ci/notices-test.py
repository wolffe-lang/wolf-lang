#!/usr/bin/env python3
"""The third-party notices refuse to go stale (ci/notices.py): offline, no build. Every row edits a copy of the
committed inputs, or packs an archive of its own, and reads the tool's own answer. The Linked rows also ask cargo, which may
fetch crates; without its answer they fail, they never skip."""
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tarfile
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
TOOL = ROOT / "ci/notices.py"
NOTICES = "crates/wolf_rt/notices"
INPUTS = ["Cargo.lock", "rust-toolchain.toml", f"{NOTICES}/parts.json", f"{NOTICES}/RUNTIME-NOTICES",
          f"{NOTICES}/THIRD-PARTY-NOTICES"]

# The crates whose objects the published 0.2.48 runtimes hold, read from the archives' own member tables.
UNIX = ("addr2line adler2 alloc cfg_if compiler_builtins core gimli hashbrown libc memchr miniz_oxide object panic_unwind "
        "rustc_demangle rustc_std_workspace_alloc rustc_std_workspace_core std std_detect unwind wolf_rt").split()
WINDOWS = ("alloc cfg_if compiler_builtins core hashbrown panic_unwind rustc_demangle rustc_std_workspace_alloc "
           "rustc_std_workspace_core std std_detect unwind windows_link wolf_rt").split()
FREESTANDING = "compiler_builtins core wolf_rt_none".split()
UNIX_TARGETS = ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu", "aarch64-apple-darwin",
                "x86_64-unknown-linux-musl"]
STD_PATHS = ("addr2line-0.25.1 cfg-if-1.0.4 gimli-0.32.3 hashbrown-0.17.1 libc-0.2.185 memchr-2.7.6 miniz_oxide-0.8.9 "
             "object-0.37.3 rustc-demangle-0.1.27").split()
RUSTC = "8bab26f4f68e0e26f0bb7960be334d5b520ea452"
# Parts of the runtime that Rust's own COPYRIGHT-library.html (1.97.1) never names.
OMITTED = ["addr2line 0.25.1", "object 0.37.3", "memchr 2.7.6", "miniz_oxide 0.8.9", "adler2 2.0.1",
           "compiler_builtins 0.1.160"]


def tool(*args, root=None, path=None, require=None):
    argv = [sys.executable, "-I", str(TOOL)] + (["--root", str(root)] if root else []) + [str(a) for a in args]
    env = dict(os.environ)
    if path:
        env["PATH"] = str(path)
    if require is None:
        env.pop("WOLF_NOTICES_REQUIRE", None)
    else:
        env["WOLF_NOTICES_REQUIRE"] = require
    r = subprocess.run(argv, capture_output=True, text=True, env=env)
    return r.returncode, r.stdout + r.stderr


def ar(names, body=b""):
    """A GNU ar archive of members NAMES; BODY is every member's content."""
    longs, heads = b"", []
    for n in names:
        heads.append(b"/%d" % len(longs))
        longs += n.encode() + b"/\n"

    def member(name, data):
        return b"%-16s%-12d%-6d%-6d%-8s%-10d`\n" % (name, 0, 0, 0, b"644", len(data)) + data + b"\n" * (len(data) & 1)
    return b"!<arch>\n" + member(b"//", longs) + b"".join(member(h, body) for h in heads)


def objects(crates, compiler_rt=True):
    names = [f"{c}-0123456789abcdef.{c}.fedcba98-cgu.0.rcgu.o" for c in crates]
    return names + (["45c91108d938afe8-absvdi2.o", "45c91108d938afe8-ffsti2.o"] if compiler_rt else [])


def body(paths=STD_PATHS, rustc=RUSTC):
    return b"\0".join([f"/rustc/{rustc}/library/core/src/lib.rs".encode()] + [f"/rust/deps/{p}/src/lib.rs".encode() for p in paths])


class Case(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="notices-")
        self.dir = Path(self.tmp.name)
        self.addCleanup(self.tmp.cleanup)

    def refused(self, got, *words):
        code, text = got
        self.assertEqual(code, 1, text)
        self.assertIn("REFUSED", text)
        for w in words:
            self.assertIn(w, text)

    def passed(self, got):
        code, text = got
        self.assertEqual(code, 0, text)
        self.assertIn("PASS", text)


class Stale(Case):
    """What moves the linked code must move the notices."""

    def copy(self, edits=()):
        root = self.dir / "repo"
        for f in INPUTS:
            (root / f).parent.mkdir(parents=True, exist_ok=True)
            (root / f).write_bytes((ROOT / f).read_bytes())
        for f, old, new in edits:
            data = (root / f).read_bytes()
            self.assertIn(old.encode(), data, f)
            (root / f).write_bytes(data.replace(old.encode(), new.encode(), 1))
        return root

    def package(self, name):
        text = (ROOT / "Cargo.lock").read_text()
        return next(b for b in text.split("\n\n") if f'name = "{name}"\n' in b)

    def moved(self, name, version="9.9.9"):
        block = self.package(name)
        return block, re.sub(r'(?m)^version = "[^"]+"$', f'version = "{version}"', block)

    def test_the_committed_notices_are_current(self):
        self.passed(tool("check"))

    def test_a_runtime_dependency_version_refuses(self):
        self.refused(tool("check", root=self.copy([("Cargo.lock", *self.moved("libc"))])), "wolf_rt", "libc 9.9.9")

    def test_a_runtime_dependency_checksum_refuses(self):
        block = self.package("libc")
        old = re.search(r'checksum = "([0-9a-f]{64})"', block).group(1)
        self.refused(tool("check", root=self.copy([("Cargo.lock", old, "0" * 64)])), "wolf_rt", "libc")

    def test_a_new_runtime_dependency_refuses(self):
        block = self.package("wolf_rt")
        self.refused(tool("check", root=self.copy([("Cargo.lock", block, block.replace(' "libc",\n', ' "libc",\n "smallvec",\n'))])),
                     "wolf_rt", "smallvec")

    def test_a_compiler_dependency_refuses(self):
        self.refused(tool("check", root=self.copy([("Cargo.lock", *self.moved("regalloc2"))])), "the compiler", "regalloc2 9.9.9")

    def test_the_rust_version_refuses(self):
        self.refused(tool("check", root=self.copy([("rust-toolchain.toml", 'channel = "1.97.1"', 'channel = "1.98.0"')])),
                     "1.98.0", "1.97.1")

    def test_an_unrelated_lockfile_change_passes(self):
        root = self.copy([("Cargo.lock", *self.moved("wolf_driver"))])
        with (root / "Cargo.lock").open("a") as f:
            f.write('\n[[package]]\nname = "unrelated"\nversion = "1.0.0"\n'
                    'source = "registry+https://github.com/rust-lang/crates.io-index"\nchecksum = "%s"\n' % ("1" * 64))
        self.passed(tool("check", root=root))

    def test_an_edited_text_refuses(self):
        root = self.copy([(f"{NOTICES}/RUNTIME-NOTICES", "Permission is hereby granted", "Permission is hereby GRANTED")])
        self.refused(tool("check", root=root), "RUNTIME-NOTICES")

    def test_a_dropped_part_refuses(self):
        root = self.copy()
        p = root / NOTICES / "parts.json"
        d = json.loads(p.read_text())
        d["runtime"] = [x for x in d["runtime"] if x["name"] != "addr2line"]
        p.write_text(json.dumps(d))
        self.refused(tool("check", root=root), "RUNTIME-NOTICES")


class Linked(Case):
    """The crates cargo links into what is shipped are the listed ones, both ways. The lockfile cannot tell: a crate that only
    tests used is in it already, so making it a shipped one changes no line there."""

    def workspace(self, *edits):
        """A copy cargo can resolve: every manifest, and every Rust file by name only."""
        root = self.dir / "workspace"
        for f in INPUTS + ["Cargo.toml"]:
            (root / f).parent.mkdir(parents=True, exist_ok=True)
            (root / f).write_bytes((ROOT / f).read_bytes())
        for top in [*(ROOT / "crates").iterdir(), ROOT / "xtask"]:
            for f in [top / "Cargo.toml", *top.glob("*.rs"), *(g for d in ("src", "tests", "benches", "examples") for g in (top / d).rglob("*.rs"))]:
                if f.is_file():
                    (root / f.relative_to(ROOT)).parent.mkdir(parents=True, exist_ok=True)
                    (root / f.relative_to(ROOT)).write_bytes(f.read_bytes() if f.name == "Cargo.toml" else b"")
        for f, old, new in edits:
            text = (root / f).read_text()
            self.assertEqual(text.count(old), 1, f"{old!r} in {f}")
            (root / f).write_text(text.replace(old, new))
        return root

    def test_the_shipped_crates_are_the_listed_ones(self):
        self.passed(tool("links"))

    def test_a_test_only_crate_made_a_shipped_one_refuses(self):
        root = self.workspace(("crates/wolf_cimport/Cargo.toml", "\n[dev-dependencies]\ninsta.workspace = true\n", "insta.workspace = true\n"))
        self.passed(tool("check", root=root))  # the lockfile's answer, which is why this row asks cargo
        self.refused(tool("links", root=root), "the compiler links insta ", "the compiler links linux-raw-sys ")

    def test_a_listed_crate_no_longer_shipped_refuses(self):
        root = self.workspace(("crates/wolf_driver/Cargo.toml", "[target.'cfg(windows)'.dependencies]\nfind-msvc-tools",
                               "[target.'cfg(windows)'.dev-dependencies]\nfind-msvc-tools"))
        self.passed(tool("check", root=root))
        self.refused(tool("links", root=root), "find-msvc-tools ", "links on no released host")

    def test_a_runtime_dependency_made_test_only_refuses(self):
        root = self.workspace(("crates/wolf_rt/Cargo.toml", "[target.'cfg(unix)'.dependencies]\nlibc", "[target.'cfg(unix)'.dev-dependencies]\nlibc"))
        self.refused(tool("links", root=root), "libc ", "the runtime links on no released host")

    def test_no_answer_from_cargo_refuses(self):
        self.refused(tool("links", path=self.dir), "cargo")
        for script in ("echo no such package >&2; exit 101", "exit 0", "echo 'serde v1.0.0'"):
            (self.dir / "cargo").write_text(f"#!/bin/sh\n{script}\n")
            (self.dir / "cargo").chmod(0o755)
            self.refused(tool("links", path=self.dir), "cargo tree")

    def test_a_release_asks_before_its_draft_exists(self):
        create = (ROOT / ".github/workflows/release.yml").read_text().split("\n  create:\n", 1)[1].split("\n  dist:\n", 1)[0]
        self.assertIn("run: python3 -I ci/notices.py links\n", create)
        self.assertLess(create.index("ci/notices.py links"), create.index("name: create the draft release"))


class ReleasePython(unittest.TestCase):
    def test_notices_refuse_without_tomllib_before_command_dispatch(self):
        # Make the missing stdlib module deterministic even on hosts that
        # already have a supported Python. Run the real CLI, isolated.
        isolate = """
import builtins, runpy, sys
real_import = builtins.__import__
def without_tomllib(name, *args, **kwargs):
    if name == 'tomllib':
        raise ModuleNotFoundError('No module named tomllib', name=name)
    return real_import(name, *args, **kwargs)
builtins.__import__ = without_tomllib
sys.argv = [sys.argv[1], 'check']
runpy.run_path(sys.argv[0], run_name='__main__')
"""
        run = subprocess.run([sys.executable, "-I", "-c", isolate, str(TOOL)], capture_output=True, text=True)
        self.assertEqual(run.returncode, 2, run.stderr)
        self.assertEqual(run.stdout, "")
        self.assertEqual(run.stderr.strip(), "notices: REFUSED Python 3.11 or newer with tomllib is required")

    def test_every_release_notices_job_sets_up_python_before_use(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text()
        jobs = dict(re.findall(r"^  ([a-z-]+):\n(.*?)(?=^  [a-z-]+:\n|\Z)",
                               workflow.split("\njobs:\n", 1)[1], re.M | re.S))
        setup = "      - uses: ./.github/actions/release-python\n"
        consumers = {"create": "python3 -I ci/notices.py links",
                     "dist": "run: cargo xtask dist\n",
                     "dist-musl": "run: cargo xtask dist-rt --target x86_64-unknown-linux-musl",
                     "readback": "python3 -I ci/notices.py archive"}
        for job, command in consumers.items():
            with self.subTest(job=job):
                body = jobs[job]
                self.assertEqual(body.count(setup), 1, f"{job}: release Python setup must occur once")
                self.assertLess(body.index("uses: actions/checkout@"), body.index(setup))
                self.assertLess(body.index(setup), body.index(command))
        self.assertNotIn(setup, jobs["run-gate"])

    def test_release_python_checks_the_configured_executable(self):
        action = ROOT / ".github/actions/release-python/action.yml"
        self.assertTrue(action.is_file(), "missing release Python action")
        spec = action.read_text()
        self.assertRegex(spec, r"(?m)^    - uses: actions/setup-python@[a-f0-9]{40}(?: +#.*)?$")
        self.assertRegex(spec, r'(?m)^        python-version: "3\.[0-9]+\.[0-9]+"$')
        self.assertIn("steps.setup.outputs.python-path", spec)
        self.assertIn('if [[ "$RUNNER_OS" == Windows ]]; then python=python; else python=python3; fi', spec)
        self.assertIn("os.path.samefile(sys.executable", spec)
        self.assertIn('"$python" -I ci/notices.py check', spec)


class Contents(Case):
    def named(self, text, part):
        return re.search(r"(?m)^  %s: " % re.escape(part), text)

    def test_every_part_has_a_text_and_the_omitted_ones_are_named(self):
        parts = json.loads((ROOT / NOTICES / "parts.json").read_text())
        text = (ROOT / NOTICES / "RUNTIME-NOTICES").read_text(errors="replace")
        for p in parts["runtime"] + parts["compiler"]:
            self.assertTrue(p["files"], p["name"])
        for name in OMITTED + ["libc 0.2.185", "libc 0.2.189", "LLVM compiler-rt dcc3606807c9"]:
            self.assertTrue(self.named(text, name), name)
        for line in ["Copyright (c) 2015 Andrew Gallant", "Copyright (c) 2016-2018 The gimli Developers", "Copyright (c) 2020 Frommi"]:
            self.assertTrue(line in text, line)

    def test_the_compiler_file_holds_the_runtime_parts_too(self):
        parts = json.loads((ROOT / NOTICES / "parts.json").read_text())
        text = (ROOT / NOTICES / "THIRD-PARTY-NOTICES").read_text(errors="replace")
        self.assertGreater(len(parts["compiler"]), 60)
        for p in parts["runtime"] + parts["compiler"]:
            self.assertTrue(self.named(text, p["name"] + " " + p["version"]), p["name"])


class StartFiles(Case):
    def test_each_package_and_each_common_text_appears_once(self):
        self.addCleanup(setattr, sys, "dont_write_bytecode", sys.dont_write_bytecode)
        sys.dont_write_bytecode = True
        spec = importlib.util.spec_from_file_location("notices", TOOL)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        text = module.start_notices(
            [("libc6-dev", "2.39", ["Scrt1.o", "crti.o"], "see /usr/share/common-licenses/LGPL-2.1.\n"),
             ("libgcc-13-dev", "13.3", ["crtbeginS.o"], "see /usr/share/common-licenses/GPL and /usr/share/common-licenses/GPL-3\n")],
            {"GPL": "gpl three", "GPL-3": "gpl three", "LGPL-2.1": "lesser"}.__getitem__)
        self.assertIn("  libc6-dev 2.39: Scrt1.o, crti.o\n  libgcc-13-dev 13.3: crtbeginS.o\n", text)
        self.assertEqual((text.count("gpl three"), text.count("lesser")), (1, 1), text)
        self.assertIn("the common licence GPL = GPL-3\n", text)


class Members(Case):
    def lib(self, names, content=None):
        p = self.dir / "libwolf_rt.a"
        p.write_bytes(ar(names, body() if content is None else content))
        return p

    def test_the_published_unix_sets_are_the_listed_set(self):
        for t in UNIX_TARGETS:
            self.passed(tool("members", self.lib(objects(UNIX)), "--target", t))

    def test_the_published_windows_set_is_the_listed_set(self):
        names = objects(WINDOWS, False) + ["bcryptprimitives.dll", "C:\\a\\out\\d067f95df2315da6-ucmpti2.o"]
        self.passed(tool("members", self.lib(names, body([])), "--target", "x86_64-pc-windows-msvc"))

    def test_the_freestanding_set_is_the_listed_set(self):
        self.passed(tool("members", self.lib(objects(FREESTANDING), body([])), "--target", "x86_64-unknown-none"))

    def test_an_unlisted_crate_refuses(self):
        self.refused(tool("members", self.lib(objects(UNIX + ["foldhash"])), "--target", UNIX_TARGETS[0]), "foldhash")

    def test_a_missing_crate_refuses(self):
        self.refused(tool("members", self.lib(objects([c for c in UNIX if c != "memchr"])), "--target", UNIX_TARGETS[0]), "memchr")

    def test_an_unknown_object_refuses(self):
        self.refused(tool("members", self.lib(objects(UNIX) + ["stranger.o"]), "--target", UNIX_TARGETS[0]), "stranger.o")

    def test_another_version_of_a_std_crate_refuses(self):
        paths = [p.replace("gimli-0.32.3", "gimli-0.33.0") for p in STD_PATHS]
        self.refused(tool("members", self.lib(objects(UNIX), body(paths)), "--target", UNIX_TARGETS[0]), "gimli-0.33.0")

    def test_another_rustc_refuses(self):
        self.refused(tool("members", self.lib(objects(UNIX), body(rustc="f" * 40)), "--target", UNIX_TARGETS[0]), "f" * 40)

    def test_an_empty_archive_refuses(self):
        self.refused(tool("members", self.lib([]), "--target", UNIX_TARGETS[0]), "wolf_rt")


class Archives(Case):
    """An archive without its notices is refused, whoever packed it."""

    def pack(self, stem, target, change=None):
        rt = stem.startswith("wolf-rt-")
        files = {"RUNTIME-NOTICES": (ROOT / NOTICES / "RUNTIME-NOTICES").read_bytes(), "libwolf_rt.a": ar(objects(UNIX), body())}
        if not rt:
            files["THIRD-PARTY-NOTICES"] = (ROOT / NOTICES / "THIRD-PARTY-NOTICES").read_bytes()
            files["libwolf_rt_none.a"] = ar(objects(FREESTANDING), body([]))
            if target.endswith("-linux-gnu"):
                files["START-FILE-NOTICES"] = b"Scrt1.o crti.o crtbeginS.o crtendS.o crtn.o\n"
        if change:
            change(files)
        p = self.dir / f"{stem}-{target}.tar.gz"
        with tarfile.open(p, "w:gz") as t:
            for name, data in files.items():
                i = tarfile.TarInfo(f"{stem}-{target}/{name}")
                i.size = len(data)
                t.addfile(i, io.BytesIO(data))
        return p

    def test_complete_archives_pass(self):
        self.passed(tool("archive", self.pack("wolf-9.9.9", UNIX_TARGETS[0]), self.pack("wolf-9.9.9", UNIX_TARGETS[2]),
                         self.pack("wolf-rt-9.9.9", UNIX_TARGETS[3])))

    def test_an_archive_without_a_notices_file_refuses(self):
        for name in ["RUNTIME-NOTICES", "THIRD-PARTY-NOTICES", "START-FILE-NOTICES"]:
            self.refused(tool("archive", self.pack("wolf-9.9.9", UNIX_TARGETS[0], lambda f: f.pop(name))), name)
        self.refused(tool("archive", self.pack("wolf-rt-9.9.9", UNIX_TARGETS[3], lambda f: f.pop("RUNTIME-NOTICES"))), "RUNTIME-NOTICES")

    def test_an_altered_notices_file_refuses(self):
        def cut(f):
            f["RUNTIME-NOTICES"] = f["RUNTIME-NOTICES"][:-100]
        self.refused(tool("archive", self.pack("wolf-9.9.9", UNIX_TARGETS[2], cut)), "RUNTIME-NOTICES")

    def test_musl_in_an_archive_needs_its_notices(self):
        def musl(files, notices):
            files["libc.a"] = ar(["malloc.lo"])
            files.update({"LINK-FILE-NOTICES": notices} if notices else {})
        for notices, ok in ((b"musl (libc.a)\n", True), (b"something else\n", False), (None, False)):
            got = tool("archive", self.pack("wolf-rt-9.9.9", UNIX_TARGETS[3], lambda f: musl(f, notices)))
            self.passed(got) if ok else self.refused(got, "LINK-FILE-NOTICES")

    def test_an_archive_without_a_runtime_refuses(self):
        self.refused(tool("archive", self.pack("wolf-9.9.9", UNIX_TARGETS[2], lambda f: f.pop("libwolf_rt.a"))), "libwolf_rt.a")

    def test_a_development_archive_may_lack_only_what_its_host_cannot_make(self):
        def dev(f):
            f.pop("START-FILE-NOTICES")
            f.pop("libwolf_rt_none.a")
        code, text = got = tool("archive", "--partial", self.pack("wolf-9.9.9", UNIX_TARGETS[0], dev))
        self.passed(got)
        self.assertEqual(text.count("SKIP"), 2, text)
        self.refused(tool("archive", self.pack("wolf-9.9.9", UNIX_TARGETS[0], dev)), "START-FILE-NOTICES", "libwolf_rt_none.a")
        self.refused(tool("archive", "--partial", self.pack("wolf-9.9.9", UNIX_TARGETS[0], lambda f: f.pop("RUNTIME-NOTICES"))),
                     "RUNTIME-NOTICES")

    def local_archive_with(self, data):
        def alter(f):
            f["libwolf_rt.a"] = data
        return self.pack("wolf-9.9.9", UNIX_TARGETS[0], alter)

    def warned_once_for_local_rust(self, archive):
        code, text = got = tool("archive", "--partial", archive)
        self.passed(got)
        warning = [s for s in text.splitlines() if s.startswith("notices: WARN ")]
        self.assertEqual(len(warning), 1, text)
        self.assertIn(f"notices describe the official release's rustc {RUSTC}", warning[0])
        self.assertIn("this local build uses its own Rust libraries", warning[0])
        self.assertNotIn("REFUSED", text)

    def test_local_archive_with_another_rustc_warns_and_passes(self):
        self.warned_once_for_local_rust(self.local_archive_with(ar(objects(UNIX), body(rustc="f" * 40))))

    def test_local_archive_with_an_unlisted_object_warns_and_passes(self):
        self.warned_once_for_local_rust(self.local_archive_with(ar(objects(UNIX) + ["floatuntixf.c.o"], body())))

    def test_local_rust_advisory_can_be_deferred_separately_from_pass(self):
        archive = self.local_archive_with(ar(objects(UNIX), body(rustc="f" * 40)))
        env = dict(os.environ)
        env.pop("WOLF_NOTICES_REQUIRE", None)
        run = subprocess.run([sys.executable, "-I", str(TOOL), "archive", "--partial", str(archive)],
                             capture_output=True, text=True, env=env)
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertTrue(run.stdout.startswith("notices: PASS archive:"), run.stdout)
        self.assertNotIn("WARN", run.stdout)
        warning, = run.stderr.splitlines()
        self.assertTrue(warning.startswith("notices: WARN "), run.stderr)

    def test_required_archive_with_another_rustc_refuses(self):
        archive = self.local_archive_with(ar(objects(UNIX), body(rustc="f" * 40)))
        self.refused(tool("archive", "--partial", archive, require="1"), "was built by rustc", "f" * 40)
        self.refused(tool("archive", archive), "was built by rustc")

    def test_required_archive_with_an_unlisted_object_refuses(self):
        archive = self.local_archive_with(ar(objects(UNIX) + ["floatuntixf.c.o"], body()))
        self.refused(tool("archive", "--partial", archive, require="1"), "floatuntixf.c.o", "belongs to no listed part")
        self.refused(tool("archive", archive), "floatuntixf.c.o")

    def test_partial_does_not_allow_a_wrong_local_runtime(self):
        archive = self.local_archive_with(ar(objects([c for c in UNIX if c != "wolf_rt"]), body(rustc="f" * 40)))
        self.refused(tool("archive", "--partial", archive), "lacks the crate wolf_rt")
        invalid = self.local_archive_with(b"not a real archive")
        self.refused(tool("archive", "--partial", invalid), "not an ar archive")

    def test_no_archive_at_all_refuses(self):
        self.refused(tool("archive"), "no archive")

    def test_the_workflows_run_the_checks(self):
        release = (ROOT / ".github/workflows/release.yml").read_text()
        readback = release.split("\n  readback:\n", 1)[1].split("\n  run-gate:\n", 1)[0]
        self.assertIn("python3 -I ci/notices.py archive readback/assets/*.tar.gz", readback)
        dist = release.split("\n  dist:\n", 1)[1].split("\n  dist-musl:\n", 1)[0]
        self.assertIn('WOLF_NOTICES_REQUIRE: "1"', dist)
        self.assertIn("python3 ci/notices-test.py", (ROOT / ".github/workflows/ci.yml").read_text())


if __name__ == "__main__":
    unittest.main(verbosity=2)
