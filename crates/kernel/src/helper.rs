//! File helpers (S7-P2): a parser of untrusted bytes (a PDF, an Office file, a picture) runs in a process of its own,
//! started from the server's own program (`<program> __helper <name>`) inside the operator's sandbox command
//! ([`SANDBOX_FILE`]). Without one, every helper is refused: the platform does not sandbox by itself.
//!
//! What the platform itself enforces: a fixed argv, an empty environment, stdin/stdout/stderr only, a private empty
//! working directory removed afterwards, its own process group killed whole at the wall time, the output cap, the end
//! or when the caller stops waiting,
//! limits on CPU time, file size (0), open files and core dumps, memory on Linux, no-new-privs on Linux, and at most
//! `FERRUM_HELPERS` at once per replica. What it does not: the helper runs as the server's user, with the network, and can
//! read whatever that user can (the server's files, `/proc/<server>/environ`). Only the sandbox closes those.
//! A limit passed, a crash or a refusal is an invalid file, never a crash of the server.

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

/// Where the server reads the operator's sandbox command at start ([`sandbox_from`]).
pub const SANDBOX_FILE: &str = "/run/ferrum/helper-sandbox";
/// What a helper call answers (`Unavailable`) where no sandbox is configured.
pub const NOT_CONFIGURED: &str = "file helpers are not configured on this installation";

