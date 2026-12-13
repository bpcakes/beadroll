#!/usr/bin/env python3
"""Compare bead, br and bd on identical synthetic Beads trackers.

Run from a scratch directory outside any checkout or .beads directory. Requires Linux 5.3+
x86-64, Python 3.11+, git, util-linux unshare with user/network/PID namespaces enabled,
and a release bead (BEAD_UNDER_TEST absolute path or ~/.local/bin/bead, as in selected.py).

    python3 /path/to/infra/compare.py --fetch
    python3 /path/to/infra/compare.py

Only --fetch accesses the network. It caches the pinned release archives in --out.
The offline run writes results.jsonl and summary.md there and removes its stores.
Select local, shared or concurrent scenarios with --suites on both commands.
The concurrent suite also needs Python pidfd support and runs Dolt on a private socket.
Use a fresh output directory for each run. Allow many hours and several GB of disk.
For a smoke test, use --sizes 250 --runs 1 --history 1 --session-loops 1 on the second command.
"""

import argparse
from contextlib import contextmanager, nullcontext
import json
import math
import os
from pathlib import Path
import platform
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

if __name__ == "__main__":
    sys.dont_write_bytecode = True

from compare_data import GROUP_SIZE, TREE_ROOT, disagreement, generate, key, loop_task
from compare_concurrent import concurrent
from compare_shared import SESSION, shared
from compare_tools import Tool, fetch, isolated, outside_tracker

SIZES = (250, 2500, 25000)
SUITES = ("local", "shared", "concurrent")
READS = ("ready", "list", "list --all", "show", "blocked", "search", "dep tree")
WRITES = ("create", "claim", "comment", "update", "dep add", "close")


def statistics_for(samples):
    times = sorted(row["wall_ms"] for row in samples)
    return (statistics.median(times), times[math.ceil(.9 * len(times)) - 1],
            statistics.median(row["cpu_ms"] for row in samples), max(row["peak_kib"] for row in samples),
            statistics.median(row["disk_bytes"] for row in samples))


