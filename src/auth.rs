use std::fs;
use std::os::unix::fs::PermissionsExt;

use crate::json::{self, Json};
use crate::util::{credentials_path, now_unix_secs};

pub fn cred_key(site: &str) -> String {
    let mut s = site.trim();
    if let Some((_, rest)) = s.split_once("://") {
        s = rest;
    }
    if let Some((host, _)) = s.split_once('/') {
        s = host;
    }
    if let Some((_, host)) = s.rsplit_once('@') {
        s = host;
    }
    s.to_ascii_lowercase()
}

pub fn load_store() -> Result<Json, String> {
    let path = credentials_path();
    match fs::read_to_string(&path) {
        Ok(raw) => {
            let v = json::parse(&raw).map_err(|e| format!("parse {}: {e}", path.display()))?;
            if v.get("sites").is_none() {
                Ok(Json::obj(vec![("sites", Json::Obj(vec![]))]))
            } else {
                Ok(v)
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok(Json::obj(vec![("sites", Json::Obj(vec![]))]))
        }
        Err(e) => Err(format!("read {}: {e}", path.display())),
    }
}

pub fn save_store(store: &Json) -> Result<std::path::PathBuf, String> {
    let path = credentials_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create config dir: {e}"))?;
    }
    fs::write(&path, store.to_pretty()).map_err(|e| format!("write {}: {e}", path.display()))?;
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    Ok(path)
}

pub fn handle_auth_cli(args: &[String]) -> Result<String, String> {
    if args.is_empty() {
        return Err("auth requires a subcommand: add <site> <user> <pass> | list | remove <site>".to_string());
    }
    let mut store = load_store()?;
    let mut sites = store
        .get("sites")
        .and_then(|v| v.as_obj())
        .map(|o| o.to_vec())
        .unwrap_or_default();

    match args[0].as_str() {
        "add" => {
            if args.len() < 4 {
                return Err("auth add requires <site> <user> <pass>".to_string());
            }
            let key = cred_key(&args[1]);
            if key.is_empty() {
                return Err("auth add: empty site".to_string());
            }
            let entry = Json::obj(vec![
                ("url", Json::Str(args[1].clone())),
                ("user", Json::Str(args[2].clone())),
                ("pass", Json::Str(args[3..].join(" "))),
                ("updated", Json::Num(now_unix_secs() as f64)),
            ]);
            sites.retain(|(k, _)| k != &key);
            sites.push((key.clone(), entry));
            store = Json::obj(vec![("sites", Json::Obj(sites))]);
            let path = save_store(&store)?;
            Ok(format!("ok auth add {key} -> {}", path.display()))
        }
        "list" => {
            if sites.is_empty() {
                return Ok("no saved credentials".to_string());
            }
            sites.sort_by(|a, b| a.0.cmp(&b.0));
            let lines: Vec<String> = sites
                .iter()
                .map(|(k, v)| {
                    let user = v.get("user").and_then(|u| u.as_str()).unwrap_or("");
                    format!("{k} {user} (saved)")
                })
                .collect();
            Ok(lines.join("\n"))
        }
        "remove" => {
            if args.len() != 2 {
                return Err("auth remove requires <site>".to_string());
            }
            let key = cred_key(&args[1]);
            let before = sites.len();
            sites.retain(|(k, _)| k != &key);
            if sites.len() == before {
                return Err(format!("no saved credentials for {key}"));
            }
            store = Json::obj(vec![("sites", Json::Obj(sites))]);
            save_store(&store)?;
            Ok(format!("ok auth remove {key}"))
        }
        other => Err(format!("unknown auth subcommand {other:?} (add, list, remove)")),
    }
}

pub fn lookup_credentials(site_or_url: &str) -> Result<(String, String), String> {
    let key = cred_key(site_or_url);
    let store = load_store()?;
    let entry = store
        .get("sites")
        .and_then(|s| s.get(&key))
        .ok_or_else(|| {
            format!(
                "no saved credentials for {key}; run `ocellus auth add {key} <user> <pass>` or pass --user and --pass"
            )
        })?;
    let user = entry
        .get("user")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let pass = entry
        .get("pass")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    Ok((user, pass))
}
