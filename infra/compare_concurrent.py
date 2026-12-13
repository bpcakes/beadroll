"""Simultaneous agent loops, a separate race for one claim, and checks of acknowledged writes."""

from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from dataclasses import dataclass, field
import json
import math
import statistics
import subprocess
import threading
import time

from compare_data import disagreement, key, loop_task
from compare_server import server_tracker
from compare_shared import connect, worktree
from compare_tools import CommandError, Cost, ZERO

COUNTS = (2, 4, 8)


def workers(stack, tool):
    actors = []
    for i in range(max(COUNTS)):
        name = f"worker-{i}"
        if tool.name == "br":
            agent = tool.at(tool.repo)
        else:
            agent = stack.enter_context(worktree(tool, tool.root / name))
        agent.env = dict(tool.env, BEAD_THREAD=name)
        agent.actor = name
        actors.append(agent)
    return actors


@dataclass
class Attempt:
    actor: str
    issue: str
    marker: str
    writes: set = field(default_factory=set)
    error: str = ""
    elapsed_ms: float = 0
    cost: Cost = field(default_factory=lambda: ZERO)


def owns(actor, row):
    assignee = row.get("assignee") or ""
    return assignee == actor or assignee.startswith(f"bench:{actor}@")


def attempt(agent, issue, marker, barrier, ready, active):
    result = Attempt(agent.actor, issue, marker)
    barrier.wait(timeout=60)
    start = time.monotonic_ns()
    try:
        # The separate claim race stops at the claim, so no winner releases it early.
        if marker:
            ids, result.cost = agent.read("ready", issue)
            if issue not in ids or ids - active != ready - active:
                raise ValueError("unexpected ready set")
        _, cost = agent.write("claim", issue)
        result.writes.add("claim")
        result.cost += cost
        if marker:
            row, cost = agent.show(issue)
            result.cost += cost
            if row["status"] != "in_progress" or not owns(agent.actor, row):
                raise ValueError("unexpected claim owner")
            for action in ("comment", "close"):
                _, cost = agent.write(action, issue, comment=marker)
                result.writes.add(action)
                result.cost += cost
    except CommandError as error:
        result.error = error.kind
    except subprocess.TimeoutExpired:
        result.error = "timeout"
    except (ValueError, KeyError, TypeError):
        result.error = "answer mismatch"
    result.elapsed_ms = (time.monotonic_ns() - start) / 1e6
    return result


def launch(pool, agents, issues, markers, ready):
    barrier = threading.Barrier(len(agents))
    active = set(issues)
    pending = [pool.submit(attempt, agent, issue, marker, barrier, ready, active)
               for agent, issue, marker in zip(agents, issues, markers, strict=True)]
    return [task.result() for task in pending]


def audit(attempts, rows):
    lost = 0
    holders = {}
    for trial in attempts:
        row = rows[trial.issue]
        if "claim" in trial.writes:
            holders.setdefault(trial.issue, set()).add(trial.actor)
            if not owns(trial.actor, row) or row["status"] not in ("in_progress", "closed"):
                lost += 1
        if "comment" in trial.writes and not any(c["text"] == trial.marker for c in row.get("comments", [])):
            lost += 1
        if "close" in trial.writes and row["status"] != "closed":
            lost += 1
    return lost, sum(len(actors) > 1 for actors in holders.values())


def reset(agents, rows):
    for issue, row in rows.items():
        actor = next((agent for agent in agents if owns(agent.actor, row)), agents[0])
        if row["status"] == "closed":
            actor.write("reopen", issue)
        elif row["status"] == "in_progress":
            if actor.name == "bead":
                actor.run("release", issue)
            else:
                actor.run("update", issue, "--status", "open", "--assignee", "")


