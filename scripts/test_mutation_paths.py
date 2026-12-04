#!/usr/bin/env python3
"""scripts/mutation_paths.py finds an app's direct writes, by the function they are in, and leaves out
tests and comments."""

import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import mutation_paths  # noqa: E402

SOURCE = '''
pub async fn start(tx: &mut Tx) -> Result<()> {
    // update e_not_this: a comment
    sqlx::query("INSERT  INTO e_campaign_recipient (id) values ($1)").execute(tx).await?;
    let send = |r| async move {
        sqlx::query("update e_campaign_recipient set status = 'Queued'").execute(r).await
    };
    Ok(())
}

fn finish() {
    let _ = "delete from e_email_suppression where id = $1";
}

#[cfg(test)]
mod tests {
    fn writes() { let _ = "update e_test_only set x = 1"; }
}
'''

with tempfile.TemporaryDirectory() as d:
    root = Path(d)
    (root / "src").mkdir()
    (root / "src/campaign.rs").write_text(SOURCE)
    (root / "tests").mkdir()
    (root / "tests/it.rs").write_text('fn t() { let _ = "update e_in_tests set x = 1"; }')
    found = [(f, w, fn) for _, f, w, fn, _ in mutation_paths.statements("campaigns", root)]
    assert found == [
        ("src/campaign.rs", "insert into e_campaign_recipient", "start"),
        ("src/campaign.rs", "update e_campaign_recipient", "start"),
        ("src/campaign.rs", "delete from e_email_suppression", "finish"),
    ], found


def test_a_direct_write_to_a_history_entity_fails():
    with tempfile.TemporaryDirectory() as d:
        root = Path(d)
        (root / "packages/people/entities").mkdir(parents=True)
        (root / "packages/people/entities/people.yaml").write_text(
            "- name: EmployeeRecord\n  label: Employee\n  history: true\n  fields: []\n- name: Note\n  fields: []\n- {name: Grade, history: true}\n"
        )
        (root / "src").mkdir()
        (root / "src/a.rs").write_text('fn move_it() { let _ = "update e_employee_record set x = 1"; let _ = "update e_note set y = 1"; }')
        tables = mutation_paths.history_tables(root)
        assert tables == {"e_employee_record", "e_grade"}, tables
        writes = mutation_paths.history_writes(mutation_paths.statements("people", root), tables)
        assert [w[2] for w in writes] == ["update e_employee_record"], writes


def test_backfills_are_listed():
    with tempfile.TemporaryDirectory() as d:
        root = Path(d)
        (root / "packages/people").mkdir(parents=True)
        (root / "packages/people/package.yaml").write_text(
            "package: people\nbackfills:\n  - {name: serving, entity: EmployeeRecord, needs: \"t.x\", set: \"x = 1\"}\n  # a note\n  - {name: other, entity: Note, needs: \"t.y\", set: \"y = 1\"}\n"
        )
        assert mutation_paths.backfills("people", root) == [("people", "people", "serving", "EmployeeRecord"), ("people", "people", "other", "Note")]


def test_the_platform_s_own_write_to_a_history_entity_fails():
    with tempfile.TemporaryDirectory() as d:
        root = Path(d)
        (root / "packages/people/entities").mkdir(parents=True)
        (root / "packages/people/entities/people.yaml").write_text("- name: EmployeeRecord\n  history: true\n")
        (root / "crates/kernel/src").mkdir(parents=True)
        (root / "crates/kernel/src/x.rs").write_text('fn sweep() { let _ = "update e_employee_record set y = 1"; }')
        (root / "crates/kernel/tests").mkdir()
        (root / "crates/kernel/tests/it.rs").write_text('fn t() { let _ = "update e_employee_record set y = 1"; }')
        (root / "server/src").mkdir(parents=True)
        (root / "server/src/s.rs").write_text('fn other() { let _ = "update e_note set y = 1"; }')
        found = mutation_paths.history_writes(mutation_paths.platform_statements(root), mutation_paths.history_tables(root))
        assert [(f[1], f[3]) for f in found] == [("crates/kernel/src/x.rs", "sweep")], found


test_a_direct_write_to_a_history_entity_fails()
test_the_platform_s_own_write_to_a_history_entity_fails()
test_backfills_are_listed()
print("ok")
