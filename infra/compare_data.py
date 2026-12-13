"""Synthetic Beads exports and the common part of the three tools' JSON answers."""

import json
import random

# Rounded distributions from 6,380 issues in 48 exports. Text lengths are decile midpoints.
TITLES = (42, 50, 55, 58, 60, 63, 65, 68, 73, 84)
BODIES = (186, 257, 306, 382, 515, 938, 1640, 2384, 4295, 12090)
COMMENTS = (223, 438, 597, 715, 859, 1013, 1229, 1484, 1974, 3385)
LABELS = ("api", "cli", "storage", "sync", "ui", "docs", "tests")
WORDS = "cache index worker export audit ledger budget queue schema login retry proxy token".split()
STAMP = "2026-01-01T00:00:00Z"
GROUP_SIZE = 25
LOOP_SLOT = 3


def key(index):
    return f"cmp-{index:05x}"


TREE_ROOT = key(2)
SATISFIED = key(14)


def loop_task(size, iteration):
    return key(LOOP_SLOT + GROUP_SIZE * (iteration % (size // GROUP_SIZE)))


def generate(path, size, seed):
    """Write the same graph for all tools. Return the open epics with unfinished children."""
    rng = random.Random(seed)

    def prose(lengths):
        length = rng.choice(lengths)
        return " ".join(rng.choices(WORDS, k=length // 5 + 2))[:length].rstrip()

    epics = set()
    with path.open("w", encoding="utf-8") as output:
        for index in range(size):
            issue = key(index)
            slot = index % GROUP_SIZE
            kind = rng.choices(("task", "bug", "feature", "chore"), (71, 15, 7, 3))[0]
            status = rng.choices(("closed", "open", "in_progress", "deferred"), (68, 29, 2, 1))[0]
            link = None
            if slot == 0:
                # A three-node tree for dep tree and a separate, reusable task for the loop.
                chain = "open" if index == 0 or rng.random() < .32 else "closed"
            if slot <= 2:
                status = chain
                if slot:
                    link = ("blocks", index - 1)
            elif slot == LOOP_SLOT:
                kind, status = "task", "open"
            elif slot == 4:
                kind = "epic"
                status = "open" if index + 1 < size and (index == 4 or rng.random() < .32) else "closed"
                if status == "open":
                    epics.add(issue)
            elif slot <= 13:
                parent = index - slot + 4
                link = ("parent-child", parent)
                if slot == 5:
                    status = "open" if key(parent) in epics else "closed"
            elif issue == SATISFIED:
                status = "closed"  # A satisfied prerequisite for dep add.
            elif slot >= 15:
                link = ("blocks", index - 1)

            title = ("widget " if index % 10 == 0 else "") + prose(TITLES) + f" {index}"
            row = dict(id=issue, title=title, description=prose(BODIES), status=status, issue_type=kind,
                       priority=rng.choices(range(5), (3, 39, 38, 18, 2))[0],
                       created_at=STAMP, updated_at=STAMP)
            if status == "closed":
                row.update(closed_at=STAMP, close_reason="done")
            if link:
                row["dependencies"] = [dict(issue_id=issue, depends_on_id=key(link[1]),
                                            type=link[0], created_at=STAMP, created_by="agent")]
            count = rng.choices(range(8), (1820, 231, 1252, 1070, 1060, 726, 200, 21))[0]
            if count:
                row["labels"] = rng.sample(LABELS, count)
            count = rng.choices((0, 1, 2, 3, 4, 5, 8, 16), (4625, 558, 461, 137, 164, 93, 210, 132))[0]
            if count:
                row["comments"] = [dict(id=index * 16 + n + 1, issue_id=issue, author="agent",
                                        text=prose(COMMENTS), created_at=STAMP) for n in range(count)]
            print(json.dumps(row, separators=(",", ":")), file=output)
    return epics


def answer(action, result):
    if isinstance(result, dict):
        result = result["nodes" if action == "dep tree" else "issues"]
    if not isinstance(result, list):
        raise ValueError(f"{action} did not return an issue list")
    if action == "show":
        row, = result
        fields = {k: row[k] for k in ("id", "title", "status", "issue_type", "priority")}
        # Actor identifiers, comment IDs and modification times are local to each tool.
        fields.update(description=row.get("description", ""), labels=sorted(row.get("labels", [])),
                      assigned=bool(row.get("assignee")),
                      comments=sorted(c["text"] for c in row.get("comments", [])),
                      dependencies=sorted((d["id"], d["dependency_type"]) for d in row.get("dependencies", [])))
        return fields
    if action == "dep tree":
        return {(row["id"], row["depth"]) for row in result}
    return {row["id"] for row in result}


def disagreement(action, answers, epics):
    """Report counts or field names only. Compare against bead even if it is the odd one out."""
    reference = answers["bead"]
    for name in ("br", "bd"):
        other = answers[name]
        expected = reference
        # bd does not make an epic wait for its unfinished children. The generator
        # gives each open epic at least one such child and no other blocker.
        if name == "bd" and action == "ready":
            expected = reference | epics
        if name == "bd" and action == "blocked":
            expected = reference - epics
        if other != expected:
            if action == "show":
                fields = [k for k in expected if expected[k] != other[k]]
                return f"{name} and bead differ on {', '.join(fields)}"
            return (f"Compared with bead, {name} has {len(expected - other)} missing "
                    f"and {len(other - expected)} extra entries")
    return None
