#!/usr/bin/env python3
"""Real-data compatibility check (from the first independent audit): every Beads export under
~/Documents/*/.beads/issues.jsonl is imported into a fresh scratch tracker, exported again, loaded by
`br` and fed to `bv`; readiness is compared with br's. Reads the exports only; bead/br/bv run in
scratch repositories with no remotes. Writes results.json under --out. The bead it runs, and the preflight
record of it before any data is written, are infra/selected.py's: the one BEAD_UNDER_TEST names (an absolute
path), else the installed one."""
import argparse, json, os, pathlib, shutil, subprocess, tempfile
import environment
import selected
from records import canonical
P=pathlib.Path
parser=argparse.ArgumentParser();parser.add_argument('--out', help='where results.json goes (default: a new scratch directory)');parser.add_argument('--documents',default=os.path.expanduser('~/Documents'));args=parser.parse_args()
# a scratch directory of its own only when --out names none: a default made at parse time was made either way
root=P(args.out) if args.out else P(tempfile.mkdtemp(prefix='bead-compat-real-'));root.mkdir(parents=True,exist_ok=True)
bead=selected.local_bead();selected.preflight(bead)
br=shutil.which('br') or os.path.expanduser('~/.local/bin/br');bv=shutil.which('bv') or os.path.expanduser('~/.local/bin/bv')
env=environment.scrubbed('BEADS','BV_','BD_')  # br's and bv's own as well
env.update(BEAD_HOME=str(root/'bead-home'), BEAD_AGENT='audit', BEAD_THREAD='audit-compat',XDG_CACHE_HOME=str(root/'cache'),BV_NO_CACHE='1',BV_OUTPUT_FORMAT='json')
# seconds a bead, br or bv command on one tracker may take: one longer is hung, and the check stops on it
TIMEOUT=60
def run(command,cwd,extra=None):
 return subprocess.run(command,cwd=cwd,env={**env,**(extra or {})},capture_output=True,text=True,timeout=TIMEOUT)
def parse(p):return json.loads(p.stdout)
def canon(listed):
 return sorted(map(canonical,listed),key=lambda r:r['id'])
def keys(p):
 x=parse(p)
 if isinstance(x,dict):x=x.get('issues',x.get('blocked',[]))
 return sorted(i['id'] for i in x)
summary=[]
for src in sorted(P(args.documents).glob('*/.beads/issues.jsonl')):
 name=src.parent.parent.name;case=root/name;case.mkdir(exist_ok=True)
 records=[json.loads(l) for l in src.read_text().splitlines() if l.strip()]
 r=run(['git','init','-q',str(case)],root);assert r.returncode==0,r.stderr
 extra={'BEAD_WORKSPACE':'compat-'+name}
 # README's migration step as written: bead takes the prefix the records share, and br is given it
 r=run([bead,'init','--import',str(src),'--json'],case,extra)
 row={'name':name,'records':len(records),'bead_import_rc':r.returncode}
 if r.returncode:row['bead_error']=r.stderr
 else:
  prefix=json.loads(r.stdout)['prefix']
  output=run([bead,'export'],case,extra);exported=[json.loads(l) for l in output.stdout.splitlines() if l.strip()]
  row['roundtrip_equal']=canon(records)==canon(exported)
  if not row['roundtrip_equal']:
   row['differences']=[{'id':a['id'],'fields':[k for k in a.keys()|b.keys() if a.get(k)!=b.get(k)]}for a,b in zip(canon(records),canon(exported)) if a!=b]
  (case/'bead-export.jsonl').write_text(output.stdout)
  bead_ready=run([bead,'ready','--json'],case,extra);bead_blocked=run([bead,'blocked','--json'],case,extra)
  init=run([br,'init','--prefix',prefix,'--json'],case);row['br_init_rc']=init.returncode
  (case/'.beads/issues.jsonl').write_bytes(src.read_bytes())
  imp=run([br,'sync','--import-only','--json'],case);row['br_source_import_rc']=imp.returncode
  if imp.returncode:row['br_source_error']=imp.stderr
  else:
   ready=run([br,'ready','--limit','0','--json'],case);blocked=run([br,'blocked','--limit','0','--json'],case)  # both default to 50
   row['ready_equal']=keys(ready)==keys(bead_ready);row['blocked_equal']=keys(blocked)==keys(bead_blocked)
   row['ready_counts']=[len(keys(ready)),len(keys(bead_ready))];row['blocked_counts']=[len(keys(blocked)),len(keys(bead_blocked))]
   if not row['ready_equal']:row['ready_differences']={'br_only':sorted(set(keys(ready))-set(keys(bead_ready))),'bead_only':sorted(set(keys(bead_ready))-set(keys(ready)))}
   if not row['blocked_equal']:row['blocked_differences']={'br_only':sorted(set(keys(blocked))-set(keys(bead_blocked))),'bead_only':sorted(set(keys(bead_blocked))-set(keys(blocked)))}
  if imp.returncode:
   (case/'.beads/issues.jsonl').write_text(output.stdout)
   eximp=run([br,'sync','--import-only','--json'],case);row['br_bead_export_import_rc']=eximp.returncode;row['br_bead_export_error']=eximp.stderr
  (case/'.beads/issues.jsonl').write_text(output.stdout)
  row['bv']={}
  for mode in ('triage','plan','insights'):
   p=run([bv,'--robot-'+mode,'--no-cache'],case)
   try: json.loads(p.stdout);valid=True
   except ValueError:valid=False
   row['bv'][mode]={'rc':p.returncode,'valid_json':valid}
   if p.returncode:row['bv'][mode]['error']=p.stderr
 summary.append(row);(root/'results.json').write_text(json.dumps(summary,indent=2));print(json.dumps(row),flush=True)
print(json.dumps({'trackers':len(summary),'records':sum(r['records']for r in summary),'roundtrip_equal':sum(r.get('roundtrip_equal',False)for r in summary),'br_loadable':sum(r.get('br_source_import_rc')==0 for r in summary)}),flush=True)
