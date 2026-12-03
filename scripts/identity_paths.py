#!/usr/bin/env python3
"""Portal paths that do not end at an identity field (A11 2.3.1 rule 12, APIQ-2; docs/guides/05).

    scripts/identity_paths.py --check [--app DIR ...]   # fails on an unlisted path, or on a row the list gained
    scripts/identity_paths.py --write  DIR ...          # writes the list from these apps' packages (first list only)

A portal role reaches records through `created_by` and identity fields (a link to User declaring `identity`), never by
an address someone typed. A portal rule whose `via` ends anywhere else loads only while it is a row of
`crates/meta/data/unverified-portal-paths.md`, which the meta crate compiles in; each app's API slice (HD-API, ERP-API,
BKG-API-1, ...) moves its paths onto identity fields and the lead's pin removes their rows. The list only shrinks:
`--check` refuses a row that the list at `origin/main` does not hold.
"""

import subprocess
import sys
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parent.parent
LIST = ROOT / "crates/meta/data/unverified-portal-paths.md"
HEAD = """# Portal paths not ending at an identity field

A portal rule reaches its holders' records through `created_by` and identity fields only (A11 2.3.1 rule 12). The rows
below are portal rules of apps' packages whose `via` still ends at an address field: they keep loading, and only they.
This list only shrinks (`scripts/identity_paths.py --check`, in local and app CI): an app's API slice moves its paths
onto identity fields, and the lead's pin removes their rows.

| package | role | entity | via |
|---|---|---|---|
"""


def package_dirs(roots):
    for root in roots:
        for manifest in sorted(Path(root).glob("**/packages/*/package.yaml")):
            if "/target/" not in str(manifest) and "/tests/" not in str(manifest):
                yield manifest.parent


def load(text):
    """A YAML document; where PyYAML reads it otherwise than serde_yaml (a `?` inside a flow mapping), the top-level
    `roles:` block alone, which is all a manifest is read for here."""
    try:
        return yaml.safe_load(text)
    except yaml.YAMLError:
        lines, out, inside = text.split("\n"), [], False
        for line in lines:
            if line.startswith("roles:"):
                inside = True
            elif inside and line and not line[0].isspace() and not line.startswith("-"):
                break
            if inside:
                out.append(line)
        try:
            return yaml.safe_load("\n".join(out)) or {}
        except yaml.YAMLError:
            return {}


def entities(dirs):
    """{entity name: {field name: field}} of every entity these packages declare."""
    out = {}
    for d in dirs:
        for f in sorted(d.glob("entities/*.yaml")):
            doc = load(f.read_text()) or []
            for e in doc if isinstance(doc, list) else [doc]:
                if isinstance(e, dict) and "name" in e:
                    out[e["name"]] = {x["name"]: x for x in e.get("fields", []) if isinstance(x, dict) and "name" in x}
    return out


def ends_at_identity(ents, entity, via):
    """Whether `via` from `entity` ends at a link to User declaring `identity` (links and one table followed by name)."""
    at = ents.get(entity, {})
    parts = via.split(".")
    for i, name in enumerate(parts):
        f = at.get(name)
        if f is None:
            return False
        if i + 1 == len(parts):
            return f.get("type") == "link" and f.get("to") == "User" and bool(f.get("identity"))
        at = ents.get(f.get("to") or f.get("of") or "", {})
    return False


def unverified(dirs):
    """Rows `(package, role, entity, via)` of portal rules whose path ends elsewhere than at an identity field."""
    dirs = list(dirs)
    ents = entities(dirs)
    rows = set()
    for d in dirs:
        text = (d / "package.yaml").read_text()
        m = load(text) or {}
        if "package" not in m:
            m["package"] = next((ln.split(":", 1)[1].strip() for ln in text.split("\n") if ln.startswith("package:")), d.name)
        for role in m.get("roles", []) or []:
            if not role.get("portal"):
                continue
            for p in role.get("permissions", []) or []:
                via = p.get("via")
                if via and not ends_at_identity(ents, p["entity"], via):
                    rows.add((m.get("package", d.name), role["name"], p["entity"], via))
    return rows


def parse(text):
    rows = set()
    for line in text.splitlines():
        cells = [c.strip().strip("`") for c in line.strip().strip("|").split("|")]
        if len(cells) == 4 and line.startswith("| ") and cells[0] not in ("package", "---"):
            rows.add(tuple(cells))
    return rows


def render(rows):
    return HEAD + "".join(f"| {p} | {r} | {e} | `{v}` |\n" for p, r, e, v in sorted(rows))


def committed():
    """The list as `origin/main` holds it, or None when it has none yet (the first list)."""
    r = subprocess.run(["git", "show", f"origin/main:{LIST.relative_to(ROOT)}"], cwd=ROOT, capture_output=True, text=True)
    return parse(r.stdout) if r.returncode == 0 else None


def check(listed, before, found):
    """Problems: a row the list gained since `before`, and a path found that the list does not hold."""
    problems = [f"the list only shrinks: {'/'.join(r)} is new" for r in sorted(listed - before)] if before is not None else []
    problems += [f"{p}: portal role {r} on {e} reaches records by {v}, which is no identity field and not listed" for p, r, e, v in sorted(found - listed)]
    return problems


def main(argv):
    apps = [a for i, a in enumerate(argv) if i > 0 and argv[i - 1] == "--app"]
    if "--write" in argv:
        dirs = [a for a in argv[1:] if a != "--write"]
        LIST.write_text(render(unverified(package_dirs([ROOT, *dirs]))))
        return 0
    problems = check(parse(LIST.read_text()), committed(), unverified(package_dirs([ROOT, *apps])))
    for p in problems:
        print(p)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
