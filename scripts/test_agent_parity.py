#!/usr/bin/env python3
"""scripts/agent_parity.py finds an app's routes that write outside the gate and its visible actions without a
contract, leaves out tests and comments, and never lets the allowed numbers grow."""

import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import agent_parity  # noqa: E402

SITE = '''
use ferrum_kernel::{Kernel, Site};

pub struct XSite;

impl Site for XSite {
    async fn handle(&self, k: &Kernel, req: SiteRequest) -> Result<SiteResponse> {
        if req.method == "DELETE" { return gone(k).await; }
        let out = match (req.method.as_str(), segs.as_slice()) {
            ("GET", ["things"]) => list(k).await?,
            ("POST", ["things"]) => (201, make(k, &req).await?),
            ("POST", ["things", t, "close"]) => close(k, t).await?,
            ("PUT" | "PATCH", ["things", t]) => {
                k.invoke(&ctx, &Invocation::new("x.thing.rename", body)).await?;
                note(k, t).await?
            }
            ("POST", ["things", "search"]) => search(k, &req).await?,
            // ("POST", ["in", "a", "comment"]) => k.insert(&ctx, doc).await?,
            _ => return Err(Error::NotFound("x".into())),
        };
        Ok(out)
    }
}

async fn make(k: &Kernel, req: &SiteRequest) -> Result<Value> {
    let doc = shape(req)?;
    store(k, doc).await
}

async fn store(k: &Kernel, doc: Doc) -> Result<Value> {
    // k.insert(ctx, doc) in a comment writes nothing
    let ctx = Ctx::system();
    Ok(k.insert(&ctx, doc).await?.to_json())
}

async fn close(k: &Kernel, t: &str) -> Result<Value> {
    k.invoke(&ctx, &Invocation::new("x.thing.close", json!({"id": t})).key(t)).await
}

async fn note(k: &Kernel, t: &str) -> Result<Value> {
    sqlx::query("UPDATE e_x_thing SET noted = true WHERE id = $1").execute(&k.db.pool).await?;
    Ok(json!({}))
}

async fn search(k: &Kernel, req: &SiteRequest) -> Result<Value> {
    let _ = "update means nothing here without a table and set";
    k.list(&ctx, "Thing", q).await
}

async fn gone(k: &Kernel) -> Result<SiteResponse> {
    k.delete(&ctx, "Thing", id).await
}

#[cfg(test)]
mod tests {
    async fn t(k: &Kernel) { k.insert(&ctx, doc).await.unwrap(); }
}
'''

ENTITIES = '''
- name: Thing
  label: Thing
  kind: master
  fields: [{name: title, type: data}]
  actions:
    - {name: close, label: Close, contract: {effect: transactional_action, returns: {type: object}, completion: "Closed"}}
    - {name: reopen, label: Reopen, contract: {effect: transactional_action, completion: "Open again"}}
    - {name: recount, label: Recount, hidden: true}
    - {name: archive, label: Archive}
'''

PACKAGE = '''
package: x
version: 0.1.0
overlays:
  - entity: Contact
    ops:
      - {op: add_field, field: {name: thing, type: link, to: Thing}}
      - op: add_action
        action: {name: make_thing, label: Make Thing}
'''


def app_tree(d: Path) -> Path:
    root = d / "ferrum-app-x"
    (root / "src").mkdir(parents=True)
    (root / "src/site.rs").write_text(SITE)
    (root / "tests").mkdir()
    (root / "tests/it.rs").write_text('impl Site for T { async fn handle() { match m { ("POST", ["t"]) => k.insert(c, d), } } }')
    (root / "packages/x/entities").mkdir(parents=True)
    (root / "packages/x/package.yaml").write_text(PACKAGE)
    (root / "packages/x/entities/thing.yaml").write_text(ENTITIES)
    return root


def routes(root: Path) -> dict:
    return {r[2]: r for r in agent_parity.site_routes("x", root)}


def a_site_arm_reaching_a_write_two_calls_down_is_found(root):
    r = routes(root)['["things"]']
    assert r == ("x:src/site.rs", "POST", '["things"]', "make"), r


def an_arm_that_only_invokes_the_gate_passes(root):
    assert '["things", t, "close"]' not in routes(root)


def an_arm_that_invokes_and_also_writes_is_found(root):
    r = routes(root)['["things", t]']
    assert r[1] == "PUT/PATCH", r


def a_post_that_only_reads_passes(root):
    assert '["things", "search"]' not in routes(root)


