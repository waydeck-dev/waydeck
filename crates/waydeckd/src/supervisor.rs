use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tracing::{info, warn};

const CORE_BIN_NAME: &str = "waydeck-core";

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
static SIGNAL_READ_FD: AtomicI32 = AtomicI32::new(-1);
static SIGNAL_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    pub core_bin: Option<PathBuf>,
    pub restart_delay_secs: u64,
    pub max_restart_delay_secs: u64,
    pub stable_secs: u64,
    pub max_restarts: u32,
    pub shutdown_timeout_secs: u64,
    pub health_check_url: Option<String>,
    pub health_check_interval_secs: u64,
    pub health_check_failures: u32,
    pub health_check_grace_secs: u64,
}

#[derive(Debug, Clone)]
struct HealthCheck {
    url: String,
    interval: Duration,
    failures: u32,
    grace: Duration,
}

enum ChildEnd {
    Exited(ExitStatus),
    HealthKill,
}

extern "C" fn handle_stop_signal(sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
    let fd = SIGNAL_WRITE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = sig as u8;
        // Async-signal-safe: wake poll() in the supervisor loop.
        unsafe {
            libc::write(fd, &byte as *const u8 as *const libc::c_void, 1);
        }
    }
}

fn setup_signals() -> Result<()> {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error()).context("failed to create signal pipe");
    }
    let (read_fd, write_fd) = (fds[0], fds[1]);

    // Non-blocking write end so the signal handler can never block.
    let flags = unsafe { libc::fcntl(write_fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(write_fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } != 0 {
        return Err(io::Error::last_os_error()).context("failed to set signal pipe non-blocking");
    }
    SIGNAL_READ_FD.store(read_fd, Ordering::SeqCst);
    SIGNAL_WRITE_FD.store(write_fd, Ordering::SeqCst);

    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = handle_stop_signal as *const () as usize;
    action.sa_flags = libc::SA_RESTART;
    unsafe { libc::sigemptyset(&mut action.sa_mask) };

    for sig in [libc::SIGTERM, libc::SIGINT] {
        if unsafe { libc::sigaction(sig, &action, std::ptr::null_mut()) } != 0 {
            return Err(io::Error::last_os_error())
                .with_context(|| format!("failed to install signal handler for {sig}"));
        }
    }
    Ok(())
}

fn drain_signal_pipe() {
    let fd = SIGNAL_READ_FD.load(Ordering::Relaxed);
    if fd < 0 {
        return;
    }
    let mut buf = [0u8; 64];
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

/// Sleep in small poll slices so SIGTERM/SIGINT wakes us immediately.
fn poll_signal(timeout: Duration) {
    let fd = SIGNAL_READ_FD.load(Ordering::Relaxed);
    if fd < 0 {
        std::thread::sleep(timeout.min(Duration::from_millis(200)));
        return;
    }
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    if rc > 0 && pfd.revents & libc::POLLIN != 0 {
        drain_signal_pipe();
    }
}

fn sleep_interruptible(delay: Duration) {
    let deadline = Instant::now() + delay;
    while !STOP_REQUESTED.load(Ordering::SeqCst) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        poll_signal(remaining.min(Duration::from_millis(200)));
    }
}

fn stop_requested() -> bool {
    STOP_REQUESTED.load(Ordering::SeqCst)
}

fn resolve_core_bin(explicit: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        if path.components().count() > 1 || path.to_string_lossy().contains('/') {
            if path.is_file() {
                return Ok(path);
            }
            bail!(
                "--core-bin does not point to an executable file: {}",
                path.display()
            );
        }
        // Bare name: search PATH below.
        return find_in_path(OsStr::new(&path))
            .with_context(|| format!("{CORE_BIN_NAME} not found in PATH for --core-bin"));
    }

    if let Some(env_path) = env::var_os("WAYDECK_CORE_BIN") {
        let path = PathBuf::from(env_path);
        if path.is_file() {
            return Ok(path);
        }
        if let Some(found) = find_in_path(path.as_os_str()) {
            return Ok(found);
        }
        warn!(
            value = %path.display(),
            "WAYDECK_CORE_BIN not found, falling back to sibling/PATH lookup"
        );
    }

    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join(CORE_BIN_NAME);
            if sibling.is_file() {
                return Ok(sibling);
            }
        }
    }

    find_in_path(OsStr::new(CORE_BIN_NAME)).with_context(|| {
        format!("cannot locate {CORE_BIN_NAME}; pass --core-bin or set WAYDECK_CORE_BIN")
    })
}

