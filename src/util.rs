use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[repr(C)]
pub struct PollFd {
    pub fd: i32,
    pub events: i16,
    pub revents: i16,
}

pub const POLLIN: i16 = 0x0001;

extern "C" {
    pub fn setsid() -> i32;
    pub fn kill(pid: i32, sig: i32) -> i32;
    pub fn poll(fds: *mut PollFd, nfds: usize, timeout: i32) -> i32;
}

pub fn process_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    unsafe { kill(pid, 0) == 0 }
}

pub fn kill_group_signal(pid: i32, sig: i32) {
    if pid > 1 {
        unsafe {
            kill(-pid, sig);
            kill(pid, sig);
        }
    }
}

pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs() as i64
}

pub fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

pub fn data_dir() -> PathBuf {
    if let Ok(over) = env::var("OCELLUS_HOME") {
        let trimmed = over.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    home_dir().join(".config").join("ocellus")
}

pub fn browser_dir() -> PathBuf {
    data_dir().join("browser")
}

pub fn daemon_socket_path() -> PathBuf {
    browser_dir().join("daemon.sock")
}

pub fn session_file_path() -> PathBuf {
    browser_dir().join("session.json")
}

pub fn profile_dir_path() -> PathBuf {
    if let Ok(pinned) = env::var("OCELLUS_PROFILE_DIR") {
        let trimmed = pinned.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    browser_dir().join("profile")
}

pub fn credentials_path() -> PathBuf {
    if let Ok(custom) = env::var("OCELLUS_CREDENTIALS") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    data_dir().join("credentials.json")
}

pub fn default_screenshot_path() -> PathBuf {
    let ts = now_unix_secs();
    data_dir()
        .join("browser-shots")
        .join(format!("shot-{}.png", ts))
}

pub fn default_download_dir() -> PathBuf {
    data_dir().join("browser-downloads")
}

pub fn resolve_path_from(base: Option<&str>, raw: &str) -> Result<PathBuf, String> {
    let p = Path::new(raw);
    if p.is_absolute() {
        return Ok(clean_path(p));
    }
    let root = match base {
        Some(b) if !b.trim().is_empty() => PathBuf::from(b.trim()),
        _ => env::current_dir().map_err(|e| format!("cwd: {e}"))?,
    };
    Ok(clean_path(&root.join(p)))
}

fn clean_path(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            c => out.push(c.as_os_str()),
        }
    }
    out
}

pub fn local_file_url(base: Option<&str>, raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("open requires either a url or --file <path>".to_string());
    }
    let resolved = resolve_path_from(base, trimmed)?;
    let meta = fs::metadata(&resolved).map_err(|e| format!("open {}: {}", trimmed, e))?;
    if meta.is_dir() {
        return Err(format!(
            "open {}: that is a directory, name a file inside it",
            trimmed
        ));
    }
    let abs = fs::canonicalize(&resolved).unwrap_or(resolved);
    let s = abs.to_string_lossy();
    let mut encoded = String::from("file://");
    for b in s.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                encoded.push(*b as char);
            }
            other => {
                encoded.push_str(&format!("%{:02X}", other));
            }
        }
    }
    Ok(encoded)
}

pub fn human_bytes(size: u64) -> String {
    if size >= 1 << 20 {
        format!("{:.1} MB", size as f64 / (1 << 20) as f64)
    } else if size >= 1 << 10 {
        format!("{:.1} KB", size as f64 / (1 << 10) as f64)
    } else {
        format!("{} B", size)
    }
}