def test_code_and_comments_are_left_out(root):
    assert sorted(routes(root)) == ['["things", t]', '["things"]', 'if req.method == "DELETE" { return gone(k).await; }'], routes(root)


def a_route_guarded_by_a_tuple_compared_with_a_method_is_found(d):
    root = d / "ferrum-app-z"
    (root / "src").mkdir(parents=True)
    (root / "src/site.rs").write_text('''
impl Site for ZSite {
    async fn handle(&self, k: &Kernel, req: SiteRequest) -> Result<SiteResponse> {
        if (req.method.as_str(), req.path.trim_matches('/')) != ("POST", "discovery") {
            return Err(Error::NotFound("z".into()));
        }
        k.insert(&ctx, doc).await?;
        Ok(SiteResponse::json(200, &json!({})))
    }
}
''')
    found = agent_parity.site_routes("z", root)
    assert [(r[1], r[3]) for r in found] == [("POST", "?")], found


def a_method_test_outside_an_arm_is_found_for_a_person_to_read(root):
    r = routes(root)['if req.method == "DELETE" { return gone(k).await; }']
    assert r[1:] == ("DELETE", r[2], "?"), r


def a_hidden_action_needs_no_contract(root):
    found = {a[3] for a in agent_parity.actions("x", root)}
    assert "recount" not in found and "close" not in found, found


def a_visible_action_without_returns_is_found(root):
    found = {a[3]: a for a in agent_parity.actions("x", root)}
    assert found["reopen"] == ("x", "x", "Thing", "reopen") and "archive" in found, found


def an_overlay_add_action_is_read(root):
    found = {a[3]: a for a in agent_parity.actions("x", root)}
    assert found["make_thing"] == ("x", "x", "Contact", "make_thing"), found


def registry(d: Path, routes_allowed: int, actions_allowed: int) -> None:
    agent_parity.REGISTRY = d / "agent-parity.md"
    agent_parity.REGISTRY.write_text(
        f"# Agent parity\n\nRoutes in debt allowed: {routes_allowed}\nActions without a contract allowed: {actions_allowed}\n\n"
        "## Routes\n\n| Where | Method | Route | Handler | Kind |\n|---|---|---|---|---|\n"
        "| `x:src/site.rs` | POST | `[\"a\"]` | `a` | debt |\n"
        "| `x:src/site.rs` | POST | `[\"b\" \\| \"c\"]` | `b` | debt |\n\n"
        "## Actions without a contract\n\n| App | Package | Entity | Action |\n|---|---|---|---|\n| x | x | Thing | archive |\n"
    )


FOUND_ROUTES = [("x:src/site.rs", "POST", '["a"]', "a"), ("x:src/site.rs", "POST", '["b" | "c"]', "b")]
FOUND_ACTIONS = [("x", "x", "Thing", "archive"), ("x", "x", "Thing", "reopen")]


def write_never_raises_the_allowed_numbers(d):
    registry(d, 1, 1)
    reg = agent_parity.read_registry()
    assert len(reg["routes"]) == 2 and reg["routes"][1][2] == '["b" | "c"]', reg["routes"]
    problems = agent_parity.problems(FOUND_ROUTES, FOUND_ACTIONS, reg, set())
    assert any("2 routes in debt, 1 allowed" in p for p in problems), problems
    agent_parity.write_registry(FOUND_ROUTES, FOUND_ACTIONS, reg)
    reg = agent_parity.read_registry()
    assert (reg["allowed_routes"], reg["allowed_actions"]) == (1, 1), reg
    problems = agent_parity.problems(FOUND_ROUTES, FOUND_ACTIONS, reg, set())
    assert any("2 routes in debt, 1 allowed" in p for p in problems), problems
    assert any("2 visible actions without a contract, 1 allowed" in p for p in problems), problems


