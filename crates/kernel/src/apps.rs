//! Apps on this cluster (docs/plan/apps.md). The kernel sees a release as packages: making one
//! available adds its packages to the cluster catalog (validated together with everything else,
//! tables created), records it, and tells every replica to reload; workspaces then install and
//! remove those packages. Bundles, signatures and stores are the server's business (`ferrum-apps`).

use crate::db::Tx;
use crate::error::{Error, Result};
use crate::registry::{CATALOG_CHANGED, META_CHANNEL, Registry};
use crate::{Ctx, Kernel, ddl};
use ferrum_meta::{Catalog, EntityKind, Package};
use serde_json::{Value, json};
use sqlx::AssertSqlSafe;
use std::collections::BTreeMap;
use std::sync::Arc;
use uuid::Uuid;

/// A release to make available (from the store, an upload, or a native app in this build).
#[derive(Debug, Clone)]
pub struct NewRelease {
    pub app_id: String,
    pub version: String,
    /// `native`, `wasm` or `meta`.
    pub runtime: String,
    pub manifest: Value,
    pub digest: String,
    pub signatures: Option<Value>,
    /// `native`, `upload`, or `store:<url>`.
    pub source: String,
    pub bundle_key: Option<String>,
    /// Package name → (path inside the package → text).
    pub packages: BTreeMap<String, BTreeMap<String, String>>,
    pub plugin_sha256: Option<String>,
    /// Workspace-private uploads: sandboxed code only, visible to that workspace alone.
    pub private_tenant: Option<Uuid>,
    pub created_by: Option<Uuid>,
    /// The workspace whose administrator agreed to it in a plan that showed what it changes there.
    /// Every other workspace with its packages is told what it changed once it lands.
    pub shown_to: Option<Uuid>,
}

/// A release recorded on the cluster.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Release {
    pub id: Uuid,
    pub app_id: String,
    pub version: String,
    pub runtime: String,
    pub manifest: Value,
    pub digest: String,
    pub signatures: Option<Value>,
    pub source: String,
    pub bundle_key: Option<String>,
    pub packages: Value,
    pub plugin_sha256: Option<String>,
    pub status: String,
    pub status_reason: Option<String>,
    pub private_tenant: Option<Uuid>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// What was established about one exact artifact, on one profile, by whom. None of these says anything
/// about safety, and none carries over to a new build.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, sqlx::FromRow)]
pub struct Label {
    pub dimension: String,
    pub profile: String,
    pub evidence: String,
    pub reviewer: String,
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl Release {
    /// Its packages, read again from what was stored when it was made available.
    pub fn parsed_packages(&self) -> Result<Vec<Package>> {
        let files: BTreeMap<String, BTreeMap<String, String>> = serde_json::from_value(self.packages.clone())
            .map_err(|e| Error::Internal(format!("{} {}: stored packages unreadable: {e}", self.app_id, self.version)))?;
        parse_packages(&self.app_id, &files)
    }

    pub fn package_names(&self) -> Vec<String> {
        self.packages.as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default()
    }
}

/// A workspace's installation of an app.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Installation {
    pub app_id: String,
    pub version: String,
    pub enabled: bool,
    pub consent_digest: Option<String>,
    pub plugin_id: Option<Uuid>,
    pub installed_by: Option<Uuid>,
    pub installed_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    /// The app whose installation brought this one in (it required it); `None` when installed for
    /// itself.
    pub brought_by: Option<String>,
}

const RELEASE_COLUMNS: &str = "id, app_id, version, runtime, manifest, digest, signatures, source, bundle_key, packages, plugin_sha256, status, \
                               status_reason, private_tenant, created_at";

fn parse_packages(app: &str, packages: &BTreeMap<String, BTreeMap<String, String>>) -> Result<Vec<Package>> {
    packages
        .iter()
        .map(|(name, files)| {
            let p = ferrum_meta::catalog::load_package_files(files).map_err(|e| Error::invalid(format!("{app}: package {name}: {e}")))?;
            if p.name() != name {
                return Err(Error::invalid(format!("{app}: package directory {name} holds package {}", p.name())));
            }
            Ok(p)
        })
        .collect()
}

