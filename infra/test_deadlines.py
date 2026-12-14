"""Every process an infra driver starts has a deadline, so that a hung git, ssh or bead stops the run
instead of holding it: each subprocess call passes `timeout`, or is a wrapper's, forwarding a `timeout`
parameter that defaults to one (drive.py's `ran`)."""
import ast
import unittest
from pathlib import Path

INFRA = Path(__file__).resolve().parent
TIMED = {"run", "call", "check_call", "check_output"}
BANNED = {("subprocess", "Popen"), ("os", "system"), ("os", "popen")}
UNSET = object()


def drivers():
    """The infra scripts that are not tests: the drivers and their shared modules."""
    return sorted(path for path in INFRA.glob("*.py") if not path.name.startswith("test_"))


def valid_deadline(expr, values, seen=()):
    if expr is None or expr is UNSET:
        return False
    if isinstance(expr, ast.Constant):
        return expr.value is not None and not isinstance(expr.value, bool)
    if isinstance(expr, ast.Name):
        return False if expr.id in seen else valid_deadline(values[expr.id], values, (*seen, expr.id)) if expr.id in values else True
    if isinstance(expr, ast.IfExp):
        return valid_deadline(expr.body, values, seen) and valid_deadline(expr.orelse, values, seen)
    return True


def resolve(func, aliases):
    if isinstance(func, ast.Name):
        target = aliases.get(func.id)
        return target[1:] if isinstance(target, tuple) and target[0] == "fn" else (None, func.id)
    if isinstance(func, ast.Attribute) and isinstance(func.value, ast.Name):
        target = aliases.get(func.value.id)
        if isinstance(target, tuple) and target[0] == "mod":
            return target[1], func.attr
    return None, None


def undated(source):
    """The lines of `source` that start a process with no deadline: `os.system`/`Popen`, a `subprocess` call
    with missing/`None` `timeout`, or a call overriding a wrapper's `timeout` with `None`."""
    tree = ast.parse(source)
    defs = {n.name: [a.arg for a in n.args.posonlyargs + n.args.args]
            for n in ast.walk(tree) if isinstance(n, (ast.FunctionDef, ast.AsyncFunctionDef))}
    found = []

    def inspect_expr(node, aliases, values):
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            inspect_fn(node, aliases, values)
            return
        if isinstance(node, ast.Call):
            mod, attr = resolve(node.func, aliases)
            kw = next((k.value for k in node.keywords if k.arg == "timeout"), UNSET)
            if (mod, attr) in BANNED or (mod == "os" and (attr or "").startswith(("spawn", "exec"))):
                found.append(node.lineno)
            elif mod == "subprocess" and attr in TIMED:
                if not valid_deadline(kw, values):
                    found.append(node.lineno)
            else:
                pos = (node.args[defs[attr].index("timeout")]
                       if mod is None and attr in defs and "timeout" in defs[attr] and defs[attr].index("timeout") < len(node.args)
                       else UNSET)
                passed = kw if kw is not UNSET else pos
                if passed is not UNSET and not valid_deadline(passed, values):
                    found.append(node.lineno)
        for child in ast.iter_child_nodes(node):
            inspect_expr(child, aliases, values)

    def inspect_block(stmts, aliases, values):
        for stmt in stmts:
            if isinstance(stmt, ast.Import):
                for item in stmt.names:
                    if item.name in ("subprocess", "os"):
                        aliases[item.asname or item.name] = ("mod", item.name)
            elif isinstance(stmt, ast.ImportFrom) and stmt.module in ("subprocess", "os"):
                for item in stmt.names:
                    aliases[item.asname or item.name] = ("fn", stmt.module, item.name)
            elif isinstance(stmt, (ast.FunctionDef, ast.AsyncFunctionDef)):
                inspect_fn(stmt, aliases, values)
                continue
            for child in ast.iter_child_nodes(stmt):
                inspect_expr(child, aliases, values)
            if isinstance(stmt, ast.Assign):
                mod, attr = resolve(stmt.value, aliases)
                for t in (t for t in stmt.targets if isinstance(t, ast.Name)):
                    values[t.id] = stmt.value
                    if mod:
                        aliases[t.id] = ("fn", mod, attr)

    def inspect_fn(fn, aliases, values):
        args, pos = fn.args, fn.args.posonlyargs + fn.args.args
        params = {a.arg: UNSET for a in pos + args.kwonlyargs}
        params.update(zip([a.arg for a in pos[len(pos) - len(args.defaults):]], args.defaults))
        params.update({a.arg: (UNSET if d is None else d) for a, d in zip(args.kwonlyargs, args.kw_defaults)})
        inspect_block(fn.body, dict(aliases), {**values, **params})

    module_values = {t.id: s.value for s in tree.body if isinstance(s, ast.Assign) for t in s.targets if isinstance(t, ast.Name)}
    inspect_block(tree.body, {}, module_values)
    return sorted(set(found))


