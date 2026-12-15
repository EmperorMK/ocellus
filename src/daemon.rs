use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use crate::cdp::CdpDriver;
use crate::chrome::{kill_chrome_child, kill_chrome_pid, launch_chrome, LaunchedChrome};
use crate::cli::execute_command_with_driver;
use crate::json::{self, Json};
use crate::util::{
    browser_dir, daemon_socket_path, idle_timeout_secs, now_unix_secs, poll, process_alive,
    session_file_path, PollFd, POLLIN,
};

pub struct BrowserHolder {
    pub driver: Option<CdpDriver>,
    pub chrome: Option<LaunchedChrome>,
}

impl BrowserHolder {
    fn new() -> Self {
        Self {
            driver: None,
            chrome: None,
        }
    }

    pub fn ensure_driver(&mut self) -> Result<&mut CdpDriver, String> {
        if let Some(ref ch) = self.chrome {
            if !process_alive(ch.pid) {
                self.cleanup();
            }
        }
        if self.driver.is_none() {
            let launched = launch_chrome()?;
            let drv = match CdpDriver::connect(&launched.ws_url) {
                Ok(d) => d,
                Err(e) => {
                    kill_chrome_pid(launched.pid, &launched.profile_dir, launched.temp_profile);
                    return Err(e);
                }
            };
            save_session_record(launched.pid, std::process::id() as i32);
            self.chrome = Some(launched);
            self.driver = Some(drv);
        }
        Ok(self.driver.as_mut().unwrap())
    }

    pub fn cleanup(&mut self) {
        if let Some(mut drv) = self.driver.take() {
            drv.close_browser();
        }
        if let Some(mut ch) = self.chrome.take() {
            kill_chrome_child(&mut ch.child, ch.pid, &ch.profile_dir, ch.temp_profile);
        }
        let _ = fs::remove_file(session_file_path());
    }
}

fn save_session_record(chrome_pid: i32, daemon_pid: i32) {
    let rec = Json::obj(vec![
        ("pid", Json::Num(chrome_pid as f64)),
        ("daemon_pid", Json::Num(daemon_pid as f64)),
        ("last_used", Json::Num(now_unix_secs() as f64)),
    ]);
    let _ = fs::write(session_file_path(), rec.to_compact());
}

pub fn run_daemon() -> Result<(), String> {
    let bdir = browser_dir();
    fs::create_dir_all(&bdir).map_err(|e| format!("create browser dir: {e}"))?;
    let sock_path: PathBuf = daemon_socket_path();
    let _ = fs::remove_file(&sock_path);

    let listener = UnixListener::bind(&sock_path)
        .map_err(|e| format!("bind {}: {e}", sock_path.display()))?;
    let _ = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600));
    let _ = listener.set_nonblocking(true);

    let mut holder = BrowserHolder::new();
    let mut last_used = now_unix_secs();
    let idle_secs = idle_timeout_secs();
    let lfd = listener.as_raw_fd();

    // Single-threaded poll() loop: 0% idle CPU and zero extra thread stack/arena memory
    loop {
        let mut pfd = PollFd {
            fd: lfd,
            events: POLLIN,
            revents: 0,
        };
        let rc = unsafe { poll(&mut pfd as *mut PollFd, 1, 10_000) };
        if rc == 0 {
            if now_unix_secs() - last_used > idle_secs {
                holder.cleanup();
                let _ = fs::remove_file(&sock_path);
                break;
            }
            continue;
        }
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }

        match listener.accept() {
            Ok((mut conn, _)) => {
                let _ = conn.set_nonblocking(false);
                last_used = now_unix_secs();
                let mut reader = BufReader::new(match conn.try_clone() {
                    Ok(c) => c,
                    Err(_) => continue,
                });
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let (exit_code, out, err, should_exit) = handle_rpc(&mut holder, &line);
                let resp = Json::obj(vec![
                    ("exit", Json::Num(exit_code as f64)),
                    ("out", Json::Str(out)),
                    ("err", Json::Str(err)),
                ])
                .to_compact();
                let _ = conn.write_all(resp.as_bytes());
                let _ = conn.write_all(b"\n");
                let _ = conn.flush();
                last_used = now_unix_secs();
                if should_exit {
                    let _ = fs::remove_file(&sock_path);
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(_) => break,
        }
    }
    Ok(())
}

