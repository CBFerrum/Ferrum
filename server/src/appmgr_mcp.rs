//! The App Manager over MCP: AI agents list, plan, install, enable, disable and remove apps
//! under the same rules as people — administrators only, and an install needs the digest of the
//! plan that was reviewed. Changes run detached, so a client that disconnects cannot cut one off.

use crate::appmgr::{AppManager, Refusal};
use ferrum_kernel::{Ctx, Error, Kernel, Result};
use ferrum_mcp::{ToolProvider, tool_definition};
use serde_json::{Value, json};
use std::sync::Arc;

pub struct AppTools(pub Arc<AppManager>);

async fn detached<T: Send + 'static>(work: impl Future<Output = Result<T>> + Send + 'static) -> Result<T> {
    tokio::spawn(work).await.map_err(|e| Error::internal(format!("app change: {e}")))?
}

fn to_value(v: impl serde::Serialize) -> Result<Value> {
    serde_json::to_value(v).map_err(Error::internal)
}

#[async_trait::async_trait]
impl ToolProvider for AppTools {
    fn tools(&self, ctx: &Ctx) -> Vec<Value> {
        let tools = app_tools(ctx);
        // Operations' tools go wherever these do: every agent looks and proposes the same way.
        #[cfg(feature = "ops")]
        let tools = tools.into_iter().chain(ferrum_ops::mcp::OpsTools.tools(ctx)).collect();
        tools
    }

    async fn call(&self, k: &Kernel, ctx: &Ctx, name: &str, args: &Value) -> Option<Result<Value>> {
        #[cfg(feature = "ops")]
        if let Some(done) = ferrum_ops::mcp::OpsTools.call(k, ctx, name, args).await {
            return Some(done);
        }
        let _ = k;
        self.call_app(ctx, name, args).await
    }

    async fn resources(&self, _: &Kernel, ctx: &Ctx) -> Vec<Value> {
        self.guides(ctx)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|g| {
                json!({"uri": format!("{GUIDE}{}", g.app), "name": format!("{} guide", g.title), "mimeType": "text/markdown",
                       "description": format!("How to work in {}", g.title)})
            })
            .collect()
    }

    async fn read(&self, _: &Kernel, ctx: &Ctx, uri: &str) -> Option<Result<Value>> {
        let app = uri.strip_prefix(GUIDE)?;
        Some(self.guide(ctx, app).await.map(|g| {
            let mut text = format!("# {}\n\n{}", g.title, g.instructions);
            if !g.questions.is_empty() {
                text.push_str("\n\n## Questions people ask\n");
                text.push_str(&g.questions.iter().map(|q| format!("- {q}")).collect::<Vec<_>>().join("\n"));
            }
            json!({"contents": [{"uri": uri, "mimeType": "text/markdown", "text": text}]})
        }))
    }

    async fn prompts(&self, _: &Kernel, ctx: &Ctx) -> Vec<Value> {
        self.guides(ctx)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|g| json!({"name": format!("{}-guide", g.app), "description": format!("Work in {} as its guide says", g.title), "arguments": []}))
            .collect()
    }

    async fn prompt(&self, _: &Kernel, ctx: &Ctx, name: &str, _: &Value) -> Option<Result<Value>> {
        let app = name.strip_suffix("-guide")?;
        // Not an app's guide here: the platform's own prompts answer (or say it is unknown).
        let g = self.guide(ctx, app).await.ok()?;
        let text = format!("You are working in {} in Ferrum. {}", g.title, g.instructions);
        Some(Ok(json!({"description": format!("Work in {}", g.title), "messages": [{"role": "user", "content": {"type": "text", "text": text}}]})))
    }
}

/// Where an app's guide is read.
const GUIDE: &str = "ferrum://guide/";

/// An enabled app's guide (A5.10): its name, its `shell.assistant` instructions and suggested questions.
struct Guide {
    app: String,
    title: String,
    instructions: String,
    questions: Vec<String>,
}

impl AppTools {
    /// The guides of the apps enabled in `ctx`'s workspace whose packages its zone sees.
    async fn guides(&self, ctx: &Ctx) -> Result<Vec<Guide>> {
        let text = |i: &Value, key: &str| i.get(key).and_then(Value::as_str).unwrap_or_default().trim().to_string();
        Ok(self
            .0
            .assistant_guides(ctx.tenant)
            .await?
            .into_iter()
            .filter(|(_, _, packages, _)| packages.iter().all(|p| ctx.sees_package(p)))
            .map(|(app, title, _, items)| Guide {
                app,
                title,
                instructions: items.iter().map(|i| text(i, "instructions")).filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n\n"),
                questions: items
                    .iter()
                    .flat_map(|i| i.get("suggestions").and_then(Value::as_array).cloned().unwrap_or_default())
                    .filter_map(|q| q.as_str().map(str::to_string))
                    .collect(),
            })
            .collect())
    }

