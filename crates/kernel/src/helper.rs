//! Confined helpers (S7-P2): a parser of untrusted bytes (a PDF, an Office file, a picture) runs in a process of its own,
//! started from the server's own program (`<program> __helper <name>`), with no environment, limits on memory, CPU time,
//! files it may open or write, and wall time, at most [`RUNNING`] at once per replica. What it answers is its output;
//! what kills it, or a limit it passes, is an invalid file, never a crash of the server.
//!
//! ponytail: rlimits and no-new-privs, no seccomp filter or network namespace; add a seccomp filter if a parser is ever
//! found reaching the network. macOS keeps no memory limit (it ignores `RLIMIT_AS`).

use crate::error::{Error, Result};
use crate::{HookRegistry, Kernel};
use serde_json::Value;
use std::io::{Read, Write};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A helper: the input's bytes and its arguments in, its output out; `Err` says why the input cannot be read.
pub type HelperFn = fn(input: &[u8], args: &Value) -> std::result::Result<Vec<u8>, String>;

/// What one run of a helper may take.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub memory_mb: u64,
    pub cpu_secs: u64,
    pub wall_secs: u64,
    pub max_output: usize,
}

/// The first argument a helper's process is started with; the second is the helper's name.
pub const HELPER_ARG: &str = "__helper";
/// The most of a helper's complaint kept.
const MAX_STDERR: u64 = 4096;
/// How a helper says the input cannot be read (its complaint on stderr).
const UNREADABLE: i32 = 2;

/// Helpers running at once on this replica (`FERRUM_HELPERS`, 2 by default), so parsing never takes the CPU from requests.
fn running() -> &'static tokio::sync::Semaphore {
    static RUNNING: OnceLock<tokio::sync::Semaphore> = OnceLock::new();
    RUNNING.get_or_init(|| tokio::sync::Semaphore::new(crate::env::var("FERRUM_HELPERS").and_then(|v| v.parse().ok()).filter(|n| *n > 0).unwrap_or(2)))
}

/// `Some(name)` when this process was started to run helper `name` (`<program> __helper <name>`): the server checks it
/// before anything else starts, then calls [`serve`].
pub fn asked(args: &[String]) -> Option<&str> {
    (args.get(1).map(String::as_str) == Some(HELPER_ARG)).then(|| args.get(2).map(String::as_str)).flatten()
}

/// Runs helper `name` of `hooks` on what stdin carries (its arguments as JSON on the first line, then the input) and
/// ends the process: its output on stdout (exit 0), or why the input cannot be read on stderr (exit 2).
pub fn serve(hooks: &HookRegistry, name: &str) -> ! {
    let Some(run) = hooks.helper(name) else {
        let _ = writeln!(std::io::stderr(), "no helper {name}");
        std::process::exit(UNREADABLE);
    };
    let mut all = Vec::new();
    if std::io::stdin().read_to_end(&mut all).is_err() {
        std::process::exit(UNREADABLE);
    }
    let split = all.iter().position(|b| *b == b'\n').unwrap_or(all.len());
    let args: Value = serde_json::from_slice(&all[..split]).unwrap_or(Value::Null);
    let input = all.get(split + 1..).unwrap_or_default();
    match run(input, &args) {
        Ok(out) => {
            let mut stdout = std::io::stdout().lock();
            let ok = stdout.write_all(&out).and_then(|_| stdout.flush()).is_ok();
            std::process::exit(if ok { 0 } else { UNREADABLE })
        }
        Err(why) => {
            let _ = std::io::stderr().write_all(why.as_bytes());
            std::process::exit(UNREADABLE)
        }
    }
}

