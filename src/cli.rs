use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{self, Read};
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use crate::auth;
use crate::cdp::Viewport;
use crate::daemon::{send_to_daemon, BrowserHolder};
use crate::json;
use crate::netguard::validate_browser_url;
use crate::util::{
    daemon_socket_path, default_download_dir, default_screenshot_path, local_file_url,
    resolve_path_from,
};

pub const VERSION: &str = "0.2.0";

const KNOWN_ACTIONS: &[&str] = &[
    "open", "snapshot", "text", "html", "click", "type", "upload", "verify", "download",
    "reload", "back", "forward", "scroll", "hover", "select", "press", "wait", "extract",
    "clickat", "locate", "frame", "auth", "login", "eval", "shot", "viewport", "flow", "batch",
    "console", "net", "status", "close", "version", "help",
];

pub fn usage() -> &'static str {
    "\
usage: ocellus <action> [args]

Core:
  open <url>|--file <p> [--allow-local] [--fresh] [--wait ms] [--mobile|--viewport WxH]
  snapshot [--max n] [--text-max n] [--selector s] [--diff] [--full] [--json]
  text [sel] [--max n]             html [sel] [--raw] [--max n]
  click <@ref|sel> [--wait ms] [--force]     type <@ref|sel> <text>... [--submit]
  upload [@ref|sel] <file>... [--submit <@ref|sel>] [--wait ms] [--timeout ms]
  verify <text|selector|url|file|status> <expected> [--timeout ms] [--not]
  download [sel] [--url u] [--path dir] [--allow-local]
  flow \"cmd1 ; cmd2 ; ...\" | '[[\"open\",\"...\"], ...]'   (batch in 1 call)

Forms, Navigation, Inspection:
  select <@ref|sel> <val>          press <key> [--to sel]
  hover <@ref|sel>                 scroll <down|up|top|bottom|sel> [--amount n]
  wait <@ref|sel> [--timeout ms] [--hidden]
  back | forward | reload [--fresh]
  extract [--links|--tables] [--csv|--md|--json]
  frame list | --frame <name|#idx|url> <click|type|select|upload|text|html|eval> ...
  eval [--pretty] <js>             shot [path] [--full] [--selector s]
  clickat <x> <y>                  locate <x> <y>
  console                          net (recent fetch/XHR requests)
  viewport [<WxH>] [--mobile|--desktop] [--dpr d]
  auth <add|list|remove> ...       login [url] [--user u --pass p]
  status | close | version

Tips:
- `upload` works on hidden <input type=file>, <label>, upload buttons/dropzones, or `upload <file>` (auto-find) and verifies DOM + HTTP + UI state.
- Pass `--human` to click/type/hover (or OCELLUS_HUMAN=1) when human-paced timing is needed."
}

pub fn run() {
    let mut args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("{}", usage());
        std::process::exit(1);
    }

    let action = args[0].trim().to_ascii_lowercase();
    match action.as_str() {
        "help" | "-h" | "--help" => {
            println!("{}", usage());
            return;
        }
        "version" => {
            println!("ocellus {VERSION}");
            return;
        }
        "auth" => {
            match auth::handle_auth_cli(&args[1..]) {
                Ok(out) => {
                    if !out.is_empty() {
                        println!("{out}");
                    }
                }
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            }
            return;
        }
        "status" | "close" if !daemon_socket_path().exists() => {
            println!("no browser is open");
            return;
        }
        _ => {}
    }

    if !KNOWN_ACTIONS.contains(&action.as_str()) {
        eprintln!("unknown action {:?}\n\n{}", args[0], usage());
        std::process::exit(1);
    }

    // If `flow` / `batch` wants stdin, read it in the CLI process and forward inline.
    if (action == "flow" || action == "batch") && (args.len() == 1 || args.get(1).map(|s| s.as_str()) == Some("-")) {
        let mut buf = String::new();
        if io::stdin().read_to_string(&mut buf).is_err() || buf.trim().is_empty() {
            eprintln!("flow requires steps as arguments, --file <path>, or stdin");
            std::process::exit(1);
        }
        args.truncate(1);
        args.push("--inline".to_string());
        args.push(buf);
    }

    let cwd = env::current_dir()
        .ok()
        .map(|p| p.to_string_lossy().to_string());

    match send_to_daemon(&args, cwd.as_deref()) {
        Ok((code, out, err)) => {
            if !out.is_empty() {
                println!("{out}");
            }
            if !err.is_empty() {
                eprintln!("{err}");
            }
            if code != 0 {
                std::process::exit(code);
            }
        }
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}

