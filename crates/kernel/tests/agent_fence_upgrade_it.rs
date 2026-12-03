//! The agents' fence reaches a database an earlier build synced (gapclose/reports/AG-6b-1-review.md H1), against a real
//! PostgreSQL (`FERRUM_TEST_DATABASE_URL`, emptied first): a start syncs once for a new DDL version though no package
//! changed, and puts the fence back on an entity table that lacks it. Alone in its binary: it takes a table's fence away.

use ferrum_kernel::KernelSettings;
use ferrum_meta::agents::Class;
use ferrum_testkit::{Kit, agent_run, database, refused, run};
use uuid::Uuid;

#[test]
fn a_database_synced_before_the_fence_gets_it_at_its_next_start() {
    run(async {
        let kit = Kit::boot_with(&database("FERRUM_TEST_DATABASE_URL"), &[], vec![], KernelSettings::default()).await;
        let k = &kit.k;
        let mut tx = k.db.system_tx().await.unwrap();
        let table: String = sqlx::query_scalar(
            "select c.relname::text from pg_trigger t join pg_class c on c.oid = t.tgrelid where t.tgname = 'ferrum_agent_fence' \
             and c.relname like 'e\\_%' order by 1 limit 1",
        )
        .fetch_one(&mut *tx)
        .await
        .expect("an entity table with the fence");
        // As an earlier build left it: the table without the fence, the fingerprint of the version before.
        sqlx::query(sqlx::AssertSqlSafe(format!("drop trigger ferrum_agent_fence on {table}"))).execute(&mut *tx).await.unwrap();
        sqlx::query("update cluster_state set value = regexp_replace(value, ':[0-9]+$', ':3') where key = 'catalog_fingerprint'")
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
    });
}
