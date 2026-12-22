"""No infra driver reads what a failed command printed as its answer: a process whose output is read where it is
started passes `check=True`; one that may fail is kept, so that its `returncode` can be read first."""
import ast
import unittest
from pathlib import Path

INFRA = Path(__file__).resolve().parent
PRINTED = {"stdout", "stderr"}


def unchecked(source):
    """The lines of `source` that read the output of a call that does not pass `check=True`."""
    return sorted(node.lineno for node in ast.walk(ast.parse(source))
                  if isinstance(node, ast.Attribute) and node.attr in PRINTED and isinstance(node.value, ast.Call)
                  and not any(word.arg == "check" and isinstance(word.value, ast.Constant) and word.value.value is True
                              for word in node.value.keywords))


class CheckedCommands(unittest.TestCase):
    def test_every_output_read_is_a_command_that_succeeded(self):
        found = {path.name: unchecked(path.read_text()) for path in sorted(INFRA.glob("*.py"))}
        self.assertEqual({name: lines for name, lines in found.items() if lines}, {})

    def test_an_output_read_without_a_check_is_found(self):
        cases = {
            "status = ran(['git', 'status'], text=True).stdout\n": [1],
            "import subprocess\nsubprocess.run(['git'], check=False).stdout.strip()\n": [2],
            "status = ran(['git', 'status'], check=True).stdout\n": [],
            "proc = ran(['git', 'status'])\nout = proc.stdout if proc.returncode == 0 else None\n": [],
        }
        for source, lines in cases.items():
            with self.subTest(source=source):
                self.assertEqual(unchecked(source), lines)


if __name__ == "__main__":
    unittest.main()