def write_lowers_them(d):
    registry(d, 5, 5)
    reg = agent_parity.read_registry()
    found = FOUND_ROUTES[:1] + [("x:src/site.rs", "DELETE", '["n"]', "n")]
    assert agent_parity.problems(found, FOUND_ACTIONS[:1], reg, set()) == [
        "not in the registry: `x:src/site.rs` DELETE `[\"n\"]` `n`",
        "in the registry, not in the code: `x:src/site.rs` POST `[\"b\" | \"c\"]` `b`",
    ], agent_parity.problems(found, FOUND_ACTIONS[:1], reg, set())
    agent_parity.write_registry(found, FOUND_ACTIONS[:1], reg)
    reg = agent_parity.read_registry()
    assert (reg["allowed_routes"], reg["allowed_actions"]) == (1, 1), reg
    assert reg["routes"][0][4] == agent_parity.UNCLASSIFIED and reg["routes"][1][4] == "debt", reg["routes"]
    assert agent_parity.problems(found, FOUND_ACTIONS[:1], reg, set()) == ["no kind yet: `x:src/site.rs` DELETE `[\"n\"]` `n`"]
    # A kind given by a person: the check passes, and an operation must name one there is.
    text = agent_parity.REGISTRY.read_text().replace(agent_parity.UNCLASSIFIED, "operation: *.delete")
    agent_parity.REGISTRY.write_text(text)
    assert agent_parity.problems(found, FOUND_ACTIONS[:1], agent_parity.read_registry(), set()) == []
    agent_parity.REGISTRY.write_text(text.replace("*.delete", "remove_thing"))
    assert agent_parity.problems(found, FOUND_ACTIONS[:1], agent_parity.read_registry(), {"delete_record"}) == [
        "not a kind: `x:src/site.rs` DELETE `[\"n\"]` `n`: operation: remove_thing"
    ]


def the_routes_number_is_set_once_every_route_has_a_kind(d):
    registry(d, 0, 9)
    agent_parity.REGISTRY.write_text(agent_parity.REGISTRY.read_text().replace("Routes in debt allowed: 0\n", "").replace("| debt |", "| unclassified |"))
    found = FOUND_ROUTES
    agent_parity.write_registry(found, [], agent_parity.read_registry())
    assert agent_parity.read_registry()["allowed_routes"] is None
    agent_parity.REGISTRY.write_text(agent_parity.REGISTRY.read_text().replace("| unclassified |", "| debt |"))
    agent_parity.write_registry(found, [], agent_parity.read_registry())
    reg = agent_parity.read_registry()
    assert (reg["allowed_routes"], reg["allowed_actions"]) == (2, 0), reg
    assert agent_parity.problems(found, [], reg, set()) == [], agent_parity.problems(found, [], reg, set())


CONTROLLER = '''
pub fn routes() -> Routes {
    use axum::routing::{get, post as p};
    Routes::new()
        .prefix("/api")
        .add("/things", get(list).post(create))
        // .add("/old", post(old))
        .add("/things/{id}", axum::routing::put(change).delete(remove).layer(DefaultBodyLimit::max(MAX)))
        .add("/mcp", p(serve))
}

pub fn more() -> Routes {
    Routes::new().add("/files/{id}", any(files))
}
'''


def platform_routes_are_read_with_their_prefix(d):
    (d / "server/src/controllers").mkdir(parents=True)
    (d / "server/src/controllers/things.rs").write_text(CONTROLLER)
    found = agent_parity.platform_routes(d)
    where = "server/src/controllers/things.rs"
    assert found == [
        (where, "POST", "/api/things", "create"),
        (where, "PUT", "/api/things/{id}", "change"),
        (where, "DELETE", "/api/things/{id}", "remove"),
        (where, "POST", "/api/mcp", "serve"),
        (where, "ANY", "/files/{id}", "files"),
    ], found


AGENT_ENTITIES = '''
- name: Mail
  label: Mail
  kind: master
  fields: [{name: status, type: select, options: [Queued, Sending, Sent, Withheld]}, {name: body, type: text}]
  agent:
    money: false
    decides: false
    sends: {field: status, waiting: [Queued], sending: [Sending], done: [Sent], ended: [Withheld]}
    external: [create]
  actions:
    - {name: resend, label: Resend, contract: {effect: external_effect, returns: {type: object}, completion: "Sent", agent: {money: false, destructive: false, decides: false}}}
    - {name: purge, label: Purge, hidden: true, contract: {effect: transactional_action, completion: "Gone"}}
    - {name: tidy, label: Tidy, hidden: true}
    - {name: peek, label: Peek, read_only: true, contract: {effect: query, completion: "Seen"}}
    - {name: stamp, label: Stamp, effects: [{type: set_fields, values: {body: "'x'"}}]}
- name: Note
  label: Note
  kind: master
  fields: [{name: state, type: select, options: [Open, Done]}]
  agent: {money: false, decides: false, sends: false}
- name: Loose
  label: Loose
  kind: master
  agent: {money: false, decides: false}
- name: Line
  label: Line
  kind: child
'''

