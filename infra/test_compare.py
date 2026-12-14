"""Offline harness checks. Only the measurement test executes a stand-in tool."""

import contextlib
import hashlib
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest import mock

import compare
import compare_tools
from compare_data import answer, disagreement, generate, key
from compare_tools import Cost, environment, measure, outside_tracker


class Scratch(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()


class Data(Scratch):
    def test_seed_controls_content_and_all_links_stay_inside_the_export(self):
        path = self.root / "input"
        epics = generate(path, 250, 42)
        first = path.read_bytes()
        self.assertEqual(generate(path, 250, 42), epics)
        self.assertEqual(path.read_bytes(), first)
        generate(path, 250, 43)
        self.assertNotEqual(path.read_bytes(), first)
        issues = {row["id"]: row for row in map(json.loads, first.splitlines())}
        self.assertEqual(set(issues), {key(i) for i in range(250)})
        self.assertTrue(epics)
        self.assertEqual(issues[key(14)]["status"], "closed")
        for index in range(3, 250, 25):
            self.assertEqual(issues[key(index)]["status"], "open")
            self.assertNotIn("dependencies", issues[key(index)])
        for row in issues.values():
            for link in row.get("dependencies", []):
                self.assertIn(link["depends_on_id"], issues)
                self.assertLess(link["depends_on_id"], row["id"])

    def test_only_the_expected_epics_can_differ(self):
        active = {key(1), key(2)}
        epics = {key(4)}
        ready = dict(bead=active, br=active, bd=active | epics)
        self.assertIsNone(disagreement("ready", ready, epics))
        self.assertIsNotNone(disagreement("list", ready, epics))
        self.assertIsNotNone(disagreement("ready", dict(ready, bd={key(3), key(4)}), epics))
        blocked = dict(bead=epics, br=epics, bd=set())
        self.assertIsNone(disagreement("blocked", blocked, epics))
        self.assertIsNotNone(disagreement("blocked", dict(blocked, br=set()), epics))

    def test_tree_depth_and_show_contents_matter_but_local_ids_do_not(self):
        node = dict(id=key(1), depth=0)
        self.assertEqual(answer("dep tree", {"nodes": [node]}), answer("dep tree", [node]))
        self.assertNotEqual(answer("dep tree", [node]), answer("dep tree", [dict(node, depth=1)]))
        issue = dict(id=key(1), title="private title", issue_type="task", priority=2, status="open")
        shown = answer("show", [dict(issue, comments=[dict(id=1, text="original")])])
        other = answer("show", [dict(issue, comments=[dict(id="abc", text="original")])])
        self.assertEqual(shown, other)
        changed = answer("show", [dict(issue, comments=[dict(id=1, text="different")])])
        self.assertEqual(disagreement("show", dict(bead=shown, br=shown, bd=changed), set()),
                         "bd and bead differ on comments")

    def test_median_nearest_rank_p90_and_peak(self):
        samples = [dict(wall_ms=n, cpu_ms=n * 2, peak_kib=n, disk_bytes=n * 4) for n in range(20, 0, -1)]
        self.assertEqual(compare.statistics_for(samples), (10.5, 18, 21, 20, 42))
        self.assertEqual(Cost(1, 2, 20) + Cost(4, 8, 15), Cost(5, 10, 20))


class Isolation(Scratch):
    def test_refuses_git_directories_worktree_files_and_beads_ancestors(self):
        for marker in (".git", ".beads"):
            path = self.root / marker
            path.mkdir()
            with self.assertRaises(ValueError):
                outside_tracker(self.root / "inside" / "repo")
            path.rmdir()
        path = self.root / ".git"
        path.write_text("gitdir: elsewhere")
        with self.assertRaises(ValueError):
            outside_tracker(self.root)
        with self.assertRaises(ValueError):
            outside_tracker(self.root.parent / ".beads" / "scratch")

    def test_bad_archive_stops_before_extraction_or_launch(self):
        work = self.root / "work"
        work.mkdir()
        _, url, _ = compare_tools.RELEASES["br"]
        (self.root / Path(url).name).write_bytes(b"corrupt")
        with mock.patch("subprocess.run") as run, self.assertRaisesRegex(ValueError, "SHA-256"):
            compare_tools.isolated(work, {})
        run.assert_not_called()
        self.assertEqual(list(work.iterdir()), [])

    def test_bd_rejects_a_binary_reporting_a_different_release(self):
        binary = self.root / "bd"
        binary.write_bytes(b"stub")
        with (mock.patch("compare_tools.measure", return_value=(b"bd version 0.0.0 (build)", None)),
              self.assertRaisesRegex(ValueError, "wrong bd version")):
            compare_tools.Tool("bd", binary, self.root / "tracker")

    def test_only_the_verified_binary_is_unpacked_and_the_cached_archive_is_rechecked(self):
        buffer = io.BytesIO()
        with tarfile.open(fileobj=buffer, mode="w:gz") as archive:
            for name in ("tool", "README.md"):
                member = tarfile.TarInfo(name)
                member.size = 4
                archive.addfile(member, io.BytesIO(b"stub"))
        data = buffer.getvalue()
        release = ("tool 1", "release/archive.tar.gz", hashlib.sha256(data).hexdigest())
        work = self.root / "work"
        work.mkdir()
        with (mock.patch.object(compare_tools, "RELEASES", {"tool": release}),
              mock.patch("urllib.request.urlopen", return_value=io.BytesIO(data)) as download):
            compare_tools.fetch(self.root)
            compare_tools.fetch(self.root)
            download.assert_called_once()
            compare_tools.unpack(self.root, work)
            self.assertEqual(list(work.iterdir()), [work / "tool"])
            self.assertEqual((work / "tool").read_bytes(), b"stub")
            (self.root / "archive.tar.gz").write_bytes(b"corrupt")
            with self.assertRaisesRegex(ValueError, "SHA-256"):
                compare_tools.unpack(self.root, work)

    def test_namespace_failure_cannot_fall_back_to_an_unisolated_run(self):
        with (mock.patch("compare_tools.unpack"), mock.patch("selected.local_bead", return_value="/test/bead"),
              mock.patch("subprocess.run", side_effect=subprocess.CalledProcessError(1, "unshare")) as run,
              self.assertRaises(subprocess.CalledProcessError)):
            compare_tools.isolated(self.root, {})
        run.assert_called_once()
        command = run.call_args.args[0]
        self.assertEqual(command[0], "unshare")
        for required in ("--net", "--pid", "--kill-child"):
            self.assertIn(required, command)
        self.assertTrue(run.call_args.kwargs["check"])

    @unittest.skipUnless(sys.platform == "linux", "the runner measures Linux processes")
    def test_stand_in_has_a_private_environment_and_a_deadline(self):
        with mock.patch.dict(os.environ, {k: "outside" for k in
                             ("BEAD_HOME", "BEADS_DIR", "BR_DB", "BD_DB", "BV_CACHE", "GIT_DIR", "XDG_DATA_HOME")}):
            env = environment(self.root / "home")
        output, cost = measure(["/bin/sh", "-c", 'pwd; env'], self.root, env)
        self.assertNotIn(b"outside", output)
        self.assertEqual(output.decode().splitlines()[0], str(self.root))
        for name in ("HOME", "XDG_DATA_HOME", "BEAD_HOME", "TMPDIR"):
            self.assertTrue(Path(env[name]).is_relative_to(self.root))
        self.assertGreater(cost.wall_ms, 0)
        self.assertGreater(cost.peak_kib, 0)
        with self.assertRaisesRegex(RuntimeError, "exited"):
            measure([sys.executable, "-ISB", "-c", "import signal; signal.pause()"], self.root, env, timeout=1)


class Comparison(Scratch):
    def test_identical_inputs_history_warmups_rotation_and_mismatches(self):
        work = self.root / "work"
        work.mkdir()
        versions = {"br": "br 0.7.6", "bd": "bd version 1.4.0 (build)", "bead": "bead 1.0"}
        for name in versions:
            (work / name).write_bytes(name.encode())
        imports, searches, reopened = [], [], []

        def stub(args, cwd, env, timeout=60):
            name, verb = Path(args[0]).name, args[1]
            cost = Cost(10, 4, 100)
            if verb == "--version":
                return versions[name].encode(), cost
            self.assertEqual(args[-1], "--json")
            data = cwd / ".beads" / "issues.jsonl"
            if verb == "init":
                data.parent.mkdir()
                if name == "bd":
                    self.assertIn("--skip-agents", args)
                if name == "bead":
                    data.write_bytes(Path(args[args.index("--import") + 1]).read_bytes())
                imports.append(name)
            if verb == "import":
                data.write_bytes(Path(args[2]).read_bytes())
            if verb in ("init", "import", "sync"):
                return b"{}", cost
            issues = list(map(json.loads, data.read_bytes().splitlines()))
            ids = [dict(id=i["id"]) for i in issues]
            epics = [i for i in issues if i["issue_type"] == "epic" and i["status"] == "open"]
            result = {}
            if verb == "ready":
                self.assertFalse((cwd / "local-writes").exists())
                result = ids[3::25] + (epics if name == "bd" else [])
            elif verb == "blocked":
                result = [] if name == "bd" else epics
            elif verb == "show":
                result = [next(i for i in issues if i["id"] == args[2])]
                result[0].pop("dependencies", None)
            elif verb == "list":
                result = ids if name == "bd" else {"issues": ids[::-1]}
            elif verb == "search":
                searches.append(name)
                result = ids[:1] if name == "br" else []
            elif verb == "dep" and args[2] == "tree":
                result = [dict(id=key(2), depth=0)]
            elif verb == "create":
                (cwd / "local-writes").touch()
                result = dict(id="cmp-new")
            elif verb == "reopen":
                reopened.append((name, args[2]))
            return json.dumps(result).encode(), cost

        with (contextlib.chdir(work), contextlib.redirect_stdout(io.StringIO()),
              mock.patch("compare_tools.measure", stub), mock.patch("subprocess.run"),
              mock.patch.object(os, "sched_getaffinity", create=True, return_value={0})):
            compare.benchmark(str(work / "bead"), "1.0", [25, 50], seed=1, runs=2, history=1, suites=["local"])

        self.assertEqual(imports[:9], ["bead", "br", "bd", "br", "bd", "bead", "bd", "bead", "br"])
        self.assertEqual(len(imports), 18)
        self.assertEqual(len(reopened), 2 * 3 * (3 + 1 + 3))
        self.assertEqual(len(searches), 12)  # Only the answer check, once per tool and case.
        summary = (self.root / "summary.md").read_text()
        self.assertIn("search** is not comparable", summary)
        self.assertIn("1 extra", summary)
        rows = list(map(json.loads, (self.root / "results.jsonl").read_text().splitlines()))
        timed = [row for row in rows if "wall_ms" in row]
        self.assertEqual({row["run"] for row in timed}, {1, 2})
        self.assertEqual({row["history"] for row in timed}, {0, 1})
        self.assertEqual({row["size"] for row in timed}, {25, 50})
        self.assertEqual({row["scenario"] for row in timed},
                         (set(compare.READS + compare.WRITES) | {"agent loop", "import"}) - {"search"})
        for row in timed:
            self.assertEqual(len(row["sha256"]), 64)
            if row["scenario"] == "agent loop":
                self.assertEqual(row["wall_ms"], 50)
        self.assertNotIn("widget", json.dumps(rows) + summary)


if __name__ == "__main__":
    unittest.main()