impl Kernel {
    /// Runs helper `name` (declared with [`HookRegistry::add_helper`]) on `input` in a confined process within `limits`:
    /// its output; `Invalid` when the input cannot be read, the helper crashed, or it passed a limit. Never inside a
    /// transaction (it may take seconds).
    pub async fn run_helper(&self, name: &str, args: &Value, input: &[u8], limits: Limits) -> Result<Vec<u8>> {
        if self.hooks.helper(name).is_none() {
            return Err(Error::invalid(format!("there is no helper {name}")));
        }
        let _slot = running().acquire().await.map_err(Error::internal)?;
        let program = std::env::current_exe().map_err(Error::internal)?;
        let mut cmd = tokio::process::Command::new(program);
        cmd.arg(HELPER_ARG).arg(name).env_clear().stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        confine(&mut cmd, limits);
        let mut child = cmd.spawn().map_err(|e| Error::Unavailable(format!("a helper could not start: {e}")))?;
        let mut stdin = child.stdin.take().ok_or_else(|| Error::internal("a helper's stdin"))?;
        let mut stdout = child.stdout.take().ok_or_else(|| Error::internal("a helper's stdout"))?;
        let mut stderr = child.stderr.take().ok_or_else(|| Error::internal("a helper's stderr"))?;
        let header = serde_json::to_vec(args).map_err(Error::internal)?;
        let input = input.to_vec();
        let feed = tokio::spawn(async move {
            // A helper that stops reading (it failed early) closes the pipe: not ours to report.
            let _ = stdin.write_all(&header).await;
            let _ = stdin.write_all(b"\n").await;
            let _ = stdin.write_all(&input).await;
        });
        let cap = limits.max_output;
        let read = async {
            let mut out = Vec::new();
            (&mut stdout).take(cap as u64 + 1).read_to_end(&mut out).await.map_err(Error::internal)?;
            if out.len() > cap {
                // Past its cap: stopped now (`kill_on_drop`), not read further.
                return Ok(None);
            }
            let mut said = Vec::new();
            (&mut stderr).take(MAX_STDERR).read_to_end(&mut said).await.map_err(Error::internal)?;
            let status = child.wait().await.map_err(Error::internal)?;
            Ok::<_, Error>(Some((out, said, status)))
        };
        let ran = tokio::time::timeout(Duration::from_secs(limits.wall_secs), read).await;
        feed.abort();
        let (out, said, status) = match ran {
            Ok(Ok(Some(r))) => r,
            Ok(Ok(None)) => return Err(Error::invalid(format!("{name} gave more than {cap} bytes for this file"))),
            Ok(Err(e)) => return Err(e),
            // `kill_on_drop`: the child goes when this returns.
            Err(_) => return Err(Error::invalid(format!("{name} took longer than {}s on this file", limits.wall_secs))),
        };
        match status.code() {
            Some(0) => Ok(out),
            Some(UNREADABLE) => Err(Error::invalid(format!("this file cannot be read: {}", String::from_utf8_lossy(&said).trim()))),
            _ => Err(Error::invalid(format!(
                "{name} stopped on this file (more than {} MB of memory or {}s of processor time, or it crashed)",
                limits.memory_mb, limits.cpu_secs
            ))),
        }
    }
}

#[cfg(unix)]
fn confine(cmd: &mut tokio::process::Command, limits: Limits) {
    let (memory, cpu) = (limits.memory_mb << 20, limits.cpu_secs);
    // SAFETY: only async-signal-safe calls between fork and exec (setrlimit, prctl).
    unsafe {
        cmd.pre_exec(move || {
            let set = |what, n: u64| {
                let l = libc::rlimit { rlim_cur: n as libc::rlim_t, rlim_max: n as libc::rlim_t };
                if libc::setrlimit(what, &l) != 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
            };
            #[cfg(target_os = "linux")]
            set(libc::RLIMIT_AS, memory)?;
            #[cfg(not(target_os = "linux"))]
            let _ = memory;
            set(libc::RLIMIT_CPU, cpu)?;
            set(libc::RLIMIT_FSIZE, 0)?;
            set(libc::RLIMIT_NOFILE, 16)?;
            set(libc::RLIMIT_CORE, 0)?;
            #[cfg(target_os = "linux")]
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
fn confine(_: &mut tokio::process::Command, _: Limits) {}