/// The sandbox command in the file at `path`: its first line that is neither empty nor a `#` comment, split on spaces
/// (no quoting: a profile with spaces goes in a file of its own). `{dir}` stands for the helper's private working
/// directory and `{program}` for the server's program; the helper's own command is appended. None when there is no
/// file; refused when the file can be written by anyone but its owner (whoever writes it runs a program).
pub fn sandbox_from(path: &str) -> std::result::Result<Option<Vec<String>>, String> {
    let mut open = std::fs::OpenOptions::new();
    open.read(true);
    // One open, never through a symlink; owner and mode are the open file's, and what is read is read from it.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut open, libc::O_NOFOLLOW);
    let mut file = match open.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{path}: {e} (a plain file, not a symlink: mount it by subPath)")),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid cannot fail.
        let me = unsafe { libc::geteuid() };
        let trusted = |m: &std::fs::Metadata| (m.uid() == 0 || m.uid() == me) && m.mode() & 0o022 == 0;
        let meta = file.metadata().map_err(|e| format!("{path}: {e}"))?;
        if !meta.is_file() || !trusted(&meta) {
            return Err(format!(
                "{path} must be a file owned by root or the server's user that no one else may write (owner {}, mode {:o}): file helpers would run what others write",
                meta.uid(),
                meta.mode() & 0o777
            ));
        }
        let parent = std::path::Path::new(path).parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(std::path::Path::new("."));
        let dir = std::fs::metadata(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        if !trusted(&dir) {
            return Err(format!(
                "{} must be owned by root or the server's user and writable by no one else (owner {}, mode {:o}): whoever may write it may replace {path}",
                parent.display(),
                dir.uid(),
                dir.mode() & 0o777
            ));
        }
    }
    let mut text = String::new();
    std::io::Read::read_to_string(&mut file, &mut text).map_err(|e| format!("{path}: {e}"))?;
    let line = text.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#'));
    Ok(line.map(|l| l.split_whitespace().map(str::to_string).collect()))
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
    /// Runs helper `name` (declared with [`HookRegistry::add_helper`]) on `input` inside the operator's sandbox, within
    /// `limits`: its output; `Invalid` when the input cannot be read, the helper crashed, or it passed a limit;
    /// `Unavailable` ([`NOT_CONFIGURED`]) where no sandbox is configured, which a caller treats as "no preview, no text".
    /// Never inside a transaction (it may take seconds).
    pub async fn run_helper(&self, name: &str, args: &Value, input: &[u8], limits: Limits) -> Result<Vec<u8>> {
        if self.hooks.helper(name).is_none() {
            return Err(Error::invalid(format!("there is no helper {name}")));
        }
        let sandbox = self.settings.helper_sandbox.clone().unwrap_or_default();
        if sandbox.is_empty() {
            return Err(Error::Unavailable(NOT_CONFIGURED.into()));
        }
        let _slot = running().acquire().await.map_err(Error::internal)?;
        let program = std::env::current_exe().map_err(Error::internal)?;
        let dir = WorkDir::new()?;
        let words: Vec<String> = sandbox
            .iter()
            .map(|w| w.replace("{dir}", &dir.0.to_string_lossy()).replace("{program}", &program.to_string_lossy()))
            .chain([program.to_string_lossy().into_owned(), HELPER_ARG.into(), name.into()])
            .collect();
        let mut cmd = tokio::process::Command::new(&words[0]);
        cmd.args(&words[1..]).env_clear().current_dir(&dir.0).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);
        confine(&mut cmd, limits);
        let mut child = cmd.spawn().map_err(|e| Error::Unavailable(format!("a helper could not start: {e}")))?;
        // Its own group, led by the child: killed whole however this ends, returned or dropped (a caller that stops
        // waiting), before the child is reaped, so the id is still its; declared after `child`, so dropped first, and
        // before the slot and the working directory go.
        let mut group = Group(child.id());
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
                return Ok(None);
            }
            let mut said = Vec::new();
            (&mut stderr).take(MAX_STDERR).read_to_end(&mut said).await.map_err(Error::internal)?;
            // Whatever it started is gone with it, before the leader is reaped.
            group.kill();
            let status = child.wait().await.map_err(Error::internal)?;
            Ok::<_, Error>(Some((out, said, status)))
        };
        let ran = tokio::time::timeout(Duration::from_secs(limits.wall_secs), read).await;
        feed.abort();
        let (out, said, status) = match ran {
            Ok(Ok(Some(r))) => r,
            Ok(Ok(None)) => return Err(Error::invalid(format!("{name} gave more than {cap} bytes for this file"))),
            Ok(Err(e)) => return Err(e),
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

/// A helper's private working directory (mode 0700, empty), removed with everything in it when the run ends.
struct WorkDir(std::path::PathBuf);

impl WorkDir {
    fn new() -> Result<WorkDir> {
        let path = std::env::temp_dir().join(format!("ferrum-helper-{}", uuid::Uuid::now_v7()));
        let mut make = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut make, 0o700);
        make.create(&path).map_err(|e| Error::Unavailable(format!("a helper's working directory: {e}")))?;
        Ok(WorkDir(path))
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A helper's process group (`kill_on_drop` alone reaches only the direct child): SIGKILL to all of it once, when
/// asked or when dropped.
struct Group(Option<u32>);

impl Group {
    fn kill(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0.take().and_then(|p| i32::try_from(p).ok()).filter(|p| *p > 1) {
            // SAFETY: a plain syscall; the group is the child's own (process_group(0)), and the child is not yet reaped.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
        #[cfg(not(unix))]
        self.0.take();
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.kill();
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

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn the_sandbox_file_is_read_only_from_its_owner() {
        // A directory of the test's own, writable by no one else (a shared /tmp is writable by everyone).
        let dir = std::env::temp_dir().join(format!("ferrum-sandbox-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join("helper-sandbox");
        let p = path.to_str().unwrap();
        assert_eq!(super::sandbox_from(p), Ok(None), "no file: no sandbox");
        std::fs::write(&path, "# the operator's\n\n  bwrap --unshare-all  --chdir {dir}\nignored\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(super::sandbox_from(p), Ok(Some(vec!["bwrap".into(), "--unshare-all".into(), "--chdir".into(), "{dir}".into()])));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o664)).unwrap();
        assert!(super::sandbox_from(p).is_err(), "writable by its group: whoever writes it runs a program");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(super::sandbox_from(link.to_str().unwrap()).is_err(), "never through a symlink");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(super::sandbox_from(p).is_err(), "in a directory others may write");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