AGENT_PACKAGE = '''
package: y
version: 0.1.0
plain_tables: [y_kept]
'''

AGENT_SQL = "create table y_kept (id uuid);\\ncreate table y_stray (id uuid); -- create table y_commented (x int)\\n"

AGENT_RUST = """
use ferrum_kernel::{Kernel, hooks::EventSink, jobs::JobHandler};

pub struct Sink;
impl EventSink for Sink {
    fn name(&self) -> &'static str { "y" }
    async fn on_event(&self, k: &Kernel, e: &Event) -> Result<()> { Ok(()) }
}

pub struct Declared;
impl EventSink for Declared {
    async fn agent_classes(&self, k: &Kernel, t: Uuid, topic: &str) -> Result<SinkUse> { Ok(SinkUse::Does(vec![])) }
    async fn on_event(&self, k: &Kernel, e: &Event) -> Result<()> { Ok(()) }
}

pub struct Job;
impl JobHandler for Job {
    fn kind(&self) -> &'static str { "y.job" }
}

async fn upkeep(k: &Kernel) -> Result<()> {
    tokio::spawn(async move { send().await });
    let c = reqwest::Client::new();
    sqlx::query("update e_mail set status = 'Sent' where id = $1").execute(&k.db.pool).await?;
    let due = sqlx::query("select id from e_mail where status = 'Queued'").fetch_all(&mut *tx).await?;
    let free = sqlx::query("select id from e_mail where status = 'Queued' and ferrum_agent_free(agent_stamp)").fetch_all(&mut *tx).await?;
    sqlx::query("select set_config('ferrum.agent', '', true)").execute(&mut *tx).await?;
    // tokio::spawn in a comment is no door
    let s = "tokio::spawn in a string is none either";
    Ferrum::Trace::spawn(async move { ok().await });
    let notes = sqlx::query("select id from e_note where state = 'Open'").fetch_all(&mut *tx).await?;
    outbox::enqueue(&mut tx, notes).await?;
    Ok(())
}
"""


def agent_tree(d: Path) -> Path:
    root = d / "ferrum-app-y"
    (root / "src").mkdir(parents=True)
    (root / "src/upkeep.rs").write_text(AGENT_RUST)
    (root / "packages/y/entities").mkdir(parents=True)
    (root / "packages/y/sql").mkdir(parents=True)
    (root / "packages/y/package.yaml").write_text(AGENT_PACKAGE)
    (root / "packages/y/entities/mail.yaml").write_text(AGENT_ENTITIES)
    (root / "packages/y/sql/1.sql").write_text(AGENT_SQL)
    return root


def an_unclassified_entity_and_action_are_listed(d):
    found = set(agent_parity.unclassified("y", agent_tree(d / "u")))
    assert ("y", "y", "Loose", "record") in found and ("y", "y", "Mail", "record") not in found, found
    assert ("y", "y", "Note", "record") not in found, "sends: false is a complete block"
    assert ("y", "y", "Line", "record") not in found, "a line has no record operations of its own"


def hidden_actions_with_a_contract_are_counted(d):
    found = {a[3] for a in agent_parity.unclassified("y", agent_tree(d / "h"))}
    assert "purge" in found, "hidden, with a contract: the catalog shows it"
    assert not {"tidy", "peek", "stamp", "resend"} & found, found


def doors_outside_the_kernel_are_listed(d):
    found = agent_parity.doors("y", agent_tree(d / "d"))
    kinds = [door for _, _, door in found]
    for kind in ["plain tokio::spawn", "a client of its own", "Db.pool", "the agents' marks", "EventSink without agent_classes",
                 "JobHandler without agent_classes", "SQL writing an entity's table: e_mail", "Mail's waiting records selected without ferrum_agent_free",
                 "a table in neither money_tables nor plain_tables: y_stray", "Mail sends, and no code takes its records through restore_record"]:
        assert kind in kinds, (kind, kinds)
    assert kinds.count("plain tokio::spawn") == 1, "a comment, a string and Trace::spawn are none"
    assert kinds.count("EventSink without agent_classes") == 1, "the sink that says them is none"
    assert kinds.count("Mail's waiting records selected without ferrum_agent_free") == 1, "the selection asking ferrum_agent_free is none"
    assert not any("y_kept" in k or "y_commented" in k for k in kinds), kinds
    assert ("y", "src/upkeep.rs:22", "plain tokio::spawn") in found, found
    assert kinds.count("the agents' marks") == 1, "the stamp given to ferrum_agent_free is no door"


