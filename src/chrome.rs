use std::collections::HashSet;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::json;
use crate::util::{base64_encode, browser_dir, env_true, home_dir, kill_group_signal, process_alive, profile_dir_path, setsid};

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

/// Minimum browser version ocellus will drive. 159.0.8154.58 is the first
/// build fixing CVE-2026-147886 (headless Chrome, public PoC 2026-12-11);
/// ocellus exists to drive untrusted pages, so a stale cached or system
/// browser must not be used silently. Override the floor with
/// OCELLUS_MIN_BROWSER_VERSION, or bypass it entirely with
/// OCELLUS_ALLOW_OLD_BROWSER=1.
const MIN_BROWSER_VERSION: [u64; 4] = [159, 0, 8154, 58];

fn parse_version(text: &str) -> Option<[u64; 4]> {
    for token in text.split(|c: char| !(c.is_ascii_digit() || c == '.')) {
        let parts: Vec<&str> = token.trim_matches('.').split('.').collect();
        if parts.len() == 4 {
            let mut v = [0u64; 4];
            let mut ok = true;
            for (i, part) in parts.iter().enumerate() {
                match part.parse::<u64>() {
                    Ok(n) => v[i] = n,
                    Err(_) => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                return Some(v);
            }
        }
    }
    None
}

fn min_browser_version() -> [u64; 4] {
    env::var("OCELLUS_MIN_BROWSER_VERSION")
        .ok()
        .and_then(|v| parse_version(&v))
        .unwrap_or(MIN_BROWSER_VERSION)
}

fn format_version(v: [u64; 4]) -> String {
    format!("{}.{}.{}.{}", v[0], v[1], v[2], v[3])
}

/// Version reported by `<binary> --version`, with a hard 2s cap so a wedged
/// binary cannot stall browser resolution.
fn browser_version(binary: &Path) -> Option<[u64; 4]> {
    let mut child = Command::new(binary)
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return None,
        }
    }
    let mut out = String::new();
    child.stdout.take()?.read_to_string(&mut out).ok()?;
    parse_version(&out)
}

