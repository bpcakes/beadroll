"""infra/environment.py: what a driver's bead and git are not handed of the caller's environment."""
import os
import re
import sys
import unittest
from pathlib import Path
from unittest import mock

INFRA = Path(__file__).resolve().parent
sys.path.insert(0, str(INFRA))
import environment


class Scrubbed(unittest.TestCase):
    CALLER = {"PATH": "/bin", "HOME": "/home/x", "BEAD_HOME": "/elsewhere", "GIT_DIR": "/repo.git",
              "CLAUDE_CODE_SESSION_ID": "s", "CODEX_THREAD_ID": "t",
              "CURSOR_CONVERSATION_ID": "u", "CURSOR_AGENT": "1", "ANTIGRAVITY_AGENT": "1",
              "ANTIGRAVITY_CONVERSATION_ID": "v", "ANTIGRAVITY_SOURCE_METADATA": "{}",
              "BV_OUTPUT_FORMAT": "json"}

    def test_what_routes_bead_or_git_or_names_an_agent_is_dropped(self):
        with mock.patch.dict(os.environ, self.CALLER, clear=True):
            self.assertEqual(environment.scrubbed(),
                             {"PATH": "/bin", "HOME": "/home/x", "BV_OUTPUT_FORMAT": "json"})

    def test_another_tools_prefixes_are_dropped_as_well(self):
        with mock.patch.dict(os.environ, self.CALLER, clear=True):
            self.assertEqual(environment.scrubbed("BV_"), {"PATH": "/bin", "HOME": "/home/x"})

    def test_no_other_script_filters_the_callers_environment_itself(self):
        whole = re.compile(r"os\.environ\.(?:items|copy)\(|dict\(os\.environ\)|\*\*os\.environ\b")
        self.assertRegex("env = {**os.environ}", whole)
        self.assertRegex("for key, value in os.environ.items():", whole)
        self.assertNotRegex('os.environ.get("BEAD_HOME")', whole)
        found = [path.name for path in sorted(INFRA.glob("*.py")) if whole.search(path.read_text())]
        self.assertEqual(found, ["environment.py", "test_environment.py"], "use environment.scrubbed()")


if __name__ == "__main__":
    unittest.main()