fn find_in_path(name: &OsStr) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn spawn_child(core_bin: &Path, core_args: &[OsString]) -> Result<(Child, i32)> {
    let parent_pid = unsafe { libc::getpid() };
    let mut cmd = Command::new(core_bin);
    cmd.args(core_args);
    // Put waydeck-core (and thus Xwayland / avahi-publish / app children) into its
    // own process group so shutdown can signal the entire subtree cleanly.
    cmd.process_group(0);
    unsafe {
        cmd.pre_exec(move || {
            // If waydeckd is SIGKILLed, do not leave a zombie core holding streaming ports.
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() != parent_pid {
                libc::_exit(1);
            }
            Ok(())
        });
    }
    let child = cmd.spawn().with_context(|| {
        format!(
            "failed to spawn {} (args: {:?})",
            core_bin.display(),
            core_args
                .iter()
                .map(|s| s.to_string_lossy())
                .collect::<Vec<_>>()
        )
    })?;
    let pgid = child.id() as i32;
    Ok((child, pgid))
}

fn signal_group(pgid: i32, sig: libc::c_int) {
    // Negative pid addresses the whole child process group.
    unsafe {
        libc::kill(-pgid, sig);
    }
}

fn describe_status(status: ExitStatus) -> String {
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("exit code {code}"),
        (None, Some(sig)) => format!("signal {sig}"),
        (None, None) => "unknown exit".to_owned(),
    }
}

/// Terminate the child process group gracefully, escalating to SIGKILL after `grace`.
fn terminate_child(child: &mut Child, pgid: i32, grace: Duration) {
    signal_group(pgid, libc::SIGTERM);
    let deadline = Instant::now() + grace;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(e) => {
                warn!(error = %e, "failed waiting for waydeck-core exit");
                return;
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(50)));
    }
    warn!(
        pgid,
        "waydeck-core did not exit in time; sending SIGKILL to process group"
    );
    signal_group(pgid, libc::SIGKILL);
    if let Err(e) = child.wait() {
        warn!(error = %e, "failed reaping waydeck-core after SIGKILL");
    }
}

fn validate_health_url(url: &str) -> Result<()> {
    let rest = url
        .strip_prefix("http://")
        .with_context(|| format!("health check URL must start with http://: {url}"))?;
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        bail!("health check URL has no host: {url}");
    }
    Ok(())
}

fn resolve_authority(authority: &str) -> Option<Vec<SocketAddr>> {
    if let Ok(addr) = authority.parse::<SocketAddr>() {
        return Some(vec![addr]);
    }
    // Bare hostname (optionally with port); default to HTTP port 80.
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().ok()?),
        None => (authority, 80),
    };
    (host, port).to_socket_addrs().ok().map(|it| it.collect())
}

/// Minimal HTTP GET probe using std::net only (no heavyweight HTTP client dependency).
fn http_health_ok(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let Some(addrs) = resolve_authority(authority) else {
        return false;
    };
    let mut stream = None;
    for addr in addrs {
        if let Ok(s) = TcpStream::connect_timeout(&addr, Duration::from_secs(1)) {
            stream = Some(s);
            break;
        }
    }
    let Some(mut stream) = stream else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let req = format!("GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n");
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 256];
    let n = match stream.read(&mut buf) {
        Ok(n) if n > 0 => n,
        _ => return false,
    };
    let line = String::from_utf8_lossy(&buf[..n]);
    let status_part = line
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .unwrap_or("");
    matches!(status_part.parse::<u16>(), Ok(code) if (200..300).contains(&code))
}

fn backoff_delay(cfg: &SupervisorConfig, consecutive_crashes: u32) -> Duration {
    let factor = 1u64 << consecutive_crashes.min(20);
    let secs = cfg
        .restart_delay_secs
        .saturating_mul(factor)
        .min(cfg.max_restart_delay_secs.max(cfg.restart_delay_secs));
    Duration::from_secs(secs)
}

