"""Measure publishing through scratch bare repositories and joining them from clean checkouts."""

from contextlib import contextmanager
from pathlib import Path
import tempfile

from compare_data import disagreement, loop_task
from compare_tools import IMPORT_TIMEOUT, ZERO, environment

SESSION = "shared session"
WORKTREE = "new worktree"
CLONE = "fresh clone"
BRANCH = "refs/heads/bench"


def publish(tool):
    if tool.name == "bead":
        return ZERO  # The online writes already published.
    if tool.name == "bd":
        return tool.run("dolt", "push", "--yes", timeout=IMPORT_TIMEOUT)[1]
    _, cost = tool.run("sync", "--flush-only")
    cost += tool.git("add", "--", ".beads")
    cost += tool.git("commit", "-qm", "Share tracker")
    return cost + tool.git("push", "origin", f"HEAD:{BRANCH}")


def connect(tool):
    sender = tool.at(tool.repo)
    sender.remote = tool.root / "remote.git"
    sender.git("init", "--bare", "-q", "-b", "bench", sender.remote)
    sender.git("remote", "add", "origin", sender.remote)
    # Dolt requires an existing Git branch before its first push.
    sender.git("commit", "--allow-empty", "-qm", "Initialize benchmark checkout")
    sender.git("push", "origin", f"HEAD:{BRANCH}")
    if sender.name == "bead":
        sender.run("sync", timeout=IMPORT_TIMEOUT)
    else:
        publish(sender)
    if sender.name == "bd":
        sender.git("push", "origin", f"HEAD:{BRANCH}")
    return sender


def receive(tool):
    if tool.name == "bead":
        return tool.run("sync", timeout=IMPORT_TIMEOUT)[1]
    if tool.name == "bd":
        return tool.run("dolt", "pull", timeout=IMPORT_TIMEOUT)[1]
    cost = tool.git("pull", "--ff-only", "origin", BRANCH)
    return cost + tool.run("sync", "--import-only", timeout=IMPORT_TIMEOUT)[1]


def join(tool):
    args = {"bead": ["init"], "bd": ["bootstrap", "--yes"], "br": ["sync", "--import-only"]}
    return tool.run(*args[tool.name], timeout=IMPORT_TIMEOUT)[1]


@contextmanager
def worktree(tool, path):
    tool.git("worktree", "add", "--detach", path, "HEAD")
    try:
        yield tool.at(path)
    finally:
        tool.git("worktree", "remove", "--force", path)


def remote_bytes(path):
    return sum(file.stat().st_size for file in path.rglob("*") if file.is_file())


def session(sender, peer, issues, run):
    before = remote_bytes(sender.remote)
    cost = ZERO
    checks = []
    marker = f"Session {run} complete"
    for issue in issues:
        ready, shown, loop = sender.agent_loop(issue, marker)
        checks.extend([("ready", ready), ("show", shown)])
        cost += loop
    cost += publish(sender)
    cost += receive(peer)
    last, seen = peer.read("show", issues[-1])
    cost += seen
    growth = remote_bytes(sender.remote) - before
    for issue in issues:
        original, _ = sender.read("show", issue)
        replica = last if issue == issues[-1] else peer.read("show", issue)[0]
        if original != replica or replica["status"] != "closed" or marker not in replica["comments"]:
            raise ValueError(f"{sender.name} did not reproduce the closed issue and comment in its second clone")
    ready, _ = sender.read("ready", issues[0])
    if peer.read("ready", issues[0])[0] != ready:
        raise ValueError(f"{sender.name} returned different ready lists in the two clones")
    return cost, growth, checks


def sample(sender, issues, run):
    with tempfile.TemporaryDirectory(dir=sender.root) as scratch:
        path = Path(scratch)
        expected, _ = sender.read("ready", issues[0])
        with worktree(sender, path / "worktree") as linked:
            ready, startup = linked.read("ready", issues[0])
            worktree_disk = sender.disk_bytes()
            if sender.name == "br" and (linked.repo / ".beads/beads.db").exists():
                worktree_disk = linked.disk_bytes()
        sender.git("clone", "--no-local", sender.remote, path / "clone")
        peer = sender.at(path / "clone", environment(path / "home"))
        setup = join(peer)
        cloned, first = peer.read("ready", issues[0])
        clone_disk = peer.disk_bytes()
        if ready != expected or cloned != expected:
            raise ValueError(f"{sender.name} returned different ready lists on startup")
        cost, growth, checks = session(sender, peer, issues, run)
        samples = {WORKTREE: (startup, worktree_disk), CLONE: (setup + first, clone_disk),
                   SESSION: (cost, sender.disk_bytes())}
        return samples, growth, checks


def shared(report, epics, count):
    size = report.case["size"]
    issues = [loop_task(size, n) for n in range(count)]
    senders = {tool.name: connect(tool) for tool in report.tools}
    for run in range(report.runs + 1):
        print(f"  Shared session {run}/{report.runs}", flush=True)
        results = {}
        try:
            for tool in report.rotate():
                results[tool.name] = sample(senders[tool.name], issues, run)
            for index, (action, _) in enumerate(results["bead"][2]):
                answers = {name: checks[index][1] for name, (_, _, checks) in results.items()}
                why = disagreement(action, answers, epics)
                if why:
                    raise ValueError(f"{action} failed the shared session check. {why}")
        except ValueError as error:
            for action in (WORKTREE, CLONE, SESSION):
                report.skip(action, str(error))
            return
        for name, (costs, growth, _) in results.items():
            sender = senders[name]
            for action, (cost, disk) in costs.items():
                extra = dict(remote_bytes=growth, writes=3 * count) if action == SESSION else {}
                report.record(action, sender, run, cost, disk_bytes=disk, **extra)
            if run < report.runs:
                for issue in issues:
                    sender.write("reopen", issue)
                publish(sender)