/// True when the browser is at or above the floor. An unparseable version
/// is allowed: exotic Chromium builds should not break, only known-old
/// ones are refused.
fn meets_version_floor(binary: &Path) -> bool {
    if env_true("OCELLUS_ALLOW_OLD_BROWSER") {
        return true;
    }
    match browser_version(binary) {
        Some(v) => v >= min_browser_version(),
        None => true,
    }
}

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
            if meets_version_floor(&p) {
                return Ok(p);
            }
            return Err(format!(
                "OCELLUS_BROWSER {} is version {}, below the minimum {} (CVE-2026-147886 fix). update it, unset OCELLUS_BROWSER to use a current browser, or set OCELLUS_ALLOW_OLD_BROWSER=1 to drive it anyway",
                p.display(),
                browser_version(&p).map(format_version).unwrap_or_else(|| "unknown".to_string()),
                format_version(min_browser_version())
            ));
        }
    }
    // Discovered browsers below the floor are skipped, not used: resolution
    // falls through to a fresh Chrome for Testing download.
    let mut candidates: Vec<PathBuf> = Vec::new();
    if headless_shell_preferred() {
        if let Some(p) = find_in_path("chrome-headless-shell") {
            candidates.push(p);
        }
        if let Some(p) = find_headless_shell_installed() {
            candidates.push(p);
        }
    }
    for cand in SYSTEM_CANDIDATES {
        let p = Path::new(cand);
        if is_executable(p) {
            candidates.push(p.to_path_buf());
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
            candidates.push(p);
        }
    }
    if let Some(p) = find_playwright_browser() {
        candidates.push(p);
    }
    if let Some(p) = find_downloaded_cft() {
        candidates.push(p);
    }
    for p in candidates {
        if meets_version_floor(&p) {
            return Ok(p);
        }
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
    if !env_true("OCELLUS_ALLOW_OLD_BROWSER") {
        if let Some(v) = parse_version(version) {
            if v < min_browser_version() {
                return Err(format!(
                    "latest Chrome for Testing stable is {version}, below the minimum {} (CVE-2026-147886 fix); set OCELLUS_BROWSER to a current browser or OCELLUS_ALLOW_OLD_BROWSER=1 to proceed anyway",
                    format_version(min_browser_version())
                ));
            }
        }
    }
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

/// Proxy settings resolved from the environment.
///
/// Chrome does not read `http_proxy`-style env vars, so without this a
/// proxied CI runner or corporate network is simply unreachable. The
/// credential is kept out of the `--proxy-server` argument (process lists
/// are world-readable): for an authenticated http(s) proxy the daemon runs
/// a loopback bridge that adds `Proxy-Authorization` preemptively, because
/// some egress proxies refuse the first unauthenticated CONNECT outright
/// instead of issuing a 407 challenge Chrome could answer.
pub struct ProxyConfig {
    /// Value for `--proxy-server`, credentials stripped.
    pub server: String,
    /// Value for `--proxy-bypass-list`.
    pub bypass: String,
    pub auth: Option<(String, String)>,
    pub scheme: String,
    pub host: String,
    pub port: u16,
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse `scheme://[user[:pass]@]host[:port]` (scheme defaults to http).
/// Errors never echo the credential back.
pub fn parse_proxy(raw: &str) -> Result<Option<ProxyConfig>, String> {
    let raw = raw.trim();
    if raw.is_empty()
        || matches!(raw.to_ascii_lowercase().as_str(), "off" | "none" | "direct")
    {
        return Ok(None);
    }
    let (scheme, rest) = match raw.split_once("://") {
        Some((s, r)) => (s.to_ascii_lowercase(), r),
        None => ("http".to_string(), raw),
    };
    if !matches!(scheme.as_str(), "http" | "https" | "socks4" | "socks5") {
        return Err(format!(
            "unsupported proxy scheme {scheme:?} (use http, https, socks4 or socks5)"
        ));
    }
    let authority = rest.split('/').next().unwrap_or("");
    let (auth, host_port) = match authority.rsplit_once('@') {
        Some((userinfo, hp)) => {
            let (user, pass) = match userinfo.split_once(':') {
                Some((u, p)) => (percent_decode(u), percent_decode(p)),
                None => (percent_decode(userinfo), String::new()),
            };
            (Some((user, pass)), hp)
        }
        None => (None, authority),
    };
    if host_port.is_empty() {
        return Err("proxy URL has no host".to_string());
    }
    // Validate the port when present (host may be a bracketed IPv6 literal).
    let port_part = if let Some(close) = host_port.rfind(']') {
        host_port[close + 1..].strip_prefix(':')
    } else {
        host_port.rsplit_once(':').map(|(_, p)| p)
    };
    let default_port = match scheme.as_str() {
        "https" => 443,
        "socks4" | "socks5" => 1080,
        _ => 80,
    };
    let port = match port_part {
        Some(p) => p
            .parse::<u16>()
            .map_err(|_| format!("proxy URL has an invalid port {p:?}"))?,
        None => default_port,
    };
    let host = if let Some(close) = host_port.rfind(']') {
        host_port[..=close].trim_matches(|c| c == '[' || c == ']').to_string()
    } else {
        host_port
            .rsplit_once(':')
            .map(|(h, _)| h)
            .unwrap_or(host_port)
            .to_string()
    };
    Ok(Some(ProxyConfig {
        server: format!("{scheme}://{host_port}"),
        bypass: proxy_bypass_list(),
        auth,
        scheme,
        host,
        port,
    }))
}

fn proxy_bypass_list() -> String {
    let raw = env::var("OCELLUS_PROXY_BYPASS")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| env::var("NO_PROXY").ok().filter(|s| !s.trim().is_empty()))
        .or_else(|| env::var("no_proxy").ok().filter(|s| !s.trim().is_empty()))
        .unwrap_or_default();
    let mut parts: Vec<String> = vec!["localhost".to_string(), "127.0.0.1".to_string()];
    for p in raw.split(|c| c == ',' || c == ';' || c == ' ') {
        let p = p.trim();
        if !p.is_empty() && !parts.iter().any(|x| x == p) {
            parts.push(p.to_string());
        }
    }
    parts.join(";")
}

/// `OCELLUS_PROXY` wins; `OCELLUS_PROXY=off` forces a direct connection.
/// When it is unset, fall back to the standard proxy env vars so proxied
/// shells and CI runners work without extra configuration.
pub fn proxy_config_from_env() -> Result<Option<ProxyConfig>, String> {
    if let Ok(v) = env::var("OCELLUS_PROXY") {
        if !v.trim().is_empty() {
            return parse_proxy(&v);
        }
    }
    for name in [
        "ALL_PROXY",
        "all_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
    ] {
        if let Ok(v) = env::var(name) {
            if !v.trim().is_empty() {
                return parse_proxy(&v);
            }
        }
    }
    Ok(None)
}

/// Start a loopback bridge that forwards Chrome's proxy traffic to the
/// upstream proxy with `Proxy-Authorization` added. Returns the
/// `--proxy-server` value pointing at the bridge. The listener lives in
/// the daemon for the browser's lifetime on a random loopback port.
fn start_proxy_bridge(proxy: &ProxyConfig) -> Result<String, String> {
    let (user, pass) = proxy.auth.clone().unwrap_or_default();
    let auth_header = format!(
        "Proxy-Authorization: Basic {}",
        base64_encode(format!("{user}:{pass}").as_bytes())
    );
    let upstream = (proxy.host.clone(), proxy.port);
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .map_err(|e| format!("proxy bridge bind: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("proxy bridge addr: {e}"))?
        .port();
    thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(client) = conn else { continue };
            let upstream = upstream.clone();
            let auth_header = auth_header.clone();
            thread::spawn(move || bridge_conn(client, upstream, auth_header));
        }
    });
    Ok(format!("http://127.0.0.1:{port}"))
}