    /// App `app`'s guide, as [`AppTools::guides`] gives it to `ctx`: not found when it has none here.
    async fn guide(&self, ctx: &Ctx, app: &str) -> Result<Guide> {
        self.guides(ctx).await?.into_iter().find(|g| g.app == app).ok_or_else(|| Error::NotFound(format!("guide {app}")))
    }
}

fn app_tools(ctx: &Ctx) -> Vec<Value> {
    if !ctx.is_admin {
        return vec![];
    }
    let app = json!({"type": "string", "description": "App id, e.g. crm"});
    let version = json!({"type": "string", "description": "An exact version; the newest one that fits when omitted"});
    vec![
        tool_definition(
            "list_apps",
            "List apps",
            "Apps installed in this workspace (enabled or not, with any update available) and apps that can be installed from this server, uploads and app stores.",
            json!({}),
            &[],
            true,
            false,
            true,
        ),
        tool_definition(
            "plan_app",
            "Plan an app install",
            "What installing or upgrading an app would do: the apps it brings in dependency order, the permissions it asks for (and which are new), and the consent digest install_app needs. Show the permissions to the user and get their agreement before installing.",
            json!({"app": app, "version": version}),
            &["app"],
            true,
            false,
            true,
        ),
        tool_definition(
            "install_app",
            "Install or upgrade an app",
            "Carries out the plan from plan_app (upgrade: true for an installed app). consent must be that plan's digest; if the plan changed since, nothing is installed and the new plan comes back to review.",
            json!({"app": app, "version": version, "consent": {"type": "string", "description": "The digest of the plan the user agreed to"}, "upgrade": {"type": "boolean"}}),
            &["app", "consent"],
            false,
            false,
            false,
        ),
        tool_definition(
            "set_app_enabled",
            "Enable or disable an app",
            "Disabling takes an app's records and screens out of the workspace and turns its plugin off, keeping its data and who had which role; enabling brings everything back.",
            json!({"app": app, "enabled": {"type": "boolean"}}),
            &["app", "enabled"],
            false,
            false,
            true,
        ),
        tool_definition(
            "uninstall_app",
            "Remove an app",
            "Removes an app from this workspace. With delete_data: true its records are deleted for good — ask the user first.",
            json!({"app": app, "delete_data": {"type": "boolean"}}),
            &["app"],
            false,
            true,
            false,
        ),
    ]
}

impl AppTools {
    async fn call_app(&self, ctx: &Ctx, name: &str, args: &Value) -> Option<Result<Value>> {
        let text = |key: &str| args.get(key).and_then(Value::as_str).map(str::to_string);
        let flag = |key: &str| args.get(key).and_then(Value::as_bool).unwrap_or(false);
        let app = || text("app").ok_or_else(|| Error::field("app", "is required"));
        let (apps, ctx) = (self.0.clone(), ctx.clone());
        Some(match name {
            "list_apps" => apps.overview(&ctx).await,
            "plan_app" => match app() {
                Ok(id) => apps.plan(&ctx, &id, text("version").as_deref()).await.and_then(to_value),
                Err(e) => Err(e),
            },
            "install_app" => {
                let (id, consent) = match (app(), text("consent").ok_or_else(|| Error::field("consent", "is required (the digest from plan_app)"))) {
                    (Ok(id), Ok(c)) => (id, c),
                    (Err(e), _) | (_, Err(e)) => return Some(Err(e)),
                };
                let (version, upgrade) = (text("version"), flag("upgrade"));
                detached(async move {
                    match apps.install(&ctx, &id, version.as_deref(), &consent, upgrade).await {
                        Ok(plan) => Ok(json!({"installed": true, "plan": to_value(plan)?})),
                        Err(Refusal::Stale(plan)) => Ok(json!({"installed": false, "reason": plan.changed_message(), "plan": to_value(plan)?})),
                        Err(Refusal::Failed(e)) => Err(e),
                    }
                })
                .await
            }
            "set_app_enabled" => match (app(), args.get("enabled").and_then(Value::as_bool)) {
                (Ok(id), Some(enabled)) => {
                    detached(async move { apps.set_enabled(&ctx, &id, enabled).await.map(|()| json!({"app": id, "enabled": enabled})) }).await
                }
                (Err(e), _) => Err(e),
                (_, None) => Err(Error::field("enabled", "is required")),
            },
            "uninstall_app" => match app() {
                Ok(id) => {
                    let delete_data = flag("delete_data");
                    detached(async move { apps.uninstall(&ctx, &id, delete_data).await.map(|deleted| json!({"removed": id, "deleted_data": deleted})) }).await
                }
                Err(e) => Err(e),
            },
            _ => return None,
        })
    }
}