fn handle_rpc(holder: &mut BrowserHolder, raw: &str) -> (i32, String, String, bool) {
    let Ok(req) = json::parse(raw.trim()) else {
        return (1, String::new(), "invalid daemon request".to_string(), false);
    };
    let args: Vec<String> = req
        .get("args")
        .and_then(|v| v.as_arr())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let cwd = req
        .get("cwd")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    if args.first().map(|s| s.as_str()) == Some("close") {
        holder.cleanup();
        return (0, "browser closed".to_string(), String::new(), true);
    }

    if args.first().map(|s| s.as_str()) == Some("status") {
        if holder.driver.is_none() {
            return (0, "no browser is open".to_string(), String::new(), false);
        }
        let drv = holder.driver.as_mut().unwrap();
        return match drv.info() {
            Ok(info) => (
                0,
                format!("open | {} | {}", info.compact_line(), drv.viewport.label()),
                String::new(),
                false,
            ),
            Err(e) => (1, String::new(), e, false),
        };
    }

    // RSS sampling is a diagnostic, not part of the hot path: spawning a
    // thread that scans /proc on every RPC costs CPU and allocator churn,
    // and joining it after a plain 100 ms sleep used to put a ~100 ms floor
    // under every warm command. Opt in with OCELLUS_RSS_LOG=1; even then the
    // wait is interruptible so finishing a command never waits out the tick.
    let sampler = if crate::util::env_true("OCELLUS_RSS_LOG") {
        holder.chrome.as_ref().map(|c| c.pid).map(|pid| {
            use std::sync::atomic::{AtomicU64, Ordering};
            use std::sync::{Arc, Condvar, Mutex};
            let stop = Arc::new((Mutex::new(false), Condvar::new()));
            let peak = Arc::new(AtomicU64::new(0));
            let (s2, p2) = (stop.clone(), peak.clone());
            let t = thread::spawn(move || loop {
                p2.fetch_max(crate::util::tree_rss_kb(pid), Ordering::Relaxed);
                let (lock, cvar) = &*s2;
                let guard = lock.lock().unwrap();
                if *guard {
                    break;
                }
                let (guard, _) = cvar
                    .wait_timeout(guard, Duration::from_millis(100))
                    .unwrap();
                if *guard {
                    break;
                }
            });
            (stop, peak, t)
        })
    } else {
        None
    };
    let result = match execute_command_with_driver(holder, &args, cwd.as_deref()) {
        Ok(out) => (0, out, String::new(), false),
        Err(e) => {
            if e.contains("browser connection closed") || e.contains("browser io error") {
                holder.cleanup();
            }
            (1, String::new(), e, false)
        }
    };
    if let Some((stop, peak, t)) = sampler {
        use std::sync::atomic::Ordering;
        {
            let (lock, cvar) = &*stop;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        let _ = t.join();
        crate::util::log_browser_rss(
            args.first().map(|s| s.as_str()).unwrap_or("?"),
            peak.load(Ordering::Relaxed),
        );
    }
    result
}

pub fn send_to_daemon(args: &[String], cwd: Option<&str>) -> Result<(i32, String, String), String> {
    let sock_path = daemon_socket_path();
    let mut stream = match UnixStream::connect(&sock_path) {
        Ok(s) => s,
        Err(_) => {
            let _ = fs::remove_file(&sock_path);
            spawn_daemon_detached()?;
            connect_with_retry(&sock_path)?
        }
    };
    let default_secs: u64 = if args.first().map(|s| s.as_str()) == Some("status") {
        15
    } else {
        120
    };
    let timeout_secs: u64 = std::env::var("OCELLUS_DAEMON_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(default_secs);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(timeout_secs)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(timeout_secs)));
    let req = Json::obj(vec![
        (
            "args",
            Json::Arr(args.iter().cloned().map(Json::Str).collect()),
        ),
        (
            "cwd",
            match cwd {
                Some(c) => Json::Str(c.to_string()),
                None => Json::Null,
            },
        ),
    ])
    .to_compact();
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("send to daemon: {e}"))?;
    stream
        .write_all(b"\n")
        .map_err(|e| format!("send to daemon: {e}"))?;
    stream.flush().map_err(|e| format!("flush daemon: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    if let Err(e) = reader.read_line(&mut resp_line) {
        if matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ) {
            return Err(format!(
                "ocellus: daemon did not answer within {timeout_secs}s (page busy or renderer wedged; {}). retry, or `ocellus close` to kill the browser",
                crate::util::cgroup_mem_line()
            ));
        }
        return Err(format!("read daemon response: {e}"));
    }
    let resp = json::parse(resp_line.trim())
        .map_err(|e| format!("parse daemon response: {e}"))?;
    let exit_code = resp.get("exit").and_then(|v| v.as_i64()).unwrap_or(1) as i32;
    let out = resp
        .get("out")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let err = resp
        .get("err")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    Ok((exit_code, out, err))
}

fn spawn_daemon_detached() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let bdir = browser_dir();
    fs::create_dir_all(&bdir).map_err(|e| format!("create browser dir: {e}"))?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("__daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    use std::os::unix::process::CommandExt;
    unsafe {
        cmd.pre_exec(|| {
            crate::util::setsid();
            Ok(())
        });
    }
    cmd.spawn().map_err(|e| format!("spawn daemon: {e}"))?;
    Ok(())
}

fn connect_with_retry(sock_path: &PathBuf) -> Result<UnixStream, String> {
    for i in 0..200 {
        if let Ok(s) = UnixStream::connect(sock_path) {
            return Ok(s);
        }
        thread::sleep(Duration::from_millis(if i < 20 { 2 } else { 10 }));
    }
    Err("ocellus daemon did not start in time".to_string())
}