def batch(pool, tool, actors, ready, size, run):
    count = len(actors)
    issues = [loop_task(size, n) for n in range(count)]
    markers = [f"Batch {count} run {run} by {agent.actor}" for agent in actors]
    loops = launch(pool, actors, issues, markers, ready)
    contested = loop_task(size, max(COUNTS))
    race = launch(pool, actors, [contested] * count, [""] * count, ready)
    rows = {issue: tool.show(issue)[0] for issue in (*issues, contested)}
    lost, duplicate = audit(loops + race, rows)
    reset(actors, rows)
    return dict(agents=count, run=run, wall_ms=max(t.elapsed_ms for t in loops),
                loop_ms=[t.elapsed_ms for t in loops if not t.error],
                cpu_ms=sum(t.cost.cpu_ms for t in loops), peak_kib=max(t.cost.peak_kib for t in loops),
                errors=Counter(t.error for t in loops if t.error),
                race_errors=Counter(t.error for t in race if t.error),
                writes=sum(len(t.writes) for t in loops + race), lost_writes=lost,
                duplicate_claims=duplicate, disk_bytes=tool.disk_bytes())


def error_counts(rows, key):
    counts = sum((Counter(row[key]) for row in rows), Counter())
    return ", ".join(f"{name} × {n}" for name, n in sorted(counts.items())) or "0"


def table(summary, size, server, samples):
    print(f"## Concurrent agents on {size:,} issues\n", file=summary)
    print(f"bd-server uses {server['server_version']} (SHA-256 `{server['server_sha256']}`). "
          "It starts from a private copy of the imported bd database. "
          "bead publishes to a local bare remote. Both bd modes use worktrees, as does bead. "
          "br uses one checkout.\n", file=summary)
    print("Agents start together on distinct ready tasks. Throughput counts successful loops per elapsed "
          "batch second. Percentiles use successful loops including client launch time. "
          "All agents then try to claim one more issue. A single winner means the other claims should be "
          "refused. The audit checks acknowledged writes from both stages. "
          "Raw CPU and peak memory figures cover loop clients only.\n",
          file=summary)
    print("| Agents | Tool | Loops/s | p50 ms | p95 ms | Loop errors | Race errors | Writes | Lost | "
          "Double claims |\n|---:|---|---:|---:|---:|---|---|---:|---:|---:|", file=summary)
    for (count, name), rows in sorted(samples.items()):
        durations = sorted(ms for row in rows for ms in row["loop_ms"])
        throughput = 1000 * len(durations) / sum(row["wall_ms"] for row in rows)
        p50 = f"{statistics.median(durations):.2f}" if durations else "—"
        p95 = f"{durations[math.ceil(.95 * len(durations)) - 1]:.2f}" if durations else "—"
        totals = [sum(row[key] for row in rows) for key in ("writes", "lost_writes", "duplicate_claims")]
        print(f"| {count} | {name} | {throughput:.2f} | {p50} | {p95} | {error_counts(rows, 'errors')} "
              f"| {error_counts(rows, 'race_errors')} | {totals[0]} | {totals[1]} | {totals[2]} |", file=summary)
    print(file=summary, flush=True)


def concurrent(report, epics):
    size = report.case["size"]
    samples = {}
    print("  Preparing concurrent worktrees and Dolt server", flush=True)
    with ExitStack() as stack:
        embedded = next(t for t in report.tools if t.name == "bd")
        server = stack.enter_context(server_tracker(embedded))
        if server.read("list --all", loop_task(size, 0))[0] != {key(i) for i in range(size)}:
            report.skip("concurrency", "bd-server issue IDs differ from the input")
            return
        tools = [connect(t) if t.name == "bead" else t for t in report.tools] + [server]
        actors = {t: workers(stack, t) for t in tools}
        ready = {t: t.read("ready", loop_task(size, 0))[0] for t in tools}
        answers = {t.info["tool"]: ids for t, ids in ready.items()}
        why = disagreement("ready", answers, epics)
        if why or answers["bd"] != answers["bd-server"]:
            report.skip("concurrency", why or "bd and bd-server disagree on ready")
            return
        pool = stack.enter_context(ThreadPoolExecutor(max_workers=max(COUNTS)))
        for count in COUNTS:
            for run in range(report.runs + 1):
                print(f"  {count} agents, batch {run}/{report.runs}", flush=True)
                for tool in report.rotate(tools):
                    trial = batch(pool, tool, actors[tool][:count], ready[tool], size, run)
                    if run:
                        row = dict(**report.machine, **report.case, **tool.info, scenario="concurrent", **trial)
                        samples.setdefault((count, row["tool"]), []).append(row)
                        print(json.dumps(row), file=report.results, flush=True)
    table(report.summary, size, server.info, samples)
