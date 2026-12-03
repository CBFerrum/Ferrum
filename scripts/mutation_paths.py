#!/usr/bin/env python3
"""The statements apps run that write entity tables outside the document pipeline, kept explicit
(docs/registry/mutation-paths.md, FERRUM-PLATFORM-011, FEO-010).

    scripts/mutation_paths.py            # CI runs this: fails when the code and the review differ
    scripts/mutation_paths.py --write    # rewrites the review's table and counts from the code

Reads `cargo metadata`, so it reads the very checkouts the build uses: every repository of CBFerrum's
apps the lock compiles in, their sources but not their tests. A statement is an `update`, `insert into`
or `delete from` of an `e_*` table, known by its app, file, what it writes and the function it is in.
One the review does not list fails the check until a person reads it and gives it a kind; one the
review lists that the code no longer has fails it too, until it is taken out. `--write` keeps each
listed statement's kind, and writes `unclassified` for a new one, which still fails the check.

A `history: true` entity's trail is complete from when its history was turned on (S9 R20), so a direct write to its
table fails whatever the review says: it leaves no event, and "as of" would show today's value as the past. Such an app
writes through the kernel (`set_values_tx`, which records the change). The platform's own crates and server are
scanned for the same rule (a literal `e_*` name only; a table built with `format!` is not seen). Backfills are listed with the entity they
change; the runner records a `derived` event per row it changes on a history entity.
"""

import json
import re
import subprocess
import sys
from collections import Counter
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
REVIEW = ROOT / "docs/registry/mutation-paths.md"
STATEMENT = re.compile(r"\b(update|insert\s+into|delete\s+from)\s+(e_[a-z0-9_]+)\b", re.I)
FUNCTION = re.compile(r"\bfn\s+([a-z_][a-z0-9_]*)")
UNCLASSIFIED = "unclassified: a person reads it and gives it a kind"
ROW = re.compile(r"^\| ([a-z0-9-]+) \| `([^`:]+):(\d+)` \| `([^`]+)` \| `([^`]+)` \| (.+) \|$")


def repositories() -> dict:
    """Each app repository the lock compiles in: its short name and its checkout's root."""
    run = subprocess.run(["cargo", "metadata", "--format-version", "1", "--locked", "--all-features"], cwd=ROOT, capture_output=True, text=True, check=True)
    out = {}
    for p in json.loads(run.stdout)["packages"]:
        m = re.match(r"git\+https://github\.com/CBFerrum/ferrum-app-([a-z0-9-]+)", p.get("source") or "")
        if not m:
            continue
        here = Path(p["manifest_path"]).parent
        parts = here.parts
        # Cargo keeps each revision whole, at checkouts/<repository>-<hash>/<revision>/.
        root = Path(*parts[: parts.index("checkouts") + 3]) if "checkouts" in parts else next((d for d in [here, *here.parents] if (d / ".git").exists()), here)
        out[m.group(1)] = root
    return out


def statements(app: str, root: Path) -> list:
    """(app, file, writes, function, line) for every direct write in an app's sources."""
    found = []
    for path in sorted(root.rglob("*.rs")):
        rel = path.relative_to(root).as_posix()
        parts = rel.split("/")
        if "tests" in parts or "target" in parts or "examples" in parts or "benches" in parts:
            continue
        lines = path.read_text(errors="replace").split("\n")
        function = None
        in_test = False
        for n, line in enumerate(lines, 1):
            if re.match(r"\s*#\[cfg\(test\)\]", line):
                in_test = True
            m = FUNCTION.search(line)
            if m and not line.lstrip().startswith("//"):
                function = m.group(1)
            if in_test or line.lstrip().startswith("//"):
                continue
            for s in STATEMENT.finditer(line):
                verb = re.sub(r"\s+", " ", s.group(1).lower())
                found.append((app, rel, f"{verb} {s.group(2).lower()}", function or "?", n))
    return found


def snake(name: str) -> str:
    """`SalesInvoice` -> `sales_invoice`, as crates/meta/src/lib.rs names tables."""
    out = []
    for i, c in enumerate(name):
        if c.isupper():
            prev_lower = i > 0 and (name[i - 1].islower() or name[i - 1].isdigit())
            next_lower = i + 1 < len(name) and name[i + 1].islower()
            if i > 0 and (prev_lower or (next_lower and name[i - 1].isupper())):
                out.append("_")
            out.append(c.lower())
        else:
            out.append(c)
    return "".join(out)


ENTITY = re.compile(r"^- (?:\{\s*)?name:\s*([A-Za-z0-9]+)", re.M)


def history_tables(root: Path) -> set:
    """The tables of the entities an app declares with `history: true` (packages/*/entities/*.yaml)."""
    out = set()
    for path in sorted(root.glob("packages/*/entities/*.yaml")):
        text = path.read_text(errors="replace")
        starts = [(m.start(), m.group(1)) for m in ENTITY.finditer(text)] + [(len(text), None)]
        for (a, name), (b, _) in zip(starts, starts[1:]):
            if re.search(r"(^\s+|[{,]\s*)history:\s*true\b", text[a:b], re.M):
                out.add(f"e_{snake(name)}")
    return out


BACKFILL = re.compile(r"^\s*-\s*\{\s*name:\s*([a-z0-9_]+)\s*,\s*entity:\s*([A-Za-z0-9]+)", re.M)


