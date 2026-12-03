//! MCP under the agents' policy (gapclose/design/A2-A3-agents.md 2.9.3, 2.10, row AG-9) against a real PostgreSQL
//! (`FERRUM_MCP_AGENTS_TEST_DATABASE_URL`, emptied first): an agent sees and runs only the tools declared for agents;
//! a read writes nothing, a change answers a receipt or a pending request, the rest is refused; a person's tools are as
//! they were; agents work only where the workspace turns them on.

use ferrum_kernel::{Ctx, Kernel, KernelSettings, Result, Trace};
use ferrum_mcp::{AgentUse, ToolProvider};
use ferrum_meta::Package;
use ferrum_testkit::{Kit, Workspace, at_screen, database, obj, refused, run, uid};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::OnceCell;
use uuid::Uuid;

const PACKAGE: &str = r#"package: mcpagents
version: 0.1.0
depends: [core]
roles:
  - name: Clerk
    permissions:
      - {entity: AgentNote, read: true, write: true, create: true, delete: true}
      - {entity: AgentMemo, read: true, write: true, create: true}
"#;

const NOTE: &str = "name: AgentNote\nlabel: Note\nkind: master\nfields:\n  - {name: body, label: Body, type: data}\nagent:\n  money: false\n  decides: false\n  sends: false\n";
/// Classified by nothing: an agent's change of it waits for a person.
const MEMO: &str = "name: AgentMemo\nlabel: Memo\nkind: master\nfields:\n  - {name: body, label: Body, type: data}\n";

fn package() -> Package {
    let files = BTreeMap::from([
        ("package.yaml".to_string(), PACKAGE.to_string()),
        ("entities/agent_note.yaml".to_string(), NOTE.to_string()),
        ("entities/agent_memo.yaml".to_string(), MEMO.to_string()),
    ]);
    ferrum_meta::catalog::load_package_files(&files).expect("package")
}

/// A host's tool that says nothing about agents.
struct Undeclared;

#[async_trait::async_trait]
impl ToolProvider for Undeclared {
    fn tools(&self, _: &Ctx) -> Vec<Value> {
        vec![ferrum_mcp::tool_definition("x_host_tool", "Host tool", "A host's own tool", json!({}), &[], true, false, true)]
    }
    async fn call(&self, _: &Kernel, _: &Ctx, name: &str, _: &Value) -> Option<Result<Value>> {
        (name == "x_host_tool").then(|| Ok(json!({"ran": true})))
    }
}

static KIT: OnceCell<Kit> = OnceCell::const_new();

struct World {
    kit: &'static Kit,
    ws: Workspace,
    owner: Ctx,
    agent: Uuid,
    actx: Ctx,
}

async fn world(slug: &str) -> World {
    let kit = KIT
        .get_or_init(|| async { Kit::boot_with(&database("FERRUM_MCP_AGENTS_TEST_DATABASE_URL"), &[], vec![package()], KernelSettings::default()).await })
        .await;
    let ws = kit.workspace(slug, &["mcpagents"], Value::Null).await;
    let owner = ws.user(&format!("owner@{slug}.test"), &["Clerk"]).await;
    let admin = at_screen(&kit.k, &ws.admin).await;
    let grants = json!({"entities": {"*": ["read", "write", "create", "delete"]}});
    let agent = uid(&kit.k.create_agent(&admin, &json!({"name": "Helper", "owner": owner.user, "grants": grants})).await.expect("the agent"));
    let actx = kit.k.agent_ctx(&owner, agent).await.expect("its context");
    World { kit, ws, owner, agent, actx }
}

impl World {
    fn k(&self) -> &Kernel {
        &self.kit.k
    }
    /// A JSON-RPC call as the agent's request makes it at `/mcp` (its trace names it), with `providers`.
    async fn as_agent(&self, method: &str, params: Value, providers: &[&dyn ToolProvider]) -> Value {
        let msg = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let trace = Trace { agent: Arc::new(std::sync::OnceLock::from(self.agent)), ..Default::default() };
        trace.scope(ferrum_mcp::handle_with(self.k(), &self.actx, msg, providers)).await.expect("a response")
    }
    async fn as_person(&self, ctx: &Ctx, method: &str, params: Value, providers: &[&dyn ToolProvider]) -> Value {
        let msg = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        ferrum_mcp::handle_with(self.k(), ctx, msg, providers).await.expect("a response")
    }
    /// Rows of every table of the workspace (but the agent's own tallies), summed.
    async fn rows(&self) -> i64 {
        let mut tx = self.k().db.system_tx().await.unwrap();
        let tables: Vec<String> = sqlx::query_scalar(
            "select c.table_name from information_schema.columns c join information_schema.tables t on t.table_schema = c.table_schema and t.table_name = c.table_name \
             where c.table_schema = 'public' and c.column_name = 'tenant_id' and t.table_type = 'BASE TABLE' and c.table_name not in ('agent_day', 'agent')",
        )
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        let mut n = 0;
        for t in tables {
            let c: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select count(*) from \"{t}\" where tenant_id = $1")))
                .bind(self.ws.tenant)
                .fetch_one(&mut *tx)
                .await
                .unwrap_or(0);
            n += c;
        }
        tx.commit().await.unwrap();
        n
    }
}

