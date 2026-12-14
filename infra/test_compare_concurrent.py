"""Simulate successful, lost and contended writes without a tracker or a Dolt installation."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, nullcontext, redirect_stdout
import io
import json
import os
from pathlib import Path
import sys
import tempfile
import threading
from types import SimpleNamespace
import unittest
from unittest import mock

from compare_concurrent import Attempt, audit, batch, concurrent, table, workers
from compare_data import loop_task
from compare_server import server, server_tracker
from compare_tools import CommandError, Cost, Tool, releases

UNIT = Cost(1, 1, 1)


class Tracker:
    def __init__(self):
        self.rows = {loop_task(250, n): dict(status="open", comments=[]) for n in range(10)}
        self.lock = threading.Lock()
        self.start = threading.Barrier(2)

    def disk_bytes(self):
        return 42

    def show(self, issue):
        return self.rows[issue], UNIT


class Actor:
    name = "br"

    def __init__(self, tracker, actor):
        self.tracker = tracker
        self.actor = actor

    def read(self, action, issue):
        self.tracker.start.wait(timeout=5)
        return set(self.tracker.rows), UNIT

    def show(self, issue):
        return self.tracker.show(issue)

    def write(self, action, issue, comment=""):
        with self.tracker.lock:
            row = self.tracker.rows[issue]
            if action == "claim":
                if row["status"] != "open":
                    raise CommandError("already assigned")
                row.update(status="in_progress", assignee=self.actor)
            elif action == "comment":
                row["comments"].append(dict(text=comment))
            elif action == "close":
                row["status"] = "closed"
            elif action == "reopen":
                row["status"] = "open"
            else:
                raise AssertionError(action)
        return b"", UNIT

    def run(self, action, issue, *args):
        self.tracker.rows[issue].update(status="open", assignee="")


class Concurrency(unittest.TestCase):
    def test_loops_overlap_and_claim_refusals_do_not_distort_loop_times(self):
        tracker = Tracker()
        agents = [Actor(tracker, name) for name in ("first", "second")]
        with ThreadPoolExecutor(max_workers=2) as pool:
            result = batch(pool, tracker, agents, set(tracker.rows), 250, 1)
        self.assertEqual(len(result["loop_ms"]), 2)
        self.assertEqual(result["cpu_ms"], 10)
        self.assertEqual(result["errors"], {})
        self.assertEqual(result["race_errors"], {"refusal": 1})
        self.assertEqual(result["writes"], 7)
        self.assertEqual(result["duplicate_claims"], 0)
        self.assertEqual(result["lost_writes"], 0)
        self.assertTrue(all(row["status"] == "open" for row in tracker.rows.values()))

    def test_counts_only_acknowledged_writes_and_distinct_holders_per_issue(self):
        attempts = [
            Attempt("a", "task", "first", {"claim", "comment", "close"}),
            Attempt("b", "task", "second", {"claim", "comment"}, error="timeout"),
            Attempt("c", "task", "", error="refusal"),
            Attempt("a", "other", "", {"claim"}),
        ]
        rows = {"task": dict(assignee="b", status="in_progress", comments=[dict(text="second")]),
                "other": dict(assignee="bench:a@1234abcd", status="in_progress")}
        self.assertEqual(audit(attempts, rows), (3, 1))
        self.assertEqual(audit(attempts[1:], rows), (0, 0))

    def test_separate_actor_identities_share_one_store(self):
        with ExitStack() as stack:
            tool = Tool.__new__(Tool)
            tool.name, tool.env, tool.repo = "br", {"HOME": "private"}, Path("repo")
            agents = workers(stack, tool)
            self.assertEqual(len({t.actor for t in agents}), 8)
            self.assertEqual({t.repo for t in agents}, {tool.repo})
            self.assertEqual(tool.env, {"HOME": "private"})
            with mock.patch("compare_tools.measure", return_value=(b"{}", UNIT)) as measure:
                agents[0].binary = "br"
                agents[0].run("ready")
                self.assertIn(agents[0].actor, measure.call_args.args[0])

    def test_errors_are_classified_without_issue_content(self):
        for message, kind in [("database is locked", "lock timeout"), ("ALREADY_CLAIMED", "refusal"),
                              ("already claimed by someone", "refusal"), ("timed out", "timeout"),
                              ("arbitrary issue title", "command failure")]:
            self.assertEqual(CommandError(message).kind, kind)

    def test_summary_has_percentiles_throughput_error_and_integrity_counts(self):
        out = io.StringIO()
        data = dict(wall_ms=1000, loop_ms=[10, 20], errors={}, race_errors={"refusal": 1},
                    writes=7, lost_writes=2, duplicate_claims=1)
        table(out, 250, {"server_version": "stub", "server_sha256": "test"},
              {(2, "bd"): [data], (4, "br"): [dict(data, loop_ms=[], errors={"lock timeout": 4})]})
        self.assertIn("| 2 | bd | 2.00 | 15.00 | 20.00 | 0 | refusal × 1 | 7 | 2 | 1 |", out.getvalue())
        self.assertIn("| 4 | br | 0.00 | — | — | lock timeout × 4 |", out.getvalue())

    def test_server_is_pinned_only_for_the_concurrent_suite(self):
        self.assertNotIn("dolt", dict(releases(["local", "shared"])))
        self.assertIn("dolt", dict(releases(["concurrent"])))

    def test_server_joins_a_private_copy_of_the_import_without_reimporting(self):
        with tempfile.TemporaryDirectory() as temporary:
            work = Path(temporary)
            for name in ("bd", "dolt"):
                (work / name).write_bytes(name.encode())
            root = work / "embedded"
            embedded = SimpleNamespace(root=root, repo=root / "repo", binary=str(work / "bd"))
            store = embedded.repo / ".beads"
            database = store / "embeddeddolt/cmp"
            database.mkdir(parents=True)
            (database / "contents").write_bytes(b"seed")
            (store / "metadata.json").write_text('{"project_id":"original"}')

            def measure(args, cwd, env, timeout):
                if args[1] == "--version":
                    return b"bd version 1.4.0", UNIT
                self.assertEqual(args[1], "init")
                self.assertEqual(args[args.index("--database") + 1], "cmp")
                self.assertIn("--server", args)
                address = args[args.index("--server-socket") + 1]
                self.assertEqual(address, env["BEADS_DOLT_SERVER_SOCKET"])
                (cwd / ".beads").mkdir()
                metadata = dict(project_id=project, dolt_mode="server", dolt_server_socket=address)
                (cwd / ".beads/metadata.json").write_text(json.dumps(metadata))
                return b"{}", UNIT

            with (mock.patch("compare_tools.measure", measure), mock.patch("compare_tools.subprocess.run"),
                  mock.patch("compare_server.server", side_effect=lambda *args: nullcontext()),
                  mock.patch("compare_server.measure", return_value=(b"dolt version 2.8.2", UNIT))):
                project = "original"
                with server_tracker(embedded) as tool:
                    contents = tool.server_data / "cmp/contents"
                    self.assertEqual(contents.read_bytes(), b"seed")
                    contents.write_bytes(b"server write")
                    self.assertEqual((database / "contents").read_bytes(), b"seed")
                self.assertFalse(contents.exists())
                project = "other"
                with self.assertRaisesRegex(ValueError, "imported tracker"), server_tracker(embedded):
                    self.fail("joined a different tracker")
                (store / "metadata.json").write_text("{}")
                with self.assertRaisesRegex(ValueError, "no project ID"), server_tracker(embedded):
                    self.fail("joined a tracker with no project ID")

    def test_server_with_missing_ids_is_rejected_before_timing(self):
        report = mock.Mock(case={"size": 250}, tools=[SimpleNamespace(name="bd")])
        tracker = mock.Mock()
        tracker.read.return_value = (set(), UNIT)
        with (mock.patch("compare_concurrent.server_tracker", return_value=nullcontext(tracker)),
              redirect_stdout(io.StringIO())):
            concurrent(report, set())
        report.skip.assert_called_once_with("concurrency", "bd-server issue IDs differ from the input")

    @unittest.skipUnless(sys.platform == "linux", "the server uses Linux pidfds")
    def test_server_is_reaped_on_a_failed_measurement(self):
        with tempfile.TemporaryDirectory() as root:
            directory = Path(root)
            binary = directory / "stub"
            address = directory / "s"
            binary.write_text(f"""#!{sys.executable}
import os, signal, socket
from pathlib import Path
Path({str(directory / 'pid')!r}).write_text(str(os.getpid()))
listener = socket.socket(socket.AF_UNIX)
listener.bind({str(address)!r})
listener.listen()
signal.pause()
""")
            binary.chmod(0o700)
            with self.assertRaisesRegex(ValueError, "measurement"), server(binary, directory, address, {}):
                raise ValueError("measurement")
            with self.assertRaises(ChildProcessError):
                os.waitpid(int((directory / "pid").read_text()), os.WNOHANG)


if __name__ == "__main__":
    unittest.main()