struct ParsedFlags {
    bools: HashMap<String, bool>,
    vals: HashMap<String, String>,
}

impl ParsedFlags {
    fn has(&self, k: &str) -> bool {
        self.bools.get(k).copied().unwrap_or(false)
    }

    fn val(&self, k: &str) -> Option<&str> {
        self.vals.get(k).map(|s| s.as_str())
    }

    fn int_val(&self, k: &str) -> Result<i64, String> {
        match self.val(k) {
            None => Ok(0),
            Some(raw) => raw
                .trim()
                .parse::<i64>()
                .map_err(|_| format!("--{k} expects integer, got {raw:?}")),
        }
    }
}

fn split_flags(
    args: &[String],
    bool_names: &[&str],
    val_names: &[&str],
) -> Result<(Vec<String>, ParsedFlags), String> {
    let mut rest = Vec::new();
    let mut bools = HashMap::new();
    let mut vals = HashMap::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            rest.extend_from_slice(&args[i + 1..]);
            break;
        }
        if let Some(body) = arg.strip_prefix("--") {
            let (name, inline_val) = match body.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (body, None),
            };
            if bool_names.contains(&name) {
                if inline_val.is_some() {
                    return Err(format!("--{name} does not take a value"));
                }
                bools.insert(name.to_string(), true);
                i += 1;
                continue;
            }
            if val_names.contains(&name) {
                let v = if let Some(iv) = inline_val {
                    iv.to_string()
                } else {
                    if i + 1 >= args.len() {
                        return Err(format!("--{name} requires a value"));
                    }
                    i += 1;
                    args[i].clone()
                };
                vals.insert(name.to_string(), v);
                i += 1;
                continue;
            }
            return Err(format!("unknown flag --{name}"));
        }
        rest.push(arg.clone());
        i += 1;
    }
    Ok((rest, ParsedFlags { bools, vals }))
}

fn take_frame_flag(args: &[String]) -> Result<(Option<String>, Vec<String>), String> {
    let mut out = Vec::with_capacity(args.len());
    let mut frame: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--frame" {
            if i + 1 >= args.len() {
                return Err("--frame needs a value (name, #index, or url substring)".to_string());
            }
            frame = Some(args[i + 1].clone());
            i += 2;
            continue;
        }
        if let Some(v) = a.strip_prefix("--frame=") {
            frame = Some(v.to_string());
            i += 1;
            continue;
        }
        out.push(a.clone());
        i += 1;
    }
    Ok((frame, out))
}

