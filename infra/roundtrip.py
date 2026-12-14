"""Import every local Beads export into a scratch store and export it again; records must come back identical.
Reads ~/Documents/*/.beads/issues.jsonl only; writes nothing outside the scratch store: RT_HOME, kept, or else a
store of the run's own, made empty and removed when it ends. The bead it runs, and
the preflight record of it before any data is written, are infra/selected.py's: the one BEAD_UNDER_TEST names
(an absolute path), else the installed one."""
import atexit, glob, json, os, shutil, subprocess, sys, tempfile, time
import environment
import selected
from records import canonical
BEAD = selected.local_bead()
# seconds a bead run may take: one longer than this is hung, not slow, and the driver stops on it
TIMEOUT = 600
selected.preflight(BEAD)
# a store of this run's own unless RT_HOME names one: a store reused from a run before would import every
# tracker on top of what that run left, a round trip of nothing it claims to test
HOME = os.environ.get("RT_HOME")
if not HOME:
    HOME = tempfile.mkdtemp(prefix="bead-roundtrip-")
    atexit.register(shutil.rmtree, HOME, ignore_errors=True)
env = environment.scrubbed()
env.update(BEAD_HOME=HOME, BEAD_AGENT="human")
total = same = 0; diffs = []; rows = []; failed = False
for path in sorted(glob.glob(os.path.expanduser("~/Documents/*/.beads/issues.jsonl"))):
    repo = path.split("/")[-3]
    if not os.path.isdir(os.path.dirname(os.path.dirname(path)) + "/.git"): continue
    with open(path, encoding="utf-8") as source:
        src = [json.loads(l) for l in source if l.strip()]
    if not src: continue
    e = dict(env, BEAD_WORKSPACE="rt-" + repo)
    t = time.time()
    p = subprocess.run([BEAD, "init", "--prefix", "x", "--import", path, "--offline", "--json"], env=e, capture_output=True, text=True, timeout=TIMEOUT)
    t_imp = time.time() - t
    if p.returncode: failed = True; print(repo, "IMPORT FAILED", p.stderr[:300]); continue
    t = time.time(); out = subprocess.run([BEAD, "export"], env=e, capture_output=True, text=True, timeout=TIMEOUT); t_exp = time.time() - t
    if out.returncode: failed = True; print(repo, "EXPORT FAILED", out.stderr[:300]); continue
    got = {r["id"]: r for r in map(json.loads, out.stdout.splitlines())}
    ok = 0
    for rec in src:
        total += 1
        a, b = canonical(rec), canonical(got.get(rec["id"], {}))
        if a == b: ok += 1; same += 1
        elif len(diffs) < 12:
            keys = sorted(k for k in set(a) | set(b) if a.get(k) != b.get(k))
            diffs.append((repo, rec["id"], keys, {k: (str(a.get(k))[:70], str(b.get(k))[:70]) for k in keys[:2]}))
    t = time.time(); ready = subprocess.run([BEAD, "ready", "--json"], env=e, capture_output=True, text=True, timeout=TIMEOUT); t_ready = time.time() - t
    if ready.returncode: failed = True; print(repo, "READY FAILED", ready.stderr[:300])
    seg = glob.glob(os.path.join(env["BEAD_HOME"], f"rt-{repo}/events/*/*.jsonl"))
    rows.append((repo, len(src), ok, round(t_imp*1000), round(t_exp*1000), round(t_ready*1000), sum(os.path.getsize(s) for s in seg)//1024, os.path.getsize(path)//1024))
print(f"{'tracker':30s} issues  identical  import_ms export_ms ready_ms  journal_KB  beads_KB")
for r in rows: print(f"{r[0]:30s} {r[1]:5d}  {r[2]:5d}      {r[3]:6d}  {r[4]:6d}  {r[5]:6d}   {r[6]:7d}  {r[7]:7d}")
print(f"\nTOTAL {same}/{total} records identical after import -> export (ignoring source_repo_path)")
for d in diffs: print("DIFF", d)
sys.exit(1 if failed or same != total else 0)
