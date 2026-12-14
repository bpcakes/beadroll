"""Cross-check publication, checkout isolation and growth accounting without real trackers."""

from contextlib import redirect_stdout
import io
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest import mock

import compare
from compare_data import key
from compare_shared import CLONE, SESSION, WORKTREE, connect, join, publish, receive, sample, session, shared, worktree
from compare_tools import Cost, Tool, ZERO

UNIT = Cost(1, 1, 1)


def stub(name):
    tool = mock.Mock(name=name)
    tool.name = name
    tool.info = dict(tool=name, version="stub", sha256="digest")
    tool.disk_bytes.return_value = 10
    tool.git.return_value = UNIT
    tool.run.return_value = (b"", UNIT)
    return tool


class Sharing(unittest.TestCase):
    def test_git_branch_precedes_dolt_and_the_peer_has_an_independent_home(self):
        tool = stub("bd")
        tool.at.return_value = tool
        tool.read.return_value = ({key(3)}, UNIT)
        with tempfile.TemporaryDirectory() as root:
            tool.root = Path(root)
            connect(tool)
            calls = [(name, args[0]) for name, args, _ in tool.method_calls if name in ("git", "run")]
            self.assertLess(calls.index(("git", "push")), calls.index(("run", "dolt")))
            self.assertEqual(tool.remote.parent, tool.root)
            with mock.patch("compare_shared.session", return_value=(UNIT, 100, [])):
                costs, _, _ = sample(tool, [key(3)], 1)
            self.assertEqual(costs[WORKTREE], (UNIT, 10))
            self.assertEqual(costs[CLONE], (UNIT + UNIT, 10))
            repo, env = tool.at.call_args.args
            self.assertTrue(Path(env["BEAD_HOME"]).is_relative_to(repo.parent))
            self.assertFalse(repo.parent.exists())

    def test_publication_and_join_are_specific_to_the_tool(self):
        bead = stub("bead")
        self.assertEqual(publish(bead), ZERO)
        self.assertEqual(join(bead) + receive(bead), UNIT + UNIT)
        self.assertEqual([c.args for c in bead.run.call_args_list], [("init",), ("sync",)])
        bd = stub("bd")
        publish(bd)
        join(bd)
        receive(bd)
        self.assertEqual([c.args for c in bd.run.call_args_list],
                         [("dolt", "push", "--yes"), ("bootstrap", "--yes"), ("dolt", "pull")])
        br = stub("br")
        self.assertEqual(publish(br).wall_ms, 4)
        join(br)
        self.assertEqual(receive(br).wall_ms, 2)
        self.assertEqual([c.args[0] for c in br.git.call_args_list], ["add", "commit", "push", "pull"])
        self.assertEqual([c.args for c in br.run.call_args_list],
                         [("sync", "--flush-only"), ("sync", "--import-only"), ("sync", "--import-only")])

    def test_attaching_a_remote_enables_online_bead_writes(self):
        bead = stub("bead")
        bead.remote = None
        Tool.write(bead, "claim", key(3))
        self.assertIn("--offline", bead.run.call_args.args)
        bead.remote = Path("bare")
        Tool.write(bead, "claim", key(3))
        self.assertNotIn("--offline", bead.run.call_args.args)

    def test_a_worktree_is_removed_even_when_ready_fails(self):
        tool = stub("bd")
        with self.assertRaises(ValueError), worktree(tool, Path("new")):
            raise ValueError("invalid answer")
        self.assertEqual([c.args[:2] for c in tool.git.call_args_list],
                         [("worktree", "add"), ("worktree", "remove")])

    def test_reading_a_stale_closed_issue_does_not_count_as_sharing(self):
        sender, peer = stub("bead"), stub("bead")
        sender.agent_loop.return_value = ({key(3)}, {}, UNIT)
        sender.read.return_value = (dict(status="closed", comments=["Session 1 complete"]), UNIT)
        peer.read.return_value = (dict(status="closed", comments=[]), UNIT)
        with tempfile.TemporaryDirectory() as root:
            sender.remote = Path(root)
            with self.assertRaisesRegex(ValueError, "second clone"):
                session(sender, peer, [key(3)], 1)

    def test_only_the_session_grows_the_remote_and_counts_three_writes_per_loop(self):
        tools = [stub(name) for name in ("bead", "br", "bd")]
        results, summary = io.StringIO(), io.StringIO()
        with mock.patch.object(os, "sched_getaffinity", create=True, return_value={0}):
            report = compare.Report(results, summary, tools, seed=1, runs=1)
        costs = {WORKTREE: (UNIT, 1), CLONE: (UNIT + UNIT, 2), SESSION: (Cost(20, 10, 5), 3)}
        with (redirect_stdout(io.StringIO()), mock.patch("compare_shared.connect", side_effect=lambda tool: tool),
              mock.patch("compare_shared.sample", return_value=(costs, 6144, [("ready", {key(3)})]))):
            report.start(250, 0)
            shared(report, set(), 2)
        report.finish()
        rows = list(map(json.loads, results.getvalue().splitlines()))
        self.assertEqual(len(rows), 9)
        self.assertEqual([r["writes"] for r in rows if "writes" in r], [6] * 3)
        self.assertEqual(summary.getvalue().count("| 1000.00 |"), 3)
        self.assertTrue(all(r["run"] == 1 for r in rows))


if __name__ == "__main__":
    unittest.main()
