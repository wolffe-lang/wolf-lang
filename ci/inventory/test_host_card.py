"""Mocked host placement/gate controls, never real container or engine evidence."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
HOST = HERE / "host-card.sh"
WORKER = HERE / "container-user.sh"
IMAGE = "efae9a9e6fd8234a866c11e35ad7e973fa65ab53eee149a03795143d39e667dc"
RED = "705028935a55f531a40d1220eb537b2add7bab2d"
RIG = "1" * 40


class Placement(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(dir=os.environ["TMPDIR"])
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.home = self.root / "home"
        self.home.mkdir()
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.transfer = self.root / "transfer"
        self.transfer.mkdir()
        self.job = self.home / "lanes/dw09/job"
        self.log = self.root / "calls.jsonl"
        self.env = os.environ.copy()
        self.env.update(HOME=str(self.home), SHELL="/bin/sh", CALLS=str(self.log),
                        PATH=str(self.bin) + os.pathsep + os.environ["PATH"],
                        TEST_IMAGE=IMAGE, TEST_RED=RED, TEST_RIG=RIG,
                        TEST_FREE="90000000", PODMAN=str(self.bin / "podman"),
                        AUDIT=str(self.bin / "audit"))
        (self.transfer / "heads.env").write_text(
            f"REPO_URL=https://github.com/wolffe-lang/wolf-lang\nRED_HEAD={RED}\n"
            f"RIG_HEAD={RIG}\nIMAGE_ID={IMAGE}\n"
            "LOCK_SHA256=47a5f8ae7b38fe159e44afd1d38bded1d2a3c28fbb8107ea2cf8f859b38c4284\n")
        # SHA256 of b'fixture lock\n'; no source checkout is represented as real.
        import hashlib
        text = (self.transfer / "heads.env").read_text()
        text = text.replace("47a5f8ae7b38fe159e44afd1d38bded1d2a3c28fbb8107ea2cf8f859b38c4284",
                            hashlib.sha256(b"fixture lock\n").hexdigest())
        (self.transfer / "heads.env").write_text(text)
        (self.transfer / "source.bundle").write_bytes(b"mock bundle, never imported by real git\n")
        (self.transfer / "transfer.json").write_text("{}\n")
        common = f"#!{sys.executable}\nimport json,os,pathlib,sys\nargs=sys.argv[1:]\nwith open(os.environ['CALLS'],'a') as f:f.write(json.dumps([pathlib.Path(sys.argv[0]).name,args])+'\\n')\n"
        self.executable("audit", '#!/bin/bash\nexit "${TEST_AUDIT_RC:-0}"\n')
        self.executable("id", common + "print('1000')\n")
        self.executable("df", common + "print('Filesystem 1024-blocks Used Available Capacity Mounted on\\nmock 100000000 100 '+os.environ['TEST_FREE']+' 1% /')\n")
        self.executable("podman", common + """
if args[0:2]==['image','inspect']:
 print('sha256:'+os.environ['TEST_IMAGE'])
elif args[0]=='run':
 sys.exit(int(os.environ.get('TEST_RUN_RC','0')))
else: sys.exit(89)
""")
        self.executable("flock", common + "assert args[0]=='-w' and args[1]=='21600'\nos.execvp(args[3],args[3:])\n")
        self.executable("git", common + """
if args[0]=='clone':
 p=pathlib.Path(args[-1]);p.mkdir(parents=True);(p/'Cargo.lock').write_bytes(b'fixture lock\\n')
elif args[0]=='-C':
 p=pathlib.Path(args[1]); cmd=args[2:]
 if cmd[0]=='rev-parse':
  print(('2'*40) if cmd[-1]=='HEAD^{tree}' else os.environ.get('TEST_WRONG_HEAD',os.environ['TEST_RED'] if p.name=='wolf-lang' else os.environ['TEST_RIG']))
 elif cmd[:2]==['remote','get-url']: print('https://github.com/wolffe-lang/wolf-lang')
 elif cmd[0] not in ['checkout','remote','status']: sys.exit(88)
