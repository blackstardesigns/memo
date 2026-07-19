//! Optional lifecycle management for a local model server (`mlx_lm.server` or
//! `ollama serve`, selected by `provider`).
//!
//! When `auto_start_server` is enabled, [`ManagedServer::start`] launches the
//! server as a child process and dropping the returned guard (on quit or panic)
//! shuts it back down. The guard is held by `App`, which starts it either before
//! the TUI opens (load-at-startup) or lazily on the first refine and then tears it
//! down after an idle period (`server_on_demand`).
//!
//! To stay robust across runs we record the server's PID in a small pid file. If
//! a previous `note` session was force-killed (e.g. the terminal was closed)
//! before it could stop the server, the next launch re-attaches to that process
//! via the pid file and stops it. A server we didn't start — one already
//! listening on the port with no pid file of ours — is left untouched.

use std::fs;
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::config::{self, Config, Provider};

/// How long to watch a freshly spawned server before deciding it started. A real
/// server stays up to load the model; one that exits within this window failed
/// (e.g. `mlx_lm` not installed in the chosen Python, or `ollama` missing).
const STARTUP_PROBE: Duration = Duration::from_millis(500);

/// A `mlx_lm.server` process whose lifetime this guard owns. Dropping it stops
/// the server.
pub struct ManagedServer {
    /// PID of the server (also its process-group id, since it leads a new group).
    pid: u32,
    /// Present only for a server spawned in this session, so we can reap it.
    child: Option<Child>,
}

impl ManagedServer {
    /// Start (or re-attach to) the server if configured. Returns `Ok(None)` when
    /// auto-start is disabled or an unmanaged server already owns the port.
    pub fn start(cfg: &Config) -> Result<Option<ManagedServer>> {
        if !cfg.auto_start_server {
            return Ok(None);
        }
        // Refuse to launch with no model: mlx_lm.server accepts an empty
        // `--model` but then crashes on every request, so the server would come
        // up looking healthy and hang every refine until the client's timeout.
        if cfg.model.trim().is_empty() {
            bail!(
                "`model` is empty in config.toml — set it to the model to run, \
                 or run `memo --setup` to reconfigure"
            );
        }
        let port = config::url_port(&cfg.base_url).unwrap_or(default_port(cfg.provider));

        // Re-attach to a server we left running in a previous session so we can
        // shut it down now instead of orphaning it. Only adopt the PID if a live
        // process with that id actually looks like our model server — otherwise a
        // recycled PID could make us signal an unrelated process group on quit.
        if let Some(pid) = read_pidfile() {
            if process_alive(pid) && pid_is_our_server(pid, cfg.provider) {
                return Ok(Some(ManagedServer { pid, child: None }));
            }
            let _ = fs::remove_file(pidfile_path()); // stale, or not our process
        }

        // A server we don't own is already serving here: leave it alone.
        if port_is_open(port) {
            return Ok(None);
        }

        reset_log();
        let mut cmd = build_command(cfg, port)?;
        let mut child = cmd
            .spawn()
            .with_context(|| format!("launching {:?}", cmd.get_program()))?;
        let pid = child.id();

        // If the process dies during the probe window it never really started.
        // Surface the reason (with the log tail) instead of failing silently.
        std::thread::sleep(STARTUP_PROBE);
        if let Ok(Some(status)) = child.try_wait() {
            let hint = match cfg.provider {
                Provider::Mlx => {
                    "This usually means mlx-lm isn't installed in the Python that ran it. \
                     Set `venv` (and/or `mlx_repo`) in your config to an environment that \
                     has mlx-lm installed."
                }
                Provider::Ollama => {
                    "This usually means the `ollama` command isn't on your PATH, or the port \
                     is already in use. Install Ollama from https://ollama.com, or set \
                     `auto_start_server = false` and run `ollama serve` yourself."
                }
            };
            bail!(
                "the {} AI server exited immediately ({status}).\n\n{hint}\n\n\
                 Recent server log ({}):\n{}",
                cfg.provider.label(),
                log_path().display(),
                log_tail()
            );
        }

        write_pidfile(pid);
        Ok(Some(ManagedServer {
            pid,
            child: Some(child),
        }))
    }

    /// Ask the server's whole process group to exit (SIGTERM), wait briefly, then
    /// force it (SIGKILL). Reaps an owned child and clears the pid file.
    fn shutdown(&mut self) {
        term_group(self.pid);
        self.wait_for_graceful_exit(cfg!(unix));
        if !self.exited() {
            kill_group(self.pid);
            if let Some(child) = self.child.as_mut() {
                let _ = child.kill();
            }
        }
        if let Some(child) = self.child.as_mut() {
            let _ = child.wait();
        }
        let _ = fs::remove_file(pidfile_path());
    }

