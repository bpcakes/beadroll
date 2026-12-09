"""Every process an infra driver starts has a deadline, so that a hung git, ssh or bead stops the run
instead of holding it: each subprocess call passes `timeout`, or is a wrapper's, forwarding a `timeout`
parameter that defaults to one (drive.py's `ran`)."""
import ast
import unittest
from pathlib import Path

INFRA = Path(__file__).resolve().parent
TIMED_SUBPROCESS = {"run", "call", "check_call", "check_output"}
UNBOUNDED_SUBPROCESS = {"Popen"}
UNBOUNDED_OS = {"system", "popen"}
UNSET = object()


def drivers():
    """The infra scripts that are not tests: the drivers and their shared modules."""
    return sorted(path for path in INFRA.glob("*.py") if not path.name.startswith("test_"))


def has_deadline(expr, values, seen=()):
    """Whether AST expression `expr` evaluates to a concrete non-None deadline in `values`."""
    if expr is None or expr is UNSET:
        return False
    if isinstance(expr, ast.Constant):
        return expr.value is not None and not isinstance(expr.value, bool)
    if isinstance(expr, ast.Name):
        if expr.id in seen:
            return False
        if expr.id in values:
            return has_deadline(values[expr.id], values, (*seen, expr.id))
        return True
    if isinstance(expr, ast.IfExp):
        return has_deadline(expr.body, values, seen) and has_deadline(expr.orelse, values, seen)
    return True


def resolve_callable(func, aliases):
    """Resolve `func` through module and direct-import `aliases` to `(module, attr)` or a local function name."""
    if isinstance(func, ast.Name):
        target = aliases.get(func.id)
        if isinstance(target, tuple) and target[0] == "callable":
            return target[1], target[2]
        return None, func.id
    if isinstance(func, ast.Attribute) and isinstance(func.value, ast.Name):
        target = aliases.get(func.value.id)
        if isinstance(target, tuple) and target[0] == "module":
            return target[1], func.attr
    return None, None


def parameter_bindings(fn_node):
    """Map every parameter of `fn_node` to its default AST node, or `UNSET` when it has none."""
    args = fn_node.args
    positional = args.posonlyargs + args.args
    bindings = {arg.arg: UNSET for arg in positional + args.kwonlyargs}
    if args.defaults:
        for arg, default in zip(positional[len(positional) - len(args.defaults):], args.defaults):
            bindings[arg.arg] = default
    for arg, default in zip(args.kwonlyargs, args.kw_defaults):
        bindings[arg.arg] = UNSET if default is None else default
    return bindings, [arg.arg for arg in positional]


def bind_import(stmt, aliases):
    if isinstance(stmt, ast.Import):
        for item in stmt.names:
            root = item.name.split(".")[0]
            local = item.asname or root
            if item.name in ("subprocess", "os"):
                aliases[local] = ("module", item.name)
    elif isinstance(stmt, ast.ImportFrom) and stmt.module in ("subprocess", "os"):
        for item in stmt.names:
            aliases[item.asname or item.name] = ("callable", stmt.module, item.name)


def bind_assignment(stmt, aliases, values):
    if isinstance(stmt, ast.Assign):
        resolved = resolve_callable(stmt.value, aliases)
        for target in stmt.targets:
            if isinstance(target, ast.Name):
                values[target.id] = stmt.value
                if resolved[0] is not None:
                    aliases[target.id] = ("callable", resolved[0], resolved[1])
    elif isinstance(stmt, ast.AnnAssign) and isinstance(stmt.target, ast.Name) and stmt.value is not None:
        values[stmt.target.id] = stmt.value
        resolved = resolve_callable(stmt.value, aliases)
        if resolved[0] is not None:
            aliases[stmt.target.id] = ("callable", resolved[0], resolved[1])