pub fn execute_command_with_driver(
    holder: &mut BrowserHolder,
    args: &[String],
    cwd: Option<&str>,
) -> Result<String, String> {
    if args.is_empty() {
        return Err(usage().to_string());
    }
    let action = args[0].trim().to_ascii_lowercase();
    let rest = &args[1..];
    if rest.iter().any(|a| a == "--help" || a == "-h") {
        return Ok(action_help(&action));
    }

    match action.as_str() {
        "help" | "-h" | "--help" => return Ok(usage().to_string()),
        "version" => return Ok(format!("ocellus {VERSION}")),
        "auth" => return auth::handle_auth_cli(rest),
        "flow" | "batch" => return run_flow(holder, rest, cwd),
        _ => {}
    }

    if !KNOWN_ACTIONS.contains(&action.as_str()) {
        return Err(format!("unknown action {:?}\n\n{}", args[0], usage()));
    }

    let (frame_spec, trimmed_rest) = take_frame_flag(rest)?;
    if let Some(ref fspec) = frame_spec {
        if trimmed_rest
            .first()
            .map(|s| s.starts_with('@'))
            .unwrap_or(false)
        {
            return Err("snapshot @refs only work on main page; use a CSS selector with --frame".to_string());
        }
        let drv = holder.ensure_driver()?;
        if action == "upload" {
            if trimmed_rest.len() < 2 {
                return Err("upload --frame requires selector and file path(s)".to_string());
            }
            let mut framed_args = vec![trimmed_rest[0].clone()];
            for f in &trimmed_rest[1..] {
                let p = resolve_path_from(cwd, f)?;
                if !p.exists() {
                    return Err(format!("upload file {:?}: not found", f));
                }
                framed_args.push(p.to_string_lossy().to_string());
            }
            return drv.frame_action(fspec, "upload", &framed_args);
        }
        return drv.frame_action(fspec, &action, &trimmed_rest);
    }

    match action.as_str() {
        "open" => cmd_open(holder, rest, cwd),
        "snapshot" => {
            let (pos, flags) = split_flags(
                rest,
                &["diff", "json", "full"],
                &["max", "text-max", "selector"],
            )?;
            if !pos.is_empty() {
                return Err("snapshot takes no positional arguments".to_string());
            }
            let max_refs = match flags.int_val("max")? {
                n if n > 0 => n as usize,
                _ => 60,
            };
            let text_max = match flags.int_val("text-max")? {
                n if n > 0 => n as usize,
                _ => if flags.has("full") { 4000 } else { 800 },
            };
            let drv = holder.ensure_driver()?;
            drv.snapshot(
                max_refs,
                text_max,
                flags.val("selector"),
                flags.has("diff"),
                flags.has("json"),
                flags.has("full"),
            )
        }
        "text" => {
            let (pos, flags) = split_flags(rest, &[], &["max"])?;
            if pos.len() > 1 {
                return Err("text takes at most one selector".to_string());
            }
            let max_chars = match flags.int_val("max")? {
                n if n > 0 => n as usize,
                _ => 4000,
            };
            let drv = holder.ensure_driver()?;
            drv.text(pos.first().map(|s| s.as_str()), max_chars)
        }
        "html" => {
            let (pos, flags) = split_flags(rest, &["raw"], &["max"])?;
            if pos.len() > 1 {
                return Err("html takes at most one selector".to_string());
            }
            let max_chars = match flags.int_val("max")? {
                n if n > 0 => n as usize,
                _ => 8000,
            };
            let drv = holder.ensure_driver()?;
            drv.html(pos.first().map(|s| s.as_str()), flags.has("raw"), max_chars)
        }
        "click" => {
            let (pos, flags) = split_flags(rest, &["human", "force", "json"], &["wait"])?;
            if pos.len() != 1 {
                return Err("click requires one @ref or CSS selector".to_string());
            }
            let wait_ms = flags.int_val("wait")?.max(0) as u64;
            if flags.has("json") {
                std::env::set_var("OCELLUS_JSON", "1");
            }
            let drv = holder.ensure_driver()?;
            drv.click(&pos[0], flags.has("human"), flags.has("force"), wait_ms)
        }
        "type" => {
            let (pos, flags) = split_flags(rest, &["submit", "human", "json"], &["wait"])?;
            if pos.len() < 2 {
                return Err("type requires an @ref/selector and text".to_string());
            }
            let txt = pos[1..].join(" ");
            if flags.has("json") {
                std::env::set_var("OCELLUS_JSON", "1");
            }
            let wait_ms = flags.int_val("wait")?.max(0) as u64;
            let drv = holder.ensure_driver()?;
            let out = drv.type_text(&pos[0], &txt, flags.has("submit"), flags.has("human"), cwd);
            drv.settle(wait_ms);
            out
        }
        "upload" => cmd_upload(holder, rest, cwd),
        "verify" => {
            let (pos, flags) = split_flags(rest, &["not"], &["timeout"])?;
            if pos.len() < 2 {
                return Err("verify requires <text|selector|url|file|status> <expected>".to_string());
            }
            let kind = pos[0].to_ascii_lowercase();
            let expected = pos[1..].join(" ");
            let timeout_ms = flags.int_val("timeout")?.max(0) as u64;
            let drv = holder.ensure_driver()?;
            drv.verify(&kind, &expected, timeout_ms, flags.has("not"))
        }
        "download" => {
            let (pos, flags) = split_flags(rest, &["allow-local"], &["url", "path"])?;
            if pos.len() > 1 {
                return Err("download takes at most one click target".to_string());
            }
            let url = flags.val("url").map(|s| s.trim()).filter(|s| !s.is_empty());
            let sel = pos.first().map(|s| s.as_str());
            if url.is_some() == sel.is_some() {
                return Err("download requires exactly one of a click target or --url".to_string());
            }
            if let Some(u) = url {
                validate_browser_url(u, flags.has("allow-local"))?;
            }
            let dir: PathBuf = match flags.val("path") {
                Some(p) if !p.trim().is_empty() => resolve_path_from(cwd, p)?,
                _ => default_download_dir(),
            };
            let drv = holder.ensure_driver()?;
            drv.download(sel, url, &dir)
        }
        "reload" => {
            let (pos, flags) = split_flags(rest, &["fresh"], &[])?;
            if !pos.is_empty() {
                return Err("reload takes no positional arguments".to_string());
            }
            let drv = holder.ensure_driver()?;
            let info = drv.reload(flags.has("fresh"))?;
            Ok(format!("ok reload | {}", info.compact_line()))
        }
        "back" => {
            let drv = holder.ensure_driver()?;
            let info = drv.history_step(-1)?;
            Ok(format!("ok back | {}", info.compact_line()))
        }
        "forward" => {
            let drv = holder.ensure_driver()?;
            let info = drv.history_step(1)?;
            Ok(format!("ok forward | {}", info.compact_line()))
        }
        "scroll" => {
            let (pos, flags) = split_flags(rest, &[], &["amount"])?;
            if pos.len() != 1 {
                return Err("scroll requires <down|up|top|bottom|selector>".to_string());
            }
            let amt = flags.int_val("amount")? as i32;
            let drv = holder.ensure_driver()?;
            drv.scroll(&pos[0], amt)
        }
        "hover" => {
            let (pos, flags) = split_flags(rest, &["human", "json"], &["wait"])?;
            if pos.len() != 1 {
                return Err("hover requires one @ref or CSS selector".to_string());
            }
            if flags.has("json") {
                std::env::set_var("OCELLUS_JSON", "1");
            }
            let wait_ms = flags.int_val("wait")?.max(0) as u64;
            let drv = holder.ensure_driver()?;
            let out = drv.hover(&pos[0], flags.has("human"));
            drv.settle(wait_ms);
            out
        }
        "select" => {
            let (pos, flags) = split_flags(rest, &["json"], &["wait"])?;
            if pos.len() < 2 {
                return Err("select requires <@ref|selector> <value>".to_string());
            }
            let val = pos[1..].join(" ");
            if flags.has("json") {
                std::env::set_var("OCELLUS_JSON", "1");
            }
            let wait_ms = flags.int_val("wait")?.max(0) as u64;
            let drv = holder.ensure_driver()?;
            let out = drv.select_option(&pos[0], &val);
            drv.settle(wait_ms);
            out
        }
        "press" => {
            let (pos, flags) = split_flags(rest, &["json"], &["to", "wait"])?;
            if pos.len() != 1 {
                return Err("press requires a key name".to_string());
            }
            if flags.has("json") {
                std::env::set_var("OCELLUS_JSON", "1");
            }
            let wait_ms = flags.int_val("wait")?.max(0) as u64;
            let drv = holder.ensure_driver()?;
            let out = drv.press(&pos[0], flags.val("to"));
            drv.settle(wait_ms);
            out
        }
        "console" => {
            let drv = holder.ensure_driver()?;
            drv.console_dump()
        }
        "net" => {
            let drv = holder.ensure_driver()?;
            drv.net_dump()
        }
        "wait" => {
            let (pos, flags) = split_flags(rest, &["hidden"], &["timeout"])?;
            if pos.len() != 1 {
                return Err("wait requires an @ref or CSS selector".to_string());
            }
            let timeout_ms = flags.int_val("timeout")?.max(0) as u64;
            let drv = holder.ensure_driver()?;
            drv.wait_for(&pos[0], timeout_ms, flags.has("hidden"))
        }
        "extract" => {
            let (_, flags) = split_flags(rest, &["links", "tables", "csv", "md", "json"], &[])?;
            let mut links = flags.has("links");
            let mut tables = flags.has("tables");
            if !links && !tables {
                links = true;
                tables = true;
            }
            let fmt = if flags.has("csv") {
                "csv"
            } else if flags.has("md") {
                "md"
            } else {
                "json"
            };
            let drv = holder.ensure_driver()?;
            drv.extract(links, tables, fmt)
        }
        "clickat" => {
            if rest.len() != 2 {
                return Err("clickat requires <x> <y>".to_string());
            }
            let x: f64 = rest[0].parse().map_err(|_| format!("invalid x: {:?}", rest[0]))?;
            let y: f64 = rest[1].parse().map_err(|_| format!("invalid y: {:?}", rest[1]))?;
            let drv = holder.ensure_driver()?;
            drv.click_at(x, y)
        }
        "locate" => {
            if rest.len() != 2 {
                return Err("locate requires <x> <y>".to_string());
            }
            let x: f64 = rest[0].parse().map_err(|_| format!("invalid x: {:?}", rest[0]))?;
            let y: f64 = rest[1].parse().map_err(|_| format!("invalid y: {:?}", rest[1]))?;
            let drv = holder.ensure_driver()?;
            drv.locate(x, y)
        }
        "frame" => {
            if rest.len() != 1 || rest[0] != "list" {
                return Err("frame supports `frame list`; pass `--frame <name|idx|url>` to run actions in a frame".to_string());
            }
            let drv = holder.ensure_driver()?;
            drv.list_frames()
        }
        "login" => {
            let (pos, flags) = split_flags(rest, &["allow-local"], &["user", "pass"])?;
            if pos.len() > 1 {
                return Err("login takes at most one url".to_string());
            }
            let drv = holder.ensure_driver()?;
            let mut site_url = if let Some(u) = pos.first() {
                validate_browser_url(u, flags.has("allow-local"))?;
                drv.navigate(u)?;
                u.clone()
            } else {
                drv.info()?.url
            };
            if site_url.is_empty() {
                site_url = "page".to_string();
            }
            let (user, pass) = match (flags.val("user"), flags.val("pass")) {
                (Some(u), Some(p)) => (u.to_string(), p.to_string()),
                (None, None) => auth::lookup_credentials(&site_url)?,
                _ => return Err("pass both --user and --pass, or omit both to use saved credentials".to_string()),
            };
            drv.fill_login(&user, &pass)
        }
        "eval" => {
            let (pretty, script_args) = if rest.first().map(|s| s.as_str()) == Some("--pretty") {
                (true, &rest[1..])
            } else {
                (false, rest)
            };
            if script_args.is_empty() {
                return Err("eval requires a JavaScript expression".to_string());
            }
            let drv = holder.ensure_driver()?;
            drv.eval_user_script(&script_args.join(" "), pretty)
        }
        "shot" => {
            let (pos, flags) = split_flags(
                rest,
                &["full", "mobile", "desktop"],
                &["selector", "wait", "viewport", "width", "height", "dpr"],
            )?;
            if pos.len() > 1 {
                return Err("shot takes at most one output path".to_string());
            }
            let path = match pos.first() {
                Some(p) => resolve_path_from(cwd, p)?,
                None => default_screenshot_path(),
            };
            let wait_ms = flags.int_val("wait")?.max(0) as u64;
            let drv = holder.ensure_driver()?;
            let cur = drv.viewport.clone();
            let (next, changed) = compute_viewport(&cur, &flags, None)?;
            if changed {
                drv.apply_viewport(next)?;
            }
            if wait_ms > 0 {
                thread::sleep(Duration::from_millis(wait_ms));
            }
            drv.screenshot(&path, flags.has("full"), flags.val("selector"))
        }
        "viewport" => {
            let (pos, flags) = split_flags(
                rest,
                &["mobile", "desktop"],
                &["viewport", "width", "height", "dpr"],
            )?;
            if pos.len() > 1 {
                return Err("viewport takes at most one WxH size".to_string());
            }
            let drv = holder.ensure_driver()?;
            let cur = drv.viewport.clone();
            let (next, changed) = compute_viewport(&cur, &flags, pos.first().map(|s| s.as_str()))?;
            if changed {
                drv.apply_viewport(next.clone())?;
            }
            Ok(format!("viewport: {}", drv.viewport.label()))
        }
        "status" => {
            if holder.driver.is_none() {
                Ok("no browser is open".to_string())
            } else {
                let drv = holder.driver.as_mut().unwrap();
                let info = drv.info()?;
                Ok(format!("browser open | {} | {}", info.compact_line(), drv.viewport.label()))
            }
        }
        "close" => {
            holder.cleanup();
            Ok("browser closed".to_string())
        }
        other => Err(format!("unknown action {other:?}")),
    }
}