class Deadlines(unittest.TestCase):
    def test_every_process_a_driver_starts_has_a_deadline(self):
        self.assertEqual({path.name: undated(path.read_text()) for path in drivers() if undated(path.read_text())}, {})

    def test_a_start_without_a_deadline_is_found(self):
        cases = {
            "import subprocess\nsubprocess.run(['git'])\n": [2],
            "from subprocess import run\nrun(['git'])\n": [2],
            "from subprocess import check_output as out\nout(['git'], timeout=None)\n": [2],
            "import subprocess as sp\nsp.call(['git'])\n": [2],
            "import subprocess\nNO_LIMIT = None\nsubprocess.run(['git'], timeout=NO_LIMIT)\n": [3],
            "import subprocess\ndef ran(a, timeout=None):\n    return subprocess.run(a, timeout=timeout)\n": [3],
            "import subprocess\ndef ran(a, timeout):\n    return subprocess.run(a, timeout=timeout)\n": [3],
            "import subprocess\ndef outer(a, timeout=None):\n    def inner():\n        return subprocess.run(a, timeout=timeout)\n": [4],
            "import subprocess\ndef ran(a, timeout=120):\n    return subprocess.run(a, timeout=timeout)\nran(['git'], timeout=None)\n": [4],
            "import subprocess\ndef ran(a, timeout=120):\n    return subprocess.run(a, timeout=timeout)\nran(['git'], None)\n": [4],
            "import subprocess\ndef ran(a, timeout=120):\n    return subprocess.run(a, timeout=timeout)\ndef bad(a, timeout=None):\n    return ran(a, timeout=timeout)\n": [5],
            "import os\nos.system('git status')\n": [2],
            "from os import system\nsystem('git status')\n": [2],
            "import subprocess\nsubprocess.Popen(['ssh'])\n": [2],
            "from subprocess import Popen\nPopen(['ssh'], timeout=60)\n": [2],
        }
        for source, lines in cases.items():
            with self.subTest(source=source):
                self.assertEqual(undated(source), lines)

    def test_a_deadline_given_or_defaulted_is_accepted(self):
        for source in [
            "import subprocess\nsubprocess.run(['git'], timeout=60)\n",
            "from subprocess import run\nrun(['git'], timeout=60)\n",
            "import subprocess as sp\nsp.run(['git'], timeout=60)\n",
            "import subprocess\nTIMEOUT = 5\nsubprocess.run(['git'], timeout=TIMEOUT)\n",
            "import subprocess\ndef ran(a, timeout=120):\n    return subprocess.run(a, timeout=timeout)\nran(['git'])\n",
            "import subprocess\ndef outer(a, timeout=120):\n    def inner():\n        return subprocess.run(a, timeout=timeout)\n",
        ]:
            with self.subTest(source=source):
                self.assertEqual(undated(source), [])


if __name__ == "__main__":
    unittest.main()
