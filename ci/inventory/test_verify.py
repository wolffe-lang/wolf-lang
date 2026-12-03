"""Negative controls for the expected-red recognizer, never real records."""
import importlib.util
import contextlib
import io
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location("inventory_verify", Path(__file__).with_name("verify.py"))
verify = importlib.util.module_from_spec(spec)
spec.loader.exec_module(verify)


class Recognition(unittest.TestCase):
    def dry(self):
        return ("FAIL fs_directory_entry_and_byte_limit_one_past compile\n"
                "error[E0301]: nothing named `fs_dir_cursor_open` is in scope\n")

    def test_exact_named_compile_red(self):
        self.assertFalse(verify.check("dry", self.dry(), 101, "native")[0])

    def test_success_cannot_be_a_red(self):
        self.assertTrue(verify.check("dry", self.dry(), 0, "native")[0])

    def test_other_compile_error_is_rejected(self):
        self.assertTrue(verify.check("dry", self.dry().replace("E0301", "E0001"), 101, "native")[0])

    def test_unknown_builtin_is_rejected(self):
        self.assertTrue(verify.check("dry", self.dry().replace("fs_dir_cursor_open", "unrelated"), 101, "native")[0])

    def test_extra_failure_is_rejected(self):
        self.assertTrue(verify.check("dry", self.dry()+"FAIL fs_unrelated row\n", 101, "native")[0])

    def test_skip_cannot_hide_inside_a_test_prefix(self):
        self.assertTrue(verify.check("dry", self.dry()+"test example ... SKIP reason=missing\n", 101, "native")[0])

    def test_test_executable_compile_failure_is_rejected(self):
        self.assertTrue(verify.check("dry", self.dry()+"could not compile test executable\n", 101, "native")[0])

    def test_surface_requires_every_separate_row(self):
        text="".join(f"FAIL {name} row\n" for name in sorted(verify.SURFACE))
        self.assertFalse(verify.check("surface", text, 101, "static")[0])
        self.assertTrue(verify.check("surface", text.replace(next(iter(verify.SURFACE)), "missing"), 101, "static")[0])

    def test_memory_needs_measured_positive_controls(self):
        text=self.dry().replace("fs_directory_entry_and_byte_limit_one_past", "fs_directory_admission_before_allocation")
        self.assertTrue(verify.check("memory", text, 101, "native-cursor-compile")[0])


    def test_record_requires_each_end_and_footer(self):
        head="1"*40
        text=(f"RECORD repo=wolf-lang head={head} tree={'2'*40} preflight=ok\n"
              "START inventory-memory-posture\nEND inventory-memory-posture exit=0 secs=0\n"
              "START inventory-memory-bootstrap\nEND inventory-memory-bootstrap exit=0 secs=0\n"
              "START inventory-memory-baseline\nFAIL fs_directory_admission_before_allocation expected\n"
              "END inventory-memory-baseline exit=101 secs=1\n"
              "RECORD-END worst=101 steps=3 end=2026-12-03T00:00:00Z\n")
        with tempfile.TemporaryDirectory(dir=os.environ["TMPDIR"]) as td:
            path=Path(td)/"fixture.record"
            with contextlib.redirect_stdout(io.StringIO()):
                path.write_text(text)
                self.assertFalse(verify.record_check("memory", path, head))
                path.write_text(text.replace("END inventory-memory-bootstrap exit=0 secs=0\n", ""))
                self.assertTrue(verify.record_check("memory", path, head))
                path.write_text(text.replace("worst=101", "worst=0"))
                self.assertTrue(verify.record_check("memory", path, head))

    def test_failed_dry_never_starts_recorder(self):
        with tempfile.TemporaryDirectory(dir=os.environ["TMPDIR"]) as td:
            root=Path(td); rig=root/"rig"; rig.mkdir(); out=root/"out"
            audit=root/"audit.sh"; audit.write_text("exit 0\n")
            (rig/"run.sh").write_text('if [ "$1" = dry ]; then exit 7; fi\nexit 0\n')
            recorder=root/"recorder.sh"; recorder.write_text(f'touch "{root}/recorder-ran"\nexit 0\n')
            env=os.environ.copy(); env.update(INVENTORY_RIG_DIR=str(rig), INVENTORY_OUTPUT=str(out),
                INVENTORY_HEAD="1"*40, INVENTORY_AUDIT=str(audit), INVENTORY_RECORDER=str(recorder),
                HOME=str(root), SHELL="/bin/sh")
            result=subprocess.run(["bash", str(Path(__file__).with_name("record.sh")), "red"], env=env, capture_output=True)
            self.assertEqual(result.returncode, 7, result.stderr)
            self.assertFalse((root/"recorder-ran").exists())
            self.assertEqual((out/"driver.exit").read_text().strip(), "7")


if __name__ == "__main__":
    unittest.main()