def a_state_read_before_a_door_goes_first_on_the_review_list(d):
    root = agent_tree(d / "r")
    (root / "packages/y/entities/other.yaml").write_text(
        "- {name: Quiet, label: Quiet, kind: master, fields: [{name: phase, type: select, options: [A]}], agent: {money: false, decides: false, sends: false}}\n"
    )
    assert agent_parity.review("y", root) == [("y", "y", "Note"), ("y", "y", "Quiet")], agent_parity.review("y", root)


def write_never_raises_either_number(d):
    registry(d, 2, 1)
    ops = [("y", "y", "Loose", "record"), ("y", "y", "Mail", "purge")]
    found_doors = [("y", "src/upkeep.rs:22", "plain tokio::spawn")]
    agent_parity.write_registry(FOUND_ROUTES, FOUND_ACTIONS[:1], agent_parity.read_registry(), ops, found_doors)
    reg = agent_parity.read_registry()
    assert (reg["allowed_ops"], reg["allowed_doors"]) == (2, 1), reg
    assert reg["ops"] == ops and reg["doors"] == found_doors, reg
    assert agent_parity.problems(FOUND_ROUTES, FOUND_ACTIONS[:1], reg, set(), None, ops, found_doors) == []
    # A door's line moving is no news; a new one is, and no --write takes it in.
    moved = [("y", "src/upkeep.rs:40", "plain tokio::spawn")]
    assert agent_parity.problems(FOUND_ROUTES, FOUND_ACTIONS[:1], reg, set(), None, ops, moved) == []
    more = ops + [("y", "y", "Note", "close")]
    problems = agent_parity.problems(FOUND_ROUTES, FOUND_ACTIONS[:1], reg, set(), None, more, found_doors)
    assert any(p.startswith("new operation without an agent block: y y Note close: give action close of Note") for p in problems), problems
    agent_parity.write_registry(FOUND_ROUTES, FOUND_ACTIONS[:1], reg, more, found_doors + [("y", "src/upkeep.rs:50", "Db.pool")])
    reg = agent_parity.read_registry()
    assert (reg["allowed_ops"], reg["ops"], reg["doors"]) == (2, ops, found_doors), "a --write never takes a new one in"
    agent_parity.write_registry(FOUND_ROUTES, FOUND_ACTIONS[:1], reg, ops[:1], [])
    reg = agent_parity.read_registry()
    assert (reg["allowed_ops"], reg["allowed_doors"]) == (1, 0), "and lowers it"


def todays_debt_is_taken_once_and_a_new_one_fails_by_name(d):
    registry(d, 2, 1)
    reg = agent_parity.read_registry()
    assert (reg["allowed_ops"], reg["allowed_doors"]) == (None, None)
    debt = [("y", "y", "Loose", "record")]
    # Before the first --write after AG-4 lands, nothing of the agents' fails: what apps have is today's debt.
    assert agent_parity.agents_problems(reg, debt, [("y", "src/a.rs:1", "Db.pool")]) == []
    assert agent_parity.agents_problems(reg, debt, [("y", "src/a.rs:1", "Db.pool")], "y") == []
    agent_parity.write_registry(FOUND_ROUTES, FOUND_ACTIONS[:1], reg, debt, [("y", "src/a.rs:1", "Db.pool")])
    reg = agent_parity.read_registry()
    assert (reg["allowed_ops"], reg["allowed_doors"]) == (1, 1), reg
    # After it an app that added nothing new passes; one that did is told what to add.
    assert agent_parity.agents_problems(reg, debt, [("y", "src/a.rs:9", "Db.pool")], "y") == []
    fresh = agent_parity.agents_problems(reg, debt + [("y", "y", "Fresh", "record"), ("y", "y", "Fresh", "close")], [], "y")
    assert fresh == [
        "new operation without an agent block: y y Fresh close: give action close of Fresh "
        "`contract: {agent: {money: false, destructive: false, decides: false}}` (or what it moves, destroys and decides)",
        "new operation without an agent block: y y Fresh record: give entity Fresh "
        "`agent: {money: false, decides: false, sends: false}` (or what it moves, decides and sends)",
    ], fresh
    # A door an app cannot close yet never fails, and stays outside the number; one it can close does fail.
    job = ("y", "src/a.rs:3", "JobHandler without agent_classes")
    assert agent_parity.agents_problems(reg, debt, [("y", "src/a.rs:1", "Db.pool"), job], "y") == []
    agent_parity.write_registry(FOUND_ROUTES, FOUND_ACTIONS[:1], reg, debt, [("y", "src/a.rs:1", "Db.pool"), job])
    reg = agent_parity.read_registry()
    assert reg["allowed_doors"] == 1 and job in reg["doors"], reg
    assert agent_parity.agents_problems(reg, debt, [("y", "src/b.rs:2", "plain tokio::spawn")], "y") == [
        "new door outside the kernel: y src/b.rs plain tokio::spawn: go through the kernel (A2-A3 2.3)"
    ]