else:sys.exit(87)
""")

    def executable(self, name, text):
        path = self.bin / name
        path.write_text(text)
        path.chmod(0o755)

    def calls(self, name=None):
        rows = [json.loads(s) for s in self.log.read_text().splitlines()] if self.log.exists() else []
        return [a for n, a in rows if name is None or n == name]

    def run_host(self, kind="red", job=None, **env):
        self.assertTrue(HOST.is_file(), "missing host-card.sh")
        self.env.update(env)
        result = subprocess.run(["/bin/bash", str(HOST), str(self.transfer), str(job or self.job), kind],
                                env=self.env, capture_output=True, text=True)
        self.assertTrue(result.stdout or result.stderr or result.returncode == 0)
        return result

    def marker(self, status):
        self.assertTrue((self.job / "out/launcher.pid").read_text().strip().isdigit())
        self.assertEqual((self.job / "out/launcher.exit").read_text().strip(), str(status))

    def test_invalid_kind_keeps_refusal_marker(self):
        self.assertEqual(self.run_host("green").returncode, 64)
        self.marker(64)
        self.assertFalse(self.calls("podman"))

    def test_failed_manifest_never_inspects_or_runs(self):
        self.assertEqual(self.run_host(TEST_AUDIT_RC="7").returncode, 7)
        self.marker(7)
        self.assertFalse(self.calls("podman"))

    def test_image_is_checked_by_exact_id(self):
        self.assertEqual(self.run_host(TEST_IMAGE="0" * 64).returncode, 75)
        self.marker(75)
        self.assertEqual(self.calls("podman"), [["image", "inspect", "--format", "{{.Id}}", "sha256:" + IMAGE]])
        self.assertFalse(self.calls("flock"))

    def test_disk_floor_stops_before_locks(self):
        self.assertEqual(self.run_host(TEST_FREE="36700159").returncode, 75)
        self.marker(75)
        self.assertFalse(self.calls("flock"))
        self.assertFalse(self.calls("git"))

    def test_wrong_checkout_head_is_refused(self):
        self.assertEqual(self.run_host(TEST_WRONG_HEAD="0" * 40).returncode, 75)
        self.marker(75)
        self.assertFalse(any(a[0] == "run" for a in self.calls("podman")))

    def test_red_owns_A_locks_and_explicit_container_flags(self):
        result = self.run_host()
        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        self.marker(0)
        self.assertEqual([Path(a[2]).name for a in self.calls("flock")], ["hasu-block-A.lock", "hasu-A.lock"])
        args = self.calls("podman")[-1]
        self.assertEqual(args[0], "run")
        for flag, value in [("--memory", "12g"), ("--memory-swap", "12g"),
                            ("--pids-limit", "16384"), ("--ulimit", "nproc=32768:32768")]:
            self.assertEqual(args[args.index(flag) + 1], value)
        self.assertIn("--init", args)
        self.assertIn("--pull=never", args)
        self.assertIn("--userns=keep-id", args)
        self.assertFalse(any(a.startswith("--cpuset") or a.startswith("--pid") and a != "--pids-limit" for a in args))
        self.assertIn(str(self.job / "work") + ":/work:rw", args)
        self.assertIn(str(self.transfer) + ":/input:ro", args)
        self.assertEqual(args[-1], "red")

    def test_memory_takes_the_light_lock_too(self):
        result = self.run_host("memory")
        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        self.marker(0)
        self.assertEqual([Path(a[2]).name for a in self.calls("flock")],
                         ["hasu-block-A.lock", "hasu-A.lock", "hasu-A-light.lock"])

    def test_container_failure_preserves_exit(self):
        self.assertEqual(self.run_host(TEST_RUN_RC="23").returncode, 23)
        self.marker(23)

    def test_existing_job_never_overwrites_old_evidence(self):
        self.job.mkdir(parents=True)
        old = self.job / "sentinel"
        old.write_text("preserve\n")
        result = self.run_host()
        self.assertEqual(result.returncode, 75)
        self.assertEqual(old.read_text(), "preserve\n")
        self.assertFalse((self.job / "out").exists())
        exits = list((self.home / "lanes/dw09/launcher-attempts").glob("*/launcher.exit"))
        self.assertEqual(len(exits), 1)
        self.assertEqual(exits[0].read_text().strip(), "75")

    def test_out_of_scope_job_uses_safe_refusal_evidence(self):
        outside = self.root / "outside"
        self.assertEqual(self.run_host(job=outside).returncode, 75)
        self.assertFalse(outside.exists())
        exits = list((self.home / "lanes/dw09/launcher-attempts").glob("*/launcher.exit"))
        self.assertEqual(len(exits), 1)
        self.assertEqual(exits[0].read_text().strip(), "75")

    def test_symlink_escape_is_refused(self):
        base = self.home / "lanes/dw09"
        base.mkdir(parents=True)
        outside = self.root / "outside"
        outside.mkdir()
        (base / "escape").symlink_to(outside, target_is_directory=True)
        self.assertEqual(self.run_host(job=base / "escape/job").returncode, 75)
        self.assertFalse((outside / "job").exists())


class DryGate(unittest.TestCase):
    def exercise(self, failed="", record_status=0):
        self.assertTrue(WORKER.is_file(), "missing container-user.sh")
        with tempfile.TemporaryDirectory(dir=os.environ["TMPDIR"]) as td:
            root = Path(td)
            engine = root / "engine"
            engine.mkdir()
            rig = root / "rig"
            rig.mkdir()
            out = root / "out"
            out.mkdir()
            log = root / "calls"
            (rig / "run.sh").write_text('printf "%s\\n" "$1" >> "$CALLS"\n[ "$1" != "$FAIL_PHASE" ] || exit 7\n')
            (rig / "record.sh").write_text('echo "record:$1" >> "$CALLS"\nexit "$RECORD_STATUS"\n')
            env = os.environ.copy()
            env.update(HOME=str(root), SHELL="/bin/sh", CALLS=str(log), FAIL_PHASE=failed,
                       RECORD_STATUS=str(record_status), INVENTORY_OUTPUT=str(out))
            result = subprocess.run(["/bin/bash", str(WORKER), str(engine), str(rig), "red", str(out)],
                                    env=env, capture_output=True, text=True)
            return result, log.read_text().splitlines()

    def test_real_dry_precedes_recorder(self):
        result, calls = self.exercise()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(calls, ["preflight", "bootstrap", "dry", "record:red"])
        self.assertIn("END standalone-real-engine-dry exit=0", result.stdout)

    def test_each_failed_dry_prerequisite_blocks_recording(self):
        for phase, expected in [("preflight", ["preflight"]),
                                ("bootstrap", ["preflight", "bootstrap"]),
                                ("dry", ["preflight", "bootstrap", "dry"])]:
            with self.subTest(phase=phase):
                result, calls = self.exercise(failed=phase)
                self.assertEqual(result.returncode, 7, result.stderr)
                self.assertEqual(calls, expected)
                self.assertIn("END standalone-real-engine-dry exit=7", result.stdout)

    def test_record_failure_cannot_be_hidden(self):
        result, calls = self.exercise(record_status=29)
        self.assertEqual(result.returncode, 29)
        self.assertEqual(calls[-1], "record:red")


class ContainerContract(unittest.TestCase):
    def test_taskset_mapping_reads_actual_cpus_without_cpuset_flags(self):
        text = (HERE / "root-entry.sh").read_text()
        self.assertIn('command -v taskset.real || command -v taskset', text)
        self.assertIn('"$TASKSET" -pc 0-5 1', text)
        self.assertIn('"$TASKSET" -pc 0-5 $$', text)
        self.assertIn('/proc/self/status', text)
        self.assertIn('export INVENTORY_CPUS="$actual_cpus"', text)
        self.assertNotIn('--cpuset', text)

    def test_foreign_init_and_ordinary_worker_use_scratch_environment(self):
        text = (HERE / "root-entry.sh").read_text()
        self.assertIn('[ "$EUID" = 0 ]', text)
        self.assertIn('[ "$INVENTORY_ROLE_UID" != 0 ]', text)
        self.assertIn('setpriv --bounding-set=-sys_chroot', text)
        self.assertIn('HOME=/work/home CARGO_HOME=/work/cargo-home TMPDIR=/work/tmp', text)
        self.assertIn('CARGO_BUILD_JOBS=2', text)
        self.assertIn('as_user /bin/bash --noprofile --norc /input/container-user.sh', text)
        self.assertNotIn('rustup component add', text)
        self.assertNotIn('rustup target add', text)


if __name__ == "__main__":
    unittest.main()
