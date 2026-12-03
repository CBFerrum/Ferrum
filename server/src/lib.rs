//! Ferrum HTTP server (Loco).
pub mod api_cache;
pub mod app;
pub mod appmgr;
pub mod appmgr_mcp;
pub mod assistant;
pub mod assistant_eval;
pub mod assistant_openai;
pub mod coedit;
pub mod controllers;
pub mod demo;
pub mod doctor;
pub mod error;
pub mod extensions;
pub mod extract;
pub mod importer;
pub mod live;
pub mod mailer;
pub mod objects;
pub mod openapi;
pub mod packages;
pub mod process;
pub mod request_log;
pub mod request_metrics;
pub mod search;
pub mod secrets;
pub mod services;
pub mod sessions;
pub mod settings;
pub mod shell;
pub mod shell_words;
pub mod state;
pub mod store;
pub mod tasks;
pub mod telemetry;
pub mod zone;
// Files over MCP through short-lived links (A4-P6).
pub mod files_mcp;

/// Document postings run deep chains of async hooks; generous stacks keep unoptimized builds
/// (and unusually deep customizations) far from the default 2 MiB limit. Untouched stack pages
/// cost no memory.
const THREAD_STACK: usize = 16 << 20;

/// The `ferrum` command: this server ([`app::start`]) and Loco's commands, its tasks among them. A binary built elsewhere
/// calls [`extensions::extend`] first.
pub fn run() -> loco_rs::Result<()> {
    // A file helper's process (ferrum_kernel::helper, inside the operator's sandbox): the apps registered as boot registers them, no database, no
    // runtime, then the helper alone runs and the process ends.
    let args: Vec<String> = std::env::args().collect();
    if let Some(name) = ferrum_kernel::helper::asked(&args) {
        let mut hooks = ferrum_kernel::HookRegistry::default();
        let _ = hooks.platform_vault();
        ferrum_domain::register(&mut hooks);
        if let Err(e) = packages::register(&mut hooks) {
            eprintln!("apps: {e}");
            std::process::exit(2);
        }
        if let Some(extra) = app::EXTRA_APPS.get() {
            extra(&mut hooks);
        }
        ferrum_kernel::helper::serve(&hooks, name);
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(THREAD_STACK)
        .build()
        .map_err(|e| loco_rs::Error::Message(format!("tokio runtime: {e}")))?
        .block_on(async {
            match app::start_command(std::env::args()) {
                Some(Ok(command)) => app::start(command).await,
                Some(Err(why)) => Err(loco_rs::Error::Message(why)),
                None => loco_rs::cli::main::<app::App>().await,
            }
        })
}
