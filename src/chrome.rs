use std::collections::HashSet;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::json;
use crate::util::{browser_dir, env_true, home_dir, kill_group_signal, process_alive, profile_dir_path, setsid};

const SYSTEM_CANDIDATES: &[&str] = &[
    "/opt/google/chrome/chrome",
    "/usr/bin/google-chrome",
    "/usr/bin/google-chrome-stable",
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
    "/snap/bin/chromium",
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
];

fn is_executable(p: &Path) -> bool {
    if let Ok(meta) = fs::metadata(p) {
        if !meta.is_dir() && (meta.permissions().mode() & 0o111) != 0 {
            return true;
        }
    }
    false
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_env = env::var_os("PATH")?;
    for dir in env::split_paths(&path_env) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn find_playwright_browser() -> Option<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(p) = env::var("PLAYWRIGHT_BROWSERS_PATH") {
        let trimmed = p.trim();
        if !trimmed.is_empty() && trimmed != "0" {
            roots.push(PathBuf::from(trimmed));
        }
    }
    roots.push(PathBuf::from("/ms-playwright"));
    roots.push(home_dir().join(".cache").join("ms-playwright"));

    let rel_candidates = [
        "chrome-linux64/chrome",
        "chrome-linux/chrome",
        "chrome-headless-shell-linux64/chrome-headless-shell",
        "chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
        "chrome-mac/Chromium.app/Contents/MacOS/Chromium",
    ];

    for root in roots {
        if !root.is_dir() {
            continue;
        }
        // Direct symlinks inside root (e.g. /ms-playwright/chrome-headless-shell-linux64/chrome-headless-shell)
        for direct in [
            "chrome-linux64/chrome",
            "chrome-linux/chrome",
            "chrome-headless-shell-linux64/chrome-headless-shell",
        ] {
            let p = root.join(direct);
            if is_executable(&p) {
                return Some(p);
            }
        }
        if let Ok(entries) = fs::read_dir(&root) {
            let mut dirs: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect();
            dirs.sort();
            dirs.reverse();
            for d in dirs {
                let name = d.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if !name.contains("chrom") {
                    continue;
                }
                for rel in rel_candidates {
                    let p = d.join(rel);
                    if is_executable(&p) {
                        return Some(p);
                    }
                }
            }
        }
    }
    None
}

