"""Negative controls for the expected-red recognizer, never real records."""
import importlib.util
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


if __name__ == "__main__":
    unittest.main()
