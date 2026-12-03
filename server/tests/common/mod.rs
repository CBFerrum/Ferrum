//! What the server's tests share.

/// Empties a test database: its tables a few dozen to a statement, then the schema with what is
/// left. One `drop schema ... cascade` over every app's tables, with their indexes, policies and
/// guards, needs more locks than Postgres has by default.
pub async fn reset(pool: &sqlx::PgPool) {
    let tables: Vec<String> =
        sqlx::query_scalar("select quote_ident(tablename) from pg_tables where schemaname = 'public'").fetch_all(pool).await.expect("reset: tables");
    for chunk in tables.chunks(50) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("drop table if exists {} cascade", chunk.join(", ")))).execute(pool).await.expect("reset");
    }
    sqlx::raw_sql("drop schema if exists public cascade; drop schema if exists vault cascade; create schema public;").execute(pool).await.expect("reset");
}

/// Opens the vault of `db` as a server does as it starts, before the kernel boots: with its credential slot (from the
/// address's password; Argon2id kept cheap here), so that the apps registered through `hooks.app` use their own handles
/// as they do in the server.
#[allow(dead_code)]
pub async fn open_vault(db: &ferrum_kernel::Db, url: &str) {
    let opener = ferrum_kernel::vault::Opener {
        database_url: url.to_string(),
        file: "/nonexistent/ferrum/root.key".into(),
        kdf: ferrum_kernel::vault::Kdf { m_kib: 64, t: 1, p: 1 },
        ..Default::default()
    };
    ferrum_kernel::vault::open(db, opener, false).await.expect("the vault opens");
}

/// `who` at a screen in a request, as the server makes one for the browser's session cookie.
#[allow(dead_code)]
pub async fn at_screen(k: &ferrum_kernel::Kernel, who: &ferrum_kernel::Ctx) -> ferrum_kernel::Ctx {
    let entry = std::sync::Arc::new(ferrum_kernel::zones::Entry {
        zones: Default::default(),
        placed: ferrum_kernel::zones::Placed::Nowhere,
        address: "10.1.2.3".into(),
        credential: ferrum_kernel::zones::Credential::Cookie,
    });
    k.request_ctx_as(who.tenant, who.user, None, "it".into(), &entry, true).await.expect("at a screen")
}

/// An agent of `owner`'s holding `grants` (`{"entities": {"*": ["read"]}}`), made at their screen, and a key of it: MCP
/// and the agents' routes take only an agent's credential (A2-A3 2.10).
#[allow(dead_code)]
pub async fn agent_key(k: &ferrum_kernel::Kernel, owner: &ferrum_kernel::Ctx, grants: serde_json::Value) -> String {
    let entry = std::sync::Arc::new(ferrum_kernel::zones::Entry {
        zones: Default::default(),
        placed: ferrum_kernel::zones::Placed::Nowhere,
        address: "10.1.2.3".into(),
        credential: ferrum_kernel::zones::Credential::Cookie,
    });
    let screen = k.request_ctx_as(owner.tenant, owner.user, None, "it".into(), &entry, true).await.expect("the owner at a screen");
    let name = format!("Agent {}", &uuid::Uuid::now_v7().simple().to_string()[20..]);
    let made = k.create_agent(&screen, &serde_json::json!({"name": name, "grants": grants})).await.expect("an agent");
    let agent: uuid::Uuid = made["id"].as_str().and_then(|s| s.parse().ok()).expect("its id");
    k.create_agent_key(&screen, agent, "test", None).await.expect("its key").1
}
