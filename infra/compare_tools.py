"""Release preparation, process isolation and command adapters for compare.py."""

import hashlib
import json
import os
from copy import copy
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import urllib.request
from dataclasses import dataclass

import selected
from compare_data import SATISFIED, answer

IMPORT_TIMEOUT = 4 * 3600
PREFIX = "cmp"

# Linux amd64 release archives, pinned independently of the download.
RELEASES = {
    "br": ("br 0.7.6", "Dicklesworthstone/beads_rust/releases/download/v0.7.6/br-0.7.6-linux_amd64.tar.gz",
           "56baae2df5e7cc6f6537e05fd5f560192a9d5ceb02659c61b10b9610b45eb3ef"),
    "bd": ("bd version 1.4.0", "gastownhall/beads/releases/download/v1.4.0/beads_1.4.0_linux_amd64.tar.gz",
           "aa15ed0645ad56ccccfb152d636c88877a3b8715c5c0c4a517da72dab0b81c5d"),
    "dolt": ("dolt version 2.8.2", "dolthub/dolt/releases/download/v2.8.2/dolt-linux-amd64.tar.gz",
             "a92c7ea40c2def513bebf505dd9f8a1fb2bb617ba86268f6fb3ea246ced70ce8"),
}


def outside_tracker(path):
    for directory in (path, *path.parents):
        if directory.name == ".beads" or any(os.path.lexists(directory / name) for name in (".git", ".beads")):
            raise ValueError(f"refusing to run inside a git worktree or Beads tracker at {directory}")