fn cmd_open(holder: &mut BrowserHolder, rest: &[String], cwd: Option<&str>) -> Result<String, String> {
    let (pos, flags) = split_flags(
        rest,
        &["mobile", "desktop", "fresh", "allow-local"],
        &["file", "wait", "viewport", "width", "height", "dpr"],
    )?;
    let target = match (flags.val("file"), pos.as_slice()) {
        (Some(_), p) if !p.is_empty() => {
            return Err("open takes either a url or --file, not both".to_string());
        }
        (Some(f), _) => local_file_url(cwd, f)?,
        (None, [u]) => {
            let trimmed = u.trim();
            validate_browser_url(trimmed, flags.has("allow-local"))?;
            trimmed.to_string()
        }
        (None, []) => return Err("open requires a url or --file <path>".to_string()),
        (None, many) => return Err(format!("open takes one url, got {} arguments", many.len())),
    };
    let wait_ms = flags.int_val("wait")?.max(0) as u64;
    let drv = holder.ensure_driver()?;
    let cur = drv.viewport.clone();
    let (next, changed) = compute_viewport(&cur, &flags, None)?;
    if changed {
        drv.apply_viewport(next)?;
    }
    let mut info = drv.navigate(&target)?;
    if flags.has("fresh") {
        info = drv.reload(true)?;
    }
    if wait_ms > 0 {
        thread::sleep(Duration::from_millis(wait_ms));
    }
    Ok(format!("ok {}", info.compact_line()))
}

