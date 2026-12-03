#!/usr/bin/env python3
"""scripts/api_compat.py: what breaks an app's callers since its last release is refused, unless past its sunset or an
advisory's (A11 2.10, API-7). Run: python3 scripts/test_api_compat.py"""

import copy
import datetime
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import api_compat  # noqa: E402

BEFORE = [
    {
        "name": "Item",
        "api": {"read": {"audience": "anyone", "fields": ["title", "price"]}, "list": {"audience": "anyone", "fields": ["title"], "filters": ["title"]}},
        "actions": [
            {
                "name": "quote",
                "params": [{"name": "qty", "type": "int", "required": True}, {"name": "note", "type": "data"}],
                "contract": {"audience": "anyone", "returns": {"type": "object", "properties": {"total": {"type": "string"}, "lines": {"type": "array"}}}},
            },
            {"name": "old", "contract": {"audience": "customer", "deprecated": "quote", "deprecated_since": "2026-01-01", "sunset": "2026-04-01"}},
        ],
    }
]
TODAY = datetime.date(2026, 12, 4)


def after(change):
    new = copy.deepcopy(BEFORE)
    change(new[0])
    return new


def test_removing_an_operation_before_its_sunset_fails():
    gone = after(lambda e: e["actions"].pop(0))
    assert any("Item.quote: removed" in p for p in api_compat.problems(BEFORE, gone, today=TODAY)), "a removed operation passed"
    # One past its sunset may go.
    past = after(lambda e: e["actions"].pop(1))
    assert api_compat.problems(BEFORE, past, today=TODAY) == []


def test_a_new_required_param_fails():
    new = after(lambda e: e["actions"][0]["params"].append({"name": "currency", "type": "data", "required": True}))
    assert any("new parameter currency is required" in p for p in api_compat.problems(BEFORE, new, today=TODAY))
    made = after(lambda e: e["actions"][0]["params"][1].update({"required": True}))
    assert any("note made required" in p for p in api_compat.problems(BEFORE, made, today=TODAY))


def test_a_removed_returns_property_fails():
    new = after(lambda e: e["actions"][0]["contract"]["returns"]["properties"].pop("lines"))
    assert any("returns property lines removed" in p for p in api_compat.problems(BEFORE, new, today=TODAY))


def test_narrowing_audience_fails():
    new = after(lambda e: e["actions"][0]["contract"].update({"audience": "customer"}))
    assert any("audience narrowed" in p for p in api_compat.problems(BEFORE, new, today=TODAY))
    fields = after(lambda e: e["api"]["read"]["fields"].remove("price"))
    assert any("api fields removed: price" in p for p in api_compat.problems(BEFORE, fields, today=TODAY))


def test_a_narrowing_citing_an_advisory_passes():
    new = after(lambda e: (e["actions"][0]["contract"].update({"audience": "customer"}), e["api"]["read"]["fields"].remove("price")))
    log = "## 0.4.1\n- Item.quote and Item.read show less to customers (security: ADV-12)\n"
    assert api_compat.problems(BEFORE, new, log.replace("Item.read", "Item.read Item.quote"), today=TODAY) == [], "an advisory's narrowing refused"
    assert api_compat.problems(BEFORE, new, "", today=TODAY) != [], "a narrowing without one passed"


def test_an_optional_param_passes():
    new = after(lambda e: e["actions"][0]["params"].append({"name": "currency", "type": "data"}))
    new[0]["actions"].append({"name": "fresh", "contract": {"audience": "anyone"}})
    new[0]["actions"][0]["contract"]["returns"]["properties"]["tax"] = {"type": "string"}
    assert api_compat.problems(BEFORE, new, today=TODAY) == []


if __name__ == "__main__":
    for name, f in sorted(globals().items()):
        if name.startswith("test_") and callable(f):
            f()
            print(f"ok {name}")
