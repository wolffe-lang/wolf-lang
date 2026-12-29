#!/usr/bin/env python3
"""Nightly workspace coverage needs the same real link inputs as merge CI."""
import contextlib
import importlib.util
import io
import json
import pathlib
import subprocess
import tempfile
import unittest

CI = pathlib.Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("verify_each", CI / "verify-each.py")
verify_each = importlib.util.module_from_spec(spec)
spec.loader.exec_module(verify_each)

# A stand-in compiler. The entry's text says how it misbehaves when the
# checks after every pass are on.
WOLF = """#!/bin/sh
for a; do case $a in *.lu) entry=$a;; esac; out=$a; done
how=$(cat "$entry")
[ "$how" != refused ] || { echo 'error: no' >&2; exit 2; }
echo ir > "$out"
[ "$WOLF_VERIFY_EACH_PASS" = 1 ] || exit 0
case $how in
    slow) printf 'wolf build: still in WIR lowering of a (30 s)\\nwolf build: still in midend/licm of a.b (60 s)\\nwolf build: finished release in 91.000s\\n' >&2;;
    ir) echo other > "$out";;
    warns) echo 'warning: new' >&2;;
    stops) rm "$out"; echo 'internal error: stale answer' >&2; exit 101;;
esac
"""


class Nightly(unittest.TestCase):
    def test_property_sweep_keeps_real_linker_coverage(self):
        text = (pathlib.Path(__file__).resolve().parent.parent /
                ".github/workflows/nightly.yml").read_text()
        job = text.split("  proptest-large:\n", 1)[1].split("  fuzz-long:\n", 1)[0]
        steps = ["rustup target add x86_64-unknown-linux-musl", "ci/fetch-entry-bundle", "cargo xtask dist-rt --target x86_64-unknown-linux-musl",
                 "WOLF_STATIC_ENTRY_MUSL_RT=", "ci/fetch-test-link-bundle",
                 "ci/build-test-ligature", "cargo test --workspace"]
        positions = [job.index(step) for step in steps]
        self.assertEqual(positions, sorted(positions))
        self.assertIn("run: rustup target add x86_64-unknown-linux-musl", job)
        self.assertNotIn("--skip", job)

    def test_dispatch_can_select_only_one_job(self):
        text = (pathlib.Path(__file__).resolve().parent.parent /
                ".github/workflows/nightly.yml").read_text()
        self.assertIn("options: [all, proptest-large, fuzz-long, fmt-fuzz-long, verify-each, bench-full]", text)
        for job in ["proptest-large", "fuzz-long", "fmt-fuzz-long", "verify-each", "bench-full"]:
            block = text.split(f"  {job}:\n", 1)[1].split("    runs-on:", 1)[0]
            self.assertIn(f"inputs.jobs == '{job}'", block)
            self.assertIn("github.event_name == 'schedule'", block)
            self.assertIn("inputs.jobs == 'all'", block)

    def test_the_program_list_is_pinned_and_public(self):
        plan = json.loads((CI / "verify-each.json").read_text())
        sources = [plan["std"]] + plan["programs"] + [b for p in plan["programs"] for b in p.get("beside", {}).values()]
        for s in sources:
            self.assertRegex(s["repository"], r"^https://github\.com/wolffe-lang/[a-z-]+$")
            self.assertRegex(s["rev"], r"^[0-9a-f]{40}$")
        names = [p["name"] for p in plan["programs"]]
        self.assertEqual(len(names), len(set(names)))
        self.assertTrue(all(p["entries"] for p in plan["programs"]))

    def run_checked(self, how):
        """verify-each over one program whose only entry misbehaves as `how`."""
        with tempfile.TemporaryDirectory() as d:
            d = pathlib.Path(d)
            wolf = d / "wolf"
            wolf.write_text(WOLF)
            wolf.chmod(0o755)
            revs = {}
            for name in ("std", "program"):
                repo = d / "from" / name
                repo.mkdir(parents=True)
                (repo / "main.lu").write_text(how)
                git = ["git", "-C", str(repo), "-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"]
                for args in (["init", "-q"], ["add", "."], ["commit", "-qm", "x"]):
                    subprocess.run(git + args, check=True)
                revs[name] = subprocess.run(git + ["rev-parse", "HEAD"], check=True, capture_output=True, text=True).stdout.strip()
            plan = d / "list.json"
            at = lambda n: {"repository": str(d / "from" / n), "rev": revs[n]}
            plan.write_text(json.dumps({"std": at("std"), "programs": [dict(at("program"), name="p", entries=["main.lu"])]}))
            kept, verify_each.LIST = verify_each.LIST, plan
            said = io.StringIO()
            try:
                with contextlib.redirect_stdout(said):
                    code = verify_each.main(["--wolf", str(wolf), "--work", str(d / "work")])
            finally:
                verify_each.LIST = kept
            return int(code), said.getvalue()

    def test_two_builds_that_agree_pass(self):
        for how in ("same", "slow"):
            code, said = self.run_checked(how)
            self.assertEqual(code, 0, said)
            self.assertIn("PASS p main.lu", said)
            self.assertIn("verify-each: 1 entries, 0 failed", said)

    def test_any_difference_fails_and_says_which(self):
        for how, reason in (("ir", "the LLVM IR differs"), ("warns", "warning: new"), ("stops", "internal error: stale answer"),
                            ("refused", "the plain build answered 2")):
            code, said = self.run_checked(how)
            self.assertEqual(code, 1, how)
            self.assertIn("FAIL p main.lu", said)
            self.assertIn(reason, said)


if __name__ == "__main__":
    unittest.main()
