//! Why someone may or may not do something: what an administrator asks when a rule surprises them,
//! before changing it or after a complaint. The answer comes from the rules requests run
//! ([`row_scope`] and [`RowScope::matches`](crate::ctx::RowScope)), so it cannot drift from what is
//! enforced. Passing `roles` answers for those roles instead of the person's own: what would change
//! if they were given them, or lost them. Nothing is changed by asking.

use crate::Kernel;
use crate::ctx::{Access, Action, Ctx, PermSet, Reach, edit_scope, export_scope, row_scope, view_scope};
use crate::error::{Error, Result};
use serde_json::{Value, json};
use sqlx::AssertSqlSafe;
use std::sync::Arc;
use uuid::Uuid;

impl Kernel {
    /// Whether `user` may do `action` on `entity`, and on `record` when one is named, and through
    /// which of their rules (administrators only). Their own account's state counts: someone
    /// inactive may do nothing, and that is the answer.
    pub async fn explain_access(&self, ctx: &Ctx, user: Uuid, entity: &str, action: Action, record: Option<Uuid>, roles: Option<Vec<String>>) -> Result<Value> {
        if !ctx.is_admin {
            return Err(Error::Forbidden("administrator access required".into()));
        }
        let ent = self.entity(ctx, entity)?;
        let mut who = match self.load_ctx(ctx.tenant, user, None, ctx.request_id.clone()).await {
            Ok(who) => who,
            Err(Error::Unauthorized(why)) => return Ok(json!({"allowed": false, "reason": why})),
            Err(e) => return Err(e),
        };
        let simulated = roles.is_some();
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        if let Some(roles) = roles {
            who.perms = Arc::new(PermSet::load(&mut tx, ctx.tenant, &roles, false, &ctx.schema).await?);
            who.is_admin = false;
            who.roles = roles;
            who.default_roles = vec![];
        }
        if who.is_admin {
            tx.commit().await?;
            return Ok(
                json!({"allowed": true, "reason": "administrators may do anything in their workspace", "roles": who.roles, "default_roles": who.default_roles, "simulated": simulated}),
            );
        }
        let column = format!("can_{}", action.verb());
        let rules: Vec<Value> = sqlx::query_scalar(AssertSqlSafe(format!(
            "select jsonb_build_object('role', role, 'entity', entity, 'if_owner', if_owner, 'where', match_rule, 'via', via) from role_permission \
             where tenant_id = $1 and role = any($2) and entity in ($3, '*') and {column} order by role, rule_key"
        )))
        .bind(ctx.tenant)
        .bind(who.roles.iter().chain(&who.default_roles).collect::<Vec<_>>())
        .bind(entity)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        // A rule of a role every portal person holds says so (BD-89).
        let rules: Vec<Value> = rules
            .into_iter()
            .map(|mut r| {
                let held = r["role"].as_str().is_some_and(|n| who.default_roles.iter().any(|d| d == n));
                r["held_by_every_portal_person"] = json!(held);
                r
            })
            .collect();
        let verb = action.verb();
        // The scope requests build for this verb (S9 §2.4): the line and shares count where they count.
        let built = match action {
            Action::Read => view_scope(&who, &ent, true),
            Action::Write => edit_scope(&who, &ent),
            Action::Export => export_scope(&who, &ent),
            _ => row_scope(&who, &ent, action),
        };
        let scope = match built {
            Ok(scope) => scope,
            Err(_) => {
                let reason = format!("none of their roles allows them to {verb} {entity}");
                return Ok(
                    json!({"allowed": false, "reason": reason, "roles": who.roles, "default_roles": who.default_roles, "rules": rules, "simulated": simulated}),
                );
            }
        };
        let scopes: Vec<&str> = scope.conds.iter().map(|c| c.field.as_deref().unwrap_or("id")).collect();
        let mut answer = json!({
            "allowed": true, "roles": who.roles, "default_roles": who.default_roles, "rules": rules, "scoped_by": scopes, "simulated": simulated,
            "reason": if scope.is_unrestricted() { format!("they may {verb} every {entity}") } else { format!("they may {verb} some of {entity}: those their rules reach") },
        });
        if let Some(id) = record {
            let system = Ctx::system(ctx.tenant, ctx.schema.clone());
            let doc = self.get(&system, entity, id, false).await?;
            let mut tx = self.db.tenant_tx(ctx.tenant).await?;
            // Which rule reached it, and through which path (BD-02), the line or a share (S9), looked up as requests do.
            let mut by = scope.reached_by(&mut tx, ctx.tenant, &doc).await?;
            let below = match by {
                Some(Reach::Below(_)) => {
                    let owner = doc.get("created_by").and_then(Value::as_str).and_then(|s| s.parse::<Uuid>().ok());
                    sqlx::query_as::<_, (String, i32)>(
                        "select coalesce(nullif(u.full_name, ''), u.email::text), b.depth from person_below b join app_user u \
                         on u.tenant_id = b.tenant_id and u.id = b.user_id where b.tenant_id = $1 and b.manager_id = $2 and b.user_id = $3",
                    )
                    .bind(ctx.tenant)
                    .bind(who.user)
                    .bind(owner)
                    .fetch_optional(&mut *tx)
                    .await?
                }
                _ => None,
            };
            tx.commit().await?;
            if scope.grants.is_empty() && !scope.matches(&doc) {
                by = None;
            }
            let reached = by.is_some();
            let rule = match by {
                Some(Reach::Rule(i) | Reach::Below(i)) => scope.grants.get(i),
                _ => None,
            };
            let via = rule.and_then(|g| g.via.as_ref()).map(|v| v.path.clone());
            answer["allowed"] = json!(reached);
            answer["reason"] = json!(match (by, &via) {
                (Some(Reach::Below(_)), _) => match &below {
                    Some((owner, depth)) =>
                        format!("a rule of theirs reaches this {entity} through the reporting line: it is {owner}'s, who reports to them ({depth} levels down)"),
                    None => format!("a rule of theirs reaches this {entity} through the reporting line"),
                },
                (Some(Reach::Shared), _) => "it was shared with them (or with a team of theirs): see its shares".to_string(),
                (Some(_), Some(path)) => format!("a rule of theirs reaches this {entity} through {path}, which leads to their email"),
                (Some(_), None) => format!("a rule of theirs reaches this {entity}"),
                (None, _) => format!("their rules reach other records of {entity}, not this one"),
            });
            answer["record"] = json!({"id": id, "reached": reached, "via": via, "by": by});
        }
        Ok(answer)
    }
}

