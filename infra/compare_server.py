"""One private Dolt server for the bd server-mode measurements at one size."""

from contextlib import contextmanager, suppress
import json
import os
from pathlib import Path
import select
import shutil
import signal
import socket
import tempfile
import time

from compare_tools import PREFIX, RELEASES, Tool, digest, measure


@contextmanager
def server(binary, directory, address, env):
    args = [str(binary), "sql-server", "--host=127.0.0.1", f"--socket={address}",
            f"--data-dir={directory}", "--loglevel=error"]
    with (directory / "server.log").open("wb") as log:
        actions = [(os.POSIX_SPAWN_DUP2, log.fileno(), fd) for fd in (1, 2)]
        pid = os.posix_spawn(args[0], args, env, file_actions=actions, setpgroup=0)
    events = select.poll()
    descriptor = None
    try:
        descriptor = os.pidfd_open(pid)
        events.register(descriptor, select.POLLIN)
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline:
            if events.poll(25):
                raise RuntimeError("Dolt exited before accepting connections")
            with socket.socket(socket.AF_UNIX) as probe:
                probe.settimeout(1)
                if probe.connect_ex(str(address)) == 0:
                    break
        else:
            raise TimeoutError("Dolt did not accept connections within 60 seconds")
        yield
        if events.poll(0):
            raise RuntimeError("Dolt exited during measurement")
    finally:
        with suppress(ProcessLookupError):
            os.killpg(pid, signal.SIGTERM)
            if descriptor is None or not events.poll(10000):
                os.killpg(pid, signal.SIGKILL)
        os.waitpid(pid, 0)
        if descriptor is not None:
            os.close(descriptor)


@contextmanager
def server_tracker(embedded):
    work = embedded.root.parent
    store = embedded.repo / ".beads"
    project = json.loads((store / "metadata.json").read_bytes()).get("project_id")
    if not project:
        raise ValueError("the imported bd tracker has no project ID")
    binary = work / "dolt"
    with tempfile.TemporaryDirectory(dir=work) as temporary:
        root = Path(temporary)
        tool = Tool("bd", embedded.binary, root / "tracker")
        tool.reset()
        data = root / "data"
        # A second large import through the server can exceed bd's SQL read timeout.
        shutil.copytree(store / "embeddeddolt" / PREFIX, data / PREFIX)
        # A short path through the worker's cwd also fits AF_UNIX under long scratch paths.
        address = Path("/proc") / str(os.getpid()) / "cwd" / "dolt.sock"
        env = dict(tool.env, DOLT_NO_UPDATE_CHECK="1", DOLT_METRICS_DISABLED="1")
        raw, _ = measure([str(binary), "version"], data, env, timeout=60)
        version = raw.decode().splitlines()[0]
        if version != RELEASES["dolt"][0]:
            raise ValueError(f"wrong Dolt version: {version}")
        tool.info.update(tool="bd-server", server_version=version, server_sha256=digest(binary))
        with server(binary, data, address, env):
            tool.server_data = data
            tool.env["BEADS_DOLT_SERVER_SOCKET"] = str(address)
            tool.init_bd("--server", "--server-socket", str(address), "--database", PREFIX)
            metadata = json.loads((tool.repo / ".beads/metadata.json").read_bytes())
            if (metadata.get("dolt_mode") != "server" or metadata.get("dolt_server_socket") != str(address)
                    or metadata.get("project_id") != project):
                raise ValueError("bd did not join the imported tracker on the private Dolt server")
            yield tool