impl Kernel {
    /// The cluster's catalog with `apps`' packages in place of those apps' own there now, or why
    /// they do not fit together.
    pub async fn catalog_with(&self, apps: Vec<(String, Vec<Package>)>) -> Result<std::result::Result<Catalog, ferrum_meta::MetaError>> {
        let mut all: Vec<Package> = self.registry.base().to_vec();
        all.extend(Registry::app_packages(&self.db).await?.into_iter().filter(|(a, _)| !apps.iter().any(|(b, _)| a == b)).flat_map(|(_, p)| p));
        all.extend(apps.into_iter().flat_map(|(_, p)| p));
        Ok(Catalog::from_packages(all))
    }

    /// Makes a release available on the cluster: its packages are validated together with the
    /// catalog, their tables and columns created (additive DDL under the cluster lock), the app's
    /// previous release superseded, and every replica reloads its catalog. The same version with
    /// different content is refused — publish a new version instead.
    pub async fn make_available(&self, rel: NewRelease) -> Result<Release> {
        let pkgs = parse_packages(&rel.app_id, &rel.packages)?;
        if rel.private_tenant.is_some() && !pkgs.is_empty() {
            return Err(Error::invalid("workspace-private apps cannot bring packages (tables); ask the operator to make the app available on the cluster"));
        }
        let catalog = if pkgs.is_empty() {
            None
        } else {
            let catalog = self
                .catalog_with(vec![(rel.app_id.clone(), pkgs)])
                .await?
                .map_err(|e| Error::invalid(format!("{} {} does not fit this platform: {e}", rel.app_id, rel.version)))?;
            ddl::sync(&self.db, &catalog, false).await?;
            Some(catalog)
        };
        // Every workspace with these packages takes the cluster's release as it is made available,
        // without an administrator of its own agreeing: what it changes in each is worked out now,
        // and said to them once it lands (FEO-056). The workspace whose plan brought it saw it there.
        let mut changed = Vec::new();
        if let Some(c) = &catalog {
            let names: Vec<String> = rel.packages.keys().cloned().collect();
            let mut tx = self.db.system_tx().await?;
            let tenants: Vec<Uuid> =
                sqlx::query_scalar("select distinct tenant_id from installed_package where name = any($1)").bind(&names).fetch_all(&mut *tx).await?;
            tx.commit().await?;
            // ponytail: one workspace after another; a job each when a cluster has thousands of them.
            for tenant in tenants.into_iter().filter(|t| Some(*t) != rel.shown_to) {
                let impact = match self.registry.schema(tenant).await {
                    Ok(schema) => self.upgrade_impact(&Ctx::system(tenant, schema), c, &[]).await,
                    Err(e) => Err(e),
                };
                match impact {
                    Ok(i) if !i.customizations.is_empty() || !i.open_work.is_empty() => changed.push((tenant, i)),
                    Ok(_) => {}
                    Err(e) => tracing::warn!(%tenant, app = %rel.app_id, "what the release changes in this workspace: {e}"),
                }
            }
        }

        let mut tx = self.db.system_tx().await?;
        let same: Option<(String, String)> =
            sqlx::query_as("select digest, status from app_release where app_id = $1 and version = $2 and private_tenant is not distinct from $3 for update")
                .bind(&rel.app_id)
                .bind(&rel.version)
                .bind(rel.private_tenant)
                .fetch_optional(&mut *tx)
                .await?;
        if let Some((digest, status)) = &same {
            if digest != &rel.digest {
                return Err(Error::Conflict(format!("{} {} already exists with different content; publish a new version", rel.app_id, rel.version)));
            }
            if status == "revoked" {
                return Err(Error::Forbidden(format!("{} {} was revoked", rel.app_id, rel.version)));
            }
        }
        sqlx::query(
            "update app_release set status = 'superseded' where app_id = $1 and version <> $2 and status = 'active' \
             and private_tenant is not distinct from $3",
        )
        .bind(&rel.app_id)
        .bind(&rel.version)
        .bind(rel.private_tenant)
        .execute(&mut *tx)
        .await?;
        let packages = serde_json::to_value(&rel.packages).map_err(|e| Error::Internal(e.to_string()))?;
        let release: Release = if same.is_some() {
            sqlx::query_as(AssertSqlSafe(format!(
                "update app_release set status = 'active', status_reason = null, manifest = $4, signatures = coalesce($5, signatures), \
                 bundle_key = coalesce($6, bundle_key) where app_id = $1 and version = $2 and private_tenant is not distinct from $3 \
                 returning {RELEASE_COLUMNS}"
            )))
            .bind(&rel.app_id)
            .bind(&rel.version)
            .bind(rel.private_tenant)
            .bind(&rel.manifest)
            .bind(&rel.signatures)
            .bind(&rel.bundle_key)
            .fetch_one(&mut *tx)
            .await?
        } else {
            sqlx::query_as(AssertSqlSafe(format!(
                "insert into app_release (app_id, version, runtime, manifest, digest, signatures, source, bundle_key, packages, plugin_sha256, \
                 private_tenant, created_by) values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) returning {RELEASE_COLUMNS}"
            )))
            .bind(&rel.app_id)
            .bind(&rel.version)
            .bind(&rel.runtime)
            .bind(&rel.manifest)
            .bind(&rel.digest)
            .bind(&rel.signatures)
            .bind(&rel.source)
            .bind(&rel.bundle_key)
            .bind(packages)
            .bind(&rel.plugin_sha256)
            .bind(rel.private_tenant)
            .bind(rel.created_by)
            .fetch_one(&mut *tx)
            .await?
        };
        if catalog.is_some() {
            sqlx::query("select pg_notify($1, $2)").bind(META_CHANNEL).bind(CATALOG_CHANGED).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        if let Some(c) = catalog {
            self.registry.set_catalog(Arc::new(c));
        }
        tracing::info!(app = %rel.app_id, version = %rel.version, source = %rel.source, "app release available");
        let name = rel.manifest.pointer("/app/name").and_then(Value::as_str).unwrap_or(&rel.app_id);
        for (tenant, impact) in changed {
            if let Err(e) = self.tell_impact(tenant, &format!("{name} {}", rel.version), &impact).await {
                tracing::warn!(%tenant, app = %rel.app_id, "telling the workspace what the release changed: {e}");
            }
        }
        Ok(release)
    }

    /// Takes a release out of service everywhere (a store revocation or an operator decision):
    /// its packages leave the catalog — workspaces keep their data but lose the app until a good
    /// release is available — and the server disables its code.
    pub async fn revoke_release(&self, app_id: &str, version: &str, reason: &str) -> Result<bool> {
        let mut tx = self.db.system_tx().await?;
        let n = sqlx::query("update app_release set status = 'revoked', status_reason = $3 where app_id = $1 and version = $2 and status <> 'revoked'")
            .bind(app_id)
            .bind(version)
            .bind(reason)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if n > 0 {
            sqlx::query("select pg_notify($1, $2)").bind(META_CHANNEL).bind(CATALOG_CHANGED).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        if n > 0 {
            self.registry.reload_catalog().await?;
            tracing::warn!(app = %app_id, %version, %reason, "app release revoked");
        }
        Ok(n > 0)
    }

    /// Releases visible to a workspace: active cluster releases and its own private ones.
    pub async fn releases(&self, tenant: Option<Uuid>) -> Result<Vec<Release>> {
        let mut tx = self.db.system_tx().await?;
        let rows = sqlx::query_as::<_, Release>(AssertSqlSafe(format!(
            "select {RELEASE_COLUMNS} from app_release where status = 'active' and (private_tenant is null or private_tenant = $1) order by app_id"
        )))
        .bind(tenant)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// Every recorded release of an app (history, including superseded and revoked ones).
    pub async fn release_history(&self, app_id: &str) -> Result<Vec<Release>> {
        let mut tx = self.db.system_tx().await?;
        let rows = sqlx::query_as::<_, Release>(AssertSqlSafe(format!(
            "select {RELEASE_COLUMNS} from app_release where app_id = $1 and private_tenant is null order by created_at desc"
        )))
        .bind(app_id)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    pub async fn installations(&self, tenant: Uuid) -> Result<Vec<Installation>> {
        let mut tx = self.db.system_tenant_tx(tenant).await?;
        let rows = sqlx::query_as::<_, Installation>(
            "select app_id, version, enabled, consent_digest, plugin_id, installed_by, installed_at, updated_at, brought_by from tenant_app where tenant_id = $1 order by app_id",
        )
        .bind(tenant)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// Records a workspace's installation (after its packages and plugin are in place).
    pub async fn record_installation(&self, ctx: &Ctx, app_id: &str, version: &str, consent: Option<&str>, plugin_id: Option<Uuid>) -> Result<()> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        sqlx::query(
            "insert into tenant_app (tenant_id, app_id, version, enabled, consent_digest, plugin_id, installed_by) values ($1, $2, $3, true, $4, $5, $6) \
             on conflict (tenant_id, app_id) do update set version = excluded.version, enabled = true, \
             consent_digest = coalesce(excluded.consent_digest, tenant_app.consent_digest), plugin_id = coalesce(excluded.plugin_id, tenant_app.plugin_id), \
             updated_at = now()",
        )
        .bind(ctx.tenant)
        .bind(app_id)
        .bind(version)
        .bind(consent)
        .bind(plugin_id)
        .bind((!ctx.user.is_nil()).then_some(ctx.user))
        .execute(&mut *tx)
        .await?;
        crate::audit::record_admin(&mut tx, ctx, "App", Uuid::nil(), "install", None, json!({"app": app_id, "version": version, "consent": consent})).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Records which app's installation brought `app_id` in (`None`: installed for itself).
    pub async fn set_brought_by(&self, ctx: &Ctx, app_id: &str, by: Option<&str>) -> Result<()> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        sqlx::query("update tenant_app set brought_by = $3 where tenant_id = $1 and app_id = $2")
            .bind(ctx.tenant)
            .bind(app_id)
            .bind(by)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Records a label. Operators do this, from the evidence: no route reaches it.
    pub async fn grant_label(&self, app_id: &str, digest: &str, label: &Label) -> Result<()> {
        let mut tx = self.db.system_tx().await?;
        sqlx::query(
            "insert into app_label (app_id, digest, dimension, profile, evidence, reviewer, expires_at) values ($1, $2, $3, $4, $5, $6, $7) \
             on conflict (app_id, digest, dimension, profile) do update set evidence = excluded.evidence, reviewer = excluded.reviewer, expires_at = excluded.expires_at, granted_at = now()",
        )
        .bind(app_id)
        .bind(digest)
        .bind(&label.dimension)
        .bind(&label.profile)
        .bind(&label.evidence)
        .bind(&label.reviewer)
        .bind(label.expires_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// What currently holds for exactly this artifact.
    pub async fn labels_of(&self, app_id: &str, digest: &str) -> Result<Vec<Label>> {
        let mut tx = self.db.system_tx().await?;
        let rows = sqlx::query_as::<_, Label>(
            "select dimension, profile, evidence, reviewer, expires_at from app_label where app_id = $1 and digest = $2 and (expires_at is null or expires_at > now()) order by dimension, profile",
        )
        .bind(app_id)
        .bind(digest)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// What an installed app is waiting for before it can be activated, or that it is not.
    pub async fn set_app_waiting(&self, ctx: &Ctx, app_id: &str, waiting: Option<&[String]>) -> Result<()> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        sqlx::query("update tenant_app set waiting_for = $3 where tenant_id = $1 and app_id = $2")
            .bind(ctx.tenant)
            .bind(app_id)
            .bind(waiting)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Every app waiting for something, in every workspace.
    pub async fn apps_waiting(&self) -> Result<Vec<(Uuid, String)>> {
        let mut tx = self.db.system_tx().await?;
        let rows = sqlx::query_as("select tenant_id, app_id from tenant_app where waiting_for is not null").fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok(rows)
    }

    pub async fn set_app_enabled(&self, ctx: &Ctx, app_id: &str, enabled: bool) -> Result<()> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let n = sqlx::query("update tenant_app set enabled = $3, updated_at = now() where tenant_id = $1 and app_id = $2")
            .bind(ctx.tenant)
            .bind(app_id)
            .bind(enabled)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if n == 0 {
            return Err(Error::NotFound(format!("app {app_id}")));
        }
        crate::audit::record_admin(&mut tx, ctx, "App", Uuid::nil(), if enabled { "enable" } else { "disable" }, None, json!({"app": app_id})).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn forget_installation(&self, ctx: &Ctx, app_id: &str, deleted_data: bool) -> Result<()> {
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        sqlx::query("delete from tenant_app where tenant_id = $1 and app_id = $2").bind(ctx.tenant).bind(app_id).execute(&mut *tx).await?;
        crate::audit::record_admin(&mut tx, ctx, "App", Uuid::nil(), "uninstall", None, json!({"app": app_id, "deleted_data": deleted_data})).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Removes packages from a workspace: refuses while another installed package depends on
    /// them; drops their roles (and those roles' grants); with `delete_data`, deletes the
    /// workspace's data: rows in the tables of their SQL files and in their entities' tables
    /// (child tables first), the files attached to those records (their bytes once this commits)
    /// and their live documents. Tables stay — other workspaces may use them.
    pub async fn uninstall_packages(&self, ctx: &Ctx, names: &[String], delete_data: bool) -> Result<()> {
        self.remove_packages(ctx, names, delete_data, false).await
    }

    /// Takes packages out of a workspace like [`Kernel::uninstall_packages`] but keeps their
    /// roles, the roles' grants and users' assignments (and all data), so enabling the app again
    /// gives everyone back exactly the access they had.
    pub async fn disable_packages(&self, ctx: &Ctx, names: &[String]) -> Result<()> {
        self.remove_packages(ctx, names, false, true).await
    }

    async fn remove_packages(&self, ctx: &Ctx, names: &[String], delete_data: bool, keep_roles: bool) -> Result<()> {
        if !ctx.is_admin && !ctx.is_system {
            return Err(Error::Forbidden("only administrators can remove apps".into()));
        }
        let catalog = self.registry.catalog();
        let remaining: Vec<String> = ctx.schema.packages.iter().filter(|p| !names.contains(p)).cloned().collect();
        let still_needed = catalog.closure(&remaining).map_err(|e| Error::invalid(e.to_string()))?;
        if let Some(blocker) = names.iter().find(|n| still_needed.contains(n)) {
            let users: Vec<&String> = remaining.iter().filter(|r| catalog.closure(std::slice::from_ref(*r)).is_ok_and(|c| c.contains(blocker))).collect();
            return Err(Error::invalid(format!(
                "{blocker} is needed by {}; remove those first",
                users.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
            )));
        }
        // What runs on these apps' capabilities waits for them once they are out, and is recorded as such
        // (FLC-CAP-008): never failed by their going.
        let waiting = if ctx.is_admin && !ctx.is_system { self.logic_dependents(ctx, names).await? } else { vec![] };
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        // An automation that names what leaves would fail on every event: it is switched off, and the removal's audit
        // entry says which and why. Switching it on again is an administrator's.
        let gone: BTreeMap<String, String> =
            names.iter().filter_map(|n| catalog.package(n)).flat_map(|p| p.entities.iter().map(|e| (e.name.clone(), p.name().to_string()))).collect();
        let active: Vec<(Uuid, String, String, Value)> =
            sqlx::query_as("select id, name, entity, actions from automation where tenant_id = $1 and is_active for update")
                .bind(ctx.tenant)
                .fetch_all(&mut *tx)
                .await?;
        let switched_off: Vec<(Uuid, Value)> = active
            .into_iter()
            .filter_map(|(id, name, entity, actions)| {
                let why = crate::automation::names_removed(&ctx.schema, &entity, &actions, &gone, names)?;
                Some((id, json!({"id": id, "name": name, "why": why})))
            })
            .collect();
        let ids: Vec<Uuid> = switched_off.iter().map(|(id, _)| *id).collect();
        sqlx::query("update automation set is_active = false, updated_at = now() where tenant_id = $1 and id = any($2)")
            .bind(ctx.tenant)
            .bind(&ids)
            .execute(&mut *tx)
            .await?;
        if delete_data {
            // Nothing a legal hold covers goes with an app: the hold is released first, which is recorded.
            let entities: Vec<String> = names.iter().filter_map(|n| catalog.package(n)).flat_map(|p| p.entities.iter().map(|e| e.name.clone())).collect();
            let placed: i64 = sqlx::query_scalar("select count(*) from legal_hold where tenant_id = $1 and released_at is null and entity = any($2)")
                .bind(ctx.tenant)
                .bind(&entities)
                .fetch_one(&mut *tx)
                .await?;
            let people: usize =
                crate::privacy::held_people_records(ctx, &mut tx).await?.into_iter().filter(|(e, _)| entities.contains(e)).map(|(_, ids)| ids.len()).sum();
            if placed > 0 || people > 0 {
                return Err(Error::Conflict(format!(
                    "legal holds cover records of these apps ({placed} placed on records, {people} records of people under a hold): \
                     release them first, or remove the apps keeping their data"
                )));
            }
            for name in names {
                let Some(pkg) = catalog.package(name) else { continue };
                // Its own tables first: they may refer to its entities' rows.
                delete_package_rows(&mut tx, ctx.tenant, pkg).await?;
                for e in pkg.entities.iter().filter(|e| e.kind != EntityKind::Child && e.kind != EntityKind::Ledger) {
                    let Some(ent) = ctx.schema.entity(&e.name) else { continue };
                    delete_entity_rows(&mut tx, ctx.tenant, ent).await?;
                }
            }
        }
        for name in names {
            if keep_roles {
                sqlx::query("delete from installed_package where tenant_id = $1 and name = $2").bind(ctx.tenant).bind(name).execute(&mut *tx).await?;
                continue;
            }
            sqlx::query("delete from role_permission where tenant_id = $1 and role in (select name from role where tenant_id = $1 and package = $2)")
                .bind(ctx.tenant)
                .bind(name)
                .execute(&mut *tx)
                .await?;
            sqlx::query("delete from user_role where tenant_id = $1 and role in (select name from role where tenant_id = $1 and package = $2)")
                .bind(ctx.tenant)
                .bind(name)
                .execute(&mut *tx)
                .await?;
            sqlx::query("delete from role where tenant_id = $1 and package = $2").bind(ctx.tenant).bind(name).execute(&mut *tx).await?;
            sqlx::query("delete from installed_package where tenant_id = $1 and name = $2").bind(ctx.tenant).bind(name).execute(&mut *tx).await?;
        }
        crate::audit::record_admin(
            &mut tx,
            ctx,
            "Package",
            Uuid::now_v7(),
            if delete_data { "remove_with_data" } else { "remove" },
            None,
            json!({"packages": names, "waiting": waiting, "switched_off": switched_off.into_iter().map(|(_, v)| v).collect::<Vec<_>>()}),
        )
        .await?;
        Registry::bump_version(&mut tx, ctx.tenant).await?;
        tx.commit().await?;
        self.registry.invalidate(ctx.tenant);
        // Its shipped Studio items go with it, but for one a workspace's own dashboard or space still shows (design S8).
        if !keep_roles && names.iter().any(|n| catalog.package(n).is_some_and(|p| !p.manifest.studio.is_empty())) {
            let sys = Ctx::system(ctx.tenant, self.registry.schema(ctx.tenant).await?);
            for name in names {
                self.sync_package_studio(&sys, name, &[]).await?;
            }
        }
        Ok(())
    }
}

/// Deletes a workspace's rows in the tables a package's SQL files create (the newest table first,
/// so none is emptied before a table that refers to it) and its live documents.
async fn delete_package_rows(tx: &mut Tx, tenant: Uuid, pkg: &Package) -> Result<()> {
    let created = sql_tables(pkg);
    if !created.is_empty() {
        // Only the workspace's rows, in tables that keep rows per workspace.
        let per_tenant: Vec<String> = sqlx::query_scalar(
            "select table_name::text from information_schema.columns where table_schema = current_schema() and column_name = 'tenant_id' and table_name = any($1)",
        )
        .bind(&created)
        .fetch_all(&mut **tx)
        .await?;
        for table in created.iter().rev().filter(|t| per_tenant.contains(t)) {
            sqlx::query(AssertSqlSafe(format!("delete from {} where tenant_id = $1", ddl::q(table)))).bind(tenant).execute(&mut **tx).await?;
        }
    }
    // Their changes go with them (coedit_update cascades).
    sqlx::query("delete from coedit_doc where tenant_id = $1 and package = $2").bind(tenant).bind(pkg.name()).execute(&mut **tx).await?;
    Ok(())
}

/// The tables a package's SQL files create (`create [unlogged] table [if not exists] [public.]name`),
/// in the order they create them, comments skipped. ponytail: a scan of the text, not a parser — a
/// `create table` inside a function body counts too; only tables with a `tenant_id` are emptied.
fn sql_tables(pkg: &Package) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (_, sql) in &pkg.sql {
        let mut text = String::with_capacity(sql.len());
        let mut rest = sql.as_str();
        while let Some(c) = rest.chars().next() {
            if let Some(after) = rest.strip_prefix("--") {
                rest = after.find('\n').map_or("", |i| &after[i..]);
            } else if let Some(after) = rest.strip_prefix("/*") {
                rest = after.find("*/").map_or("", |i| &after[i + 2..]);
            } else {
                text.push(c.to_ascii_lowercase());
                rest = &rest[c.len_utf8()..];
            }
        }
        let words: Vec<&str> = text.split(|c: char| c.is_whitespace() || c == '(' || c == ';').filter(|w| !w.is_empty()).collect();
        for i in 0..words.len() {
            if words[i] != "create" {
                continue;
            }
            let mut j = i + 1;
            if words.get(j) == Some(&"unlogged") {
                j += 1;
            }
            if words.get(j) != Some(&"table") {
                continue;
            }
            j += 1;
            if words.get(j..j + 3) == Some(&["if", "not", "exists"][..]) {
                j += 3;
            }
            let Some(name) = words.get(j).map(|w| w.strip_prefix("public.").unwrap_or(w)) else { continue };
            let plain = !name.is_empty() && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
            if plain && !out.iter().any(|t| t == name) {
                out.push(name.to_string());
            }
        }
    }
    out
}

/// Deletes a workspace's rows of an entity and of its child tables, and the files attached to
/// them: their records now, their bytes from storage once the transaction commits.
async fn delete_entity_rows(tx: &mut Tx, tenant: Uuid, ent: &ferrum_meta::EffEntity) -> Result<()> {
    if ent.table.is_empty() || ent.custom {
        return Ok(());
    }
    let keys: Vec<String> = sqlx::query_scalar("delete from file_object where tenant_id = $1 and entity = $2 returning storage_key")
        .bind(tenant)
        .bind(&ent.def.name)
        .fetch_all(&mut **tx)
        .await?;
    crate::outbox::release_objects(tx, tenant, &keys).await?;
    // The package's own child tables are its entity's alone. The lines a customization added to its records are rows
    // of `custom_record`, which holds every custom record of the workspace: only those under these records go, also
    // while their customization is off (BD-06).
    for child in ent.children.values().filter(|c| c.table != ferrum_meta::effective::CUSTOM_RECORD_TABLE) {
        sqlx::query(AssertSqlSafe(format!("delete from {} where tenant_id = $1", ddl::q(&child.table)))).bind(tenant).execute(&mut **tx).await?;
    }
    sqlx::query(AssertSqlSafe(format!(
        "delete from custom_record c where c.tenant_id = $1 and c.parent_id is not null \
         and exists (select 1 from {} p where p.tenant_id = c.tenant_id and p.id = c.parent_id)",
        ddl::q(&ent.table)
    )))
    .bind(tenant)
    .execute(&mut **tx)
    .await?;
    sqlx::query(AssertSqlSafe(format!("delete from {} where tenant_id = $1", ddl::q(&ent.table)))).bind(tenant).execute(&mut **tx).await?;
    for table in ["record_comment", "record_assignment", "record_tag", "record_follower", "record_secret", "record_target"] {
        sqlx::query(AssertSqlSafe(format!("delete from {table} where tenant_id = $1 and entity = $2")))
            .bind(tenant)
            .bind(&ent.def.name)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_packages_sql_names_the_tables_it_creates() {
        let mut pkg: Package = serde_json::from_value(json!({"package": "kit", "version": "1", "label": "Kit"})).expect("a package");
        pkg.sql = vec![
            (
                "001_init.sql".into(),
                "-- create table not_this (x int);\n/* create table nor_this ( */\nCREATE TABLE kit_log (tenant_id uuid);\n\
                 create unlogged table if not exists public.kit_cache(tenant_id uuid);\ncreate index kit_log_t on kit_log (tenant_id);"
                    .into(),
            ),
            ("002_more.sql".into(), "create table kit_log (x int); create table \"Quoted\" (x int); create table kit_items (id int);".into()),
        ];
        assert_eq!(sql_tables(&pkg), ["kit_log", "kit_cache", "kit_items"]);
    }
}