impl Kernel {
    /// The entities whose records the caller's portal roles reach as theirs (docs/builder/decisions.md
    /// BD-02), for the portal's generic pages, each with what they may do there; reference data they
    /// may read whole to pick from is not listed. Empty for someone holding none.
    pub async fn portal_entities(&self, ctx: &Ctx) -> Result<Vec<Value>> {
        // Entity rights: the roles held by default count (BD-89).
        let held: Vec<String> = ctx.roles.iter().chain(&ctx.default_roles).cloned().collect();
        if held.is_empty() {
            return Ok(vec![]);
        }
        let mut tx = self.db.tenant_tx(ctx.tenant).await?;
        let names: Vec<String> = sqlx::query_scalar(
            "select distinct p.entity from role_permission p join role r on r.tenant_id = p.tenant_id and r.name = p.role \
             where p.tenant_id = $1 and r.portal and p.role = any($2) and p.can_read and (p.if_owner or p.via is not null) order by 1",
        )
        .bind(ctx.tenant)
        .bind(&held)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(names.iter().filter_map(|n| portal_entity(ctx, n)).collect())
    }

    /// What Studio's generic portal page shows the caller (docs/builder/portal.md): `entities`, as
    /// [`Self::portal_entities`] gives them; `menus`, the workspace's menus marked for the portal in
    /// order, each holding only those of its entities that are among them (`create`: the menu offers it
    /// and their role may create it), a menu holding none left out; `other`, those in no such menu.
    pub async fn portal_menus(&self, ctx: &Ctx) -> Result<Value> {
        let entities = self.portal_entities(ctx).await?;
        let reached = |n: &str| entities.iter().any(|e| e["name"] == n);
        let mut shown: Vec<&str> = vec![];
        let mut menus = vec![];
        for m in ctx.schema.modules.iter().filter(|m| m.package == "tenant" && m.portal) {
            let mut items = vec![];
            for name in m.items.iter().filter(|i| reached(i)) {
                let Some(mut item) = portal_entity(ctx, name) else { continue };
                item["create"] = json!(m.create.contains(name) && ctx.perms.access(name, Action::Create) != Access::None);
                items.push(item);
                shown.push(name);
            }
            if !items.is_empty() {
                menus.push(json!({"name": m.name, "label": m.label, "description": m.description, "icon": m.icon, "color": m.color, "items": items}));
            }
        }
        let other: Vec<&Value> = entities.iter().filter(|e| !shown.contains(&e["name"].as_str().unwrap_or_default())).collect();
        Ok(json!({"entities": entities, "menus": menus, "other": other}))
    }
}

/// An entity as the portal's generic page lists it, with what the caller may do there.
fn portal_entity(ctx: &Ctx, name: &str) -> Option<Value> {
    let e = ctx.schema.entity(name)?;
    Some(json!({
        "name": name, "label": e.def.label, "label_plural": e.def.plural_label(), "description": e.def.description, "icon": e.def.icon,
        "permissions": crate::describe::permissions(ctx, name),
    }))
}