class Report:
    def __init__(self, results, summary, tools, seed, runs):
        self.results = results
        self.summary = summary
        self.tools = tools
        self.runs = runs
        self.turn = 0
        self.machine = dict(seed=seed, started=int(time.time()), os=platform.system(),
                            arch=platform.machine(), cpus=len(os.sched_getaffinity(0)))
        print("# Tracker comparison\n", file=summary)
        print(f"{self.machine['os']} {self.machine['arch']}, {self.machine['cpus']} CPUs, "
              f"seed {seed}, {runs} measured run{'s' if runs != 1 else ''} after one warm-up.\n", file=summary)
        for tool in tools:
            print(f"- {tool.info['version']} (SHA-256 `{tool.info['sha256']}`)", file=summary)
        print("""
Import includes initialization. The agent loop runs ready, claim, show, comment and close.
Reopening the task between loops is outside the timing. Local and shared times sum command costs.
List excludes deferred issues. Search includes closed issues. For ready and blocked,
the answer check accounts for bd treating open epics with unfinished children as ready.
Ratios divide each median by bead's. CPU and allocated disk are medians. Peak is the
maximum RSS from wait4, which includes the small launcher's memory before exec.
""", file=summary)

    def start(self, size, history):
        self.case = dict(size=size, history=history)
        self.samples = {}
        self.skipped = {}
        print(f"{size} issues, {history} prior loops", flush=True)

    def rotate(self, tools=None):
        tools = self.tools if tools is None else tools
        index = self.turn % len(tools)
        self.turn += 1
        return tools[index:] + tools[:index]

    def record(self, action, tool, run, cost, *, disk_bytes=None, **extra):
        if run == 0:
            return
        row = dict(**self.machine, **self.case, **tool.info, scenario=action, run=run,
                   **vars(cost), disk_bytes=tool.disk_bytes() if disk_bytes is None else disk_bytes, **extra)
        self.samples.setdefault(action, {}).setdefault(tool.name, []).append(row)
        print(json.dumps(row), file=self.results, flush=True)

    def skip(self, action, why):
        self.skipped[action] = why
        print(json.dumps(dict(**self.machine, **self.case, scenario=action, not_comparable=why)),
              file=self.results, flush=True)

    def finish(self):
        if not self.samples and not self.skipped:
            return
        print(f"## {self.case['size']:,} issues after {self.case['history']:,} loops\n", file=self.summary)
        for action, why in self.skipped.items():
            print(f"- **{action}** is not comparable. {why}\n", file=self.summary)
        if not self.samples:
            return
        if SESSION in self.samples and SESSION not in self.skipped:
            sessions = self.samples[SESSION]
            count = sessions["bead"][0]["writes"] // 3
            print(f"Each session runs {count} agent loop{'s' if count != 1 else ''}. "
                  "Timing ends when the second clone reads the last closed issue. "
                  "Startup measures the first ready after Git creates the checkout, including any tracker setup. "
                  "Each loop writes a claim, comment and close.\n", file=self.summary)
            print("| Tool | Median remote growth (KiB per 1,000 writes) |\n|---|---:|", file=self.summary)
            for name in sorted(sessions):
                growth = statistics.median(r["remote_bytes"] * 1000 / r["writes"] for r in sessions[name])
                print(f"| {name} | {growth / 1024:.2f} |", file=self.summary)
            print(file=self.summary)
        print("| Command | Tool | Median ms | p90 ms | × bead | CPU ms | Peak MiB | Disk MiB |\n"
              "|---|---|---:|---:|---:|---:|---:|---:|", file=self.summary)
        for action, group in self.samples.items():
            if action in self.skipped:
                continue
            baseline = statistics_for(group["bead"])[0]
            for tool in self.tools:
                median, p90, cpu, peak, disk = statistics_for(group[tool.name])
                print(f"| {action} | {tool.name} | {median:.3f} | {p90:.3f} | {median/baseline:.2f} "
                      f"| {cpu:.3f} | {peak/1024:.2f} | {disk/2**20:.2f} |", file=self.summary)
        print(file=self.summary, flush=True)


def imports(report, source):
    for run in range(report.runs + 1):
        for tool in report.rotate():
            tool.reset()
            print(f"  Import {run}/{report.runs} with {tool.name}", flush=True)
            cost = tool.load(source)
            report.record("import", tool, run, cost)


def reads(report, epics):
    for action in READS:
        for run in range(report.runs + 1):
            answers = {}
            costs = {}
            try:
                for tool in report.rotate():
                    answers[tool.name], costs[tool] = tool.read(action, TREE_ROOT)
            except ValueError as error:
                report.skip(action, str(error))
                break
            why = disagreement(action, answers, epics)
            if action == "list --all" and answers["bead"] != {key(i) for i in range(report.case["size"])}:
                why = "the imported IDs differ from the input"
            if why:
                report.skip(action, why)
                break
            for tool, cost in costs.items():
                report.record(action, tool, run, cost)


def agent_loop(tool, issue):
    result = tool.agent_loop(issue)
    tool.write("reopen", issue)
    return result


def loops(report, epics):
    if "ready" in report.skipped or "show" in report.skipped:
        report.skip("agent loop", "ready or show failed the answer check")
        return
    for run in range(report.runs + 1):
        ready, shown, costs = {}, {}, {}
        issue = loop_task(report.case["size"], run)
        for tool in report.rotate():
            ready[tool.name], shown[tool.name], costs[tool] = agent_loop(tool, issue)
        why = disagreement("ready", ready, epics) or disagreement("show", shown, epics)
        if why:
            report.skip("agent loop", why)
            return
        for tool, cost in costs.items():
            report.record("agent loop", tool, run, cost)