fn cmd_upload(holder: &mut BrowserHolder, rest: &[String], cwd: Option<&str>) -> Result<String, String> {
    let (pos, flags) = split_flags(rest, &[], &["wait", "timeout", "submit"])?;
    if pos.is_empty() {
        return Err("upload requires [@ref|selector] <file>... (hint: omit selector to auto-find file input)".to_string());
    }

    let (target, raw_files): (Option<&str>, &[String]) = if pos.len() == 1 {
        // Auto-discover file input on page for single file argument
        (None, &pos[..])
    } else {
        let first = pos[0].trim();
        let looks_like_selector = first.starts_with('@')
            || first.starts_with('#')
            || first.starts_with('.')
            || first.starts_with('[')
            || first == "auto";
        let exists_as_file = if looks_like_selector {
            false
        } else {
            resolve_path_from(cwd, first)
                .map(|p| p.is_file())
                .unwrap_or(false)
        };
        if !exists_as_file {
            (Some(first), &pos[1..])
        } else {
            // Multiple files passed directly to auto-discovered input
            (None, &pos[..])
        }
    };

    if raw_files.is_empty() {
        return Err("upload requires at least one file path".to_string());
    }

    let mut files = Vec::with_capacity(raw_files.len());
    for raw in raw_files {
        let resolved = resolve_path_from(cwd, raw)?;
        let meta = fs::metadata(&resolved)
            .map_err(|e| format!("upload file {:?}: {}", raw, e))?;
        if meta.is_dir() {
            return Err(format!("upload file {:?}: is a directory", raw));
        }
        files.push(resolved.to_string_lossy().to_string());
    }

    let wait_ms = flags.int_val("wait")?.max(0) as u64;
    let timeout_ms = match flags.int_val("timeout")? {
        n if n > 0 => n as u64,
        _ => 3000,
    };
    let drv = holder.ensure_driver()?;
    drv.upload(target, &files, wait_ms, timeout_ms, flags.val("submit"))
}