fn tool_names(r: &Value) -> Vec<String> {
    r["result"]["tools"].as_array().expect("tools").iter().map(|t| t["name"].as_str().unwrap().to_string()).collect()
}

#[test]
fn every_agent_tool_is_refused_or_receipted() {
    run(async {
        let w = world("ag9-every").await;
        let listed = tool_names(&w.as_agent("tools/list", json!({}), &[]).await);
        assert!(!listed.iter().any(|n| n == "bulk_records" || n == "customize_entity"), "{listed:?}");
        for name in &listed {
            let args = match name.as_str() {
                "create_record" => json!({"entity": "AgentNote", "data": {"body": "by the agent"}, "idempotency_key": "ag9-every-create"}),
                "describe_entity" | "search_records" => json!({"entity": "AgentNote"}),
                _ => json!({}),
            };
            let before = w.rows().await;
            let r = w.as_agent("tools/call", json!({"name": name, "arguments": args}), &[]).await;
            let result = &r["result"];
            let after = w.rows().await;
            let changed = after != before;
            if result["isError"] == json!(true) || r.get("error").is_some() {
                assert!(!changed, "{name} refused, yet wrote");
                continue;
            }
            let shown = &result["structuredContent"];
            match name.as_str() {
                "create_record"
                | "update_record"
                | "delete_record"
                | "submit_record"
                | "cancel_record"
                | "amend_record"
                | "run_action"
                | "workflow_transition"
                | "invoke_capability"
                | "invoke_batch"
                | "add_comment"
                | "assign_record"
                | "set_tags" => assert!(
                    shown.get("capability").is_some() || shown.get("receipts").is_some() || shown["request"]["status"] == json!("pending"),
                    "{name} answers a receipt or a pending request (guard: gate-tool-has-receipt): {shown}"
                ),
                "cancel_request" => {}
                _ => assert!(!changed, "{name} is a read and wrote nothing (guard: read-writes-nothing): {before} then {after}"),
            }
        }
        for name in ["bulk_records", "customize_entity"] {
            let r = w.as_agent("tools/call", json!({"name": name, "arguments": {}}), &[]).await;
            assert_eq!(r["result"]["isError"], json!(true), "{name}: {r}");
            assert!(r["result"]["content"][0]["text"].as_str().unwrap_or_default().contains("not a tool for agents"), "{name}: {r}");
        }
    });
}

#[test]
fn an_undeclared_provider_tool_is_refused() {
    run(async {
        let w = world("ag9-undeclared").await;
        let host: &[&dyn ToolProvider] = &[&Undeclared];
        assert_eq!(Undeclared.agent_use("x_host_tool"), AgentUse::No, "the default");
        assert!(!tool_names(&w.as_agent("tools/list", json!({}), host).await).contains(&"x_host_tool".to_string()), "not listed for an agent");
        let r = w.as_agent("tools/call", json!({"name": "x_host_tool", "arguments": {}}), host).await;
        assert!(
            r["result"]["isError"] == json!(true) && r["result"]["content"][0]["text"].as_str().unwrap_or_default().contains("not a tool for agents"),
            "refused, never run (guard: undeclared-tool-refused): {r}"
        );
        let person = w.as_person(&w.owner, "tools/call", json!({"name": "x_host_tool", "arguments": {}}), host).await;
        assert_eq!(person["result"]["structuredContent"], json!({"ran": true}), "a person's runs as before");
    });
}

#[test]
fn get_request_answers_requests_and_jobs_its_owner_queued() {
    run(async {
        let w = world("ag9-get-request").await;
        let args = json!({"entity": "AgentMemo", "data": {"body": "asks"}, "idempotency_key": "ag9-get-req-1"});
        let r = w.as_agent("tools/call", json!({"name": "create_record", "arguments": args}), &[]).await;
        let request = r["result"]["structuredContent"]["request"]["id"].as_str().map(str::to_string).unwrap_or_else(|| panic!("pending: {r}"));
        let got = w.as_agent("tools/call", json!({"name": "get_request", "arguments": {"request": format!("request:{request}")}}), &[]).await;
        assert_eq!(got["result"]["structuredContent"]["status"], json!("working"), "{got}");
        // A job its call queued for its owner (agent_id and created_by): its to read.
        let mut tx = w.k().db.tenant_tx(w.ws.tenant).await.unwrap();
        sqlx::query("select set_config('ferrum.agent', $1, true)").bind(w.agent.to_string()).execute(&mut *tx).await.unwrap();
        let job = ferrum_kernel::jobs::enqueue(&mut tx, w.ws.tenant, Some(w.owner.user), ferrum_kernel::jobs::NewJob::new("mcpagents.nothing", json!({})))
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let got = w.as_agent("tools/call", json!({"name": "get_request", "arguments": {"request": format!("job:{job}")}}), &[]).await;
        assert_eq!(got["result"]["structuredContent"]["taskId"], json!(format!("job:{job}")), "{got}");
    });
}