fn bridge_conn(mut client: TcpStream, upstream: (String, u16), auth_header: String) {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
        {
            break pos + 4;
        }
        if buf.len() > 64 * 1024 {
            return;
        }
        match client.read(&mut tmp) {
            Ok(0) => return,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(_) => return,
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines: Vec<&str> = head
        .trim_end_matches("\r\n")
        .split("\r\n")
        .filter(|l| !l.to_ascii_lowercase().starts_with("proxy-authorization:"))
        .collect();
    lines.push(&auth_header);
    let Ok(mut server) = TcpStream::connect((upstream.0.as_str(), upstream.1)) else {
        return;
    };
    if server
        .write_all(format!("{}\r\n\r\n", lines.join("\r\n")).as_bytes())
        .is_err()
        || server.write_all(&buf[head_end..]).is_err()
    {
        return;
    }
    let Ok(mut client_read) = client.try_clone() else {
        return;
    };
    let Ok(mut server_write) = server.try_clone() else {
        return;
    };
    thread::spawn(move || {
        let _ = std::io::copy(&mut client_read, &mut server_write);
        let _ = server_write.shutdown(std::net::Shutdown::Write);
    });
    let _ = std::io::copy(&mut server, &mut client);
    let _ = client.shutdown(std::net::Shutdown::Write);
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
    let proxy = proxy_config_from_env()?;
    if let Some(p) = &proxy {
        let server = if p.auth.is_some() && matches!(p.scheme.as_str(), "http" | "https") {
            start_proxy_bridge(p)?
        } else {
            p.server.clone()
        };
        args.push(format!("--proxy-server={server}"));
        args.push(format!("--proxy-bypass-list={}", p.bypass));
    }
    if env_true("OCELLUS_IGNORE_CERT_ERRORS") {
        // For MITM egress proxies whose CA Chrome does not trust, and for
        // local dev servers with self-signed certs. Off by default.
        args.push("--ignore-certificate-errors".to_string());
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_floor_parsing() {
        assert_eq!(
            parse_version("Google Chrome for Testing 159.0.8154.59"),
            Some([159, 0, 8154, 59])
        );
        assert_eq!(parse_version("Chromium 131.0.6778.204"), Some([131, 0, 6778, 204]));
        assert_eq!(parse_version("no version here"), None);
        assert!(parse_version("159.0.8154.57").unwrap() < MIN_BROWSER_VERSION);
        assert!(parse_version("159.0.8154.58").unwrap() >= MIN_BROWSER_VERSION);
        assert!(parse_version("160.0.1.2").unwrap() >= MIN_BROWSER_VERSION);
    }

    #[test]
    fn proxy_parsing() {
        let p = parse_proxy("http://user:p%40ss@proxy.example.com:3128")
            .unwrap()
            .unwrap();
        assert_eq!(p.server, "http://proxy.example.com:3128");
        assert_eq!(p.auth, Some(("user".to_string(), "p@ss".to_string())));
        assert!(p.bypass.contains("localhost"));

        let p = parse_proxy("socks5://127.0.0.1:1080").unwrap().unwrap();
        assert_eq!(p.server, "socks5://127.0.0.1:1080");
        assert_eq!(p.auth, None);

        let p = parse_proxy("proxy.example.com:8080").unwrap().unwrap();
        assert_eq!(p.server, "http://proxy.example.com:8080");

        let p = parse_proxy("http://u:p@[::1]:3128").unwrap().unwrap();
        assert_eq!(p.server, "http://[::1]:3128");

        assert!(parse_proxy("off").unwrap().is_none());
        assert!(parse_proxy("direct").unwrap().is_none());
        assert!(parse_proxy("").unwrap().is_none());
        assert!(parse_proxy("ftp://proxy.example.com:21").is_err());
        assert!(parse_proxy("http://proxy.example.com:notaport").is_err());
    }
}