fn compute_viewport(
    current: &Viewport,
    flags: &ParsedFlags,
    pos_vp: Option<&str>,
) -> Result<(Viewport, bool), String> {
    let mut next = current.clone();
    let mut changed = false;
    let vp_raw = pos_vp.or_else(|| flags.val("viewport"));
    if let Some(raw) = vp_raw {
        let (w, h) = parse_vp(raw)?;
        next.width = w;
        next.height = h;
        changed = true;
    }
    if let Some(raw) = flags.val("width") {
        let w = parse_dim("width", raw)?;
        next.width = w;
        changed = true;
    }
    if let Some(raw) = flags.val("height") {
        let h = parse_dim("height", raw)?;
        next.height = h;
        changed = true;
    }
    if let Some(raw) = flags.val("dpr") {
        let dpr: f64 = raw
            .trim()
            .parse()
            .map_err(|_| format!("invalid --dpr {raw:?}"))?;
        if !(0.5..=4.0).contains(&dpr) {
            return Err(format!("--dpr must be 0.5..=4.0, got {dpr}"));
        }
        next.dpr = dpr;
        changed = true;
    }
    let mob = flags.has("mobile");
    let desk = flags.has("desktop");
    if mob && desk {
        return Err("--mobile and --desktop cannot be combined".to_string());
    }
    if mob {
        next.mobile = true;
        changed = true;
    } else if desk {
        next.mobile = false;
        if flags.val("dpr").is_none() {
            next.dpr = 1.0;
        }
        changed = true;
    }
    Ok((next, changed))
}

