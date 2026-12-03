//! The agents' fence and stamp reach a database an earlier build synced (gapclose/reports/AG-6b-1-review.md H1), against a
//! real PostgreSQL (`FERRUM_TEST_DATABASE_URL`, emptied first): a start syncs once for a new DDL version though no package
//! changed, puts the fence back on an entity table that lacks it, and the stamp and the claim on a table whose records
//! wait to be sent. Alone in its binary: it takes a table's fence and stamp away.

use ferrum_kernel::KernelSettings;
use ferrum_meta::agents::Class;
use ferrum_testkit::{Kit, agent_run, database, refused, run};
use std::collections::BTreeMap;
use uuid::Uuid;

/// A package whose notices wait to be sent (A2-A3 2.2 `sends`).
fn package() -> ferrum_meta::Package {
    let notice = "name: Notice\nlabel: Notice\nkind: master\nfields:\n  - {name: status, label: Status, type: select, options: [Queued, Sending, Sent, Withheld]}\n\
                  agent:\n  money: false\n  decides: false\n  sends: {field: status, waiting: [Queued], sending: [Sending], done: [Sent], ended: [Withheld]}\n  external: [create]\n";
    let files = BTreeMap::from([
        ("package.yaml".to_string(), "package: upgradetest\nversion: 0.1.0\ndepends: [core]\n".to_string()),
        ("entities/notice.yaml".to_string(), notice.to_string()),
    ]);
    ferrum_meta::catalog::load_package_files(&files).expect("package")
}

#[test]
fn a_database_synced_before_the_fence_gets_it_at_its_next_start() {
    run(async {
        let kit = Kit::boot_with(&database("FERRUM_TEST_DATABASE_URL"), &[], vec![package()], KernelSettings::default()).await;
        let k = &kit.k;
        let mut tx = k.db.system_tx().await.unwrap();
        let table: String = sqlx::query_scalar(
            "select c.relname::text from pg_trigger t join pg_class c on c.oid = t.tgrelid where t.tgname = 'ferrum_agent_fence' \
             and c.relname like 'e\\_%' order by 1 limit 1",
        )
        .fetch_one(&mut *tx)
        .await
        .expect("an entity table with the fence");
        // As an earlier build left it: the table without the fence, the waiting table without its stamp, the fingerprint of
        // the version before.
        sqlx::query(sqlx::AssertSqlSafe(format!("drop trigger ferrum_agent_fence on {table}"))).execute(&mut *tx).await.unwrap();
        sqlx::raw_sql("drop trigger ferrum_agent_stamp on e_notice; drop trigger ferrum_agent_claim on e_notice; alter table e_notice drop column agent_stamp")
            .execute(&mut *tx)
            .await
            .unwrap();
        // And the fence on workspace entities' records, which DDL 8 adds (AG-6 f).
        sqlx::query("drop trigger ferrum_agent_fence on custom_record").execute(&mut *tx).await.unwrap();
        sqlx::query("update cluster_state set value = regexp_replace(value, ':[0-9]+$', ':4') where key = 'catalog_fingerprint'")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        // The next start's sync, with no package changed.
        ferrum_kernel::ddl::sync(&k.db, &k.registry.catalog(), false).await.expect("the sync");
        // The fence is there again, and refuses app SQL in an agent's call.
        let refusal = agent_run(Uuid::now_v7(), &[Class::Transactional], false, async {
            let mut tx = k.db.system_tx().await?;
            if let Some(run) = ferrum_kernel::agent::claim_run() {
                ferrum_kernel::agent::open_run(&mut tx, &run).await?;
            }
            let insert = format!("insert into {table} (tenant_id, id) values (gen_random_uuid(), gen_random_uuid())");
            sqlx::query(sqlx::AssertSqlSafe(insert)).execute(&mut *tx).await?;
            Ok::<_, ferrum_kernel::Error>(())
        })
        .await;
        refused(refusal, "agent fence", "during an agent's call only the kernel writes here");
        // And the waiting table has its stamp and both its triggers again.
        let mut tx = k.db.system_tx().await.unwrap();
        let back: i64 = sqlx::query_scalar(
            "select count(*) from pg_trigger t join pg_class c on c.oid = t.tgrelid where c.relname = 'e_notice' \
             and t.tgname in ('ferrum_agent_stamp', 'ferrum_agent_claim') and exists (select 1 from information_schema.columns \
             where table_name = 'e_notice' and column_name = 'agent_stamp')",
        )
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        // N12: the claim carries five arguments at DDL 6 (field, waiting, sending, ended, done).
        let nargs: i16 = sqlx::query_scalar(
            "select t.tgnargs from pg_trigger t join pg_class c on c.oid = t.tgrelid where c.relname = 'e_notice' and t.tgname = 'ferrum_agent_claim'",
        )
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(back, 2, "the stamp and the claim are back on the waiting table");
        let mut tx = k.db.system_tx().await.unwrap();
        let custom: i64 = sqlx::query_scalar(
            "select count(*) from pg_trigger t join pg_class c on c.oid = t.tgrelid where c.relname = 'custom_record' and t.tgname = 'ferrum_agent_fence'",
        )
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(custom, 1, "the fence is on workspace entities' records at DDL 8");
        assert_eq!(nargs, 5, "the claim is given the done values (DDL 6)");
    });
}