pub fn run(cfg: SupervisorConfig, core_args: &[OsString]) -> Result<()> {
    let core_bin = resolve_core_bin(cfg.core_bin.clone())?;

    // Diagnostic / MCP stdio subcommands do not need a supervisor loop.
    if core_args[0] != OsStr::new("run") {
        let err = Command::new(&core_bin).args(core_args).exec();
        return Err(err).with_context(|| format!("failed to exec {}", core_bin.display()));
    }

    let health = match cfg.health_check_url.as_deref() {
        Some(url) => {
            validate_health_url(url)?;
            Some(HealthCheck {
                url: url.to_owned(),
                interval: Duration::from_secs(cfg.health_check_interval_secs.max(1)),
                failures: cfg.health_check_failures.max(1),
                grace: Duration::from_secs(cfg.health_check_grace_secs),
            })
        }
        None => None,
    };

    setup_signals()?;

    info!(
        core_bin = %core_bin.display(),
        args = ?core_args.iter().map(|s| s.to_string_lossy()).collect::<Vec<_>>(),
        restart_delay_secs = cfg.restart_delay_secs,
        max_restart_delay_secs = cfg.max_restart_delay_secs,
        stable_secs = cfg.stable_secs,
        max_restarts = cfg.max_restarts,
        health_check = ?cfg.health_check_url,
        "waydeckd supervisor started"
    );

    let stable = Duration::from_secs(cfg.stable_secs);
    let shutdown_grace = Duration::from_secs(cfg.shutdown_timeout_secs.max(1));
    let mut restarts: u32 = 0;
    let mut consecutive_crashes: u32 = 0;

    loop {
        if stop_requested() {
            info!("shutdown signal received; waydeckd exiting");
            return Ok(());
        }

        let spawn_at = Instant::now();
        let (mut child, pgid) = spawn_child(&core_bin, core_args)?;
        info!(
            child_pid = pgid,
            restarts,
            uptime_secs = 0,
            "spawned waydeck-core"
        );

        let mut health_failures: u32 = 0;
        let mut next_health = spawn_at + health.as_ref().map(|h| h.grace).unwrap_or_default();

        let end = loop {
            if stop_requested() {
                info!(
                    child_pid = pgid,
                    "stopping waydeck-core on supervisor shutdown"
                );
                terminate_child(&mut child, pgid, shutdown_grace);
                info!("waydeckd stopped cleanly");
                return Ok(());
            }

            if let Some(status) = child.try_wait()? {
                break ChildEnd::Exited(status);
            }

            if let Some(ref probe) = health {
                let now = Instant::now();
                if now >= next_health {
                    next_health = now + probe.interval;
                    if spawn_at.elapsed() >= probe.grace {
                        if http_health_ok(&probe.url) {
                            health_failures = 0;
                        } else {
                            health_failures = health_failures.saturating_add(1);
                            warn!(
                                url = %probe.url,
                                health_failures,
                                threshold = probe.failures,
                                "waydeck-core health probe failed"
                            );
                            if health_failures >= probe.failures {
                                warn!(
                                    child_pid = pgid,
                                    "waydeck-core unresponsive; terminating for restart"
                                );
                                terminate_child(&mut child, pgid, Duration::from_secs(3));
                                break ChildEnd::HealthKill;
                            }
                        }
                    }
                }
            }

            poll_signal(Duration::from_millis(200));
        };

        let uptime = spawn_at.elapsed();
        let reason = match end {
            ChildEnd::Exited(status) => describe_status(status),
            ChildEnd::HealthKill => "health check timeout".to_owned(),
        };

        if uptime >= stable {
            consecutive_crashes = 0;
        }
        let delay = backoff_delay(&cfg, consecutive_crashes);
        consecutive_crashes = consecutive_crashes.saturating_add(1);

        if cfg.max_restarts > 0 && restarts >= cfg.max_restarts {
            bail!(
                "waydeck-core terminated ({reason}) and restart limit ({}) reached; \
                 waydeckd exiting so systemd can handle the failure",
                cfg.max_restarts
            );
        }
        restarts = restarts.saturating_add(1);

        warn!(
            child_pid = pgid,
            reason = %reason,
            uptime_secs = uptime.as_secs(),
            restart_in_secs = delay.as_secs(),
            restarts,
            "waydeck-core exited; scheduling restart"
        );

        sleep_interruptible(delay);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> SupervisorConfig {
        SupervisorConfig {
            core_bin: None,
            restart_delay_secs: 1,
            max_restart_delay_secs: 10,
            stable_secs: 60,
            max_restarts: 0,
            shutdown_timeout_secs: 10,
            health_check_url: None,
            health_check_interval_secs: 3,
            health_check_failures: 3,
            health_check_grace_secs: 5,
        }
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let mut c = cfg();
        c.restart_delay_secs = 1;
        c.max_restart_delay_secs = 8;
        assert_eq!(backoff_delay(&c, 0), Duration::from_secs(1));
        assert_eq!(backoff_delay(&c, 1), Duration::from_secs(2));
        assert_eq!(backoff_delay(&c, 2), Duration::from_secs(4));
        assert_eq!(backoff_delay(&c, 3), Duration::from_secs(8));
        assert_eq!(backoff_delay(&c, 10), Duration::from_secs(8));
    }

    #[test]
    fn health_url_requires_http_scheme_and_host() {
        assert!(validate_health_url("http://127.0.0.1:47990/api/status").is_ok());
        assert!(validate_health_url("https://127.0.0.1:47990/api/status").is_err());
        assert!(validate_health_url("http://").is_err());
    }

    #[test]
    fn resolve_authority_keeps_explicit_port() {
        let addrs = resolve_authority("127.0.0.1:47990").unwrap();
        assert_eq!(
            addrs,
            vec!["127.0.0.1:47990".parse::<SocketAddr>().unwrap()]
        );
        let addrs = resolve_authority("localhost").unwrap();
        assert!(addrs.iter().all(|a| a.port() == 80));
    }

    #[test]
    fn http_health_ok_accepts_200_and_rejects_500() {
        use std::net::TcpListener;

        for (status, expected) in [("200 OK", true), ("500 Internal Server Error", false)] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let body = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n");
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req = [0u8; 256];
                let _ = stream.read(&mut req);
                let _ = stream.write_all(body.as_bytes());
            });
            let url = format!("http://{addr}/api/status");
            assert_eq!(http_health_ok(&url), expected, "status={status}");
            server.join().unwrap();
        }
    }
}