fn parse_vp(raw: &str) -> Result<(i32, i32), String> {
    let norm = raw.trim().to_ascii_lowercase().replace(['*', '×'], "x");
    let (lw, lh) = norm
        .split_once('x')
        .ok_or_else(|| format!("viewport must be WxH (e.g. 390x844), got {raw:?}"))?;
    Ok((parse_dim("viewport", lw)?, parse_dim("viewport", lh)?))
}

fn parse_dim(name: &str, raw: &str) -> Result<i32, String> {
    let n: i32 = raw
        .trim()
        .parse()
        .map_err(|_| format!("--{name} must be 1..=8192, got {raw:?}"))?;
    if !(1..=8192).contains(&n) {
        return Err(format!("--{name} must be 1..=8192, got {n}"));
    }
    Ok(n)
}

fn run_flow(
    holder: &mut BrowserHolder,
    rest: &[String],
    cwd: Option<&str>,
) -> Result<String, String> {
    let (pos, flags) = split_flags(rest, &["continue-on-error"], &["file", "inline"])?;
    let raw_spec = if let Some(inline) = flags.val("inline") {
        inline.to_string()
    } else if let Some(fp) = flags.val("file") {
        let path = resolve_path_from(cwd, fp)?;
        fs::read_to_string(&path).map_err(|e| format!("read flow {:?}: {e}", fp))?
    } else if !pos.is_empty() {
        pos.join(" ")
    } else {
        return Err("flow requires step string, JSON array, --file <path>, or stdin".to_string());
    };

    let steps = parse_flow_steps(&raw_spec)?;
    if steps.is_empty() {
        return Err("flow: no steps provided".to_string());
    }

    let keep_going = flags.has("continue-on-error");
    let mut lines = Vec::with_capacity(steps.len());
    for (idx, step_args) in steps.iter().enumerate() {
        let label = step_args.first().map(|s| s.as_str()).unwrap_or("");
        match execute_command_with_driver(holder, step_args, cwd) {
            Ok(out) => {
                let compact = out.replace('\n', " \\n ");
                lines.push(format!("[{}] {}", idx + 1, compact));
            }
            Err(e) => {
                if keep_going {
                    lines.push(format!("[{}] ERR({label}): {e}", idx + 1));
                } else {
                    if !lines.is_empty() {
                        return Err(format!(
                            "{}\n[{}] FAIL({label}): {e}",
                            lines.join("\n"),
                            idx + 1
                        ));
                    }
                    return Err(format!("flow step {} ({label}) failed: {e}", idx + 1));
                }
            }
        }
    }
    Ok(lines.join("\n"))
}

fn parse_flow_steps(raw: &str) -> Result<Vec<Vec<String>>, String> {
    let trimmed = raw.trim();
    if trimmed.starts_with('[') {
        let parsed = json::parse(trimmed).map_err(|e| format!("parse flow JSON: {e}"))?;
        let arr = parsed.as_arr().ok_or("flow JSON must be an array")?;
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            if let Some(sub) = item.as_arr() {
                let mut cmd = Vec::with_capacity(sub.len());
                for tok in sub {
                    if let Some(s) = tok.as_str() {
                        cmd.push(s.to_string());
                    } else {
                        cmd.push(tok.to_compact());
                    }
                }
                if !cmd.is_empty() {
                    out.push(cmd);
                }
            } else if let Some(s) = item.as_str() {
                let toks = shell_split(s)?;
                if !toks.is_empty() {
                    out.push(toks);
                }
            }
        }
        return Ok(out);
    }

    let mut out = Vec::new();
    for line in trimmed.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        for part in split_semicolons(l) {
            let toks = shell_split(&part)?;
            if !toks.is_empty() {
                out.push(toks);
            }
        }
    }
    Ok(out)
}

fn split_semicolons(input: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut esc = false;
    for ch in input.chars() {
        if esc {
            cur.push(ch);
            esc = false;
            continue;
        }
        if ch == '\\' && !in_single {
            cur.push(ch);
            esc = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            cur.push(ch);
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            cur.push(ch);
            continue;
        }
        if ch == ';' && !in_single && !in_double {
            let t = cur.trim().to_string();
            if !t.is_empty() {
                parts.push(t);
            }
            cur.clear();
            continue;
        }
        cur.push(ch);
    }
    let t = cur.trim().to_string();
    if !t.is_empty() {
        parts.push(t);
    }
    parts
}