fn find_downloaded_cft() -> Option<PathBuf> {
    let dir = browser_dir();
    let Ok(entries) = fs::read_dir(&dir) else {
        return None;
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with("cft-") || n.starts_with("chromium-"))
                    .unwrap_or(false)
        })
        .collect();
    dirs.sort();
    dirs.reverse();
    let chrome_rels = [
        "chrome-linux64/chrome",
        "chrome-linux/chrome",
        "chrome",
        "chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
        "chrome-mac-x64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
    ];
    let shell_rels = [
        "chrome-headless-shell-linux64/chrome-headless-shell",
        "chrome-headless-shell-mac-arm64/chrome-headless-shell",
        "chrome-headless-shell-mac-x64/chrome-headless-shell",
    ];
    let passes: &[&[&str]] = if headless_shell_preferred() {
        &[&shell_rels, &chrome_rels]
    } else {
        &[&chrome_rels]
    };
    for rels in passes {
        for d in &dirs {
            for r in *rels {
                let p = d.join(r);
                if is_executable(&p) {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn headless_shell_preferred() -> bool {
    !env_true("OCELLUS_HEADED")
}

fn find_headless_shell_installed() -> Option<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(p) = env::var("PLAYWRIGHT_BROWSERS_PATH") {
        let trimmed = p.trim();
        if !trimmed.is_empty() && trimmed != "0" {
            roots.push(PathBuf::from(trimmed));
        }
    }
    roots.push(PathBuf::from("/ms-playwright"));
    roots.push(home_dir().join(".cache").join("ms-playwright"));
    roots.push(browser_dir());
    let rels = [
        "chrome-headless-shell-linux64/chrome-headless-shell",
        "chrome-headless-shell-mac-arm64/chrome-headless-shell",
        "chrome-headless-shell-mac-x64/chrome-headless-shell",
    ];
    for root in roots {
        if !root.is_dir() {
            continue;
        }
        for rel in rels {
            let p = root.join(rel);
            if is_executable(&p) {
                return Some(p);
            }
        }
        if let Ok(entries) = fs::read_dir(&root) {
            let mut dirs: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect();
            dirs.sort();
            dirs.reverse();
            for d in dirs {
                for rel in rels {
                    let p = d.join(rel);
                    if is_executable(&p) {
                        return Some(p);
                    }
                }
            }
        }
    }
    None
}

fn check_browser_shared_libs(binary: &Path) -> Result<(), String> {
    if !cfg!(target_os = "linux") {
        return Ok(());
    }
    let ldd = match find_in_path("ldd") {
        Some(p) => p,
        None => return Ok(()),
    };
    let out = match Command::new(&ldd)
        .arg(binary)
        .env("LD_LIBRARY_PATH", build_library_path())
        .output()
    {
        Ok(o) => o,
        Err(_) => return Ok(()),
    };
    if !out.status.success() {
        return Ok(());
    }
    let mut missing: Vec<String> = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if line.contains("not found") {
            if let Some(first) = line.split_whitespace().next() {
                missing.push(first.to_string());
            }
        }
    }
    missing.sort();
    missing.dedup();
    if missing.is_empty() {
        return Ok(());
    }
    Err(format!(
        "browser {} is missing shared libraries: {}. install them once with: apt-get install -y libnss3 libatk1.0-0 libatk-bridge2.0-0 libcups2 libdrm2 libxkbcommon0 libxcomposite1 libxdamage1 libxfixes3 libxrandr2 libgbm1 libasound2 libpango-1.0-0 libcairo2 (or your distro's equivalent), or set OCELLUS_BROWSER to another binary",
        binary.display(),
        missing.join(" ")
    ))
}

pub fn resolve_browser_binary() -> Result<PathBuf, String> {
    if let Ok(explicit) = env::var("OCELLUS_BROWSER") {
        let p = PathBuf::from(explicit.trim());
        if !explicit.trim().is_empty() && is_executable(&p) {
            return Ok(p);
        }
    }
    if headless_shell_preferred() {
        if let Some(p) = find_in_path("chrome-headless-shell") {
            return Ok(p);
        }
        if let Some(p) = find_headless_shell_installed() {
            return Ok(p);
        }
    }
    for cand in SYSTEM_CANDIDATES {
        let p = Path::new(cand);
        if is_executable(p) {
            return Ok(p.to_path_buf());
        }
    }
    for bin in [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "chrome-headless-shell",
    ] {
        if let Some(p) = find_in_path(bin) {
            return Ok(p);
        }
    }
    if let Some(p) = find_playwright_browser() {
        return Ok(p);
    }
    if let Some(p) = find_downloaded_cft() {
        return Ok(p);
    }
    download_cft_browser()
}

fn download_cft_browser() -> Result<PathBuf, String> {
    let shell = headless_shell_preferred();
    let platform = if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            "mac-arm64"
        } else {
            "mac-x64"
        }
    } else {
        "linux64"
    };
    let meta_url = "https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json";
    let meta_out = Command::new("curl")
        .args(["-fsSL", meta_url])
        .output()
        .map_err(|e| format!("no browser found and curl failed: {e}"))?;
    if !meta_out.status.success() {
        return Err("no browser found and failed to fetch chrome-for-testing index".to_string());
    }
    let meta_str = String::from_utf8_lossy(&meta_out.stdout);
    let parsed = json::parse(&meta_str).map_err(|e| format!("parse cft index: {e}"))?;
    let stable = parsed
        .get_path(&["channels", "Stable"])
        .ok_or("chrome-for-testing index missing Stable channel")?;
    let version = stable
        .get("version")
        .and_then(|v| v.as_str())
        .ok_or("missing Stable version")?;
    let dl_key = if shell { "chrome-headless-shell" } else { "chrome" };
    let dl_arr = stable
        .get_path(&["downloads", dl_key])
        .and_then(|v| v.as_arr())
        .ok_or_else(|| {
            format!("missing {dl_key} downloads array in the chrome-for-testing index")
        })?;
    let url = dl_arr
        .iter()
        .find(|entry| entry.get("platform").and_then(|v| v.as_str()) == Some(platform))
        .and_then(|entry| entry.get("url").and_then(|v| v.as_str()))
        .ok_or_else(|| format!("no chrome-for-testing download for {platform}"))?;

    let bdir = browser_dir();
    if let Some(s) = bdir.to_str() {
        let tmp_root = env::temp_dir().to_string_lossy().to_string();
        if s == tmp_root || s.starts_with(&format!("{tmp_root}/")) {
            return Err(format!(
                "refusing to cache the browser under {s}: a tmp directory is wiped on restart. set OCELLUS_HOME to a persistent directory, e.g. export OCELLUS_HOME=\"$HOME/.config/ocellus\""
            ));
        }
    }
    let missing_tools: Vec<&str> = ["curl", "unzip"]
        .into_iter()
        .filter(|t| find_in_path(t).is_none())
        .collect();
    if !missing_tools.is_empty() {
        return Err(format!(
            "cannot download a browser: {} missing from PATH. install once with: apt-get install -y curl unzip (or your distro's equivalent)",
            missing_tools.join(" and ")
        ));
    }
    fs::create_dir_all(&bdir).map_err(|e| format!("create browser dir: {e}"))?;
    let prefix = if shell { "chs" } else { "cft" };
    let zip_path = bdir.join(format!("{prefix}-{version}.zip"));
    let root_dir = bdir.join(format!("{prefix}-{version}"));

    let dl_status = Command::new("curl")
        .args(["-fsSL", "-o"])
        .arg(&zip_path)
        .arg(url)
        .status()
        .map_err(|e| format!("download browser: {e}"))?;
    if !dl_status.success() {
        return Err(format!("failed to download browser from {url}"));
    }

    let unzip_status = Command::new("unzip")
        .args(["-q", "-o"])
        .arg(&zip_path)
        .arg("-d")
        .arg(&root_dir)
        .status()
        .map_err(|e| format!("unpack browser with unzip: {e}"))?;
    let _ = fs::remove_file(&zip_path);
    if !unzip_status.success() {
        return Err("failed to unpack downloaded browser".to_string());
    }
    let bin = match (platform, shell) {
        ("linux64", true) => root_dir.join("chrome-headless-shell-linux64/chrome-headless-shell"),
        ("linux64", false) => root_dir.join("chrome-linux64/chrome"),
        ("mac-arm64", true) => root_dir.join("chrome-headless-shell-mac-arm64/chrome-headless-shell"),
        ("mac-arm64", false) => root_dir.join("chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing"),
        (_, true) => root_dir.join("chrome-headless-shell-mac-x64/chrome-headless-shell"),
        (_, false) => root_dir.join("chrome-mac-x64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing"),
    };
    if !bin.exists() {
        return Err("downloaded archive missing browser binary".to_string());
    }
    let _ = fs::set_permissions(&bin, fs::Permissions::from_mode(0o755));
    Ok(bin)
}