pub fn env_true(name: &str) -> bool {
    matches!(
        env::var(name).unwrap_or_default().trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

pub fn env_false(name: &str) -> bool {
    matches!(
        env::var(name).unwrap_or_default().trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

pub fn idle_timeout_secs() -> i64 {
    if let Ok(raw) = env::var("OCELLUS_BROWSER_IDLE") {
        let s = raw.trim();
        if let Some(secs) = parse_duration_secs(s) {
            if secs > 1 {
                return secs;
            }
        }
    }
    1800
}

fn parse_duration_secs(s: &str) -> Option<i64> {
    if let Some(v) = s.strip_suffix("ms") {
        return v.parse::<i64>().ok().map(|ms| (ms / 1000).max(1));
    }
    if let Some(v) = s.strip_suffix('s') {
        return v.parse::<i64>().ok();
    }
    if let Some(v) = s.strip_suffix('m') {
        return v.parse::<i64>().ok().map(|m| m * 60);
    }
    if let Some(v) = s.strip_suffix('h') {
        return v.parse::<i64>().ok().map(|h| h * 3600);
    }
    s.parse::<i64>().ok()
}

pub struct Rng64 {
    state: u64,
}

impl Rng64 {
    pub fn from_time() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::from_nanos(1))
            .as_nanos() as u64;
        let pid = std::process::id() as u64;
        let mut s = nanos ^ (pid.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        if s == 0 {
            s = 0xDEAD_BEEF_CAFE_BABE;
        }
        Self { state: s }
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }

    pub fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / ((1u64 << 53) as f64)
    }

    pub fn range_u64(&mut self, lo: u64, hi: u64) -> u64 {
        if hi <= lo {
            return lo;
        }
        lo + (self.next_u64() % (hi - lo + 1))
    }
}

const B64_ALPHA: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity((input.len() + 2) / 3 * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_ALPHA[((triple >> 18) & 0x3F) as usize] as char);
        out.push(B64_ALPHA[((triple >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            B64_ALPHA[((triple >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64_ALPHA[(triple & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    let mut table = [255u8; 256];
    for (i, &b) in B64_ALPHA.iter().enumerate() {
        table[b as usize] = i as u8;
    }
    let clean: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if clean.len() % 4 != 0 {
        return Err("invalid base64 length".to_string());
    }
    let mut out = Vec::with_capacity(clean.len() / 4 * 3);
    for chunk in clean.chunks(4) {
        let a = if chunk[0] == b'=' { 0 } else { table[chunk[0] as usize] };
        let b = if chunk[1] == b'=' { 0 } else { table[chunk[1] as usize] };
        let c = if chunk[2] == b'=' { 0 } else { table[chunk[2] as usize] };
        let d = if chunk[3] == b'=' { 0 } else { table[chunk[3] as usize] };
        if a == 255 || b == 255 || (chunk[2] != b'=' && c == 255) || (chunk[3] != b'=' && d == 255) {
            return Err("invalid base64 byte".to_string());
        }
        let n = ((a as u32) << 18) | ((b as u32) << 12) | ((c as u32) << 6) | (d as u32);
        out.push(((n >> 16) & 0xFF) as u8);
        if chunk[2] != b'=' {
            out.push(((n >> 8) & 0xFF) as u8);
        }
        if chunk[3] != b'=' {
            out.push((n & 0xFF) as u8);
        }
    }
    Ok(out)
}

pub fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for i in 0..80 {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(w[i]);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (i, h) in [h0, h1, h2, h3, h4].iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&h.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_and_sha1_rfc6455() {
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        let combined = format!("{}258EAFA5-E914-47DA-95CA-C5AB0DC85B11", key);
        let accept = base64_encode(&sha1(combined.as_bytes()));
        assert_eq!(accept, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
        assert_eq!(base64_decode(&base64_encode(b"ocellus")).unwrap(), b"ocellus");
    }
}

pub fn cgroup_memory_limit_bytes() -> Option<u64> {
    if let Ok(s) = std::fs::read_to_string("/sys/fs/cgroup/memory.max") {
        let t = s.trim();
        if t != "max" {
            if let Ok(v) = t.parse::<u64>() {
                return Some(v);
            }
        }
    }
    if let Ok(s) = std::fs::read_to_string("/sys/fs/cgroup/memory/memory.limit_in_bytes") {
        if let Ok(v) = s.trim().parse::<u64>() {
            if v < (1u64 << 60) {
                return Some(v);
            }
        }
    }
    None
}

pub fn cgroup_memory_current_bytes() -> Option<u64> {
    for p in ["/sys/fs/cgroup/memory.current", "/sys/fs/cgroup/memory/memory.usage_in_bytes"] {
        if let Ok(s) = std::fs::read_to_string(p) {
            if let Ok(v) = s.trim().parse::<u64>() {
                return Some(v);
            }
        }
    }
    None
}

pub fn cgroup_mem_line() -> String {
    match (cgroup_memory_limit_bytes(), cgroup_memory_current_bytes()) {
        (Some(l), Some(c)) => format!("mem {}/{} MB", c / (1024 * 1024), l / (1024 * 1024)),
        (Some(l), None) => format!("mem ?/{} MB", l / (1024 * 1024)),
        _ => "cgroup memory limit unknown".to_string(),
    }
}

fn rss_kb_of(pid: i32) -> u64 {
    match std::fs::read_to_string(format!("/proc/{pid}/status")) {
        Ok(s) => {
            for line in s.lines() {
                if let Some(rest) = line.strip_prefix("VmRSS:") {
                    return rest
                        .trim()
                        .split_whitespace()
                        .next()
                        .and_then(|n| n.parse().ok())
                        .unwrap_or(0);
                }
            }
            0
        }
        Err(_) => 0,
    }
}

pub fn tree_rss_kb(root: i32) -> u64 {
    let mut children: std::collections::HashMap<i32, Vec<i32>> = std::collections::HashMap::new();
    let mut rss: std::collections::HashMap<i32, u64> = std::collections::HashMap::new();
    if let Ok(dir) = std::fs::read_dir("/proc") {
        for e in dir.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let pid: i32 = match name.parse() {
                Ok(p) => p,
                Err(_) => continue,
            };
            let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                Ok(s) => s,
                Err(_) => continue,
            };
            let after = match stat.rfind(')') {
                Some(i) => &stat[i + 1..],
                None => continue,
            };
            let mut it = after.split_whitespace();
            let _state = it.next();
            let ppid: i32 = match it.next().and_then(|s| s.parse().ok()) {
                Some(p) => p,
                None => continue,
            };
            let k = rss_kb_of(pid);
            children.entry(ppid).or_default().push(pid);
            rss.insert(pid, k);
        }
    }
    let mut total = 0u64;
    let mut stack = vec![root];
    let mut seen = std::collections::HashSet::new();
    while let Some(p) = stack.pop() {
        if !seen.insert(p) {
            continue;
        }
        total += rss.get(&p).copied().unwrap_or(0);
        if let Some(cs) = children.get(&p) {
            stack.extend(cs.iter().copied());
        }
    }
    total
}

pub fn log_browser_rss(action: &str, kb: u64) {
    if kb == 0 {
        return;
    }
    let line = format!("t={} action={action} rss_kb={kb}\n", now_unix_secs());
    let path = data_dir().join("browser.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        use std::io::Write;
        let _ = f.write_all(line.as_bytes());
    }
}