def writes(report):
    for run in range(report.runs + 1):
        for tool in report.rotate():
            issue = f"Local change {run}"
            for action in WRITES:
                output, cost = tool.write(action, issue)
                if action == "create":
                    issue = json.loads(output)["id"]
                report.record(action, tool, run, cost)


@contextmanager
def restore_stores(tools):
    # Keep absolute paths stable for the trackers and Git.
    for tool in tools:
        shutil.copytree(tool.root, tool.root.with_suffix(".seed"))
    try:
        yield
    finally:
        for tool in tools:
            shutil.rmtree(tool.root)
            tool.root.with_suffix(".seed").rename(tool.root)


def scenarios(report, source, size, history, seed, suites, session_loops):
    epics = generate(source, size, seed)
    report.start(size, 0)
    if "local" in suites:
        imports(report, source)
        reads(report, epics)
    else:
        for tool in report.tools:
            tool.reset()
            tool.load(source)
    if "shared" in suites:
        with restore_stores(report.tools) if len(suites) > 1 else nullcontext():
            shared(report, epics, session_loops)
    if "concurrent" in suites:
        with restore_stores(report.tools) if "local" in suites else nullcontext():
            concurrent(report, epics)
    if "local" not in suites:
        report.finish()
        return
    with restore_stores(report.tools) if history else nullcontext():
        loops(report, epics)
        writes(report)
        report.finish()
    if not history:
        return
    for n in range(history):
        if n % 25 == 0:
            print(f"  Building history {n}/{history}", flush=True)
        for tool in report.rotate():
            agent_loop(tool, loop_task(size, n))
    report.start(size, history)
    reads(report, epics)
    loops(report, epics)
    writes(report)
    report.finish()


def benchmark(bead, expect, sizes, seed, runs, history, suites=SUITES, session_loops=3):
    work = Path.cwd()
    tools = [Tool(name, path, work / (name + "-case"), expect) for name, path in
             (("bead", bead), ("br", work / "br"), ("bd", work / "bd"))]
    with ((work.parent / "results.jsonl").open("x") as results,
          (work.parent / "summary.md").open("x") as summary):
        report = Report(results, summary, tools, seed, runs)
        for size in sizes:
            scenarios(report, work / "input.jsonl", size, history, seed, suites, session_loops)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--out", type=Path, default=Path("bead-compare"), help="scratch and reports directory")
    parser.add_argument("--fetch", action="store_true", help="download and verify the release archives, then exit")
    parser.add_argument("--sizes", type=int, nargs="+", choices=SIZES, default=SIZES)
    parser.add_argument("--suites", nargs="+", choices=SUITES, default=SUITES)
    parser.add_argument("--session-loops", type=int, default=3, help="agent loops per shared session (default 3)")
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--runs", type=int, default=20, help="timed repetitions per scenario (default 20)")
    parser.add_argument("--history", type=int, default=1000, help="loops before second measurement (0 skips it)")
    args = parser.parse_args()
    if args.runs < 1 or args.history < 0:
        parser.error("runs must be positive and history cannot be negative")
    if "shared" in args.suites and not 1 <= args.session_loops <= min(args.sizes) // GROUP_SIZE:
        parser.error(f"session loops must fit the available loop tasks (one per {GROUP_SIZE} issues)")
    if sys.platform != "linux" or platform.machine() != "x86_64":
        parser.error("the pinned binaries require Linux x86-64")
    root = args.out.resolve()
    outside_tracker(Path.cwd())
    outside_tracker(root)
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    if args.fetch:
        fetch(root, args.suites)
        return
    if any((root / file).exists() for file in ("results.jsonl", "summary.md")):
        parser.error("reports already exist, choose a fresh --out")
    print(f"Results in {root}", flush=True)
    with tempfile.TemporaryDirectory(dir=root) as work:
        isolated(Path(work), dict(sizes=args.sizes, seed=args.seed, runs=args.runs, history=args.history,
                                  suites=args.suites, session_loops=args.session_loops))


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        sys.exit(str(error))
