#!/usr/bin/env python3
"""scripts/identity_paths.py: a portal rule whose path ends anywhere but at an identity field is refused unless the
list holds it, and the list only shrinks (A11 2.3.1 rule 12, APIQ-2)."""

import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import identity_paths  # noqa: E402

ENTITIES = """
- name: Ticket
  label: Ticket
  kind: master
  fields:
    - {name: caller_email, type: data}
    - {name: caller, type: link, to: User, identity: {verified: true, address: caller_email}}
"""


def package(root: Path, via: str) -> Path:
    d = root / "packages/help"
    (d / "entities").mkdir(parents=True, exist_ok=True)
    (d / "entities/help.yaml").write_text(ENTITIES)
    (d / "package.yaml").write_text(
        f"package: help\nversion: 0.1.0\nroles:\n  - name: Callers\n    portal: true\n    permissions:\n      - {{entity: Ticket, read: true, via: {via}}}\n"
    )
    return d


def test_a_path_to_an_identity_field_is_never_listed():
    with tempfile.TemporaryDirectory() as t:
        assert identity_paths.unverified([package(Path(t), "caller")]) == set()


def test_a_path_to_an_address_is_found():
    with tempfile.TemporaryDirectory() as t:
        assert identity_paths.unverified([package(Path(t), "caller_email")]) == {("help", "Callers", "Ticket", "caller_email")}


def test_the_list_only_shrinks():
    row = ("help", "Callers", "Ticket", "caller_email")
    other = ("itsm", "IT Self Service", "Incident", "caller_email")
    # A row the committed list did not hold is refused, even for a path that exists (guard: `listed - before`).
    assert any("only shrinks" in p for p in identity_paths.check({row, other}, {other}, {row}))
    # Dropping a row is fine; an unlisted path found is refused.
    assert identity_paths.check({other}, {row, other}, set()) == []
    assert any("not listed" in p for p in identity_paths.check(set(), set(), {row}))
    # The table round-trips through its own rendering.
    assert identity_paths.parse(identity_paths.render({row, other})) == {row, other}


if __name__ == "__main__":
    for name, f in list(globals().items()):
        if name.startswith("test_"):
            f()
            print("ok", name)
