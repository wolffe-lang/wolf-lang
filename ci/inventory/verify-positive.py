#!/usr/bin/env python3
"""Accept complete successful engine rows only; memory bounds are recomputed."""
import importlib.util
from pathlib import Path
import re
import sys

spec=importlib.util.spec_from_file_location('inventory_baseline_sets',Path(__file__).with_name('verify.py'))
baseline=importlib.util.module_from_spec(spec);spec.loader.exec_module(baseline)
SURFACE=baseline.SURFACE
CONTROLS=baseline.CONTROLS
DRIVER=baseline.DRIVER|{'fs_existing_info_metadata_truth'}
MEMORY='fs_directory_admission_before_allocation'


def check(mode,text,status,tier):
    errors=[]
    if status!=0:errors.append(f'positive cargo exit={status}')
    if re.search(r'\b(?:FAIL|SKIP|CARRY)(?:\s|:)|error\[E\d+\]|could not compile',text):errors.append('failure/skip/carry/compile error in positive output')
    expected={'surface':SURFACE,'controls':CONTROLS,'driver':DRIVER,'dry':{'fs_directory_entry_and_byte_limit_one_past'},'memory':{MEMORY}}[mode]
    rows=set(re.findall(r'\bPASS ((?:fs_|inventory_)\w+)',text))
    if rows!=expected:errors.append('PASS-set difference '+str(sorted(rows^expected)))
    count={'surface':12,'controls':15,'driver':10,'dry':1,'memory':1}[mode]
    if not re.search(rf'test result: ok\. {count} passed; 0 failed;',text):errors.append(f'missing successful {count}-test result')
    if mode=='driver' and f'PASS fs_existing_info_metadata_truth tiers={tier}' not in text:errors.append('selected language tier not witnessed')
    if mode=='memory':
        matches=re.findall(r'REPORT '+MEMORY+r' (base|legacy|admit) (native|release) n=(2000|40000) VmHWM=(\d+) KiB',text)
        peaks={(stem,lane,int(n)):int(value) for stem,lane,n,value in matches}
        if len(matches)!=12 or len(peaks)!=12:errors.append('missing/duplicate measured VmHWM rows')
        else:
            for lane in ['native','release']:
                grown=max(0,peaks['legacy',lane,40000]-peaks['legacy',lane,2000])
                admitted=max(0,peaks['admit',lane,40000]-peaks['admit',lane,2000])
                over=max(0,peaks['admit',lane,40000]-peaks['base',lane,40000])
                if grown<4096 or admitted>512 or over>1024:errors.append(f'{lane} bounds listing={grown} cursor={admitted} over-base={over}')
                if f'{lane}: the whole listing grew {grown} KiB from 2000 to 40000 entries' not in text:errors.append(f'{lane} whole-list report differs from peaks')
                if f'{lane}: listing +{grown} KiB, cursor +{admitted} KiB (+{over} over base)' not in text:errors.append(f'{lane} final comparison differs from peaks')
        if 'PASS '+MEMORY+' native release' not in text:errors.append('both native/release memory completion absent')
    return errors


def steps(kind):
    if kind=='red':
        return [('inventory-positive-posture',None,None),('inventory-positive-bootstrap',None,None),
                ('inventory-positive-surface','surface','static'),('inventory-positive-runtime-controls','controls','wolf_rt'),
                ('inventory-positive-checked-controls','controls','wolf_mem'),('inventory-positive-native','driver','native'),
                ('inventory-positive-release','driver','release'),('inventory-positive-checked','driver','checked')]
    if kind=='memory':return [('inventory-positive-memory-posture',None,None),('inventory-positive-memory-bootstrap',None,None),('inventory-positive-memory-bounds','memory','native-release')]
    raise ValueError('unknown card kind')


def record_check(kind,text,head):
    errors=[];required=steps(kind)
    first=text.splitlines()[0] if text.splitlines() else ''
    if not first.startswith(f'RECORD repo=wolf-lang head={head} ') or ' preflight=ok' not in first:errors.append('wrong head/repo or failed heavy preflight')
    if re.findall(r'^END (\S+) exit=(\d+) secs=\S+$',text,re.M)!=[(name,'0') for name,_,_ in required]:errors.append('missing/extra/reordered/nonzero END')
    if re.findall(r'^START (\S+)$',text,re.M)!=[name for name,_,_ in required]:errors.append('missing/extra/reordered START')
    if re.search(r'\b(?:SKIP|CARRY)(?:\s|:)',text):errors.append('skip/carry in fresh positive record')
    if not re.search(rf'^RECORD-END worst=0 steps={len(required)} end=\S+$',text,re.M):errors.append('wrong/missing footer')
    for name,mode,tier in required:
        if mode is None:continue
        block=re.search(rf'^START {name}\n(.*?)^END {name} exit=',text,re.M|re.S)
        if block is None:errors.append('missing block '+name)
        else:errors.extend(name+': '+e for e in check(mode,block[1],0,tier))
    return errors


def main():
    if len(sys.argv)==5 and sys.argv[1]=='--record':
        kind,path,head=sys.argv[2:]; errors=record_check(kind,Path(path).read_text(),head)
        for e in errors:print('INVALID-POSITIVE-RECORD '+e)
        if not errors:print(f'POSITIVE-RECORD exact kind={kind} steps={len(steps(kind))} head={head}')
        return bool(errors)
    if len(sys.argv)!=5:raise SystemExit('usage: verify-positive.py MODE LOG EXIT TIER')
    mode,path,status,tier=sys.argv[1:];errors=check(mode,Path(path).read_text(),int(status),tier)
    for e in errors:print('INVALID-POSITIVE '+e)
    if not errors:print(f'POSITIVE-STEP exact mode={mode} tier={tier} cargo_exit=0')
    return bool(errors)


if __name__=='__main__':sys.exit(main())
