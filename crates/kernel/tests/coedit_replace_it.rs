//! A live document's earlier version put back in place (`Kernel::replace_document`, Drive's and Docs' "restore this
//! version"), against a real PostgreSQL (`FERRUM_TEST_DATABASE_URL`, reset first): one change in the document's
//! sequence, what was there just before (a change stored a moment earlier included) handed back, the document then the
//! version, and a document nobody opened live starting from its package's copy. Only someone the package's editor lets
//! write it may, and not over a change newer than the one they were shown.

use async_trait::async_trait;
use ferrum_kernel::coedit;
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, DocAccess, DocHost, Error, HookRegistry, Kernel, KernelSettings};
use ferrum_meta::Catalog;
use std::path::Path;
use std::sync::Arc;
use uuid::Uuid;

/// The package's live editor: `writer` may write every document but `hidden`, which nobody finds; anyone else reads.
struct Host {
    writer: Arc<std::sync::Mutex<Uuid>>,
    hidden: Uuid,
}

#[async_trait]
impl DocHost for Host {
    async fn access(&self, _: &Kernel, ctx: &Ctx, doc: Uuid) -> ferrum_kernel::Result<DocAccess> {
        Ok(if doc == self.hidden {
            DocAccess::None
        } else if ctx.user == *self.writer.lock().unwrap() {
            DocAccess::Write
        } else {
            DocAccess::Read
        })
    }
}

const PKG: &str = "core";
use yrs::{Transact, XmlFragment};

#[test]
fn a_version_is_put_back_in_place() {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

async fn scenario() {
    let url = std::env::var("FERRUM_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_test".into());
    let db = Db::connect(DbConfig { url, max_connections: 8, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists public cascade; drop schema if exists vault cascade; create schema public;").execute(&db.pool).await.expect("reset");
    let catalog = Catalog::load_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages")).expect("catalog");
    let (writer, hidden) = (Arc::new(std::sync::Mutex::new(Uuid::nil())), Uuid::now_v7());
    let mut hooks = HookRegistry::default();
    hooks.add_doc_host(PKG, Arc::new(Host { writer: writer.clone(), hidden }));
    let k = Kernel::boot(db, catalog, hooks, KernelSettings::default(), None).await.expect("boot");
    let tenant = k
        .create_tenant(NewTenant {
            slug: "acme".into(),
            name: "Acme".into(),
            admin_email: "admin@acme.test".into(),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: vec!["core".into()],
            settings: None,
        })
        .await
        .expect("workspace");
    let session = k.login("acme", "admin@acme.test", "Correct-Horse-9").await.unwrap();
    let admin = k.load_ctx(tenant, session.user, None, "it".into()).await.unwrap();
    *writer.lock().unwrap() = admin.user;
    let (author, id) = (admin.user, Uuid::now_v7());
    let version = coedit::encode(&coedit::from_markdown("# Plan\n\nThe version that comes back."));

    // A live document, and a change someone stored a moment before the restore.
    let mut tx = k.db.system_tenant_tx(tenant).await.unwrap();
    coedit::append(&mut tx, tenant, PKG, id, None, "# Draft\n\nTyped first.", author).await.unwrap();
    let live = coedit::load(&mut tx, tenant, PKG, id).await.unwrap().unwrap();
    let typed = {
        let f = live.doc.get_or_insert_xml_fragment(coedit::FRAGMENT);
        let mut txn = live.doc.transact_mut();
        let p = f.push_back(&mut txn, yrs::XmlElementPrelim::empty("paragraph"));
        p.push_back(&mut txn, yrs::XmlTextPrelim::new("Typed just before."));
        txn.encode_update_v1()
    };
    let last = coedit::store(&mut tx, tenant, PKG, id, &typed, &[author], "replica").await.unwrap().unwrap();
    // Someone who may only read it, a document they do not find, and a change newer than the one shown: refused.
    let mut reader = admin.clone();
    reader.user = Uuid::now_v7();
    assert!(matches!(k.replace_document(&reader, &mut tx, PKG, id, None, &version, None).await, Err(Error::Forbidden(_))), "a reader");
    assert!(matches!(k.replace_document(&admin, &mut tx, PKG, hidden, None, &version, None).await, Err(Error::NotFound(_))), "not theirs to find");
    assert!(matches!(k.replace_document(&admin, &mut tx, "other", id, None, &version, None).await, Err(Error::NotFound(_))), "no such package");
    let stale = k.replace_document(&admin, &mut tx, PKG, id, None, &version, Some(last - 1)).await;
    assert!(matches!(stale, Err(Error::Conflict(_))), "over a change they were not shown: {stale:?}");
    let (seq, before) = k.replace_document(&admin, &mut tx, PKG, id, None, &version, Some(last)).await.unwrap();
    tx.commit().await.unwrap();

    assert_eq!(seq, last + 1, "one change of its own, next in the sequence");
    let was = coedit::markdown(&coedit::decode(&before));
    assert!(was.contains("Typed first.") && was.contains("Typed just before."), "what it replaced, the last change included: {was}");
    let mut tx = k.db.system_tenant_tx(tenant).await.unwrap();
    let now = coedit::load(&mut tx, tenant, PKG, id).await.unwrap().unwrap();
    assert_eq!(coedit::markdown(&now.doc), coedit::markdown(&coedit::decode(&version)), "the version, whole");
    // Its history keeps what was typed: the change before the restore is still stored.
    let since = coedit::read_since(&mut tx, tenant, PKG, id, last - 1).await.unwrap();
    assert!(since.iter().any(|(s, data)| *s == last && data.as_deref() == Some(typed.as_slice())));

    // Nobody opened it live yet: it starts from its package's copy, which the version then replaces.
    let fresh = Uuid::now_v7();
    let initial = coedit::encode(&coedit::from_markdown("Package copy."));
    let (_, before) = k.replace_document(&admin, &mut tx, PKG, fresh, Some(&initial), &version, None).await.unwrap();
    assert_eq!(coedit::markdown(&coedit::decode(&before)).trim(), "Package copy.");
    assert!(k.replace_document(&admin, &mut tx, PKG, fresh, None, b"not a document", None).await.is_err(), "only a document's state");
    tx.commit().await.unwrap();
}