#[test]
fn a_system_job_from_an_agents_call_is_not_its_to_read_or_cancel() {
    run(async {
        let w = world("ag9-system-job").await;
        let mut tx = w.k().db.tenant_tx(w.ws.tenant).await.unwrap();
        sqlx::query("select set_config('ferrum.agent', $1, true)").bind(w.agent.to_string()).execute(&mut *tx).await.unwrap();
        let job = ferrum_kernel::jobs::enqueue(&mut tx, w.ws.tenant, None, ferrum_kernel::jobs::NewJob::new("mcpagents.nothing", json!({}))).await.unwrap();
        tx.commit().await.unwrap();
        for tool in ["get_request", "cancel_request"] {
            let r = w.as_agent("tools/call", json!({"name": tool, "arguments": {"request": format!("job:{job}")}}), &[]).await;
            assert_eq!(r["result"]["isError"], json!(true), "{tool}: a system job is not its (C:N9): {r}");
        }
        let mut tx = w.k().db.tenant_tx(w.ws.tenant).await.unwrap();
        let asked: bool = sqlx::query_scalar("select cancel_requested from job where id = $1").bind(job).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert!(!asked, "not cancelled");
    });
}

#[test]
fn list_capabilities_says_what_waits_for_a_person() {
    run(async {
        let w = world("ag9-for-you").await;
        let r = w.as_agent("tools/call", json!({"name": "list_capabilities", "arguments": {"app": "mcpagents", "limit": 50}}), &[]).await;
        let caps = r["result"]["structuredContent"]["capabilities"].as_array().cloned().unwrap_or_default();
        let of = |id: &str| caps.iter().find(|c| c["id"] == json!(id)).map(|c| c["for_you"].clone()).unwrap_or(Value::Null);
        assert_eq!(of("mcpagents.agent_note.create"), json!("runs"), "{caps:?}");
        assert_eq!(of("mcpagents.agent_memo.create"), json!("a person decides"), "{caps:?}");
    });
}

#[test]
fn a_persons_tools_are_unchanged() {
    run(async {
        let w = world("ag9-person").await;
        let admin = w.ws.admin.clone();
        let names = tool_names(&w.as_person(&admin, "tools/list", json!({}), &[]).await);
        for t in ["bulk_records", "customize_entity", "create_record", "get_request"] {
            assert!(names.contains(&t.to_string()), "{t} for a person: {names:?}");
        }
        let r = w.as_person(&admin, "tools/call", json!({"name": "list_capabilities", "arguments": {"app": "mcpagents"}}), &[]).await;
        let caps = r["result"]["structuredContent"]["capabilities"].as_array().cloned().unwrap_or_default();
        assert!(!caps.is_empty() && caps.iter().all(|c| c.get("for_you").is_none()), "nothing of agents for a person: {caps:?}");
    });
}

#[test]
fn agents_open_where_the_workspace_says() {
    run(async {
        let kit = KIT
            .get_or_init(|| async { Kit::boot_with(&database("FERRUM_MCP_AGENTS_TEST_DATABASE_URL"), &[], vec![package()], KernelSettings::default()).await })
            .await;
        let off = kit.workspace("ag9-off", &["mcpagents"], json!({"agents": {"enabled": false}})).await;
        assert!(!kit.k.agents_open(off.tenant).await.unwrap(), "off where the workspace says (guard: setting-off-refuses)");
        let admin = at_screen(&kit.k, &off.admin).await;
        refused(kit.k.create_agent(&admin, &json!({"name": "Nope"})).await, "agents off", "turned off in this workspace");
        kit.k.update_tenant_settings(&admin, &obj(json!({"agents": {"enabled": true}}))).await.expect("turned on");
        assert!(kit.k.agents_open(off.tenant).await.unwrap(), "open once turned on");
        kit.k.create_agent(&admin, &json!({"name": "Now"})).await.expect("made");
        assert!(!ferrum_kernel::agent::Settings::default().enabled, "a workspace that says nothing has agents off");
    });
}