fn build_library_path() -> String {
    let mut dirs = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |p: PathBuf| {
        if p.as_os_str().is_empty() || !p.is_dir() {
            return;
        }
        let s = p.to_string_lossy().to_string();
        if seen.insert(s.clone()) {
            dirs.push(s);
        }
    };
    if let Ok(over) = env::var("OCELLUS_BROWSER_LD_LIBRARY_PATH") {
        for p in env::split_paths(&over) {
            add(p);
        }
    }
    add(browser_dir().join("libs"));
    let home = home_dir();
    for arch in ["x86_64-linux-gnu", "aarch64-linux-gnu"] {
        add(home.join(".local/chrome-libs/root/usr/lib").join(arch));
    }
    if let Ok(existing) = env::var("LD_LIBRARY_PATH") {
        for p in env::split_paths(&existing) {
            add(p);
        }
    }
    dirs.join(":")
}

fn ensure_headed_display() -> Result<Option<String>, String> {
    if let Ok(d) = env::var("DISPLAY") {
        if !d.trim().is_empty() {
            return Ok(None);
        }
    }
    let xvfb = find_in_path("Xvfb").ok_or_else(|| {
        "headed browser requested but there is no DISPLAY and no Xvfb on PATH".to_string()
    })?;
    for display in 99..110 {
        let socket = format!("/tmp/.X11-unix/X{display}");
        if Path::new(&socket).exists() {
            continue;
        }
        let mut cmd = Command::new(&xvfb);
        cmd.args([&format!(":{display}"), "-screen", "0", "1280x800x24", "-nolisten", "tcp"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            cmd.pre_exec(|| {
                setsid();
                Ok(())
            });
        }
        let mut child = cmd.spawn().map_err(|e| format!("start Xvfb: {e}"))?;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if Path::new(&socket).exists() {
                return Ok(Some(format!(":{display}")));
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = child.kill();
        return Err("Xvfb started but its display socket never appeared".to_string());
    }
    Err("every Xvfb display from :99 to :109 is busy".to_string())
}

pub fn profile_in_use(dir: &Path) -> bool {
    let lock = dir.join("SingletonLock");
    let Ok(target) = fs::read_link(&lock) else {
        return false;
    };
    let s = target.to_string_lossy();
    let Some(pid_str) = s.rsplit('-').next() else {
        return false;
    };
    let Ok(pid) = pid_str.parse::<i32>() else {
        return false;
    };
    pid > 1 && process_alive(pid)
}

pub struct LaunchedChrome {
    pub child: Child,
    pub pid: i32,
    pub ws_url: String,
    pub profile_dir: PathBuf,
    pub temp_profile: bool,
}

pub fn launch_chrome() -> Result<LaunchedChrome, String> {
    let binary = resolve_browser_binary()?;
    check_browser_shared_libs(&binary)?;
    let bdir = browser_dir();
    fs::create_dir_all(&bdir).map_err(|e| format!("create browser dir: {e}"))?;

    let mut profile_dir = profile_dir_path();
    let mut temp_profile = false;
    if profile_in_use(&profile_dir) {
        let tmp = env::temp_dir().join(format!("ocellus-chrome-{}", std::process::id()));
        fs::create_dir_all(&tmp).map_err(|e| format!("create temp profile: {e}"))?;
        profile_dir = tmp;
        temp_profile = true;
    } else {
        fs::create_dir_all(&profile_dir).map_err(|e| format!("create browser profile: {e}"))?;
    }

    let headed = env_true("OCELLUS_HEADED");
    let extra_display = if headed { ensure_headed_display()? } else { None };
    let is_headless_shell = binary
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.contains("headless-shell"))
        .unwrap_or(false);

    let mut args = vec![
        "--no-sandbox".to_string(),
        "--disable-gpu".to_string(),
        "--disable-dev-shm-usage".to_string(),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--disable-background-networking".to_string(),
        "--disable-extensions".to_string(),
        "--disable-sync".to_string(),
        "--disable-translate".to_string(),
        "--mute-audio".to_string(),
        "--no-pings".to_string(),
        "--disable-default-apps".to_string(),
        "--disable-component-update".to_string(),
        "--disable-domain-reliability".to_string(),
        "--disable-renderer-backgrounding".to_string(),
        "--renderer-process-limit=1".to_string(),
        "--js-flags=--max-old-space-size=128".to_string(),
        "--disable-features=Translate,BackForwardCache,AcceptCHFrame,MediaRouter,OptimizationHints".to_string(),
        "--remote-debugging-address=127.0.0.1".to_string(),
        "--remote-debugging-port=0".to_string(),
        format!("--user-data-dir={}", profile_dir.display()),
    ];
    if !headed {
        args.push("--no-zygote".to_string());
        // Keep the GPU and network services in the browser process instead
        // of spawning a gpu-process and a network utility process. With
        // --disable-gpu already set there is nothing for a separate GPU
        // process to accelerate, and the two extra processes cost roughly
        // 130 MB of summed RSS and most of the cold-start latency.
        // Measured on chrome-headless-shell: 4 procs / 332 MB summed RSS /
        // 167 ms to DevTools, down to 2 procs / 203 MB / 83 ms.
        args.push("--in-process-gpu".to_string());
        args.push("--disable-software-rasterizer".to_string());
        args.push("--enable-features=NetworkServiceInProcess2".to_string());
        if !is_headless_shell {
            args.push("--headless=new".to_string());
        }
    }
    let budget_mb: Option<u64> = env::var("OCELLUS_MEMORY_BUDGET_MB")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .or_else(|| {
            crate::util::cgroup_memory_limit_bytes().map(|limit| {
                limit.saturating_sub(
                    crate::util::cgroup_memory_current_bytes().unwrap_or(0),
                ) / (1024 * 1024)
            })
        });
    if let Some(mb) = budget_mb {
        if mb < 400 {
            args.retain(|a| !a.starts_with("--js-flags"));
            let js = (mb / 2).clamp(32, 128);
            args.push(format!("--js-flags=--max-old-space-size={js}"));
            args.push("--process-per-site".to_string());
        }
    }
    args.push("about:blank".to_string());

    let mut cmd = Command::new(&binary);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let lib_path = build_library_path();
    if !lib_path.is_empty() {
        cmd.env("LD_LIBRARY_PATH", lib_path);
    }
    if let Some(disp) = extra_display {
        cmd.env("DISPLAY", disp);
    }
    unsafe {
        cmd.pre_exec(|| {
            setsid();
            Ok(())
        });
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("start {}: {e}", binary.display()))?;
    let pid = child.id() as i32;
    let stderr = child.stderr.take().ok_or("missing browser stderr pipe")?;
    let log_path = bdir.join("browser.log");

    let (tx, rx) = mpsc::channel::<Result<String, String>>();
    thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut log_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .ok();
        let mut line = String::new();
        let mut sent = false;
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => {
                    if !sent {
                        let _ = tx.send(Err("browser exited before announcing DevTools endpoint".to_string()));
                    }
                    break;
                }
                Ok(_) => {
                    if let Some(f) = log_file.as_mut() {
                        let _ = f.write_all(line.as_bytes());
                    }
                    if !sent {
                        if let Some(idx) = line.find("DevTools listening on ") {
                            let ws = line[idx + "DevTools listening on ".len()..]
                                .split_whitespace()
                                .next()
                                .unwrap_or("")
                                .to_string();
                            if !ws.is_empty() {
                                sent = true;
                                let _ = tx.send(Ok(ws));
                            }
                        }
                    }
                }
                Err(e) => {
                    if !sent {
                        let _ = tx.send(Err(format!("read browser stderr: {e}")));
                    }
                    break;
                }
            }
        }
    });

    match rx.recv_timeout(Duration::from_secs(30)) {
        Ok(Ok(ws_url)) => Ok(LaunchedChrome {
            child,
            pid,
            ws_url,
            profile_dir,
            temp_profile,
        }),
        Ok(Err(e)) => {
            kill_chrome_pid(pid, &profile_dir, temp_profile);
            let _ = child.wait();
            Err(e)
        }
        Err(_) => {
            kill_chrome_pid(pid, &profile_dir, temp_profile);
            let _ = child.wait();
            Err("timed out waiting for browser DevTools endpoint".to_string())
        }
    }
}

pub fn kill_chrome_pid(pid: i32, profile_dir: &Path, temp_profile: bool) {
    if pid > 0 {
        kill_group_signal(pid, 15);
        let deadline = Instant::now() + Duration::from_millis(400);
        while Instant::now() < deadline {
            if !process_alive(pid) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        if process_alive(pid) {
            kill_group_signal(pid, 9);
        }
    }
    if temp_profile {
        let _ = fs::remove_dir_all(profile_dir);
    }
}

pub fn kill_chrome_child(child: &mut Child, pid: i32, profile_dir: &Path, temp_profile: bool) {
    // Reap immediately if Browser.close already caused exit; else SIGTERM process group and try_wait.
    if matches!(child.try_wait(), Ok(Some(_))) {
        kill_group_signal(pid, 15);
    } else if pid > 0 {
        kill_group_signal(pid, 15);
        let deadline = Instant::now() + Duration::from_millis(400);
        let mut reaped = false;
        while Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                reaped = true;
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        if !reaped {
            kill_group_signal(pid, 9);
            let _ = child.wait();
        }
    }
    if temp_profile {
        let _ = fs::remove_dir_all(profile_dir);
    }
}