    /// Poll for up to 2s for the process to exit on its own after `term_group`.
    /// `is_unix` is passed in (rather than checked via `cfg!` inline) so the
    /// skip-on-non-unix behavior can be exercised from a unix test host: on
    /// non-unix, `term_group` is a no-op (no process-group signalling), so
    /// waiting here could never observe a graceful exit — it would just burn
    /// the full 2s before falling through to the hard kill regardless.
    fn wait_for_graceful_exit(&mut self, is_unix: bool) {
        if !is_unix {
            return;
        }
        for _ in 0..40 {
            if self.exited() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Whether the server has exited. Uses the child handle when we own it (which
    /// also reaps the zombie), otherwise probes the PID directly.
    fn exited(&mut self) -> bool {
        match self.child.as_mut() {
            Some(child) => matches!(child.try_wait(), Ok(Some(_))),
            None => !process_alive(self.pid),
        }
    }
}

impl Drop for ManagedServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Default port for a provider, used when `base_url` has no explicit port.
fn default_port(provider: Provider) -> u16 {
    match provider {
        Provider::Mlx => 8080,
        Provider::Ollama => 11434,
    }
}

/// Build the server command for the configured provider. Output is sent to a log
/// file so it can't corrupt the TUI, and the process leads its own group so we
/// can signal the whole tree on shutdown.
fn build_command(cfg: &Config, port: u16) -> Result<Command> {
    let mut cmd = match cfg.provider {
        Provider::Mlx => build_mlx_command(cfg, port)?,
        Provider::Ollama => build_ollama_command(port),
    };

    cmd.stdin(Stdio::null())
        .stdout(log_target())
        .stderr(log_target());

    // Put the server in its own process group so we can signal the whole tree.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    Ok(cmd)
}

/// Build `python -m mlx_lm.server --model <model> --port <port>`, honouring the
/// configured repo directory and virtualenv.
fn build_mlx_command(cfg: &Config, port: u16) -> Result<Command> {
    let mut cmd = Command::new(python_path(cfg)?);
    cmd.arg("-m")
        .arg("mlx_lm.server")
        .arg("--model")
        .arg(&cfg.model)
        .arg("--port")
        .arg(port.to_string());

    if !cfg.mlx_repo.trim().is_empty() {
        let repo = config::expand_tilde(&cfg.mlx_repo);
        if !repo.is_dir() {
            bail!("`mlx_repo` is not a directory: {}", repo.display());
        }
        cmd.current_dir(repo);
    }

    Ok(cmd)
}

/// Build `ollama serve`, binding it to `port` via the `OLLAMA_HOST` env var
/// (the only way to set the listen address for `ollama serve`). Ollama loads
/// models lazily on the first request, so no model argument is needed here — the
/// model from your config must already be pulled (`ollama pull <model>`).
fn build_ollama_command(port: u16) -> Command {
    let mut cmd = Command::new("ollama");
    cmd.arg("serve")
        .env("OLLAMA_HOST", format!("127.0.0.1:{port}"));
    cmd
}

/// Resolve the Python interpreter to run the server with.
///
/// With a `venv` configured we use `<venv>/bin/python` (a relative venv is
/// resolved against `mlx_repo`). If the venv is set but no interpreter is found
/// there, that's a configuration error we report — rather than silently falling
/// back to a system `python3` that probably lacks `mlx_lm`. With no venv we use
/// `python3` from `PATH`.
fn python_path(cfg: &Config) -> Result<PathBuf> {
    let venv = cfg.venv.trim();
    if venv.is_empty() {
        return Ok(PathBuf::from("python3"));
    }

    let mut dir = config::expand_tilde(venv);
    if dir.is_relative() {
        if cfg.mlx_repo.trim().is_empty() {
            bail!(
                "`venv` is a relative path ({venv}) but `mlx_repo` is empty — use an \
                 absolute venv path, or set `mlx_repo` so it can be resolved."
            );
        }
        dir = config::expand_tilde(&cfg.mlx_repo).join(&dir);
    }

    for name in ["python", "python3"] {
        let py = dir.join("bin").join(name);
        if py.exists() {
            return Ok(py);
        }
    }
    bail!(
        "no Python interpreter found in the configured venv (looked for \
         {0}/bin/python and {0}/bin/python3). Check `venv`/`mlx_repo` in your config.",
        dir.display()
    )
}

fn log_path() -> PathBuf {
    config::config_dir().join("mlx-server.log")
}

/// Append-only handle to the server log (stdout and stderr share it).
fn log_target() -> Stdio {
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path())
    {
        Ok(f) => Stdio::from(f),
        Err(_) => Stdio::null(),
    }
}

/// Truncate the log so its contents reflect only the current launch.
fn reset_log() {
    let _ = fs::create_dir_all(config::config_dir());
    let _ = fs::write(log_path(), b"");
}

/// Last few lines of the server log, for embedding in an error message.
fn log_tail() -> String {
    match fs::read_to_string(log_path()) {
        Ok(s) => {
            let lines: Vec<&str> = s.lines().collect();
            let start = lines.len().saturating_sub(15);
            let tail = lines[start..].join("\n");
            if tail.trim().is_empty() {
                "(server log is empty)".to_string()
            } else {
                tail
            }
        }
        Err(_) => "(no server log)".to_string(),
    }
}

fn pidfile_path() -> PathBuf {
    config::config_dir().join("mlx-server.pid")
}

fn read_pidfile() -> Option<u32> {
    fs::read_to_string(pidfile_path()).ok()?.trim().parse().ok()
}

fn write_pidfile(pid: u32) {
    let _ = fs::create_dir_all(config::config_dir());
    let _ = fs::write(pidfile_path(), pid.to_string());
}

// --- process signalling ----------------------------------------------------
// The server leads its own process group (see `process_group(0)`), so a negative
// PID signals the whole group, catching any child processes it spawned.

#[cfg(unix)]
fn term_group(pid: u32) {
    unsafe {
        libc::kill(-(pid as i32), libc::SIGTERM);
    }
}

#[cfg(unix)]
fn kill_group(pid: u32) {
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    // Signal 0 performs error checking but sends nothing: 0 => the process exists.
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

#[cfg(not(unix))]
fn term_group(_pid: u32) {}

#[cfg(not(unix))]
fn kill_group(_pid: u32) {}

#[cfg(not(unix))]
fn process_alive(_pid: u32) -> bool {
    // No portable probe; rely on the owned child handle to drive shutdown.
    false
}

// --- PID ownership verification ---------------------------------------------
// A PID alone doesn't prove the live process is *our* server: after a previous
// session was force-killed without clearing the pid file, the OS may recycle that
// PID for something unrelated. Before adopting (and later signalling) a PID, we
// confirm the running process's command line looks like the server we manage.

/// Marker substring identifying an MLX server in a process's command line.
/// `mlx_lm.server` is specific enough (a Python module path) that a plain
/// substring match doesn't risk false positives the way a single bare word
/// would — unlike Ollama, which needs the stricter check below.
const MLX_MARKER: &str = "mlx_lm.server";

/// Whether `command` (a process command line, as reported by `ps`) looks like
/// the server we manage.
///
/// Ollama can't use a plain substring match on "ollama": that would also match
/// an unrelated process whose command line merely mentions the word, e.g.
/// `tail -f ollama.log`. Instead require argv[0] to actually be an `ollama`
/// binary (bare name or full path) followed by the `serve` subcommand, mirroring
/// exactly how [`build_ollama_command`] invokes it.
fn command_is_server(command: &str, provider: Provider) -> bool {
    match provider {
        Provider::Mlx => command.contains(MLX_MARKER),
        Provider::Ollama => {
            let mut tokens = command.split_whitespace();
            let program = tokens
                .next()
                .and_then(|argv0| argv0.rsplit(['/', '\\']).next())
                .unwrap_or("");
            program.eq_ignore_ascii_case("ollama") && tokens.next() == Some("serve")
        }
    }
}

/// True only when a live `pid` looks like our model server, so we never
/// SIGTERM/SIGKILL a process group that merely reuses a recycled PID.
fn pid_is_our_server(pid: u32, provider: Provider) -> bool {
    match process_command(pid) {
        Some(cmd) => command_is_server(&cmd, provider),
        None => false,
    }
}

/// The command line of `pid` via `ps`. `None` when it can't be determined (the
/// process is gone, `ps` is unavailable, or a non-unix platform) — in which case
/// we decline to adopt the PID.
#[cfg(unix)]
fn process_command(pid: u32) -> Option<String> {
    let out = Command::new("ps")
        .arg("-p")
        .arg(pid.to_string())
        .arg("-o")
        .arg("command=")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let cmd = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if cmd.is_empty() {
        None
    } else {
        Some(cmd)
    }
}

#[cfg(not(unix))]
fn process_command(_pid: u32) -> Option<String> {
    None
}

/// Extract the port from a base URL like `http://localhost:8080/v1`.
/// True if something is already accepting connections on `127.0.0.1:port`.
fn port_is_open(port: u16) -> bool {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression: launching with an empty `model` must be refused up front.
    /// mlx_lm.server accepts an empty --model but then crashes on every
    /// request, which the client experiences as a hang until its timeout.
    #[test]
    fn start_refuses_empty_model() {
        let cfg = Config {
            model: "   ".to_string(),
            auto_start_server: true,
            ..Config::default()
        };
        let err = match ManagedServer::start(&cfg) {
            Err(e) => e,
            Ok(_) => panic!("an empty model must refuse to launch a server"),
        };
        assert!(
            err.to_string().contains("model"),
            "error must name the `model` key, got: {err:#}"
        );
    }

    #[test]
    fn command_is_server_matches_only_real_servers() {
        assert!(command_is_server(
            "/opt/venv/bin/python -m mlx_lm.server --model x --port 8080",
            Provider::Mlx
        ));
        assert!(command_is_server("ollama serve", Provider::Ollama));
        // Wrong provider's marker must not match.
        assert!(!command_is_server("ollama serve", Provider::Mlx));
        assert!(!command_is_server(
            "python -m mlx_lm.server",
            Provider::Ollama
        ));
        // An unrelated process that reused the PID must never be adopted.
        assert!(!command_is_server("/usr/bin/vim notes.md", Provider::Mlx));
        assert!(!command_is_server(
            "/usr/bin/vim notes.md",
            Provider::Ollama
        ));
    }

    #[test]
    fn ollama_marker_rejects_processes_that_merely_mention_the_word() {
        // A recycled PID reused by any of these must never be adopted just
        // because "ollama" appears somewhere in its command line.
        assert!(!command_is_server("tail -f ollama.log", Provider::Ollama));
        assert!(!command_is_server(
            "vim ollama-notes.md",
            Provider::Ollama
        ));
        assert!(!command_is_server(
            "grep ollama /var/log/syslog",
            Provider::Ollama
        ));
        // A real `ollama serve`, bare or via full path, still matches.
        assert!(command_is_server("ollama serve", Provider::Ollama));
        assert!(command_is_server(
            "/opt/homebrew/bin/ollama serve",
            Provider::Ollama
        ));
        // Any other ollama subcommand is not our managed server process.
        assert!(!command_is_server("ollama pull llama3.1", Provider::Ollama));
    }

    #[cfg(unix)]
    #[test]
    fn wait_for_graceful_exit_returns_immediately_when_not_unix() {
        // Simulates the non-unix path: term_group is a no-op there, so this
        // must not burn the 2s polling window before the caller falls through
        // to the hard kill.
        let child = Command::new("sleep").arg("5").spawn().unwrap();
        let pid = child.id();
        let mut srv = ManagedServer {
            pid,
            child: Some(child),
        };

        let start = std::time::Instant::now();
        srv.wait_for_graceful_exit(false);
        let elapsed = start.elapsed();

        // Clean up the still-running child before asserting, so a failure
        // doesn't leak the process.
        if let Some(child) = srv.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        assert!(
            elapsed < Duration::from_millis(200),
            "wait_for_graceful_exit(false) must return immediately, took {elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn wait_for_graceful_exit_polls_until_the_child_exits() {
        let child = Command::new("sh").arg("-c").arg("exit 0").spawn().unwrap();
        let pid = child.id();
        let mut srv = ManagedServer {
            pid,
            child: Some(child),
        };

        srv.wait_for_graceful_exit(true);
        assert!(srv.exited(), "a child that already exited must be observed");
    }

    #[cfg(unix)]
    #[test]
    fn detects_live_and_dead_pids() {
        assert!(process_alive(std::process::id()));
        // PID 0 maps to "current process group"; a very high PID is almost
        // certainly free, so it should read as not alive.
        assert!(!process_alive(2_000_000_000));
    }

    #[test]
    fn python_path_defaults_to_python3_without_venv() {
        let cfg = Config::default();
        assert_eq!(python_path(&cfg).unwrap(), PathBuf::from("python3"));
    }

    #[test]
    fn default_port_matches_provider() {
        assert_eq!(default_port(Provider::Mlx), 8080);
        assert_eq!(default_port(Provider::Ollama), 11434);
    }

    #[test]
    fn ollama_command_serves_on_configured_port() {
        let cmd = build_ollama_command(11434);
        assert_eq!(cmd.get_program(), "ollama");
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, ["serve"]);
        let host = cmd
            .get_envs()
            .find(|(k, _)| *k == "OLLAMA_HOST")
            .and_then(|(_, v)| v)
            .unwrap();
        assert_eq!(host, "127.0.0.1:11434");
    }

    #[test]
    fn python_path_errors_when_venv_interpreter_missing() {
        let cfg = Config {
            venv: "/definitely/not/a/real/venv".into(),
            ..Config::default()
        };
        // Must NOT silently fall back to python3 — that's the bug we're fixing.
        let err = python_path(&cfg).unwrap_err();
        assert!(format!("{err:#}").contains("/definitely/not/a/real/venv"));
    }

    #[test]
    fn python_path_errors_on_relative_venv_without_repo() {
        let cfg = Config {
            venv: ".venv".into(),
            mlx_repo: String::new(),
            ..Config::default()
        };
        let err = python_path(&cfg).unwrap_err();
        assert!(format!("{err:#}").contains("relative"));
    }
}