def backfills(app: str, root: Path) -> list:
    """(app, package, backfill, entity) for each backfill an app's packages declare by entity."""
    out = []
    for path in sorted(root.glob("packages/*/package.yaml")):
        text = path.read_text(errors="replace")
        if "backfills:" not in text:
            continue
        part = text.split("backfills:", 1)[1]
        for m in BACKFILL.finditer(part):
            out.append((app, path.parent.name, m.group(1), m.group(2)))
    return out


def platform_statements(root: Path) -> list:
    """The platform's own direct writes (its crates and the server, not tests): only checked against history tables,
    since the platform's engine writes are its own to keep right, not the apps' review's."""
    found = []
    for part in ("crates", "server"):
        if (root / part).is_dir():
            found += [(app, f"{part}/{rel}", w, fn, n) for app, rel, w, fn, n in statements("platform", root / part)]
    return found


def history_writes(code: list, tables: set) -> list:
    """The direct writes of `code` to a history entity's table: each fails the check."""
    return [c for c in code if c[2].split(" ")[-1] in tables]


def reviewed() -> list:
    """(app, file, writes, function, line, kind) as the review lists them."""
    out = []
    for line in REVIEW.read_text().split("\n"):
        m = ROW.match(line)
        if m:
            app, file, n, writes, function, kind = m.groups()
            out.append((app, file, writes, function, int(n), kind))
    return out


def key(row: tuple) -> tuple:
    return row[:4]


def write(code: list, review: list) -> None:
    kinds = {}
    for r in review:
        kinds.setdefault(key(r), []).append(r[5])
    rows = []
    for c in sorted(code, key=lambda c: (c[0], c[1], c[4])):
        listed = kinds.get(key(c)) or []
        kind = listed.pop(0) if listed else UNCLASSIFIED
        rows.append(f"| {c[0]} | `{c[1]}:{c[4]}` | `{c[2]}` | `{c[3]}` | {kind} |")
    text = REVIEW.read_text()
    head, rest = text.split("## The statements\n", 1)
    table_start = rest.index("| App |")
    lines = rest[table_start:].split("\n")
    end = next(i for i, l in enumerate(lines) if i > 1 and not l.startswith("|"))
    rest = rest[:table_start] + "\n".join(lines[:2] + rows + lines[end:])
    # The counts above the table follow it.
    by_kind = Counter(r.split(" | ")[4] for r in rows)
    def count(m):
        label = m.group(1)
        first = label.split(":")[0].split(" (")[0].lower()
        n = sum(v for k, v in by_kind.items() if k.lower().startswith(first))
        return f"| {label} | {n} |"
    head = re.sub(r"^\| ([^|]+?) \| \d+ \|", count, head, flags=re.M)
    head = re.sub(r"## The \d+ statements, by kind", f"## The {len(rows)} statements, by kind", head)
    apps = Counter(c[0] for c in code)
    named = {"erp": "ERP", "crm": "CRM", "pos": "POS", "hr": "HR", "lms": "LMS", "dam": "DAM"}
    order = sorted(apps.items(), key=lambda a: (-a[1], a[0]))
    many = [f"{named.get(a, a.replace('-', ' ').title())} {n}" for a, n in order if n > 1]
    ones = [named.get(a, a.replace("-", " ").title()) for a, n in order if n == 1]
    line = "By app: " + ", ".join(many) + (f",\nand one each in {', '.join(ones[:-1])} and {ones[-1]}." if len(ones) > 1 else (f", and {ones[0]} 1." if ones else "."))
    head = re.sub(r"By app: .*?\.\n", line + "\n", head, count=1, flags=re.S)
    head = re.sub(r"(the statements in the apps compiled in at the revisions in\n)", r"\1", head)
    REVIEW.write_text(head + "## The statements\n" + rest)


def main() -> int:
    repos = sorted(repositories().items())
    code = [s for app, root in repos for s in statements(app, root)]
    tables = history_tables(ROOT).union(*(history_tables(root) for _, root in repos))
    kept = history_writes(code + platform_statements(ROOT), tables)
    for c in kept:
        print(f"writes a history entity's table directly (S9 R20): {c[0]} {c[1]}:{c[4]} `{c[2]}` in `{c[3]}`: write it through the kernel")
    for b in (b for app, root in repos for b in backfills(app, root)):
        if f"e_{snake(b[3])}" in tables:
            print(f"backfill {b[0]}/{b[1]}/{b[2]} changes {b[3]}, a history entity: the runner records each row it changes")
    review = reviewed()
    if "--write" in sys.argv:
        write(code, review)
        review = reviewed()
    have, listed = Counter(key(c) for c in code), Counter(key(r) for r in review)
    new, gone = have - listed, listed - have
    unclassified = [r for r in review if r[5] == UNCLASSIFIED]
    for k, n in sorted(new.items()):
        print(f"not in the review ({n}): {k[0]} {k[1]} `{k[2]}` in `{k[3]}`")
    for k, n in sorted(gone.items()):
        print(f"in the review, not in the code ({n}): {k[0]} {k[1]} `{k[2]}` in `{k[3]}`")
    for r in unclassified:
        print(f"no kind yet: {r[0]} {r[1]}:{r[4]} `{r[2]}` in `{r[3]}`")
    apps = len({c[0] for c in code})
    print(f"{len(code)} statements in {apps} apps write entity tables directly; {len(review)} reviewed")
    return 1 if new or gone or unclassified or kept else 0


if __name__ == "__main__":
    sys.exit(main())
