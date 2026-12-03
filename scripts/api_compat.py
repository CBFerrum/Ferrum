#!/usr/bin/env python3
"""An app's API stays compatible with its previous release (gapclose/design/A11-app-apis.md 2.10, API-7).

For every operation of the app's packages (every audience) it refuses, against the previous release tag: removing an
operation, removing or renaming a parameter, making a parameter required, narrowing a parameter's type, removing a
`returns` property, narrowing its `audience`, removing an `api` field or filter; unless the operation's `sunset` has
passed. Adding operations, optional parameters and properties passes. A narrowing (an audience, a `returns` property, an
`api` field) whose CHANGELOG line cites an advisory (`security: ADV-{n}`) passes at once.

    python3 scripts/api_compat.py --app <app dir> [--since <tag>]     (default: the newest `v*` tag before HEAD)
"""

import argparse
import datetime
import re
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from identity_paths import load  # noqa: E402

AUDIENCES = ["staff", "customer", "anyone"]
ADVISORY = re.compile(r"security:\s*ADV-\d+")


def operations(entities):
    """{operation id: (entity, declaration)}: each action, and each entity's `api` read and list."""
    out = {}
    for e in entities:
        name = e.get("name", "")
        for a in e.get("actions") or []:
            out[f"{name}.{a.get('name')}"] = ("action", a)
        api = e.get("api") or {}
        for part in ("read", "list"):
            if api.get(part):
                out[f"{name}.{part}"] = (part, api[part])
    return out


def types(t):
    return set(t) if isinstance(t, list) else {t}


def advisory(changelog, op):
    """Whether a CHANGELOG line naming `op` cites an advisory."""
    return any(op in line and ADVISORY.search(line) for line in changelog.splitlines())


def problems(old, new, changelog="", today=None):
    """What breaks callers of `old` (entity definitions) in `new`, as sentences."""
    today = today or datetime.date.today()
    out = []
    before, after = operations(old), operations(new)
    for op, (kind, was) in before.items():
        contract = (was.get("contract") or {}) if kind == "action" else was
        sunset = contract.get("sunset")
        if sunset and datetime.date.fromisoformat(str(sunset)) <= today:
            continue
        if op not in after:
            out.append(f"{op}: removed before its sunset")
            continue
        now = after[op][1]
        now_contract = (now.get("contract") or {}) if kind == "action" else now
        excused = advisory(changelog, op)
        # Audience: never narrower (an advisory excuses it).
        a0, a1 = contract.get("audience", "staff"), now_contract.get("audience", "staff")
        if AUDIENCES.index(a1) < AUDIENCES.index(a0) and not excused:
            out.append(f"{op}: audience narrowed from {a0} to {a1}")
        if kind == "action":
            p0 = {p["name"]: p for p in was.get("params") or []}
            p1 = {p["name"]: p for p in now.get("params") or []}
            for name, p in p0.items():
                if name not in p1:
                    out.append(f"{op}: parameter {name} removed or renamed")
                    continue
                q = p1[name]
                if q.get("required") and not p.get("required"):
                    out.append(f"{op}: parameter {name} made required")
                if q.get("type", "data") != p.get("type", "data"):
                    out.append(f"{op}: parameter {name} narrowed from {p.get('type', 'data')} to {q.get('type', 'data')}")
            for name, p in p1.items():
                if name not in p0 and p.get("required"):
                    out.append(f"{op}: new parameter {name} is required")
            r0 = ((contract.get("returns") or {}).get("properties") or {})
            r1 = ((now_contract.get("returns") or {}).get("properties") or {})
            for name, s in r0.items():
                if name not in r1:
                    if not excused:
                        out.append(f"{op}: returns property {name} removed")
                elif not types(s.get("type", [])) <= types(r1[name].get("type", [])) and s.get("type") is not None:
                    out.append(f"{op}: returns property {name} narrowed")
        else:
            for part in ("fields", "filters"):
                gone = set(was.get(part) or []) - set(now.get(part) or [])
                if gone and not (excused and part == "fields"):
                    out.append(f"{op}: api {part} removed: {', '.join(sorted(gone))}")
    return out


def entities_at(app, rev):
    """Every entity of the app's packages, at git revision `rev` (None: the working tree)."""
    out = []
    if rev is None:
        for f in sorted(Path(app).glob("**/packages/*/entities/*.yaml")):
            out.extend(load(f.read_text()) or [])
        return out
    names = subprocess.run(["git", "-C", app, "ls-tree", "-r", "--name-only", rev], capture_output=True, text=True, check=True).stdout.split()
    for n in sorted(n for n in names if re.search(r"(^|/)packages/[^/]+/entities/[^/]+\.yaml$", n)):
        text = subprocess.run(["git", "-C", app, "show", f"{rev}:{n}"], capture_output=True, text=True, check=True).stdout
        out.extend(load(text) or [])
    return out


def main():
    a = argparse.ArgumentParser()
    a.add_argument("--app", required=True)
    a.add_argument("--since")
    args = a.parse_args()
    since = args.since
    if since is None:
        tags = subprocess.run(["git", "-C", args.app, "tag", "--list", "v*", "--sort=-creatordate", "--merged", "HEAD"], capture_output=True, text=True).stdout.split()
        since = tags[0] if tags else None
    if since is None:
        print("api_compat: no release before this one: nothing to keep compatible with")
        return 0
    changelog = Path(args.app, "CHANGELOG.md").read_text() if Path(args.app, "CHANGELOG.md").exists() else ""
    found = problems(entities_at(args.app, since), entities_at(args.app, None), changelog)
    for p in found:
        print(f"api_compat: {p} (since {since})")
    if found:
        print("api_compat: deprecate with deprecated_since and a sunset at least 90 days out, or cite an advisory (security: ADV-n)")
        return 1
    print(f"api_compat: compatible with {since}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