def the_platform_packages_are_read(d):
    root = d / "p"
    (root / "packages/core/entities").mkdir(parents=True)
    (root / "packages/core/package.yaml").write_text("package: core\nversion: 1.0.0\n")
    (root / "packages/core/entities/c.yaml").write_text("- {name: Company, label: Company, kind: master}\n")
    where = agent_parity.platform_packages(root)
    assert where["platform"] == root / "packages" and where["ops"] == root / "crates/ops/packages", where
    assert agent_parity.unclassified("platform", where["platform"]) == [("platform", "core", "Company", "record")]


CASES = [
    a_site_arm_reaching_a_write_two_calls_down_is_found,
    an_arm_that_only_invokes_the_gate_passes,
    an_arm_that_invokes_and_also_writes_is_found,
    a_post_that_only_reads_passes,
    test_code_and_comments_are_left_out,
    a_method_test_outside_an_arm_is_found_for_a_person_to_read,
    a_hidden_action_needs_no_contract,
    a_visible_action_without_returns_is_found,
    an_overlay_add_action_is_read,
]

def test_portal_undeclared_only_shrinks(d: Path):
    """API-3a's interim list (A11 2.2 R25): a portal role's grant on an entity declaring nothing for customers is found,
    one declared is not, and a pair the list gained is refused (guard: `listed - before` in undeclared_problems)."""
    pkg = d / "portal_app" / "packages" / "help"
    (pkg / "entities").mkdir(parents=True, exist_ok=True)
    (pkg / "package.yaml").write_text(
        "package: help\nversion: 0.1.0\nroles:\n  - name: Callers\n    portal: true\n    permissions:\n"
        "      - {entity: Ticket, read: true, create: true, actions: [rate, close]}\n      - {entity: Faq, read: true}\n"
    )
    (pkg / "entities" / "help.yaml").write_text(
        "- name: Ticket\n  label: Ticket\n  kind: master\n  fields: [{name: title, type: data}]\n"
        "  actions:\n    - {name: rate, label: Rate, contract: {effect: transactional_action, completion: Rated, audience: customer, returns: {type: object, properties: {}}}}\n"
        "    - {name: close, label: Close}\n"
        "- name: Faq\n  label: Faq\n  kind: master\n  fields: [{name: q, type: data}]\n  api: {read: {audience: anyone, fields: [q]}}\n"
    )
    found = agent_parity.portal_undeclared(d / "portal_app")
    assert found == {("Ticket", "read"), ("Ticket", "create"), ("Ticket", "attach"), ("Ticket", "action:close")}, found
    listed = set(found)
    assert agent_parity.undeclared_problems(listed, set(found), found) == []
    assert any("only shrinks" in p for p in agent_parity.undeclared_problems(listed | {("Faq", "read")}, set(found), found))
    assert any("not listed" in p for p in agent_parity.undeclared_problems(listed - {("Ticket", "read")}, None, found))
    assert agent_parity.read_undeclared("# head\nTicket read\nTicket action:close\n") == {("Ticket", "read"), ("Ticket", "action:close")}


with tempfile.TemporaryDirectory() as d:
    root = app_tree(Path(d))
    for case in CASES:
        case(root)
    for case in (write_never_raises_the_allowed_numbers, write_lowers_them, the_routes_number_is_set_once_every_route_has_a_kind,
                 platform_routes_are_read_with_their_prefix, an_unclassified_entity_and_action_are_listed,
                 hidden_actions_with_a_contract_are_counted, doors_outside_the_kernel_are_listed,
                 a_state_read_before_a_door_goes_first_on_the_review_list, write_never_raises_either_number, the_platform_packages_are_read,
                 todays_debt_is_taken_once_and_a_new_one_fails_by_name,
                 a_route_guarded_by_a_tuple_compared_with_a_method_is_found, test_portal_undeclared_only_shrinks):
        case(Path(d))
print("agent_parity: ok")