fn shell_split(input: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut has_tok = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut esc = false;

    for ch in input.chars() {
        if esc {
            cur.push(ch);
            esc = false;
            has_tok = true;
            continue;
        }
        if ch == '\\' && !in_single {
            esc = true;
            has_tok = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            has_tok = true;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            has_tok = true;
            continue;
        }
        if ch.is_whitespace() && !in_single && !in_double {
            if has_tok {
                out.push(std::mem::take(&mut cur));
                has_tok = false;
            }
            continue;
        }
        cur.push(ch);
        has_tok = true;
    }
    if in_single || in_double {
        return Err(format!("unterminated quote in flow step: {input:?}"));
    }
    if has_tok {
        out.push(cur);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flow_splits_semicolons_and_quotes() {
        let steps = parse_flow_steps(
            r#"open http://127.0.0.1:8000 --allow-local ; type #title "hello; world" ; upload #btn file.txt --submit #go"#,
        )
        .unwrap();
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0], vec!["open", "http://127.0.0.1:8000", "--allow-local"]);
        assert_eq!(steps[1], vec!["type", "#title", "hello; world"]);
        assert_eq!(steps[2], vec!["upload", "#btn", "file.txt", "--submit", "#go"]);
    }

    #[test]
    fn flow_parses_json_array() {
        let steps = parse_flow_steps(r#"[["open","http://127.0.0.1:8080","--allow-local"],["verify","text","ok"]]"#).unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[1], vec!["verify", "text", "ok"]);
    }
}

fn action_help(action: &str) -> String {
    let help = match action {
        "open" => "open <url> [--fresh]  opens the browser/page; OCELLUS_HEADED=1 for headed, OCELLUS_MEMORY_BUDGET_MB to cap memory",
        "snapshot" => "snapshot [--max n] [--text-max n] [--selector s] [--diff] [--full] [--json]  interactive refs (@n) plus page text; every item carries a stable ~id you can target across re-renders; hidden text fields are listed with (hid)",
        "click" => "click <@ref|~id|sel|text=X|sel:contains(\"txt\")> [--wait ms] [--force] [--json]  fails on stale/obscured/out-of-viewport targets unless --force; ~id is the stable identity shown on every snapshot line",
        "type" => "type <@ref|~id|sel> <text> [--submit] [--wait ms] [--json]  hidden inputs auto-route to a visible twin in a child frame",
        "press" => "press <key> [--to sel] [--wait ms] [--json]  keys: enter,tab,esc,arrows,pageup,pagedown,home,end,backspace,delete,space",
        "select" => "select <@ref|sel> <value> [--wait ms] [--json]  matches option value or visible text, exact first then prefix",
        "hover" => "hover <@ref|sel> [--wait ms] [--human] [--json]",
        "wait" => "wait <@ref|sel> [--timeout ms] [--hidden]  blocks until the element is visible (or hidden/gone)",
        "verify" => "verify <text|selector|url|file|status> <expected> [--timeout ms] [--not]",
        "text" => "text [@ref|sel] [--max n]  visible text of page or element",
        "html" => "html [@ref|sel] [--max n]  outerHTML of element",
        "eval" => "eval [--pretty] <js>  runs JS in the page and returns the result",
        "shot" => "shot [path] [--full] [--selector s]",
        "upload" => "upload <@ref|sel> <file...>  works on hidden file inputs, labels and dropzones",
        "download" => "download [@ref|sel|--url u] [--path dir]",
        "scroll" => "scroll <down|up|top|bottom|@ref|sel> [--amount n]",
        "frame" => "frame list | --frame <name|#idx|url-substring> <click|type|select|upload|text|html|eval> ...  #idx = positional child frame",
        "console" => "console  page console errors and warnings captured since the browser opened",
        "net" => "net  recent fetch/XHR requests with status or failure reason",
        "status" => "status  browser + page summary line",
        "close" => "close  kills the browser",
        "flow" => "flow <\"cmd; cmd; ...\"> or a JSON array  runs several actions in one call",
        _ => return usage().to_string(),
    };
    format!("{help}\nrun `ocellus help` for the full usage")
}
