#!/usr/bin/env python3
"""ci/fetch-lupin's own rows, stdlib only, with no network: a stand-in `gh` serves a release from a directory."""
import hashlib
import importlib.machinery
import importlib.util
import io
import json
import os
import pathlib
import platform
import stat
import subprocess
import sys
import tarfile
import tempfile
import unittest
import zipfile

ROOT = pathlib.Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "ci/fetch-lupin"
loader = importlib.machinery.SourceFileLoader("fetch_lupin", str(SCRIPT))
fetch = importlib.util.module_from_spec(importlib.util.spec_from_loader("fetch_lupin", loader))
sys.dont_write_bytecode = True
loader.exec_module(fetch)

GH = """#!/usr/bin/env python3
import pathlib, shutil, sys
here = pathlib.Path(__file__).resolve().parent
if sys.argv[2] == "view":
    print((here / "assets.json").read_text())
else:
    name, to = sys.argv[sys.argv.index("--pattern") + 1], sys.argv[sys.argv.index("--dir") + 1]
    shutil.copy(here / name, pathlib.Path(to) / name)
"""


class Pure(unittest.TestCase):
    def test_the_version_is_pairings(self):
        text = (ROOT / "crates/wolf_driver/PAIRING").read_text()
        self.assertRegex(fetch.paired(text), r"^\d+\.\d+\.\d+$")
        with self.assertRaisesRegex(SystemExit, "names no lupin-version"):
            fetch.paired("# lupin-version is told in prose only\n")

    def test_each_hosted_runner_has_an_archive(self):
        for host, name in {
            ("Linux", "x86_64"): "lupin-1.2.3-x86_64-unknown-linux-gnu.tar.gz",
            ("Darwin", "arm64"): "lupin-1.2.3-aarch64-apple-darwin.tar.gz",
            ("Windows", "AMD64"): "lupin-1.2.3-x86_64-pc-windows-msvc.zip",
        }.items():
            self.assertEqual(fetch.asset("1.2.3", *host)[0], name)
        with self.assertRaisesRegex(SystemExit, "publishes nothing for Plan9 vax"):
            fetch.asset("1.2.3", "Plan9", "vax")

    def test_a_zip_with_windows_paths_gives_the_program(self):
        with tempfile.TemporaryDirectory() as d:
            d = pathlib.Path(d)
            with zipfile.ZipFile(d / "a.zip", "w") as z:
                z.writestr("lupin-1.2.3/lupin.exe", b"program")
                z.writestr("lupin-1.2.3/README.md", b"text")
            self.assertEqual(fetch.unpack(d / "a.zip", "lupin.exe", d).read_bytes(), b"program")
            with self.assertRaisesRegex(SystemExit, "holds 0 files named"):
                fetch.unpack(d / "a.zip", "lupin", d)


@unittest.skipIf(platform.system() == "Windows", "the stand-in gh is a script with a #! line")
class Run(unittest.TestCase):
    def fetch(self, spoil=None):
        """The script against a release of one archive; (exit, output, what GITHUB_ENV holds)."""
        version = fetch.paired((ROOT / "crates/wolf_driver/PAIRING").read_text())
        name, _ = fetch.asset(version, platform.system(), platform.machine())
        with tempfile.TemporaryDirectory() as d:
            d = pathlib.Path(d)
            program = b"#!/bin/sh\necho stand-in lupin \"$1\"\n"
            with tarfile.open(d / name, "w:gz") as t:
                info = tarfile.TarInfo(name.removesuffix(".tar.gz") + "/lupin")
                info.size, info.mode = len(program), 0o755
                t.addfile(info, io.BytesIO(program))
            digest = "sha256:" + hashlib.sha256((d / name).read_bytes()).hexdigest()
            assets = [{"name": name, "digest": digest}]
            if spoil == "digest":
                assets[0]["digest"] = "sha256:" + "0" * 64
            elif spoil == "asset":
                assets[0]["name"] = "lupin-for-another-host.tar.gz"
            (d / "assets.json").write_text(json.dumps({"assets": assets}))
            (d / "gh").write_text(GH)
            (d / "gh").chmod(stat.S_IRWXU)
            env = dict(os.environ, PATH=f"{d}{os.pathsep}{os.environ['PATH']}", GITHUB_ENV=str(d / "env"))
            (d / "env").touch()
            r = subprocess.run([sys.executable, str(SCRIPT), str(d / "out")], env=env, capture_output=True, text=True)
            return r.returncode, r.stdout + r.stderr, (d / "env").read_text()

    def test_a_good_release_is_unpacked_and_required(self):
        code, out, env = self.fetch()
        self.assertEqual(code, 0, out)
        self.assertIn("stand-in lupin --version", out)
        self.assertRegex(env, r"^LUPIN=/.*/out/lupin\nWOLF_PAIRING_REQUIRE_SIBLING=1\n$")

    def test_a_wrong_digest_is_refused_and_nothing_is_set(self):
        code, out, env = self.fetch("digest")
        self.assertNotEqual(code, 0, out)
        self.assertIn("REFUSED fetch-lupin", out)
        self.assertNotIn("stand-in lupin", out)
        self.assertEqual(env, "")

    def test_a_release_without_this_hosts_archive_is_refused(self):
        code, out, env = self.fetch("asset")
        self.assertNotEqual(code, 0, out)
        self.assertIn("publishes no lupin-", out)
        self.assertEqual(env, "")


if __name__ == "__main__":
    unittest.main(verbosity=2)