def digest(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def verify(path, expected):
    if digest(path) != expected:
        raise ValueError(f"SHA-256 mismatch for {path.name}")


def releases(suites):
    for name, release in RELEASES.items():
        if name != "dolt" or "concurrent" in suites:
            yield name, release


def fetch(root, suites=()):
    for _, (_, url, checksum) in releases(suites):
        archive = root / Path(url).name
        if archive.exists():
            verify(archive, checksum)
            continue
        with tempfile.TemporaryDirectory(dir=root) as staging:
            download = Path(staging) / archive.name
            with urllib.request.urlopen("https://github.com/" + url, timeout=120) as src, download.open("xb") as dst:
                shutil.copyfileobj(src, dst)
            verify(download, checksum)
            download.rename(archive)


def unpack(root, work, suites=()):
    for name, (_, url, checksum) in releases(suites):
        archive = root / Path(url).name
        if not archive.is_file():
            raise ValueError(f"missing {archive.name}, run with --fetch first")
        verify(archive, checksum)
        binary = work / name
        with tarfile.open(archive, "r:gz") as tar:
            member = tar.getmember("dolt-linux-amd64/bin/dolt" if name == "dolt" else name)
            if not member.isfile():
                raise ValueError(f"expected a regular file for {name}")
            with tar.extractfile(member) as src, binary.open("xb") as dst:
                shutil.copyfileobj(src, dst)
        binary.chmod(0o700)


def environment(home):
    home.mkdir(mode=0o700)
    env = dict(PATH=os.defpath, HOME=str(home), USER="agent", LANG="C.UTF-8", TMPDIR=str(home),
               GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull, GIT_TERMINAL_PROMPT="0",
               GIT_AUTHOR_NAME="agent", GIT_COMMITTER_NAME="agent", GIT_AUTHOR_EMAIL="agent@example.invalid",
               GIT_COMMITTER_EMAIL="agent@example.invalid", DO_NOT_TRACK="1",
               BEAD_HOME=str(home / "store"), BEAD_WORKSPACE="compare", BEAD_AGENT="bench", BEAD_THREAD="agent")
    for kind in ("CACHE_HOME", "CONFIG_HOME", "DATA_HOME", "STATE_HOME", "RUNTIME_DIR"):
        folder = home / kind.lower()
        folder.mkdir(mode=0o700)
        env["XDG_" + kind] = str(folder)
    return env


def isolated(work, options):
    """Only the child runs tools. Exiting its PID namespace also kills detached descendants."""
    unpack(work.parent, work, options.get("suites", ()))
    options.update(bead=selected.local_bead(), expect=os.environ.get("BEAD_EXPECT_VERSION"))
    script = """import json, sys
sys.path.insert(0, sys.argv[1])
import compare
compare.benchmark(**json.loads(sys.argv[2]))
"""
    subprocess.run(["unshare", "--user", "--map-current-user", "--net", "--pid", "--fork",
                    "--kill-child", "--mount-proc", sys.executable, "-IB", "-c", script,
                    str(Path(__file__).resolve().parent), json.dumps(options)],
                   stdin=subprocess.DEVNULL, env=environment(work / "home"), cwd=work,
                   check=True, timeout=7 * 86400)


@dataclass
class Cost:
    wall_ms: float
    cpu_ms: float
    peak_kib: int

    def __add__(self, other):
        return Cost(self.wall_ms + other.wall_ms, self.cpu_ms + other.cpu_ms,
                    max(self.peak_kib, other.peak_kib))


ZERO = Cost(0, 0, 0)


class CommandError(RuntimeError):
    def __init__(self, message):
        super().__init__(message)
        text = message.lower()
        if any(s in text for s in ("already_claimed", "already claimed", "already assigned",
                                    "claimed_by_other", "status_conflict", "not_owner")):
            self.kind = "refusal"
        elif any(s in text for s in ("locked", "lock timeout", "lock wait", "database is busy",
                                      "acquire lock", "sqlite_busy", "timed out waiting for lock")):
            self.kind = "lock timeout"
        elif "timeout" in text or "timed out" in text:
            self.kind = "timeout"
        else:
            self.kind = "command failure"


def measure(args, cwd, env, timeout=300):
    runner = Path(__file__).with_name("compare_run.py").resolve()
    with tempfile.TemporaryFile(dir=env["TMPDIR"]) as out:
        fd = out.fileno()
        proc = subprocess.run([sys.executable, "-ISB", runner, str(timeout), str(fd), *args],
                              env=env, cwd=cwd, stdin=subprocess.DEVNULL, capture_output=True,
                              pass_fds=(fd,), timeout=timeout + 5)
        if proc.returncode:
            out.seek(0)
            raise CommandError((proc.stderr[-1024:] + out.read(1024)).decode(errors="replace"))
        wall, cpu, peak = proc.stdout.split()
        out.seek(0)
        return out.read(), Cost(float(wall), float(cpu), int(peak))


class Tool:
    def __init__(self, name, binary, root, expect=None):
        self.name = name
        self.binary = str(binary)
        self.root = root
        self.repo = root / "repo"
        self.remote = None
        self.actor = None
        self.server_data = None
        root.mkdir()
        self.env = environment(root / "home")
        version, _ = measure([self.binary, "--version"], root, self.env, timeout=60)
        version = version.decode().splitlines()[0]
        self.info = dict(tool=name, version=version, sha256=digest(Path(binary)))
        if name == "bead":
            problem = selected.verdict(dict(path=binary, **self.info), expect)
            if problem:
                raise ValueError(problem)
        elif version.split(" (")[0] != RELEASES[name][0]:
            raise ValueError(f"wrong {name} version: {version}")

    def reset(self):
        shutil.rmtree(self.root)
        self.repo.mkdir(parents=True)
        self.env = environment(self.root / "home")
        subprocess.run(["git", "init", "-q", "-b", "bench"], env=self.env, cwd=self.repo, check=True, timeout=60)

    def at(self, repo, env=None):
        other = copy(self)
        other.repo = repo
        if env is not None:
            other.env = env
        return other

    def git(self, *args):
        git = shutil.which("git", path=self.env["PATH"])
        if not git:
            raise RuntimeError("git is required")
        return measure([git, *map(str, args)], self.repo, self.env, timeout=IMPORT_TIMEOUT)[1]

    def disk_bytes(self):
        store = Path(self.env["BEAD_HOME"]) if self.name == "bead" else self.repo / ".beads"
        roots = [store] if self.server_data is None else [store, self.server_data]
        return sum(path.stat().st_blocks * 512 for root in roots for path in root.rglob("*"))

    def run(self, *args, timeout=300):
        actor = ["--actor", self.actor] if self.actor and self.name != "bead" else []
        return measure([self.binary, *args, *actor, "--json"], self.repo, self.env, timeout=timeout)

    def init_bd(self, *args):
        return self.run("init", "--prefix", PREFIX, "--non-interactive", "--skip-hooks", "--skip-agents", *args)[1]

    def load(self, source):
        prefix = ["--prefix", PREFIX]
        if self.name == "bead":
            return self.run("init", *prefix, "--import", str(source), "--offline", timeout=IMPORT_TIMEOUT)[1]
        if self.name == "bd":
            return self.init_bd() + self.run("import", str(source), timeout=IMPORT_TIMEOUT)[1]
        _, init = self.run("init", *prefix)
        shutil.copyfile(source, self.repo / ".beads/issues.jsonl")
        return init + self.run("sync", "--import-only", timeout=IMPORT_TIMEOUT)[1]

    def show(self, issue):
        flags = ["--include-comments"] if self.name == "bd" else []
        raw, cost = self.run("show", issue, *flags)
        row, = json.loads(raw)
        if row["id"] != issue:
            raise ValueError(f"{self.name} showed the wrong issue")
        return row, cost

    def read(self, action, issue):
        unlimited = ["--limit", "0"]
        # br and bd include deferred issues by default. Match bead's active list explicitly.
        statuses = {"bead": [], "br": ["-s", "open", "-s", "in_progress", "-s", "blocked"],
                    "bd": ["-s", "open,in_progress,blocked"]}
        args = {
            "ready": ["ready", *unlimited],
            "list": ["list", *statuses[self.name], *unlimited],
            "list --all": ["list", "--all", *unlimited],
            "blocked": ["blocked"] + (unlimited if self.name == "br" else []),
            "search": ["search", "widget"] + ([] if self.name == "bd" else ["--all"])
                      + ([] if self.name == "bead" else unlimited),
            "dep tree": ["dep", "tree", issue],
        }
        try:
            if action == "show":
                row, cost = self.show(issue)
                return answer(action, [row]), cost
            raw, cost = self.run(*args[action])
            return answer(action, json.loads(raw)), cost
        except (KeyError, TypeError, ValueError) as error:
            raise ValueError(f"{self.name} returned an invalid {action} answer") from error

    def write(self, action, issue, *, comment="Checked the change"):
        args = {
            "create": ["create", issue, "--type", "task", "--priority", "2"],
            "claim": ["claim", issue] if self.name == "bead" else ["update", issue, "--claim"],
            "comment": ["comments", "add", issue, comment],
            "update": ["update", issue, "--priority", "1"],
            "dep add": ["dep", "add", issue, SATISFIED],
            "close": ["close", issue],
            "reopen": ["reopen", issue],
        }
        if self.name == "bead" and self.remote is None:
            args[action].append("--offline")
        return self.run(*args[action])

    def agent_loop(self, issue, comment="Checked the change"):
        ids, ready = self.read("ready", issue)
        if issue not in ids:
            raise ValueError(f"{self.name} did not list the loop task as ready")
        _, claim = self.write("claim", issue)
        fields, show = self.read("show", issue)
        _, added = self.write("comment", issue, comment=comment)
        _, close = self.write("close", issue)
        return ids, fields, ready + claim + show + added + close