def collect_wrappers(tree):
    """Find top-level/nested functions that start processes (directly or through another wrapper), recording
    their positional parameter order and whether their `timeout` parameter has a valid default."""
    aliases = {}
    values = {}
    functions = {}

    for stmt in tree.body:
        bind_import(stmt, aliases)
        bind_assignment(stmt, aliases, values)
        if isinstance(stmt, (ast.FunctionDef, ast.AsyncFunctionDef)):
            functions[stmt.name] = stmt

    wrappers = {}
    changed = True
    while changed:
        changed = False
        for name, fn_node in functions.items():
            if name in wrappers:
                continue
            fn_aliases = dict(aliases)
            for node in ast.walk(fn_node):
                if isinstance(node, (ast.Import, ast.ImportFrom)):
                    bind_import(node, fn_aliases)
            starts_process = False
            for node in ast.walk(fn_node):
                if not isinstance(node, ast.Call):
                    continue
                mod, attr = resolve_callable(node.func, fn_aliases)
                if (
                    (mod == "subprocess" and attr in (TIMED_SUBPROCESS | UNBOUNDED_SUBPROCESS))
                    or (mod == "os" and (attr in UNBOUNDED_OS or (attr or "").startswith(("spawn", "exec"))))
                    or (mod is None and attr in wrappers)
                ):
                    starts_process = True
                    break
            if starts_process:
                params, positional = parameter_bindings(fn_node)
                fn_values = {**values, **params}
                wrappers[name] = (
                    positional,
                    ("timeout" not in params) or has_deadline(params["timeout"], fn_values),
                )
                changed = True
    return wrappers


def undated(source):
    """The lines of `source` that start a process with no deadline: `os.system`/`Popen`, a `subprocess` call
    (direct, `from`-imported, or aliased) with missing/`None` `timeout`, or a call overriding a wrapper's
    deadline with `None` or an un-defaulted parameter."""
    tree = ast.parse(source)
    wrappers = collect_wrappers(tree)
    found = []

    module_aliases = {}
    module_values = {}
    for stmt in tree.body:
        bind_import(stmt, module_aliases)
        bind_assignment(stmt, module_aliases, module_values)

    def inspect_expr(node, aliases, values):
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            inspect_function(node, aliases, values)
            return
        if isinstance(node, ast.Call):
            mod, attr = resolve_callable(node.func, aliases)
            if mod == "os" and (attr in UNBOUNDED_OS or (attr or "").startswith(("spawn", "exec"))):
                found.append(node.lineno)
            elif mod == "subprocess" and attr in UNBOUNDED_SUBPROCESS:
                found.append(node.lineno)
            elif mod == "subprocess" and attr in TIMED_SUBPROCESS:
                timeout = next((k.value for k in node.keywords if k.arg == "timeout"), None)
                if not has_deadline(timeout, values):
                    found.append(node.lineno)
            elif mod is None and attr in wrappers:
                positional, default_ok = wrappers[attr]
                kw_timeout = next((k.value for k in node.keywords if k.arg == "timeout"), UNSET)
                pos_timeout = UNSET
                if "timeout" in positional:
                    idx = positional.index("timeout")
                    if idx < len(node.args):
                        pos_timeout = node.args[idx]
                passed = kw_timeout if kw_timeout is not UNSET else pos_timeout
                if passed is not UNSET and not has_deadline(passed, values):
                    found.append(node.lineno)
                elif passed is UNSET and not default_ok:
                    found.append(node.lineno)
        for child in ast.iter_child_nodes(node):
            inspect_expr(child, aliases, values)

    def inspect_block(stmts, aliases, values):
        for stmt in stmts:
            bind_import(stmt, aliases)
            if isinstance(stmt, (ast.FunctionDef, ast.AsyncFunctionDef)):
                inspect_function(stmt, aliases, values)
                continue
            for child in ast.iter_child_nodes(stmt):
                inspect_expr(child, aliases, values)
            bind_assignment(stmt, aliases, values)

    def inspect_function(fn_node, outer_aliases, outer_values):
        aliases = dict(outer_aliases)
        params, _ = parameter_bindings(fn_node)
        values = {**outer_values, **params}
        inspect_block(fn_node.body, aliases, values)

    inspect_block(tree.body, dict(module_aliases), dict(module_values))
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
