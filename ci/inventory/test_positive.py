"""Synthetic recognizer/gate controls, never positive engine or memory evidence."""
import importlib.util
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

HERE=Path(__file__).resolve().parent


def load(name):
    path=HERE/name
    if not path.is_file(): raise AssertionError('missing '+name)
    spec=importlib.util.spec_from_file_location(name.replace('.','_'),path)
    module=importlib.util.module_from_spec(spec);spec.loader.exec_module(module)
    return module


class Recognition(unittest.TestCase):
    def setUp(self): self.v=load('verify-positive.py')
    def driver(self):
        return ''.join('PASS '+n+' tiers=checked\n' for n in sorted(self.v.DRIVER))+'test result: ok. 10 passed; 0 failed; 1 filtered out\n'
    def memory(self):
        rows=[]
        for stem,small,large in [('base',1000,1000),('legacy',2000,7000),('admit',1100,1100)]:
            for tier in ['native','release']:
                for n,peak in [(2000,small),(40000,large)]:rows.append(f'REPORT fs_directory_admission_before_allocation {stem} {tier} n={n} VmHWM={peak} KiB\n')
        for tier in ['native','release']:
            rows.append(f'REPORT fs_directory_admission_before_allocation {tier}: the whole listing grew 5000 KiB from 2000 to 40000 entries\n')
            rows.append(f'REPORT fs_directory_admission_before_allocation {tier}: listing +5000 KiB, cursor +0 KiB (+100 over base)\n')
        return ''.join(rows)+'PASS fs_directory_admission_before_allocation native release\ntest result: ok. 1 passed; 0 failed;\n'
    def test_complete_driver_is_accepted(self): self.assertFalse(self.v.check('driver',self.driver(),0,'checked'))
    def test_nonzero_is_never_positive(self): self.assertTrue(self.v.check('driver',self.driver(),101,'checked'))
    def test_missing_row_is_rejected(self): self.assertTrue(self.v.check('driver',self.driver().replace('PASS fs_cursor_raw_names','absent'),0,'checked'))
    def test_skip_hidden_in_test_prefix_is_rejected(self): self.assertTrue(self.v.check('driver',self.driver()+'test x ... SKIP reason=fixture\n',0,'checked'))
    def test_wrong_selected_tier_is_rejected(self): self.assertTrue(self.v.check('driver',self.driver(),0,'native'))
    def test_compile_error_is_rejected(self): self.assertTrue(self.v.check('driver',self.driver()+'error[E0301]: missing\n',0,'checked'))
    def test_zero_tests_are_rejected(self): self.assertTrue(self.v.check('driver',self.driver().replace('10 passed','0 passed'),0,'checked'))
    def test_memory_requires_all_measurements(self): self.assertFalse(self.v.check('memory',self.memory(),0,'native-release'))
    def test_missing_cursor_peak_is_rejected(self): self.assertTrue(self.v.check('memory',self.memory().replace('admit release n=40000 VmHWM=1100','missing release n=40000 VmHWM=1100'),0,'native-release'))
    def test_small_legacy_positive_control_is_rejected(self): self.assertTrue(self.v.check('memory',self.memory().replace('legacy native n=40000 VmHWM=7000','legacy native n=40000 VmHWM=2100'),0,'native-release'))
    def test_cursor_growth_over_512_is_rejected(self): self.assertTrue(self.v.check('memory',self.memory().replace('admit native n=40000 VmHWM=1100','admit native n=40000 VmHWM=1700'),0,'native-release'))
    def test_cursor_over_baseline_1024_is_rejected(self): self.assertTrue(self.v.check('memory',self.memory().replace('admit native n=2000 VmHWM=1100','admit native n=2000 VmHWM=2100').replace('admit native n=40000 VmHWM=1100','admit native n=40000 VmHWM=2100'),0,'native-release'))
    def test_record_requires_every_step_and_footer(self):
        head='1'*40
        text=f'RECORD repo=wolf-lang head={head} tree={"2"*40} preflight=ok\n'
        for name,mode,tier in self.v.steps('memory'):
            body=self.memory() if mode=='memory' else 'POSTURE uid=1000\n'
            text+=f'START {name}\n'+body+f'END {name} exit=0 secs=1\n'
        text+='RECORD-END worst=0 steps=3 end=2026-12-04T00:00:00Z\n'
        self.assertFalse(self.v.record_check('memory',text,head))
        self.assertTrue(self.v.record_check('memory',text.replace('END inventory-positive-memory-bootstrap exit=0 secs=1\n',''),head))
        self.assertTrue(self.v.record_check('memory',text.replace('worst=0','worst=101'),head))


class Gate(unittest.TestCase):
    def exercise(self,failed=''):
        worker=HERE/'container-user-positive.sh'
        self.assertTrue(worker.is_file(),'missing container-user-positive.sh')
        with tempfile.TemporaryDirectory(dir=os.environ['TMPDIR']) as td:
            root=Path(td);rig=root/'rig';rig.mkdir();engine=root/'engine';engine.mkdir();out=root/'out';out.mkdir();calls=root/'calls'
            (rig/'run-positive.sh').write_text('echo "$1" >> "$CALLS"\n[ "$1" != "$FAIL_PHASE" ] || exit 7\n')
            (rig/'record-positive.sh').write_text('echo "record:$1" >> "$CALLS"\n')
            env=os.environ.copy();env.update(HOME=str(root),SHELL='/bin/sh',CALLS=str(calls),FAIL_PHASE=failed)
            result=subprocess.run(['/bin/bash',str(worker),str(engine),str(rig),'red',str(out)],env=env,capture_output=True,text=True)
            return result,calls.read_text().splitlines()
    def test_positive_dry_precedes_recorder(self):
        result,calls=self.exercise();self.assertEqual(result.returncode,0,result.stderr);self.assertEqual(calls,['preflight','bootstrap','dry','record:red'])
    def test_failed_positive_dry_stops_recording(self):
        for phase in ['preflight','bootstrap','dry']:
            result,calls=self.exercise(phase);self.assertEqual(result.returncode,7,result.stderr);self.assertFalse(any(c.startswith('record:') for c in calls))
    def test_record_gate_also_refuses_a_failed_dry(self):
        with tempfile.TemporaryDirectory(dir=os.environ['TMPDIR']) as td:
            root=Path(td);rig=root/'rig';rig.mkdir();out=root/'out';out.mkdir()
            audit=root/'audit.sh';audit.write_text('exit 0\n')
            (rig/'run-positive.sh').write_text('if [ "$1" = dry ]; then exit 7; fi\nexit 0\n')
            recorder=root/'recorder.sh';recorder.write_text('touch "$RECORDER_MARKER"\n')
            env=os.environ.copy();env.update(HOME=str(root),SHELL='/bin/sh',INVENTORY_RIG_DIR=str(rig),INVENTORY_OUTPUT=str(out),INVENTORY_HEAD='1'*40,INVENTORY_AUDIT=str(audit),INVENTORY_RECORDER=str(recorder),RECORDER_MARKER=str(root/'recorder-started'))
            result=subprocess.run(['/bin/bash',str(HERE/'record-positive.sh'),'red'],env=env,capture_output=True,text=True)
            self.assertEqual(result.returncode,7,result.stderr)
            self.assertFalse((root/'recorder-started').exists())
            self.assertEqual((out/'driver.exit').read_text().strip(),'7')


if __name__=='__main__':unittest.main()
