use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use crate::json::{self, quote_js, Json};
use crate::util::{base64_decode, env_false, env_true, human_bytes, Rng64};
use crate::ws::{WsClient, WsError};

const DEFAULT_CDP_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug)]
pub struct Viewport {
    pub width: i32,
    pub height: i32,
    pub mobile: bool,
    pub dpr: f64,
}

impl Default for Viewport {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 800,
            mobile: false,
            dpr: 1.0,
        }
    }
}

impl Viewport {
    pub fn label(&self) -> String {
        let mode = if self.mobile { "mobile" } else { "desktop" };
        if (self.dpr - 1.0).abs() < 1e-6 {
            format!("{}x{} {}", self.width, self.height, mode)
        } else {
            format!("{}x{} {} dpr {}", self.width, self.height, mode, self.dpr)
        }
    }
}

#[derive(Clone, Debug)]
pub struct PageInfo {
    pub url: String,
    pub title: String,
    pub status: i32,
}

impl PageInfo {
    pub fn compact_line(&self) -> String {
        let mut s = self.url.clone();
        if !self.title.is_empty() {
            s.push_str(&format!(" | {:?}", self.title));
        }
        if self.status != 0 {
            s.push_str(&format!(" | {}", self.status));
        }
        s
    }
}

#[derive(Clone, Debug)]
struct NetEntry {
    seq: u64,
    req_id: String,
    method: String,
    url: String,
    status: i32,
    done: bool,
    failed: bool,
    error_text: String,
}

#[derive(Clone, Debug)]
struct FileChooserEv {
    backend_node_id: Option<i64>,
}

#[derive(Clone, Debug)]
struct SnapshotCache {
    url: String,
    items: Vec<String>,
    content_lines: Vec<String>,
}

pub struct CdpDriver {
    ws: WsClient,
    next_id: i64,
    pub session_id: String,
    page_events: VecDeque<String>,
    domains_enabled: bool,
    main_frame_id: String,
    last_status: i32,
    net_seq: u64,
    net_log: VecDeque<NetEntry>,
    file_choosers: VecDeque<FileChooserEv>,
    console_log: VecDeque<String>,
    pub viewport: Viewport,
    viewport_applied: bool,
    last_snapshot: Option<SnapshotCache>,
    rng: Rng64,
    mouse_x: f64,
    mouse_y: f64,
    mouse_seen: bool,
}

impl CdpDriver {
    pub fn connect(ws_url: &str) -> Result<Self, String> {
        let ws = WsClient::connect(ws_url, Duration::from_secs(10))?;
        let mut driver = Self {
            ws,
            next_id: 1,
            session_id: String::new(),
            page_events: VecDeque::with_capacity(16),
            domains_enabled: false,
            main_frame_id: String::new(),
            last_status: 0,
            net_seq: 0,
            net_log: VecDeque::with_capacity(32),
            file_choosers: VecDeque::new(),
            console_log: VecDeque::with_capacity(16),
            viewport: Viewport::default(),
            viewport_applied: false,
            last_snapshot: None,
            rng: Rng64::from_time(),
            mouse_x: 0.0,
            mouse_y: 0.0,
            mouse_seen: false,
        };
        let target_id = driver.pick_page_target()?;
        let attached = driver.call_browser(
            "Target.attachToTarget",
            Json::obj(vec![
                ("targetId", Json::Str(target_id)),
                ("flatten", Json::Bool(true)),
            ]),
        )?;
        driver.session_id = attached
            .get("sessionId")
            .and_then(|v| v.as_str())
            .ok_or("Target.attachToTarget returned no sessionId")?
            .to_string();
        driver.apply_identity();
        Ok(driver)
    }

    fn pick_page_target(&mut self) -> Result<String, String> {
        let targets = self.call_browser("Target.getTargets", Json::Obj(vec![]))?;
        if let Some(arr) = targets.get("targetInfos").and_then(|v| v.as_arr()) {
            for item in arr.iter().rev() {
                if item.get("type").and_then(|v| v.as_str()) == Some("page") {
                    if let Some(id) = item.get("targetId").and_then(|v| v.as_str()) {
                        return Ok(id.to_string());
                    }
                }
            }
        }
        let created = self.call_browser(
            "Target.createTarget",
            Json::obj(vec![("url", Json::Str("about:blank".to_string()))]),
        )?;
        created
            .get("targetId")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| "Target.createTarget returned no targetId".to_string())
    }

    fn call_raw(
        &mut self,
        session_id: Option<&str>,
        method: &str,
        params: Json,
        timeout: Duration,
    ) -> Result<Json, String> {
        let id = self.next_id;
        self.next_id += 1;
        let mut fields = vec![
            ("id", Json::Num(id as f64)),
            ("method", Json::Str(method.to_string())),
            ("params", params),
        ];
        if let Some(sid) = session_id {
            if !sid.is_empty() {
                fields.push(("sessionId", Json::Str(sid.to_string())));
            }
        }
        let payload = Json::obj(fields).to_compact();
        self.ws.send_text(&payload)?;

        let deadline = Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(format!("cdp timeout waiting for {method}"));
            }
            match self.ws.recv_text(rem) {
                Ok(raw) => {
                    let Ok(msg) = json::parse(&raw) else {
                        continue;
                    };
                    if let Some(msg_id) = msg.get("id").and_then(|v| v.as_i64()) {
                        if msg_id == id {
                            if let Some(err) = msg.get("error") {
                                let code = err.get("code").and_then(|v| v.as_i64()).unwrap_or(0);
                                let text = err
                                    .get("message")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("unknown devtools error");
                                return Err(format!("devtools error {code}: {text}"));
                            }
                            return Ok(msg.get("result").cloned().unwrap_or(Json::Null));
                        }
                    } else if msg.get("method").is_some() {
                        self.record_event(msg);
                    }
                }
                Err(WsError::Timeout) => return Err(format!("cdp timeout waiting for {method}")),
                Err(WsError::Closed) => return Err("browser connection closed".to_string()),
                Err(WsError::Io(e)) => return Err(format!("browser io error: {e}")),
            }
        }
    }

    fn record_event(&mut self, msg: Json) {
        let method = msg
            .get("method")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let params = msg.get("params").cloned().unwrap_or(Json::Null);
        match method.as_str() {
            "Page.frameNavigated" => {
                if let Some(frame) = params.get("frame") {
                    let parent = frame.get("parentId").and_then(|v| v.as_str()).unwrap_or("");
                    if parent.is_empty() {
                        if let Some(fid) = frame.get("id").and_then(|v| v.as_str()) {
                            self.main_frame_id = fid.to_string();
                        }
                    }
                }
            }
            "Network.requestWillBeSent" => {
                let req_id = params
                    .get("requestId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let req_method = params
                    .get_path(&["request", "method"])
                    .and_then(|v| v.as_str())
                    .unwrap_or("GET")
                    .to_string();
                let mut url = params
                    .get_path(&["request", "url"])
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if url.len() > 200 {
                    url.truncate(200);
                }
                if !req_id.is_empty() {
                    self.net_seq += 1;
                    if self.net_log.len() >= 32 {
                        self.net_log.pop_front();
                    }
                    self.net_log.push_back(NetEntry {
                        seq: self.net_seq,
                        req_id,
                        method: req_method,
                        url,
                        status: 0,
                        done: false,
                        failed: false,
                        error_text: String::new(),
                    });
                }
            }
            "Network.responseReceived" => {
                let rtype = params.get("type").and_then(|v| v.as_str()).unwrap_or("");
                let resp = params.get("response");
                let status = resp
                    .and_then(|r| r.get("status"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0) as i32;
                let frame_id = params.get("frameId").and_then(|v| v.as_str()).unwrap_or("");
                if rtype == "Document"
                    && !self.main_frame_id.is_empty()
                    && frame_id == self.main_frame_id
                {
                    self.last_status = status;
                }
                if let Some(req_id) = params.get("requestId").and_then(|v| v.as_str()) {
                    if let Some(entry) = self.net_log.iter_mut().rev().find(|e| e.req_id == req_id) {
                        entry.status = status;
                        entry.done = true;
                    }
                }
            }
            "Network.loadingFinished" => {
                if let Some(req_id) = params.get("requestId").and_then(|v| v.as_str()) {
                    if let Some(entry) = self.net_log.iter_mut().rev().find(|e| e.req_id == req_id) {
                        entry.done = true;
                    }
                }
            }
            "Network.loadingFailed" => {
                if let Some(req_id) = params.get("requestId").and_then(|v| v.as_str()) {
                    let err_txt = params
                        .get("errorText")
                        .and_then(|v| v.as_str())
                        .unwrap_or("failed")
                        .to_string();
                    if let Some(entry) = self.net_log.iter_mut().rev().find(|e| e.req_id == req_id) {
                        entry.done = true;
                        entry.failed = true;
                        entry.error_text = err_txt;
                    }
                }
            }
            "Runtime.consoleAPICalled" => {
                let level = params.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if level == "error" || level == "warning" {
                    let mut parts: Vec<String> = Vec::new();
                    if let Some(args) = params.get("args").and_then(|v| v.as_arr()) {
                        for a in args.iter().take(3) {
                            let t = a
                                .get("value")
                                .or_else(|| a.get("description"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            if !t.is_empty() {
                                parts.push(t.chars().take(200).collect());
                            }
                        }
                    }
                    let line = format!("console.{level}: {}", parts.join(" "));
                    if self.console_log.len() >= 100 {
                        self.console_log.pop_front();
                    }
                    self.console_log.push_back(line);
                }
            }
            "Log.entryAdded" => {
                let level = params
                    .get_path(&["entry", "level"])
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if level == "error" {
                    let src = params
                        .get_path(&["entry", "source"])
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let text = params
                        .get_path(&["entry", "text"])
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let line = format!("log[{src}]: {}", text.chars().take(200).collect::<String>());
                    if self.console_log.len() >= 100 {
                        self.console_log.pop_front();
                    }
                    self.console_log.push_back(line);
                }
            }
            "Page.fileChooserOpened" => {
                let backend_node_id = params.get("backendNodeId").and_then(|v| v.as_i64());
                self.file_choosers.push_back(FileChooserEv { backend_node_id });
            }
            _ => {}
        }
        if method.starts_with("Page.") {
            if self.page_events.len() >= 16 {
                self.page_events.pop_front();
            }
            self.page_events.push_back(method);
        }
    }

    fn pump_events(&mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            match self.ws.recv_text(rem) {
                Ok(raw) => {
                    if let Ok(msg) = json::parse(&raw) {
                        if msg.get("method").is_some() {
                            self.record_event(msg);
                        }
                    }
                }
                Err(_) => break,
            }
        }
    }

    fn wait_for_event(&mut self, name: &str, timeout: Duration) -> bool {
        if let Some(pos) = self.page_events.iter().position(|m| m == name) {
            self.page_events.remove(pos);
            return true;
        }
        let deadline = Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return false;
            }
            match self.ws.recv_text(rem) {
                Ok(raw) => {
                    if let Ok(msg) = json::parse(&raw) {
                        if msg.get("method").is_some() {
                            let is_match =
                                msg.get("method").and_then(|v| v.as_str()) == Some(name);
                            self.record_event(msg);
                            if is_match {
                                if let Some(pos) =
                                    self.page_events.iter().rposition(|m| m == name)
                                {
                                    self.page_events.remove(pos);
                                }
                                return true;
                            }
                        }
                    }
                }
                Err(_) => return false,
            }
        }
    }

    pub fn call_browser(&mut self, method: &str, params: Json) -> Result<Json, String> {
        self.call_raw(None, method, params, DEFAULT_CDP_TIMEOUT)
    }

    pub fn call(&mut self, method: &str, params: Json) -> Result<Json, String> {
        let sid = self.session_id.clone();
        self.call_raw(Some(&sid), method, params, DEFAULT_CDP_TIMEOUT)
    }

    pub fn call_session(&mut self, sid: &str, method: &str, params: Json) -> Result<Json, String> {
        self.call_raw(Some(sid), method, params, DEFAULT_CDP_TIMEOUT)
    }

    pub fn ensure_domains(&mut self) -> Result<(), String> {
        if self.domains_enabled {
            return Ok(());
        }
        self.call("Page.enable", Json::Obj(vec![]))?;
        self.call("Network.enable", Json::Obj(vec![]))?;
        let _ = self.call("Runtime.enable", Json::Obj(vec![]));
        let _ = self.call("Log.enable", Json::Obj(vec![]));
        self.domains_enabled = true;
        Ok(())
    }

    fn apply_identity(&mut self) {
        let ua = std::env::var("OCELLUS_UA").unwrap_or_default().trim().to_string();
        let lang = std::env::var("OCELLUS_LANG").unwrap_or_default().trim().to_string();
        let tz = std::env::var("OCELLUS_TZ").unwrap_or_default().trim().to_string();
        if !ua.is_empty() {
            let mut fields = vec![("userAgent", Json::Str(ua))];
            if !lang.is_empty() {
                fields.push(("acceptLanguage", Json::Str(lang.clone())));
            }
            let _ = self.call("Network.setUserAgentOverride", Json::obj(fields));
        }
        if !lang.is_empty() {
            let locale = lang.split(',').next().unwrap_or("").split(';').next().unwrap_or("").trim();
            if !locale.is_empty() {
                let _ = self.call(
                    "Emulation.setLocaleOverride",
                    Json::obj(vec![("locale", Json::Str(locale.to_string()))]),
                );
            }
        }
        if !tz.is_empty() {
            let _ = self.call(
                "Emulation.setTimezoneOverride",
                Json::obj(vec![("timezoneId", Json::Str(tz))]),
            );
        }
        if !env_false("OCELLUS_STEALTH") {
            let langs = if lang.is_empty() {
                vec![Json::Str("en-US".to_string()), Json::Str("en".to_string())]
            } else {
                let first = lang.split(',').next().unwrap_or("en-US").split(';').next().unwrap_or("en-US").trim();
                vec![Json::Str(first.to_string())]
            };
            let script = format!(
                r#"(()=>{{try{{Object.defineProperty(Navigator.prototype,'webdriver',{{get:()=>undefined,configurable:true}});}}catch(e){{}}try{{if(!window.chrome||!window.chrome.runtime){{window.chrome=window.chrome||{{}};window.chrome.runtime=window.chrome.runtime||{{connect:function(){{}},sendMessage:function(){{}}}};}}}}catch(e){{}}try{{var mask=function(p){{if(!p)return;var o=p.getParameter;p.getParameter=function(k){{var v=o.call(this,k);if((k===37445||k===37446)&&/swiftshader|llvmpipe|software|headless/i.test(String(v)))return k===37445?'Intel Inc.':'Intel Iris OpenGL Engine';return v;}};}};mask(WebGLRenderingContext.prototype);mask(window.WebGL2RenderingContext&&WebGL2RenderingContext.prototype);}}catch(e){{}}try{{var ls={};if(!navigator.languages||navigator.languages.length<2)Object.defineProperty(navigator,'languages',{{get:function(){{return ls;}},configurable:true}});}}catch(e){{}}}})();"#,
                Json::Arr(langs).to_compact()
            );
            let _ = self.call(
                "Page.addScriptToEvaluateOnNewDocument",
                Json::obj(vec![("source", Json::Str(script.clone()))]),
            );
            let _ = self.eval_json_in(&self.session_id.clone(), None, &script);
        }
    }

    pub fn ensure_viewport(&mut self) -> Result<(), String> {
        if self.viewport_applied {
            return Ok(());
        }
        let vp = self.viewport.clone();
        self.apply_viewport(vp)
    }

    pub fn apply_viewport(&mut self, vp: Viewport) -> Result<(), String> {
        self.call(
            "Emulation.setDeviceMetricsOverride",
            Json::obj(vec![
                ("width", Json::Num(vp.width as f64)),
                ("height", Json::Num(vp.height as f64)),
                ("deviceScaleFactor", Json::Num(vp.dpr)),
                ("mobile", Json::Bool(vp.mobile)),
            ]),
        )?;
        self.call(
            "Emulation.setTouchEmulationEnabled",
            Json::obj(vec![
                ("enabled", Json::Bool(vp.mobile)),
                ("maxTouchPoints", Json::Num(if vp.mobile { 5.0 } else { 1.0 })),
            ]),
        )?;
        self.viewport = vp;
        self.viewport_applied = true;
        Ok(())
    }

    fn eval_raw(
        &mut self,
        sid: &str,
        context_id: Option<i64>,
        expression: &str,
        return_by_value: bool,
    ) -> Result<Json, String> {
        let mut fields = vec![
            ("expression", Json::Str(expression.to_string())),
            ("returnByValue", Json::Bool(return_by_value)),
        ];
        if let Some(cid) = context_id {
            if cid != 0 {
                fields.push(("contextId", Json::Num(cid as f64)));
            }
        }
        let out = self.call_session(sid, "Runtime.evaluate", Json::obj(fields))?;
        if let Some(exc) = out.get("exceptionDetails") {
            let desc = exc
                .get_path(&["exception", "description"])
                .and_then(|v| v.as_str())
                .or_else(|| exc.get("text").and_then(|v| v.as_str()))
                .unwrap_or("javascript exception");
            return Err(desc.to_string());
        }
        Ok(out.get("result").cloned().unwrap_or(Json::Null))
    }

    fn eval_json_in(
        &mut self,
        sid: &str,
        context_id: Option<i64>,
        expression: &str,
    ) -> Result<Json, String> {
        let res = self.eval_raw(sid, context_id, expression, true)?;
        if res.get("type").and_then(|v| v.as_str()) == Some("undefined") {
            return Ok(Json::Null);
        }
        Ok(res.get("value").cloned().unwrap_or(Json::Null))
    }

    pub fn eval_js(&mut self, expression: &str) -> Result<Json, String> {
        let sid = self.session_id.clone();
        self.eval_json_in(&sid, None, expression)
    }

    pub fn eval_user_script(&mut self, script: &str, pretty: bool) -> Result<String, String> {
        let trimmed = script.trim();
        let is_fn = trimmed.starts_with("function")
            || trimmed.starts_with("async function")
            || trimmed.starts_with("async (")
            || trimmed.starts_with("() =>")
            || trimmed.starts_with("async () =>");
        let wrapped = if is_fn {
            format!("({trimmed})()")
        } else {
            format!("(function(){{return (function(){{return ({trimmed});}}).call(this);}})()")
        };
        let res = match self.eval_js(&wrapped) {
            Ok(v) => v,
            Err(_) if !is_fn => {
                let body = format!("(function(){{ {trimmed} }})()");
                self.eval_js(&body).map_err(|e| format!("evaluate script: {e}"))?
            }
            Err(e) => return Err(format!("evaluate script: {e}")),
        };
        Ok(if pretty {
            res.to_pretty()
        } else {
            res.to_compact()
        })
    }

    pub fn info(&mut self) -> Result<PageInfo, String> {
        let val = self.eval_js("({url: location.href, title: document.title})")?;
        Ok(PageInfo {
            url: val
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            title: val
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            status: self.last_status,
        })
    }

    pub fn navigate(&mut self, raw_url: &str) -> Result<PageInfo, String> {
        self.ensure_domains()?;
        self.ensure_viewport()?;
        self.page_events.clear();
        self.last_status = 0;
        let nav = self.call(
            "Page.navigate",
            Json::obj(vec![("url", Json::Str(raw_url.to_string()))]),
        )?;
        if let Some(err_txt) = nav.get("errorText").and_then(|v| v.as_str()) {
            if !err_txt.is_empty() {
                return Err(format!("navigate to {raw_url}: {err_txt}"));
            }
        }
        let _ = self.wait_for_event("Page.loadEventFired", Duration::from_secs(15));
        self.info()
    }

    pub fn reload(&mut self, fresh: bool) -> Result<PageInfo, String> {
        self.ensure_domains()?;
        if fresh {
            let _ = self.eval_js(
                "(function(){try{localStorage.clear();}catch(e){}try{sessionStorage.clear();}catch(e){}return true;})()",
            );
        }
        self.page_events.clear();
        self.call("Page.reload", Json::Obj(vec![]))?;
        let _ = self.wait_for_event("Page.loadEventFired", Duration::from_secs(15));
        self.info()
    }

    pub fn history_step(&mut self, delta: i32) -> Result<PageInfo, String> {
        self.ensure_domains()?;
        let hist = self.call("Page.getNavigationHistory", Json::Obj(vec![]))?;
        let cur = hist.get("currentIndex").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
        let entries = hist
            .get("entries")
            .and_then(|v| v.as_arr())
            .ok_or("no navigation history")?;
        let target = cur + delta;
        if target < 0 || target as usize >= entries.len() {
            return Err(if delta < 0 {
                "no earlier page in history".to_string()
            } else {
                "no later page in history".to_string()
            });
        }
        let entry_id = entries[target as usize]
            .get("id")
            .and_then(|v| v.as_i64())
            .ok_or("invalid history entry")?;
        self.page_events.clear();
        self.last_status = 0;
        self.call(
            "Page.navigateToHistoryEntry",
            Json::obj(vec![("entryId", Json::Num(entry_id as f64))]),
        )?;
        let _ = self.wait_for_event("Page.loadEventFired", Duration::from_secs(15));
        self.info()
    }

    pub fn snapshot(
        &mut self,
        max_refs: usize,
        text_max: usize,
        scope_selector: Option<&str>,
        diff_mode: bool,
        as_json: bool,
        full_mode: bool,
    ) -> Result<String, String> {
        let scope_js = match scope_selector {
            Some(s) if !s.trim().is_empty() => quote_js(s.trim()),
            _ => "null".to_string(),
        };
        let full_js = if full_mode { "true" } else { "false" };
        let script = format!(
            r#"((limit, textMax, scopeSel, isFull) => {{
  const root = scopeSel ? document.querySelector(scopeSel) : document;
  if (!root) return {{error: 'no element matched ' + scopeSel}};
  window.__ocellusRefs = Object.create(null);
  document.querySelectorAll('[data-ocellus-ref]').forEach(e => e.removeAttribute('data-ocellus-ref'));
  const sel = 'a,button,input,select,textarea,summary,[role="button"],[role="link"],[role="tab"],[role="menuitem"],[role="checkbox"],[role="radio"],[role="switch"],[role="combobox"],[contenteditable="true"]';
  const seen = new Set();
  const candidates = [];
  function collect(r) {{
    if (!r || !r.querySelectorAll) return;
    for (const el of r.querySelectorAll(sel)) {{
      if (!seen.has(el)) {{ seen.add(el); candidates.push(el); }}
    }}
    for (const el of r.querySelectorAll('*')) {{
      if (el.shadowRoot) collect(el.shadowRoot);
    }}
  }}
  collect(root);
  const items = [];
  const navItems = [];
  const controlTexts = new Set();
  let n = 0;
  function ident(el) {{
    const parts = [el.tagName.toLowerCase(), el.id || '', el.name || '', el.getAttribute('aria-label') || '', el.getAttribute('placeholder') || '', (el.textContent || '').trim().slice(0, 40)];
    const s = parts.join('|');
    let h = 2166136261 >>> 0;
    for (let i = 0; i < s.length; i++) {{ h ^= s.charCodeAt(i); h = Math.imul(h, 16777619) >>> 0; }}
    return h.toString(16).padStart(8, '0');
  }}
  for (const el of candidates) {{
    const tag = el.tagName.toLowerCase();
    const itype = tag === 'input' ? (el.type || 'text').toLowerCase() : '';
    if (tag === 'input' && itype === 'hidden') continue;
    const rect = el.getBoundingClientRect();
    const cs = getComputedStyle(el);
    const visible = rect.width > 0 && rect.height > 0 && cs.display !== 'none' && cs.visibility !== 'hidden' && cs.opacity !== '0';
    const hiddenTypable = !visible && (tag === 'input' || tag === 'textarea') && itype !== 'hidden' && itype !== 'file';
    if (!visible && !(tag === 'input' && itype === 'file') && !hiddenTypable) continue;
    n += 1;
    el.setAttribute('data-ocellus-ref', String(n));
    window.__ocellusRefs[n] = el;
    el.setAttribute('data-ocellus-id', ident(el));
    let label = '';
    if (tag === 'select') {{
      label = (el.getAttribute('aria-label') || el.name || '').trim().slice(0, 32);
    }} else if (tag === 'input') {{
      label = (el.getAttribute('aria-label') || el.getAttribute('placeholder') || el.getAttribute('title') || ((itype==='submit'||itype==='button')?el.value:'') || '').trim().replace(/\s+/g, ' ').slice(0, 40);
    }} else {{
      label = (el.innerText || el.getAttribute('aria-label') || el.getAttribute('title') || el.getAttribute('name') || '').trim().replace(/\s+/g, ' ').slice(0, 48);
    }}
    if (label) controlTexts.add(label);
    const inNav = !!(el.closest && el.closest('nav'));
    let kind = el.getAttribute('role') || (tag === 'button' ? 'btn' : tag === 'select' ? 'sel' : (itype === 'file' ? 'file' : (itype && itype !== 'text' ? 'in[' + itype + ']' : (tag === 'input' ? 'in' : tag))));
    if (el.id) kind += '#' + el.id;
    else if (el.name && tag !== 'select') kind += '[name=' + el.name + ']';
    kind += '~' + el.getAttribute('data-ocellus-id');
    let meta = '';
    if (tag === 'input' && itype !== 'password' && itype !== 'file' && el.value) meta += '=' + el.value.slice(0, 28);
    if (tag === 'select' && el.selectedIndex >= 0 && el.options[el.selectedIndex]) meta += '=' + el.options[el.selectedIndex].text.trim().slice(0, 24);
    if (tag === 'input' && itype === 'file') {{
      if (el.accept) meta += ' accept=' + el.accept;
      if (el.files && el.files.length) meta += ' files=' + el.files.length;
    }}
    if (el.disabled) meta += '(dis)';
    if (!visible) meta += '(hid)';
    if (tag === 'a' && !label && el.getAttribute('href')) {{
      const h = el.getAttribute('href');
      if (h && h.length <= 40 && !h.startsWith('javascript:')) meta += '->' + h;
    }}
    if (!isFull && inNav && (tag === 'a' || tag === 'button')) {{
      const shortKind = el.id ? '#' + el.id : '';
      navItems.push('@' + n + shortKind + (label ? ' ' + label : meta));
    }} else {{
      const lblPart = label ? (inNav ? ' ' + label : ' ' + JSON.stringify(label)) : '';
      items.push('@' + n + ' ' + kind + meta + lblPart);
    }}
    if (n >= limit) break;
  }}
  if (navItems.length) items.unshift('nav: ' + navItems.join(' | '));
  const contentLines = [];
  const docBody = scopeSel ? root : document.body;
  if (docBody) {{
    const q = isFull
      ? 'h1,h2,h3,h4,p,li,label,[role="status"],[role="alert"],table,span,div'
      : 'h1,[role="status"],[role="alert"],table';
    const blocks = docBody.querySelectorAll(q);
    const seenLine = new Set();
    let totalLen = 0;
    for (const b of blocks) {{
      if (totalLen >= textMax) break;
      const btag = b.tagName.toLowerCase();
      if ((btag === 'div' || btag === 'span') && !b.getAttribute('role') && b.children.length > 0) continue;
      if (b.closest && b.closest('nav')) continue;
      const bcs = getComputedStyle(b);
      if (bcs.display === 'none' || bcs.visibility === 'hidden') continue;
      if (btag === 'table') {{
        const trs = b.querySelectorAll('tr');
        const rows = [];
        const rowLimit = isFull ? 8 : 1;
        for (let i = 0; i < trs.length && i < rowLimit; i++) {{
          const cells = Array.from(trs[i].querySelectorAll('th,td')).map(c => c.innerText.trim().replace(/\s+/g, ' '));
          if (cells.length) rows.push(cells.join('|'));
        }}
        if (rows.length) {{
          const tline = 'table(' + trs.length + 'r): ' + rows.join(' ; ');
          if (!seenLine.has(tline)) {{ seenLine.add(tline); contentLines.push(tline); totalLen += tline.length; }}
        }}
        continue;
      }}
      let txt = (b.innerText || '').trim().replace(/\s+/g, ' ');
      if (!txt || controlTexts.has(txt) || seenLine.has(txt)) continue;
      if (!isFull && txt.length > 100) txt = txt.slice(0, 97) + '...';
      const role = b.getAttribute('role');
      const line = role ? '[' + role + '] ' + txt : (btag.startsWith('h') ? '# ' + txt : txt);
      seenLine.add(txt);
      seenLine.add(line);
      contentLines.push(line);
      totalLen += line.length;
    }}
  }}
  return {{
    url: location.href,
    title: document.title,
    items: items,
    content: contentLines,
  }};
}})({max_refs}, {text_max}, {scope_js}, {full_js})"#,
        );
        let val = self.eval_js(&script)?;
        if let Some(err) = val.get("error").and_then(|v| v.as_str()) {
            return Err(err.to_string());
        }
        let url = val
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let title = val
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let items: Vec<String> = val
            .get("items")
            .and_then(|v| v.as_arr())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let content_lines: Vec<String> = val
            .get("content")
            .and_then(|v| v.as_arr())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();

        if as_json {
            let obj = Json::obj(vec![
                ("url", Json::Str(url.clone())),
                ("title", Json::Str(title.clone())),
                (
                    "refs",
                    Json::Arr(items.iter().cloned().map(Json::Str).collect()),
                ),
                (
                    "content",
                    Json::Arr(content_lines.iter().cloned().map(Json::Str).collect()),
                ),
            ]);
            self.last_snapshot = Some(SnapshotCache {
                url,
                items,
                content_lines,
            });
            return Ok(obj.to_compact());
        }

        if diff_mode {
            if let Some(prev) = &self.last_snapshot {
                let prev_items: HashSet<&str> = prev.items.iter().map(|s| s.as_str()).collect();
                let cur_items: HashSet<&str> = items.iter().map(|s| s.as_str()).collect();
                let prev_content: HashSet<&str> =
                    prev.content_lines.iter().map(|s| s.as_str()).collect();
                let mut out = String::new();
                if prev.url != url {
                    out.push_str(&format!("{url}\n"));
                } else {
                    out.push_str(&format!("diff {url}\n"));
                }
                for it in &items {
                    if !prev_items.contains(it.as_str()) {
                        out.push_str(&format!("+{it}\n"));
                    }
                }
                for it in &prev.items {
                    if !cur_items.contains(it.as_str()) {
                        out.push_str(&format!("-{it}\n"));
                    }
                }
                for c in &content_lines {
                    if !prev_content.contains(c.as_str()) {
                        out.push_str(&format!("+{c}\n"));
                    }
                }
                if out.lines().count() == 1 {
                    out.push_str("(no changes)\n");
                }
                self.last_snapshot = Some(SnapshotCache {
                    url,
                    items,
                    content_lines,
                });
                return Ok(out.trim_end().to_string());
            }
        }

        let mut out = String::new();
        out.push_str(&url);
        if !title.is_empty() {
            out.push_str(&format!(" | {title}"));
        }
        out.push('\n');
        if items.is_empty() {
            out.push_str("refs:none\n");
        } else {
            for it in &items {
                out.push_str(it);
                out.push('\n');
            }
        }
        for c in &content_lines {
            out.push_str(c);
            out.push('\n');
        }
        self.last_snapshot = Some(SnapshotCache {
            url,
            items,
            content_lines,
        });
        Ok(out.trim_end().to_string())
    }

    pub fn console_dump(&mut self) -> Result<String, String> {
        self.pump_events(Duration::from_millis(10));
        if self.console_log.is_empty() {
            return Ok("no console errors or warnings captured".to_string());
        }
        let mut out = String::new();
        for line in self.console_log.iter() {
            out.push_str(line);
            out.push('\n');
        }
        Ok(out.trim_end().to_string())
    }

    pub fn net_dump(&mut self) -> Result<String, String> {
        self.pump_events(Duration::from_millis(10));
        let mut out = String::new();
        for e in self.net_log.iter() {
            let status = if e.failed {
                format!("FAILED({})", e.error_text)
            } else if e.done {
                e.status.to_string()
            } else {
                "pending".to_string()
            };
            out.push_str(&format!("{} {} {} {}\n", e.seq, e.method, status, e.url));
        }
        Ok(out.trim_end().to_string())
    }

    pub fn settle(&mut self, wait_ms: u64) {
        if wait_ms > 0 {
            thread::sleep(Duration::from_millis(wait_ms));
        }
        self.pump_events(Duration::from_millis(10));
    }

    pub fn resolve_js_expr(target: &str) -> String {
        let t = target.trim();
        if let Some(num) = t.strip_prefix('@') {
            if let Ok(idx) = num.parse::<usize>() {
                return format!(
                    "(window.__ocellusRefs && window.__ocellusRefs[{idx}]) || document.querySelector('[data-ocellus-ref=\"{idx}\"]')"
                );
            }
        }
        if let Some(h) = t.strip_prefix('~') {
            let h = h.trim();
            if !h.is_empty() && h.len() <= 16 && h.chars().all(|c| c.is_ascii_hexdigit()) {
                return format!("document.querySelector('[data-ocellus-id=\"{h}\"]')");
            }
        }
        if let Some(txt) = t.strip_prefix("text=") {
            return Self::text_match_expr("*", txt);
        }
        if let Some((tag, txt)) = Self::parse_contains_pseudo(t) {
            return Self::text_match_expr(tag, &txt);
        }
        format!("document.querySelector({})", quote_js(t))
    }

fn parse_contains_pseudo(t: &str) -> Option<(&str, String)> {
    for marker in [":has-text(", ":contains("] {
        if let Some(pos) = t.find(marker) {
            let tag = t[..pos].trim();
            let tag = if tag.is_empty() { "*" } else { tag };
            let rest = &t[pos + marker.len()..];
            let close = rest.rfind(')')?;
            let inner = rest[..close].trim();
            let inner = inner.trim_matches(|c| c == '"' || c == '\'');
            if inner.is_empty() {
                return None;
            }
            return Some((tag, inner.to_string()));
        }
    }
    None
}

fn text_match_expr(tag: &str, want: &str) -> String {
    format!(
        r#"(()=>{{
  const tag={tag}, want={want}, wl=want.toLowerCase();
  let best=null, bestScore=Infinity;
  for(const el of document.querySelectorAll(tag)){{
    const tn=el.tagName.toLowerCase();
    if(tn==='script'||tn==='style'||tn==='noscript') continue;
    let cs;
    try{{cs=getComputedStyle(el);}}catch(e){{continue;}}
    if(cs.display==='none'||cs.visibility==='hidden'||cs.opacity==='0') continue;
    const r=el.getBoundingClientRect();
    if(r.width<=0||r.height<=0) continue;
    const txt=(el.innerText||el.textContent||'').trim();
    if(!txt.toLowerCase().includes(wl)) continue;
    const exact=txt.toLowerCase()===wl?0:1;
    const score=exact*10000+el.children.length;
    if(score<bestScore){{best=el;bestScore=score;}}
  }}
  return best;
}})()"#,
        tag = quote_js(tag),
        want = quote_js(want)
    )
}

    fn re_stamp_refs(&mut self) {
        let _ = self.eval_js(
            r#"(()=>{
  window.__ocellusRefs = Object.create(null);
  document.querySelectorAll('[data-ocellus-ref]').forEach(e=>e.removeAttribute('data-ocellus-ref'));
  const sel='a,button,input,select,textarea,summary,[role="button"],[role="link"],[role="tab"],[role="menuitem"],[role="checkbox"],[role="radio"],[role="switch"],[role="combobox"],[contenteditable="true"]';
  const seen=new Set(); const els=[];
  function ident(el){const parts=[el.tagName.toLowerCase(),el.id||'',el.name||'',el.getAttribute('aria-label')||'',el.getAttribute('placeholder')||'',(el.textContent||'').trim().slice(0,40)];const s=parts.join('|');let h=2166136261>>>0;for(let i=0;i<s.length;i++){h^=s.charCodeAt(i);h=Math.imul(h,16777619)>>>0;}return h.toString(16).padStart(8,'0');}
  function collect(r){if(!r||!r.querySelectorAll)return;for(const e of r.querySelectorAll(sel)){if(!seen.has(e)){seen.add(e);els.push(e);}}for(const e of r.querySelectorAll('*')){if(e.shadowRoot)collect(e.shadowRoot);}}
  collect(document);
  let n=0;
  for(const el of els){
    const tag=el.tagName.toLowerCase(), it=tag==='input'?(el.type||'text').toLowerCase():'';
    if(tag==='input'&&it==='hidden')continue;
    const r=el.getBoundingClientRect(), cs=getComputedStyle(el);
    const vis=r.width>0&&r.height>0&&cs.display!=='none'&&cs.visibility!=='hidden'&&cs.opacity!=='0';
    if(!vis&&!(tag==='input'&&it==='file'))continue;
    n++; el.setAttribute('data-ocellus-ref',String(n)); window.__ocellusRefs[n]=el;
    el.setAttribute('data-ocellus-id',ident(el));
    if(n>=120)break;
  }
  return n;
})()"#,
        );
    }

    fn run_with_ref_retry<F>(&mut self, raw_target: &str, mut op: F) -> Result<String, String>
    where
        F: FnMut(&mut Self, &str) -> Result<String, String>,
    {
        let res = op(self, raw_target);
        match res {
            Ok(v) => Ok(v),
            Err(e) if raw_target.trim().starts_with('@') && e.contains("no element matched") => {
                self.re_stamp_refs();
                op(self, raw_target)
                    .map_err(|e2| format!("{e2}\nrun `ocellus snapshot` for fresh @refs"))
            }
            Err(e) => Err(e),
        }
    }

    pub fn text(&mut self, target: Option<&str>, max_chars: usize) -> Result<String, String> {
        let t = target.unwrap_or("").trim().to_string();
        let res = if t.is_empty() {
            self.eval_js("(document.body?(document.body.innerText||document.body.textContent||''):'')")?
        } else {
            let txt = self.run_with_ref_retry(&t, |drv, tgt| {
                let expr = Self::resolve_js_expr(tgt);
                let val = drv.eval_js(&format!(
                    "(()=>{{const el={expr}; if(!el) return null; return (el.innerText||el.textContent||'').trim();}})()"
                ))?;
                if val == Json::Null {
                    return Err(format!("find {tgt:?}: no element matched"));
                }
                Ok(val.as_str().unwrap_or("").to_string())
            })?;
            Json::Str(txt)
        };
        let s = match res {
            Json::Str(s) => s,
            other => other.to_compact(),
        };
        Ok(compact_whitespace(&s, max_chars))
    }

    pub fn html(&mut self, target: Option<&str>, raw: bool, max_chars: usize) -> Result<String, String> {
        let t = target.unwrap_or("").trim().to_string();
        let out = if t.is_empty() {
            let js = if raw {
                "document.documentElement.outerHTML"
            } else {
                r#"(()=>{const c=document.body.cloneNode(true);c.querySelectorAll('script,style,noscript').forEach(e=>e.remove());c.querySelectorAll('svg').forEach(s=>{s.innerHTML='';});return c.innerHTML.replace(/\s+/g,' ').trim();})()"#
            };
            self.eval_js(js)?
                .as_str()
                .unwrap_or("")
                .to_string()
        } else {
            self.run_with_ref_retry(&t, |drv, tgt| {
                let expr = Self::resolve_js_expr(tgt);
                let js = if raw {
                    format!("(()=>{{const el={expr}; return el?el.outerHTML:null;}})()")
                } else {
                    format!(r#"(()=>{{const el={expr}; if(!el) return null; const c=el.cloneNode(true); c.querySelectorAll('script,style,noscript').forEach(e=>e.remove()); c.querySelectorAll('svg').forEach(s=>s.innerHTML=''); return c.outerHTML.replace(/\s+/g,' ').trim();}})()"#)
                };
                let v = drv.eval_js(&js)?;
                if v == Json::Null {
                    return Err(format!("find {tgt:?}: no element matched"));
                }
                Ok(v.as_str().unwrap_or("").to_string())
            })?
        };
        if out.len() > max_chars {
            Ok(format!("{}…[truncated]", &out[..out.floor_char_boundary(max_chars)]))
        } else {
            Ok(out)
        }
    }

    pub fn click(&mut self, target: &str, human: bool, force: bool, wait_ms: u64) -> Result<String, String> {
        let before_url = self
            .eval_js("location.href")?
            .as_str()
            .unwrap_or("")
            .to_string();
        let before_parts = self.read_live_status_parts();
        let before_alerts = self.collect_alerts();
        let note = self.run_with_ref_retry(target, |drv, tgt| drv.click_once(tgt, human, force))?;
        if wait_ms > 0 {
            thread::sleep(Duration::from_millis(wait_ms));
        } else {
            self.pump_events(Duration::from_millis(10));
        }
        let after_url = self
            .eval_js("location.href")
            .ok()
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_default();
        let after_parts = self.read_live_status_parts();
        let diff_ui = diff_status_parts(&before_parts, &after_parts);
        let new_alerts: Vec<String> = self
            .collect_alerts()
            .into_iter()
            .filter(|a| !before_alerts.contains(a))
            .collect();
        if env_true("OCELLUS_JSON") {
            return Ok(Json::obj(vec![
                ("ok", Json::Bool(true)),
                ("action", Json::Str("click".into())),
                ("target", Json::Str(target.to_string())),
                ("note", Json::Str(note.clone())),
                ("url", Json::Str(after_url.clone())),
                (
                    "alerts",
                    Json::Arr(new_alerts.iter().cloned().map(Json::Str).collect()),
                ),
                ("ui", Json::Str(diff_ui.clone())),
            ])
            .to_compact());
        }
        let mut out = format!("ok click {target}");
        if note != "clicked" {
            out.push_str(&format!(" ({note})"));
        }
        if !after_url.is_empty() && after_url != before_url {
            out.push_str(&format!(" -> {after_url}"));
        }
        if !diff_ui.is_empty() {
            out.push_str(&format!(" | ui={diff_ui:?}"));
        }
        if !new_alerts.is_empty() {
            out.push_str(&format!(" | alert={}", new_alerts.join(" ;; ")));
        }
        Ok(out)
    }

    fn collect_alerts(&mut self) -> Vec<String> {
        self.eval_js(
            r#"(()=>{const sels='[role=alert],[role=status],dialog[open],.toast,.Toast,.notification,.alert,.notyf__toast';const out=[];for(const el of document.querySelectorAll(sels)){const r=el.getBoundingClientRect(),cs=getComputedStyle(el);if(r.width<=0||cs.display==='none'||cs.visibility==='hidden')continue;const t=(el.innerText||'').trim().replace(/\s+/g,' ').slice(0,160);if(t&&!out.includes(t))out.push(t);if(out.length>=3)break;}return out;})()"#,
        )
        .ok()
        .and_then(|v| {
            v.as_arr().map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect()
            })
        })
        .unwrap_or_default()
    }

    fn click_once(&mut self, target: &str, human: bool, force: bool) -> Result<String, String> {
        let expr = Self::resolve_js_expr(target);
        let probe = self.eval_js(&format!(
            r#"(()=>{{
  const el={expr};
  if(!el) return {{found:false}};
  el.scrollIntoView({{block:'center',inline:'center'}});
  const r=el.getBoundingClientRect();
  const cx=r.x+r.width/2, cy=r.y+r.height/2;
  const hit=document.elementFromPoint(cx,cy);
  const direct=!!hit&&(hit===el||el.contains(hit));
  window.__ocellusClick={{n:0,h:null}};
  const h=()=>{{window.__ocellusClick.n++;}};
  document.addEventListener('click',h,true);
  document.addEventListener('mousedown',h,true);
  document.addEventListener('pointerdown',h,true);
  window.__ocellusClick.h=h;
  const vw=window.innerWidth||0, vh=window.innerHeight||0;
  const inVp=cx>=0&&cx<=vw&&cy>=0&&cy<=vh;
  return {{found:true,cx:cx,cy:cy,direct:direct,inVp:inVp}};
}})()"#
        ))?;
        if !probe.get("found").and_then(|v| v.as_bool()).unwrap_or(false) {
            return Err(format!("find {target:?}: no element matched"));
        }
        let cx = probe.get("cx").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let cy = probe.get("cy").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let direct = probe.get("direct").and_then(|v| v.as_bool()).unwrap_or(true);
        let in_vp = probe.get("inVp").and_then(|v| v.as_bool()).unwrap_or(true);
        let forced = force || env_true("OCELLUS_FORCE");
        if !in_vp && !forced {
            return Err(format!(
                "click {target}: element is outside the viewport ({cx},{cy}); scroll or resize first, or pass --force"
            ));
        }
        if !direct {
            if !forced {
                return Err(format!(
                    "click {target}: ref stale or the element is obscured (the element under the pointer is not the target); re-snapshot and retry, or pass --force"
                ));
            }
            self.eval_js(&format!(
                "(()=>{{const el={expr}; if(el) el.click(); const w=window.__ocellusClick; if(w&&w.h){{document.removeEventListener('click',w.h,true);document.removeEventListener('mousedown',w.h,true);document.removeEventListener('pointerdown',w.h,true);}} delete window.__ocellusClick; return true;}})()"
            ))?;
            return Ok("dom-fallback:overlay (forced)".to_string());
        }

        if human || env_true("OCELLUS_HUMAN") {
            self.human_mouse_move(cx, cy)?;
        } else {
            let _ = self.call(
                "Input.dispatchMouseEvent",
                Json::obj(vec![
                    ("type", Json::Str("mouseMoved".to_string())),
                    ("x", Json::Num(cx)),
                    ("y", Json::Num(cy)),
                ]),
            );
        }
        for kind in ["mousePressed", "mouseReleased"] {
            self.call(
                "Input.dispatchMouseEvent",
                Json::obj(vec![
                    ("type", Json::Str(kind.to_string())),
                    ("x", Json::Num(cx)),
                    ("y", Json::Num(cy)),
                    ("button", Json::Str("left".to_string())),
                    ("clickCount", Json::Num(1.0)),
                ]),
            )?;
        }
        let seen = self
            .eval_js(
                "(()=>{const w=window.__ocellusClick;if(!w)return 1;if(w.h){document.removeEventListener('click',w.h,true);document.removeEventListener('mousedown',w.h,true);document.removeEventListener('pointerdown',w.h,true);}const n=w.n;delete window.__ocellusClick;return n;})()",
            )
            .ok()
            .and_then(|v| v.as_i64())
            .unwrap_or(1);
        if seen > 0 {
            Ok("clicked".to_string())
        } else {
            self.eval_js(&format!("(()=>{{const el={expr}; if(!el) return false; el.click(); return true;}})()"))?;
            Ok("dom-fallback".to_string())
        }
    }

    fn human_mouse_move(&mut self, to_x: f64, to_y: f64) -> Result<(), String> {
        if !self.mouse_seen {
            self.mouse_x = self.rng.next_f64() * (self.viewport.width as f64) * 0.3;
            self.mouse_y = (self.viewport.height as f64) * (0.75 + 0.2 * self.rng.next_f64());
            self.mouse_seen = true;
        }
        let dx = to_x - self.mouse_x;
        let dy = to_y - self.mouse_y;
        let len = (dx * dx + dy * dy).sqrt();
        let steps = ((len / 24.0) as usize).clamp(6, 24);
        let side = (self.rng.next_f64() * 2.0 - 1.0) * (len * 0.25).max(24.0);
        let (cx, cy) = if len > 0.0 {
            (
                self.mouse_x + dx * 0.5 - dy / len * side,
                self.mouse_y + dy * 0.5 + dx / len * side,
            )
        } else {
            (self.mouse_x, self.mouse_y)
        };
        for i in 1..=steps {
            let t = i as f64 / steps as f64;
            let ease = 1.0 - (1.0 - t) * (1.0 - t);
            let u = 1.0 - ease;
            let mut x = u * u * self.mouse_x + 2.0 * u * ease * cx + ease * ease * to_x;
            let mut y = u * u * self.mouse_y + 2.0 * u * ease * cy + ease * ease * to_y;
            if i < steps {
                x += (self.rng.next_f64() * 2.0 - 1.0) * 1.5;
                y += (self.rng.next_f64() * 2.0 - 1.0) * 1.5;
            }
            self.call(
                "Input.dispatchMouseEvent",
                Json::obj(vec![
                    ("type", Json::Str("mouseMoved".to_string())),
                    ("x", Json::Num(x)),
                    ("y", Json::Num(y)),
                ]),
            )?;
            thread::sleep(Duration::from_millis(self.rng.range_u64(3, 10)));
        }
        self.mouse_x = to_x;
        self.mouse_y = to_y;
        Ok(())
    }

    pub fn type_text(
        &mut self,
        target: &str,
        text: &str,
        submit: bool,
        human: bool,
        base_dir: Option<&str>,
    ) -> Result<String, String> {
        let t = target.to_string();
        let txt = text.to_string();
        let base = base_dir.map(|s| s.to_string());
        let out = self.run_with_ref_retry(&t, |drv, tgt| {
            drv.type_once(tgt, &txt, submit, human, base.as_deref())
        })?;
        if env_true("OCELLUS_JSON") {
            return Ok(Json::obj(vec![
                ("ok", Json::Bool(true)),
                ("action", Json::Str("type".into())),
                ("target", Json::Str(t.clone())),
                ("chars", Json::Num(text.chars().count() as f64)),
                ("submit", Json::Bool(submit)),
            ])
            .to_compact());
        }
        Ok(out)
    }

    fn type_once(
        &mut self,
        target: &str,
        text: &str,
        submit: bool,
        human: bool,
        base_dir: Option<&str>,
    ) -> Result<String, String> {
        let expr = Self::resolve_js_expr(target);
        let probe = self.eval_js(&format!(
            r#"(()=>{{
  let el={expr};
  if(!el) return {{found:false}};
  const tag=el.tagName.toLowerCase();
  const type=tag==='input'?(el.type||'text').toLowerCase():'';
  if(tag==='input'&&type==='file') return {{found:true,file:true,editable:true}};
  const typable=tag==='textarea'||tag==='input'||el.isContentEditable;
  if(!typable) return {{found:true,tag:tag,type:type,editable:false}};
  let vis=false;
  try{{
    const r=el.getBoundingClientRect(), cs=getComputedStyle(el);
    vis=r.width>0&&r.height>0&&cs.display!=='none'&&cs.visibility!=='hidden'&&cs.opacity!=='0';
  }}catch(e){{vis=true;}}
  let twin=false;
  if(!vis&&(el.id||el.name)){{
    const eid=el.id?window.CSS.escape(el.id):'';
    const ename=el.name?window.CSS.escape(el.name):'';
    const sel2=eid?('input#'+eid+',textarea#'+eid):('input[name="'+ename+'"],textarea[name="'+ename+'"]');
    for(const fr of document.querySelectorAll('iframe')){{
      try{{
        const d=fr.contentDocument; if(!d) continue;
        const c=d.querySelector(sel2); if(!c) continue;
        const tr=c.getBoundingClientRect(), tcs=getComputedStyle(c);
        if(tr.width>0&&tr.height>0&&tcs.display!=='none'&&tcs.visibility!=='hidden'){{
          window.__ocellusTwin=c; el=c; twin=true; break;
        }}
      }}catch(e){{}}
    }}
  }}
  if(!vis&&!twin) return {{found:true,tag:tag,type:type,editable:true,hidden:true,focused:false}};
  el.focus();
  const focused=twin?true:(document.activeElement===el);
  return {{found:true,tag:tag,type:type,editable:true,twin:twin,focused:focused}};
}})()"#
        ))?;
        if !probe.get("found").and_then(|v| v.as_bool()).unwrap_or(false) {
            return Err(format!("find {target:?}: no element matched"));
        }
        if probe.get("file").and_then(|v| v.as_bool()).unwrap_or(false) {
            let mut files = Vec::new();
            for f in text.split_whitespace() {
                let resolved = crate::util::resolve_path_from(base_dir, f)?;
                if !resolved.exists() {
                    return Err(format!("upload file {:?}: not found", f));
                }
                files.push(resolved.to_string_lossy().to_string());
            }
            if files.is_empty() {
                return Err(format!("type into {target:?}: file input requires file paths"));
            }
            return self.upload(Some(target), &files, 0, 3000, None);
        }
        if probe.get("hidden").and_then(|v| v.as_bool()).unwrap_or(false) {
            return Err(format!(
                "type into {target:?}: element is hidden and no visible twin input was found in child frames; snapshot again and target the visible field"
            ));
        }
        let expr = if probe.get("twin").and_then(|v| v.as_bool()).unwrap_or(false) {
            "window.__ocellusTwin".to_string()
        } else {
            expr
        };
        if !probe.get("editable").and_then(|v| v.as_bool()).unwrap_or(false) {
            let tag = probe.get("tag").and_then(|v| v.as_str()).unwrap_or("element");
            return Err(format!("type into {target:?}: <{tag}> is not editable"));
        }
        if !probe.get("focused").and_then(|v| v.as_bool()).unwrap_or(false) {
            return Err(format!("type into {target:?}: element could not take focus"));
        }

        if !text.is_empty() {
            if human || env_true("OCELLUS_HUMAN") {
                self.eval_js(&format!(
                    "(()=>{{const el={expr};el.focus();if(el.tagName==='INPUT'||el.tagName==='TEXTAREA'){{el.value='';}}else{{document.execCommand('selectAll',false,null);document.execCommand('delete',false,null);}}return true;}})()"
                ))?;
                for ch in text.chars() {
                    let body = if ch == '\n' { "\r".to_string() } else { ch.to_string() };
                    self.call(
                        "Input.dispatchKeyEvent",
                        Json::obj(vec![
                            ("type", Json::Str("keyDown".to_string())),
                            ("key", Json::Str(ch.to_string())),
                            ("text", Json::Str(body)),
                        ]),
                    )?;
                    self.call(
                        "Input.dispatchKeyEvent",
                        Json::obj(vec![
                            ("type", Json::Str("keyUp".to_string())),
                            ("key", Json::Str(ch.to_string())),
                        ]),
                    )?;
                    thread::sleep(Duration::from_millis(self.rng.range_u64(20, 65)));
                }
            } else {
                // Fast React/Vue/vanilla-compatible direct input: clear via native setter + Input.insertText
                self.eval_js(&format!(
                    r#"(()=>{{
  const el={expr};
  el.focus();
  if(el.tagName==='INPUT'||el.tagName==='TEXTAREA'){{
    el.value='';
  }} else {{
    document.execCommand('selectAll',false,null);
    document.execCommand('delete',false,null);
  }}
  return true;
}})()"#
                ))?;
                self.call(
                    "Input.insertText",
                    Json::obj(vec![("text", Json::Str(text.to_string()))]),
                )?;
                // Verify text actually landed; fallback to native prototype value setter if needed
                let after = self
                    .eval_js(&format!(
                        "(()=>{{const el={expr};return el?((el.tagName==='INPUT'||el.tagName==='TEXTAREA')?el.value:el.textContent):'';}})()"
                    ))?
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                if after != text {
                    self.eval_js(&format!(
                        r#"(()=>{{
  const el={expr}, v={val};
  if(el.tagName==='INPUT'||el.tagName==='TEXTAREA'){{
    const proto=el.tagName==='TEXTAREA'?HTMLTextAreaElement.prototype:HTMLInputElement.prototype;
    const desc=Object.getOwnPropertyDescriptor(proto,'value');
    if(desc&&desc.set) desc.set.call(el,v); else el.value=v;
  }} else {{
    el.textContent=v;
  }}
  el.dispatchEvent(new Event('input',{{bubbles:true}}));
  el.dispatchEvent(new Event('change',{{bubbles:true}}));
  return true;
}})()"#,
                        val = quote_js(text)
                    ))?;
                }
            }
        }

        let char_len = self
            .eval_js(&format!(
                "(()=>{{const el={expr};const v=el?((el.tagName==='INPUT'||el.tagName==='TEXTAREA')?el.value:el.textContent):'';return v.length;}})()"
            ))?
            .as_i64()
            .unwrap_or(0);

        if submit {
            self.ensure_domains()?;
            self.page_events.clear();
            self.press_key_raw("Enter", "Enter", 13, Some("\r"))?;
            let _ = self.wait_for_event("Page.loadEventFired", Duration::from_secs(5));
        }
        Ok(format!("ok type {target} ({char_len})"))
    }

    fn press_key_raw(&mut self, key: &str, code: &str, vk: i32, text: Option<&str>) -> Result<(), String> {
        let mut down = vec![
            ("type", Json::Str("keyDown".to_string())),
            ("key", Json::Str(key.to_string())),
            ("code", Json::Str(code.to_string())),
            ("windowsVirtualKeyCode", Json::Num(vk as f64)),
            ("nativeVirtualKeyCode", Json::Num(vk as f64)),
        ];
        if let Some(t) = text {
            down.push(("text", Json::Str(t.to_string())));
            down.push(("unmodifiedText", Json::Str(t.to_string())));
        }
        self.call("Input.dispatchKeyEvent", Json::obj(down))?;
        self.call(
            "Input.dispatchKeyEvent",
            Json::obj(vec![
                ("type", Json::Str("keyUp".to_string())),
                ("key", Json::Str(key.to_string())),
                ("code", Json::Str(code.to_string())),
                ("windowsVirtualKeyCode", Json::Num(vk as f64)),
                ("nativeVirtualKeyCode", Json::Num(vk as f64)),
            ]),
        )?;
        Ok(())
    }

    fn read_live_status_parts(&mut self) -> Vec<String> {
        self.eval_js(
            r#"(()=>{
  const parts=[];
  for(const el of document.querySelectorAll('[role="status"],[role="alert"],[aria-live],.status,.alert,.error,.success,#status,#fileLabel')){
    const t=(el.innerText||el.textContent||'').trim().replace(/\s+/g,' ');
    if(t && !parts.includes(t)) parts.push(t.slice(0,160));
  }
  return parts;
})()"#,
        )
        .ok()
        .and_then(|v| {
            v.as_arr().map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect()
            })
        })
        .unwrap_or_default()
    }

    fn read_live_status_text(&mut self) -> String {
        self.read_live_status_parts().join(" | ")
    }

    /// Universal 4-strategy upload with built-in DOM + Network + UI verification.
    pub fn upload(
        &mut self,
        target: Option<&str>,
        files: &[String],
        wait_ms: u64,
        timeout_ms: u64,
        submit_target: Option<&str>,
    ) -> Result<String, String> {
        self.ensure_domains()?;
        let pre_parts = self.read_live_status_parts();
        let net_mark = self.net_seq;
        self.file_choosers.clear();

        let total_bytes: u64 = files
            .iter()
            .filter_map(|f| fs::metadata(f).ok().map(|m| m.len()))
            .sum();
        let file_names: Vec<String> = files
            .iter()
            .map(|f| {
                Path::new(f)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(f)
                    .to_string()
            })
            .collect();

        let chosen_desc: String;
        let mut attached_input_expr: Option<String> = None;

        // Determine target expression
        let resolved_target = match target {
            Some(t) if !t.trim().is_empty() && t.trim() != "auto" => Some(t.trim().to_string()),
            _ => None,
        };

        if let Some(ref tgt) = resolved_target {
            if tgt.starts_with('@') {
                // Ensure @ref resolves, re-stamp if needed
                let expr = Self::resolve_js_expr(tgt);
                let found = self
                    .eval_js(&format!("!!({expr})"))?
                    .as_bool()
                    .unwrap_or(false);
                if !found {
                    self.re_stamp_refs();
                }
            }
            let expr = Self::resolve_js_expr(tgt);
            let probe = self.eval_js(&format!(
                r#"(()=>{{
  const el={expr};
  if(!el) return {{found:false}};
  const tag=el.tagName.toLowerCase();
  const itype=tag==='input'?(el.type||'text').toLowerCase():'';
  if(tag==='input'&&itype==='file') return {{found:true,kind:'file_input'}};
  if(tag==='label'&&el.control&&el.control.tagName==='INPUT'&&el.control.type==='file'){{
    window.__ocellusUploadCtrl=el.control;
    return {{found:true,kind:'label_for_file'}};
  }}
  if(tag==='label'&&el.htmlFor){{
    const c=document.getElementById(el.htmlFor);
    if(c&&c.tagName==='INPUT'&&c.type==='file'){{
      window.__ocellusUploadCtrl=c;
      return {{found:true,kind:'label_for_file'}};
    }}
  }}
  return {{found:true,kind:'trigger',tag:tag}};
}})()"#
            ))?;
            if !probe.get("found").and_then(|v| v.as_bool()).unwrap_or(false) {
                return Err(format!("upload {tgt:?}: no element matched"));
            }
            let kind = probe.get("kind").and_then(|v| v.as_str()).unwrap_or("trigger");
            match kind {
                "file_input" => {
                    self.attach_files_to_js_expr(&expr, files)?;
                    attached_input_expr = Some(expr);
                    chosen_desc = tgt.clone();
                }
                "label_for_file" => {
                    let ctrl_expr = "window.__ocellusUploadCtrl".to_string();
                    self.attach_files_to_js_expr(&ctrl_expr, files)?;
                    attached_input_expr = Some(ctrl_expr);
                    chosen_desc = format!("{tgt}->input[file]");
                }
                _ => {
                    // Strategy 3: Arm FileChooser interception and click the trigger button/element!
                    self.call(
                        "Page.setInterceptFileChooserDialog",
                        Json::obj(vec![("enabled", Json::Bool(true))]),
                    )?;
                    let click_res = self.click_once(tgt, false, env_true("OCELLUS_FORCE"));
                    // Wait for Page.fileChooserOpened up to 800ms
                    let fc_deadline = Instant::now() + Duration::from_millis(800);
                    while self.file_choosers.is_empty() && Instant::now() < fc_deadline {
                        self.pump_events(Duration::from_millis(25));
                    }
                    let _ = self.call(
                        "Page.setInterceptFileChooserDialog",
                        Json::obj(vec![("enabled", Json::Bool(false))]),
                    );
                    if let Err(e) = click_res {
                        return Err(format!("upload click {tgt:?}: {e}"));
                    }
                    if let Some(fc) = self.file_choosers.pop_front() {
                        if let Some(bnid) = fc.backend_node_id {
                            let file_json = Json::Arr(
                                files.iter().map(|s| Json::Str(s.clone())).collect(),
                            );
                            self.call(
                                "DOM.setFileInputFiles",
                                Json::obj(vec![
                                    ("files", file_json),
                                    ("backendNodeId", Json::Num(bnid as f64)),
                                ]),
                            )?;
                            // Also resolve backendNodeId to dispatch change event if needed (usually setFileInputFiles fires change, verify/ensure via DOM.resolveNode)
                            if let Ok(resolved) = self.call(
                                "DOM.resolveNode",
                                Json::obj(vec![("backendNodeId", Json::Num(bnid as f64))]),
                            ) {
                                if let Some(oid) = resolved
                                    .get_path(&["object", "objectId"])
                                    .and_then(|v| v.as_str())
                                {
                                    let _ = self.call(
                                        "Runtime.callFunctionOn",
                                        Json::obj(vec![
                                            ("objectId", Json::Str(oid.to_string())),
                                            (
                                                "functionDeclaration",
                                                Json::Str("function(){if(!this.files||!this.files.length)return 0;return this.files.length;}".to_string()),
                                            ),
                                            ("returnByValue", Json::Bool(true)),
                                        ]),
                                    );
                                }
                            }
                            chosen_desc = tgt.clone();
                        } else {
                            let file_json = Json::Arr(
                                files.iter().map(|s| Json::Str(s.clone())).collect(),
                            );
                            self.call(
                                "Page.handleFileChooser",
                                Json::obj(vec![
                                    ("action", Json::Str("accept".to_string())),
                                    ("files", file_json),
                                ]),
                            )?;
                            chosen_desc = tgt.clone();
                        }
                    } else {
                        // Fallback: check descendant or enclosing form input[type=file]
                        let found_rel = self
                            .eval_js(&format!(
                                r#"(()=>{{
  const el={expr};
  let inp=el.querySelector('input[type="file"]');
  if(!inp && el.form) inp=el.form.querySelector('input[type="file"]');
  if(!inp && el.parentElement) inp=el.parentElement.querySelector('input[type="file"]');
  if(!inp) return false;
  window.__ocellusUploadCtrl=inp;
  return true;
}})()"#
                            ))?
                            .as_bool()
                            .unwrap_or(false);
                        if found_rel {
                            let ctrl_expr = "window.__ocellusUploadCtrl".to_string();
                            self.attach_files_to_js_expr(&ctrl_expr, files)?;
                            attached_input_expr = Some(ctrl_expr);
                            chosen_desc = format!("{tgt}->nearby-input[file]");
                        } else {
                            return Err(format!(
                                "upload {tgt:?}: element is not a file input and clicking it did not open a file chooser"
                            ));
                        }
                    }
                }
            }
        } else {
            // Auto-discover input[type=file] across main document + Shadow DOM
            let found = self
                .eval_js(
                    r#"(()=>{
  const list=[];
  function scan(r){
    if(!r||!r.querySelectorAll) return;
    for(const el of r.querySelectorAll('input[type="file"]')) list.push(el);
    for(const el of r.querySelectorAll('*')) if(el.shadowRoot) scan(el.shadowRoot);
  }
  scan(document);
  if(!list.length) return false;
  // Prefer visible input, else first input
  let pick=list.find(e=>{const r=e.getBoundingClientRect();return r.width>0&&r.height>0;})||list[0];
  window.__ocellusUploadCtrl=pick;
  return true;
})()"#,
                )?
                .as_bool()
                .unwrap_or(false);
            if !found {
                return Err("upload: no <input type=\"file\"> found on page (pass a button/dropzone @ref or selector)".to_string());
            }
            let ctrl_expr = "window.__ocellusUploadCtrl".to_string();
            self.attach_files_to_js_expr(&ctrl_expr, files)?;
            attached_input_expr = Some(ctrl_expr);
            chosen_desc = "auto:input[file]".to_string();
        }

        // Verify DOM attachment when we have an input reference
        let mut dom_files_count: i64 = -1;
        if let Some(ref inp_expr) = attached_input_expr {
            let check = self.eval_js(&format!(
                "(()=>{{const el={inp_expr};if(!el||!el.files)return -1;return el.files.length;}})()"
            ))?;
            dom_files_count = check.as_i64().unwrap_or(-1);
            if dom_files_count == 0 {
                return Err(format!("upload verification failed: {chosen_desc} has 0 attached files"));
            }
        }

        // Optional immediate submit
        if let Some(sub) = submit_target {
            self.click_once(sub, false, env_true("OCELLUS_FORCE"))?;
        }

        // Smart settle: wait_ms if specified, else pump briefly for triggered fetch/XHR uploads or DOM updates
        if wait_ms > 0 {
            thread::sleep(Duration::from_millis(wait_ms));
            self.pump_events(Duration::from_millis(20));
        } else {
            self.pump_events(Duration::from_millis(35));
            let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(500));
            loop {
                let pending_upload = self.net_log.iter().any(|e| {
                    e.seq > net_mark
                        && !e.done
                        && (e.method == "POST" || e.method == "PUT" || e.method == "PATCH")
                });
                if !pending_upload || Instant::now() >= deadline {
                    break;
                }
                self.pump_events(Duration::from_millis(25));
            }
        }

        // Check network results triggered after upload
        let mut net_summary = String::new();
        for e in self.net_log.iter().rev() {
            if e.seq <= net_mark {
                break;
            }
            if e.method == "POST" || e.method == "PUT" || e.method == "PATCH" {
                if e.failed {
                    return Err(format!(
                        "upload network failure: {} {} ({})",
                        e.method, e.url, e.error_text
                    ));
                }
                if e.status >= 400 {
                    return Err(format!(
                        "upload server error: {} {} returned HTTP {}",
                        e.method, e.url, e.status
                    ));
                }
                if e.status > 0 {
                    let short_path = e
                        .url
                        .split_once("://")
                        .and_then(|(_, r)| r.find('/').map(|i| &r[i..]))
                        .unwrap_or(&e.url);
                    net_summary = format!("{} {} {}", e.method, short_path, e.status);
                    break;
                }
            }
        }

        let post_parts = self.read_live_status_parts();
        let diff_ui = diff_status_parts(&pre_parts, &post_parts);
        let mut out = format!(
            "ok upload {} ({}) -> {}",
            file_names.join(","),
            human_bytes(total_bytes),
            chosen_desc
        );
        if dom_files_count > 0 && net_summary.is_empty() && diff_ui.is_empty() {
            out.push_str(&format!(" | files={dom_files_count}"));
        }
        if !net_summary.is_empty() {
            out.push_str(&format!(" | {net_summary}"));
        }
        if !diff_ui.is_empty() {
            // Keep most specific final status line concise
            let last = diff_ui.rsplit(" | ").next().unwrap_or(&diff_ui);
            out.push_str(&format!(" | ui={:?}", last));
        } else {
            let name_found = self
                .eval_js(&format!(
                    "document.body ? document.body.innerText.includes({}) : false",
                    quote_js(&file_names[0])
                ))
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if name_found {
                out.push_str(" | dom=ok");
            }
        }
        Ok(out)
    }

    fn attach_files_to_js_expr(&mut self, expr: &str, files: &[String]) -> Result<(), String> {
        let sid = self.session_id.clone();
        let remote = self.eval_raw(&sid, None, expr, false)?;
        let object_id = remote
            .get("objectId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "could not resolve DOM node for file input".to_string())?
            .to_string();
        let file_json = Json::Arr(files.iter().map(|s| Json::Str(s.clone())).collect());
        self.call(
            "DOM.setFileInputFiles",
            Json::obj(vec![
                ("files", file_json),
                ("objectId", Json::Str(object_id)),
            ]),
        )?;
        // Ensure input & change events fire cleanly for React/Vue/custom listeners
        let _ = self.eval_js(&format!(
            "(()=>{{const el={expr};if(!el)return false;el.dispatchEvent(new Event('input',{{bubbles:true,composed:true}}));el.dispatchEvent(new Event('change',{{bubbles:true,composed:true}}));return el.files?el.files.length:0;}})()"
        ));
        Ok(())
    }

    pub fn verify(
        &mut self,
        kind: &str,
        expected: &str,
        timeout_ms: u64,
        negate: bool,
    ) -> Result<String, String> {
        let timeout = Duration::from_millis(if timeout_ms == 0 { 5000 } else { timeout_ms });
        let deadline = Instant::now() + timeout;
        loop {
            let matched = match kind {
                "text" => self
                    .eval_js(&format!(
                        "document.body ? (document.body.innerText||'').includes({}) : false",
                        quote_js(expected)
                    ))
                    .ok()
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                "url" => self
                    .eval_js("location.href")
                    .ok()
                    .and_then(|v| v.as_str().map(|u| u.contains(expected)))
                    .unwrap_or(false),
                "selector" => {
                    let expr = Self::resolve_js_expr(expected);
                    self.eval_js(&format!(
                        "(()=>{{const e={expr};if(!e)return false;const r=e.getBoundingClientRect(),cs=getComputedStyle(e);return r.width>0&&r.height>0&&cs.display!=='none'&&cs.visibility!=='hidden';}})()"
                    ))
                    .ok()
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                }
                "file" => {
                    let fname = Path::new(expected)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(expected);
                    self.eval_js(&format!(
                        r#"(()=>{{
  const name={q};
  for(const i of document.querySelectorAll('input[type="file"]')){{
    if(i.files) for(const f of i.files) if(f.name===name && f.size>0) return true;
  }}
  return document.body ? (document.body.innerText||'').includes(name) : false;
}})()"#,
                        q = quote_js(fname)
                    ))
                    .ok()
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                }
                "status" => {
                    let want: i32 = expected.parse().unwrap_or(200);
                    self.last_status == want
                        || self.net_log.iter().any(|e| e.status == want)
                }
                other => return Err(format!("unknown verify kind {other:?} (use: text, selector, url, file, status)")),
            };
            let ok = if negate { !matched } else { matched };
            if ok {
                return Ok(format!(
                    "ok {}{} {:?}",
                    if negate { "not " } else { "" },
                    kind,
                    expected
                ));
            }
            if Instant::now() >= deadline {
                let ui = self.read_live_status_text();
                return Err(format!(
                    "verify {}{} {:?} timed out after {}ms (ui={:?})",
                    if negate { "not " } else { "" },
                    kind,
                    expected,
                    timeout.as_millis(),
                    ui
                ));
            }
            self.pump_events(Duration::from_millis(25));
        }
    }

    pub fn scroll(&mut self, spec: &str, amount: i32) -> Result<String, String> {
        let amt = if amount <= 0 { 600 } else { amount };
        let expr = match spec.to_ascii_lowercase().as_str() {
            "down" => format!("(()=>{{window.scrollBy(0,{amt});return Math.round(window.scrollY);}})()"),
            "up" => format!("(()=>{{window.scrollBy(0,-{amt});return Math.round(window.scrollY);}})()"),
            "top" => "(()=>{window.scrollTo(0,0);return Math.round(window.scrollY);})()".to_string(),
            "bottom" => "(()=>{window.scrollTo(0,document.documentElement.scrollHeight);return Math.round(window.scrollY);})()".to_string(),
            _ => {
                let sel = Self::resolve_js_expr(spec);
                format!("(()=>{{const el={sel};if(!el)return null;el.scrollIntoView({{block:'center',inline:'center'}});return Math.round(window.scrollY);}})()")
            }
        };
        let v = self.eval_js(&expr)?;
        if v == Json::Null {
            return Err(format!("scroll: no element matched {spec:?}"));
        }
        Ok(format!("ok scroll y={}", v.as_i64().unwrap_or(0)))
    }

    pub fn hover(&mut self, target: &str, human: bool) -> Result<String, String> {
        let expr = Self::resolve_js_expr(target);
        let probe = self.eval_js(&format!(
            "(()=>{{const el={expr};if(!el)return {{found:false}};el.scrollIntoView({{block:'center',inline:'center'}});const r=el.getBoundingClientRect();return {{found:true,cx:r.x+r.width/2,cy:r.y+r.height/2}};}})()"
        ))?;
        if !probe.get("found").and_then(|v| v.as_bool()).unwrap_or(false) {
            return Err(format!("find {target:?}: no element matched"));
        }
        let cx = probe.get("cx").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let cy = probe.get("cy").and_then(|v| v.as_f64()).unwrap_or(0.0);
        if human || env_true("OCELLUS_HUMAN") {
            self.human_mouse_move(cx, cy)?;
        } else {
            self.call(
                "Input.dispatchMouseEvent",
                Json::obj(vec![
                    ("type", Json::Str("mouseMoved".to_string())),
                    ("x", Json::Num(cx)),
                    ("y", Json::Num(cy)),
                ]),
            )?;
        }
        let _ = self.eval_js(&format!(
            "(()=>{{const el={expr};if(!el)return false;['mouseover','mouseenter','mousemove'].forEach(k=>el.dispatchEvent(new MouseEvent(k,{{bubbles:k!=='mouseenter',cancelable:true,view:window}})));return true;}})()"
        ));
        if env_true("OCELLUS_JSON") {
            return Ok(Json::obj(vec![
                ("ok", Json::Bool(true)),
                ("action", Json::Str("hover".into())),
                ("target", Json::Str(target.to_string())),
            ])
            .to_compact());
        }
        Ok(format!("ok hover {target}"))
    }

    pub fn select_option(&mut self, target: &str, value: &str) -> Result<String, String> {
        let tgt = target.to_string();
        let val = value.to_string();
        self.run_with_ref_retry(&tgt, |drv, t| {
            let expr = Self::resolve_js_expr(t);
            let res = drv.eval_js(&format!(
                r#"(()=>{{
  const el={expr};
  if(!el) return {{found:false}};
  if(el.tagName!=='SELECT') return {{found:true,notSelect:true,tag:el.tagName.toLowerCase()}};
  const want={want}, wl=want.toLowerCase();
  let pick=-1;
  for(let i=0;i<el.options.length;i++){{
    const o=el.options[i], v=o.value||'', txt=(o.textContent||'').trim();
    if(v===want||txt===want||v.toLowerCase()===wl||txt.toLowerCase()===wl){{pick=i;break;}}
  }}
  if(pick<0){{
    for(let i=0;i<el.options.length;i++){{
      const o=el.options[i], v=o.value||'', txt=(o.textContent||'').trim();
      if(v.toLowerCase().startsWith(wl)||txt.toLowerCase().startsWith(wl)){{pick=i;break;}}
    }}
  }}
  if(pick<0) return {{found:true,matched:false}};
  el.selectedIndex=pick;
  el.dispatchEvent(new Event('input',{{bubbles:true}}));
  el.dispatchEvent(new Event('change',{{bubbles:true}}));
  return {{found:true,matched:true,label:(el.options[pick].textContent||'').trim()}};
}})()"#,
                want = quote_js(&val)
            ))?;
            if !res.get("found").and_then(|v| v.as_bool()).unwrap_or(false) {
                return Err(format!("find {t:?}: no element matched"));
            }
            if res.get("notSelect").and_then(|v| v.as_bool()).unwrap_or(false) {
                let tag = res.get("tag").and_then(|v| v.as_str()).unwrap_or("element");
                return Err(format!("select {t:?}: <{tag}> is not a <select>"));
            }
            if !res.get("matched").and_then(|v| v.as_bool()).unwrap_or(false) {
                return Err(format!("select {t:?}: no option matched {val:?}"));
            }
            let lbl = res.get("label").and_then(|v| v.as_str()).unwrap_or(&val);
            if env_true("OCELLUS_JSON") {
                return Ok(Json::obj(vec![
                    ("ok", Json::Bool(true)),
                    ("action", Json::Str("select".into())),
                    ("target", Json::Str(t.to_string())),
                    ("value", Json::Str(val.clone())),
                    ("label", Json::Str(lbl.to_string())),
                ])
                .to_compact());
            }
            Ok(format!("ok select {lbl}"))
        })
    }

    pub fn press(&mut self, key_name: &str, to_sel: Option<&str>) -> Result<String, String> {
        let (key, code, vk, txt): (&str, &str, i32, Option<&str>) =
            match key_name.trim().to_ascii_lowercase().as_str() {
                "enter" => ("Enter", "Enter", 13, Some("\r")),
                "escape" | "esc" => ("Escape", "Escape", 27, None),
                "tab" => ("Tab", "Tab", 9, None),
                "arrowup" | "up" => ("ArrowUp", "ArrowUp", 38, None),
                "arrowdown" | "down" => ("ArrowDown", "ArrowDown", 40, None),
                "arrowleft" | "left" => ("ArrowLeft", "ArrowLeft", 37, None),
                "arrowright" | "right" => ("ArrowRight", "ArrowRight", 39, None),
                "pageup" => ("PageUp", "PageUp", 33, None),
                "pagedown" => ("PageDown", "PageDown", 34, None),
                "home" => ("Home", "Home", 36, None),
                "end" => ("End", "End", 35, None),
                "backspace" => ("Backspace", "Backspace", 8, None),
                "delete" => ("Delete", "Delete", 46, None),
                "space" => (" ", "Space", 32, Some(" ")),
                other => return Err(format!("unknown key {other:?}")),
            };
        if let Some(sel) = to_sel {
            if !sel.trim().is_empty() {
                let expr = Self::resolve_js_expr(sel);
                let ok = self
                    .eval_js(&format!("(()=>{{const e={expr};if(!e)return false;e.focus();return true;}})()"))?
                    .as_bool()
                    .unwrap_or(false);
                if !ok {
                    return Err(format!("find {sel:?}: no element matched"));
                }
            }
        }
        self.press_key_raw(key, code, vk, txt)?;
        if env_true("OCELLUS_JSON") {
            return Ok(Json::obj(vec![
                ("ok", Json::Bool(true)),
                ("action", Json::Str("press".into())),
                ("key", Json::Str(key.to_string())),
            ])
            .to_compact());
        }
        Ok(format!("ok press {key}"))
    }

    pub fn wait_for(&mut self, target: &str, timeout_ms: u64, hidden: bool) -> Result<String, String> {
        let timeout = Duration::from_millis(if timeout_ms == 0 { 10_000 } else { timeout_ms });
        let deadline = Instant::now() + timeout;
        let expr = Self::resolve_js_expr(target);
        let probe = format!(
            "(()=>{{const e={expr};if(!e)return {{p:false,v:false}};const r=e.getBoundingClientRect(),cs=getComputedStyle(e);return {{p:true,v:r.width>0&&r.height>0&&cs.visibility!=='hidden'&&cs.display!=='none'}};}})()"
        );
        loop {
            let st = self.eval_js(&probe)?;
            let present = st.get("p").and_then(|v| v.as_bool()).unwrap_or(false);
            let visible = st.get("v").and_then(|v| v.as_bool()).unwrap_or(false);
            if !hidden && present && visible {
                return Ok(format!("ok wait {target} visible"));
            }
            if hidden && (!present || !visible) {
                return Ok(format!("ok wait {target} {}", if present { "hidden" } else { "gone" }));
            }
            if Instant::now() >= deadline {
                return Err(format!("wait timed out for {target:?}"));
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    pub fn click_at(&mut self, x: f64, y: f64) -> Result<String, String> {
        for kind in ["mouseMoved", "mousePressed", "mouseReleased"] {
            let mut fields = vec![
                ("type", Json::Str(kind.to_string())),
                ("x", Json::Num(x)),
                ("y", Json::Num(y)),
            ];
            if kind != "mouseMoved" {
                fields.push(("button", Json::Str("left".to_string())));
                fields.push(("clickCount", Json::Num(1.0)));
            }
            self.call("Input.dispatchMouseEvent", Json::obj(fields))?;
        }
        Ok(format!("ok clickat ({},{})", x as i64, y as i64))
    }

    pub fn locate(&mut self, x: f64, y: f64) -> Result<String, String> {
        let v = self.eval_js(&format!(
            "(()=>{{const el=document.elementFromPoint({},{});if(!el)return {{found:false}};const r=el.getBoundingClientRect();return {{found:true,tag:el.tagName.toLowerCase(),id:el.id||'',text:(el.textContent||'').trim().slice(0,80),rect:{{x:r.x,y:r.y,w:r.width,h:r.height}}}};}})()",
            x as i64, y as i64
        ))?;
        Ok(v.to_compact())
    }

    pub fn extract(&mut self, links: bool, tables: bool, fmt: &str) -> Result<String, String> {
        let mut out = Vec::new();
        if links {
            let v = self.eval_js(
                r#"(()=>{const seen=new Set(),out=[];for(const a of document.querySelectorAll('a[href]')){if(out.length>=300)break;const h=a.href||'';if(!h||h.startsWith('javascript:'))continue;const t=(a.textContent||'').trim().replace(/\s+/g,' ');const k=h+'|'+t;if(seen.has(k))continue;seen.add(k);out.push({text:t,href:h});}return out;})()"#,
            )?;
            let arr = v.as_arr().unwrap_or(&[]);
            match fmt {
                "csv" => {
                    let mut s = String::from("text,href\n");
                    for item in arr {
                        let t = item.get("text").and_then(|x| x.as_str()).unwrap_or("");
                        let h = item.get("href").and_then(|x| x.as_str()).unwrap_or("");
                        s.push_str(&format!("{},{}\n", csv_cell(t), csv_cell(h)));
                    }
                    out.push(s.trim_end().to_string());
                }
                "json" => out.push(v.to_compact()),
                _ => {
                    let lines: Vec<String> = arr
                        .iter()
                        .map(|item| {
                            let t = item.get("text").and_then(|x| x.as_str()).unwrap_or("");
                            let h = item.get("href").and_then(|x| x.as_str()).unwrap_or("");
                            format!("- [{}]({})", if t.is_empty() { h } else { t }, h)
                        })
                        .collect();
                    out.push(lines.join("\n"));
                }
            }
        }
        if tables {
            let v = self.eval_js(
                r#"(()=>{const out=[];for(const t of document.querySelectorAll('table')){if(out.length>=30)break;const trs=t.querySelectorAll('tr');if(!trs.length)continue;let headers=[],start=0;const f=trs[0].querySelectorAll('th,td');if(trs[0].querySelector('th')){start=1;headers=Array.from(f).map(c=>(c.textContent||'').trim().replace(/\s+/g,' '));}const rows=[];for(let i=start;i<trs.length&&rows.length<500;i++)rows.push(Array.from(trs[i].querySelectorAll('th,td')).map(c=>(c.textContent||'').trim().replace(/\s+/g,' ')));if(rows.length)out.push({headers,rows});}return out;})()"#,
            )?;
            let arr = v.as_arr().unwrap_or(&[]);
            match fmt {
                "csv" => {
                    let mut s = String::new();
                    for t in arr {
                        if let Some(hs) = t.get("headers").and_then(|x| x.as_arr()) {
                            if !hs.is_empty() {
                                let row: Vec<String> = hs
                                    .iter()
                                    .map(|c| csv_cell(c.as_str().unwrap_or("")))
                                    .collect();
                                s.push_str(&row.join(","));
                                s.push('\n');
                            }
                        }
                        if let Some(rs) = t.get("rows").and_then(|x| x.as_arr()) {
                            for r in rs {
                                if let Some(cs) = r.as_arr() {
                                    let row: Vec<String> = cs
                                        .iter()
                                        .map(|c| csv_cell(c.as_str().unwrap_or("")))
                                        .collect();
                                    s.push_str(&row.join(","));
                                    s.push('\n');
                                }
                            }
                        }
                    }
                    out.push(s.trim_end().to_string());
                }
                "json" => out.push(v.to_compact()),
                _ => {
                    let mut s = String::new();
                    for t in arr {
                        let hs: Vec<String> = t
                            .get("headers")
                            .and_then(|x| x.as_arr())
                            .map(|a| {
                                a.iter()
                                    .map(|c| c.as_str().unwrap_or("").to_string())
                                    .collect()
                            })
                            .unwrap_or_default();
                        if !hs.is_empty() {
                            s.push_str(&format!("| {} |\n", hs.join(" | ")));
                            s.push_str(&format!("|{}|\n", vec![" --- "; hs.len()].join("|")));
                        }
                        if let Some(rs) = t.get("rows").and_then(|x| x.as_arr()) {
                            for r in rs {
                                if let Some(cs) = r.as_arr() {
                                    let row: Vec<&str> =
                                        cs.iter().map(|c| c.as_str().unwrap_or("")).collect();
                                    s.push_str(&format!("| {} |\n", row.join(" | ")));
                                }
                            }
                        }
                    }
                    out.push(s.trim_end().to_string());
                }
            }
        }
        Ok(out.join("\n"))
    }

    pub fn screenshot(
        &mut self,
        path: &Path,
        full_page: bool,
        selector: Option<&str>,
    ) -> Result<String, String> {
        let mut fields = vec![
            ("format", Json::Str("png".to_string())),
            ("fromSurface", Json::Bool(true)),
        ];
        if let Some(sel) = selector {
            if !sel.trim().is_empty() {
                let expr = Self::resolve_js_expr(sel);
                let box_v = self.eval_js(&format!(
                    "(()=>{{const el={expr};if(!el)return null;el.scrollIntoView({{block:'center',inline:'center'}});const r=el.getBoundingClientRect();return {{x:r.x+scrollX,y:r.y+scrollY,w:r.width,h:r.height}};}})()"
                ))?;
                if box_v == Json::Null {
                    return Err(format!("find {sel:?}: no element matched"));
                }
                fields.push((
                    "clip",
                    Json::obj(vec![
                        ("x", Json::Num(box_v.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0))),
                        ("y", Json::Num(box_v.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0))),
                        ("width", Json::Num(box_v.get("w").and_then(|v| v.as_f64()).unwrap_or(1.0))),
                        ("height", Json::Num(box_v.get("h").and_then(|v| v.as_f64()).unwrap_or(1.0))),
                        ("scale", Json::Num(1.0)),
                    ]),
                ));
                fields.push(("captureBeyondViewport", Json::Bool(true)));
            }
        } else if full_page {
            let metrics = self.call("Page.getLayoutMetrics", Json::Obj(vec![]))?;
            if let Some(cs) = metrics.get("cssContentSize") {
                fields.push((
                    "clip",
                    Json::obj(vec![
                        ("x", Json::Num(0.0)),
                        ("y", Json::Num(0.0)),
                        ("width", Json::Num(cs.get("width").and_then(|v| v.as_f64()).unwrap_or(1280.0))),
                        ("height", Json::Num(cs.get("height").and_then(|v| v.as_f64()).unwrap_or(800.0))),
                        ("scale", Json::Num(1.0)),
                    ]),
                ));
                fields.push(("captureBeyondViewport", Json::Bool(true)));
            }
        }
        let res = self.call("Page.captureScreenshot", Json::obj(fields))?;
        let b64 = res
            .get("data")
            .and_then(|v| v.as_str())
            .ok_or("captureScreenshot returned no image")?;
        let bytes = base64_decode(b64)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create dir: {e}"))?;
        }
        fs::write(path, &bytes).map_err(|e| format!("write screenshot: {e}"))?;
        Ok(format!(
            "ok shot {} ({}, {})",
            path.display(),
            human_bytes(bytes.len() as u64),
            self.viewport.label()
        ))
    }

    pub fn download(
        &mut self,
        selector: Option<&str>,
        url: Option<&str>,
        dir: &Path,
    ) -> Result<String, String> {
        fs::create_dir_all(dir).map_err(|e| format!("create download dir: {e}"))?;
        let mut before = HashSet::new();
        if let Ok(entries) = fs::read_dir(dir) {
            for e in entries.flatten() {
                before.insert(e.file_name().to_string_lossy().to_string());
            }
        }
        let dl_params = Json::obj(vec![
            ("behavior", Json::Str("allow".to_string())),
            ("downloadPath", Json::Str(dir.to_string_lossy().to_string())),
            ("eventsEnabled", Json::Bool(true)),
        ]);
        if self.call("Browser.setDownloadBehavior", dl_params.clone()).is_err() {
            self.call("Page.setDownloadBehavior", dl_params)?;
        }
        if let Some(u) = url {
            let _ = self.navigate(u);
        } else if let Some(sel) = selector {
            self.click_once(sel, false, env_true("OCELLUS_FORCE"))?;
        }
        let deadline = Instant::now() + Duration::from_secs(45);
        let mut last_name = String::new();
        let mut last_size: u64 = 0;
        let mut stable = 0;
        while Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
            let Ok(entries) = fs::read_dir(dir) else {
                continue;
            };
            let mut newest: Option<(String, u64)> = None;
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if before.contains(&name) || name.ends_with(".crdownload") {
                    continue;
                }
                if let Ok(meta) = e.metadata() {
                    if !meta.is_dir() {
                        newest = Some((name, meta.len()));
                    }
                }
            }
            if let Some((name, sz)) = newest {
                if name == last_name && sz == last_size && sz > 0 {
                    stable += 1;
                    if stable >= 3 {
                        let full = dir.join(&name);
                        return Ok(format!("ok download {} ({})", full.display(), human_bytes(sz)));
                    }
                } else {
                    last_name = name;
                    last_size = sz;
                    stable = 0;
                }
            }
        }
        Err("download timed out after 45s".to_string())
    }

    pub fn list_frames(&mut self) -> Result<String, String> {
        self.ensure_domains()?;
        let tree = self.call("Page.getFrameTree", Json::Obj(vec![]))?;
        let mut flat = Vec::new();
        fn walk(node: &Json, out: &mut Vec<Json>) {
            if let Some(f) = node.get("frame") {
                let idx = out.len();
                let id = f.get("id").and_then(|v| v.as_str()).unwrap_or("");
                let name = f.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let url = f.get("url").and_then(|v| v.as_str()).unwrap_or("");
                out.push(Json::obj(vec![
                    ("index", Json::Num(idx as f64)),
                    ("id", Json::Str(id.to_string())),
                    ("name", Json::Str(name.to_string())),
                    ("url", Json::Str(url.to_string())),
                ]));
            }
            if let Some(children) = node.get("childFrames").and_then(|v| v.as_arr()) {
                for ch in children {
                    walk(ch, out);
                }
            }
        }
        if let Some(ft) = tree.get("frameTree") {
            walk(ft, &mut flat);
        }
        Ok(Json::Arr(flat).to_compact())
    }

    pub fn frame_action(
        &mut self,
        frame_spec: &str,
        action: &str,
        args: &[String],
    ) -> Result<String, String> {
        self.ensure_domains()?;
        let frames_json = self.list_frames()?;
        let frames = json::parse(&frames_json)?;
        let arr = frames.as_arr().ok_or("no frames")?;
        let spec = frame_spec.trim();
        let spec = spec.strip_prefix('#').unwrap_or(spec);
        let chosen = if spec.is_empty() || spec.eq_ignore_ascii_case("main") || spec == "0" {
            arr.first()
        } else if let Ok(idx) = spec.parse::<usize>() {
            arr.get(idx)
        } else {
            arr.iter()
                .find(|f| {
                    f.get("name")
                        .and_then(|v| v.as_str())
                        .map(|n| n.eq_ignore_ascii_case(spec))
                        .unwrap_or(false)
                })
                .or_else(|| {
                    arr.iter().find(|f| {
                        f.get("url")
                            .and_then(|v| v.as_str())
                            .map(|u| u.to_ascii_lowercase().contains(&spec.to_ascii_lowercase()))
                            .unwrap_or(false)
                    })
                })
        }
        .ok_or_else(|| format!("no frame matched {frame_spec:?}"))?;

        let frame_id = chosen.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let frame_url = chosen.get("url").and_then(|v| v.as_str()).unwrap_or("");
        let idx = chosen.get("index").and_then(|v| v.as_i64()).unwrap_or(0);

        let mut target_sid = self.session_id.clone();
        let mut ctx_id: Option<i64> = None;
        if idx > 0 {
            if let Ok(world) = self.call(
                "Page.createIsolatedWorld",
                Json::obj(vec![("frameId", Json::Str(frame_id.to_string()))]),
            ) {
                if let Some(cid) = world.get("executionContextId").and_then(|v| v.as_i64()) {
                    ctx_id = Some(cid);
                }
            }
            if ctx_id.is_none() {
                if let Ok(targets) = self.call_browser("Target.getTargets", Json::Obj(vec![])) {
                    if let Some(tarr) = targets.get("targetInfos").and_then(|v| v.as_arr()) {
                        for t in tarr {
                            if t.get("type").and_then(|v| v.as_str()) == Some("iframe") {
                                let u = t.get("url").and_then(|v| v.as_str()).unwrap_or("");
                                if u == frame_url || (!frame_url.is_empty() && u.contains(frame_url)) {
                                    let tid = t.get("targetId").and_then(|v| v.as_str()).unwrap_or("");
                                    if let Ok(att) = self.call_browser(
                                        "Target.attachToTarget",
                                        Json::obj(vec![
                                            ("targetId", Json::Str(tid.to_string())),
                                            ("flatten", Json::Bool(true)),
                                        ]),
                                    ) {
                                        if let Some(nsid) = att.get("sessionId").and_then(|v| v.as_str()) {
                                            target_sid = nsid.to_string();
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        match action {
            "eval" => {
                if args.is_empty() {
                    return Err("eval requires javascript".to_string());
                }
                let v = self.eval_json_in(&target_sid, ctx_id, &args.join(" "))?;
                Ok(v.to_compact())
            }
            "text" => {
                let sel = args.first().map(|s| s.as_str()).unwrap_or("");
                let js = if sel.is_empty() {
                    "document.body ? document.body.innerText : ''".to_string()
                } else {
                    format!("(()=>{{const e=document.querySelector({});return e?(e.innerText||''):null;}})()", quote_js(sel))
                };
                let v = self.eval_json_in(&target_sid, ctx_id, &js)?;
                if v == Json::Null {
                    return Err(format!("find {sel:?}: no element matched in frame"));
                }
                Ok(compact_whitespace(v.as_str().unwrap_or(""), 4000))
            }
            "html" => {
                let sel = args.first().map(|s| s.as_str()).unwrap_or("");
                let js = if sel.is_empty() {
                    "document.documentElement.outerHTML".to_string()
                } else {
                    format!("(()=>{{const e=document.querySelector({});return e?e.outerHTML:null;}})()", quote_js(sel))
                };
                let v = self.eval_json_in(&target_sid, ctx_id, &js)?;
                if v == Json::Null {
                    return Err(format!("find {sel:?}: no element matched in frame"));
                }
                Ok(v.as_str().unwrap_or("").to_string())
            }
            "click" => {
                let sel = args.first().ok_or("click requires selector")?;
                let v = self.eval_json_in(
                    &target_sid,
                    ctx_id,
                    &format!("(()=>{{const e=document.querySelector({});if(!e)return false;e.click();return true;}})()", quote_js(sel)),
                )?;
                if !v.as_bool().unwrap_or(false) {
                    return Err(format!("find {sel:?}: no element matched in frame"));
                }
                Ok(format!("ok click {sel} (frame {frame_spec})"))
            }
            "type" => {
                if args.len() < 2 {
                    return Err("type requires selector and text".to_string());
                }
                let sel = &args[0];
                let text = args[1..].join(" ");
                let v = self.eval_json_in(
                    &target_sid,
                    ctx_id,
                    &format!(
                        r#"(()=>{{const e=document.querySelector({s});if(!e)return false;e.focus();e.value={t};e.dispatchEvent(new Event('input',{{bubbles:true}}));e.dispatchEvent(new Event('change',{{bubbles:true}}));return true;}})()"#,
                        s = quote_js(sel),
                        t = quote_js(&text)
                    ),
                )?;
                if !v.as_bool().unwrap_or(false) {
                    return Err(format!("find {sel:?}: no element matched in frame"));
                }
                Ok(format!("ok type {sel} (frame {frame_spec})"))
            }
            "upload" => {
                if args.len() < 2 {
                    return Err("upload in frame requires selector and file(s)".to_string());
                }
                let sel = &args[0];
                let remote = self.eval_raw(
                    &target_sid,
                    ctx_id,
                    &format!("document.querySelector({})", quote_js(sel)),
                    false,
                )?;
                let oid = remote
                    .get("objectId")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| format!("find {sel:?}: no element matched in frame"))?
                    .to_string();
                let files = Json::Arr(args[1..].iter().map(|s| Json::Str(s.clone())).collect());
                self.call_session(
                    &target_sid,
                    "DOM.setFileInputFiles",
                    Json::obj(vec![("files", files), ("objectId", Json::Str(oid))]),
                )?;
                let _ = self.eval_json_in(
                    &target_sid,
                    ctx_id,
                    &format!(
                        "(()=>{{const e=document.querySelector({});if(e){{e.dispatchEvent(new Event('input',{{bubbles:true}}));e.dispatchEvent(new Event('change',{{bubbles:true}}));}}return true;}})()",
                        quote_js(sel)
                    ),
                );
                Ok(format!("ok upload {} file(s) -> {sel} (frame {frame_spec})", args.len() - 1))
            }
            _ => Err(format!("--frame not supported for {action:?}")),
        }
    }

    pub fn fill_login(&mut self, user: &str, pass: &str) -> Result<String, String> {
        let res = self.eval_js(&format!(
            r#"(()=>{{
  const u={u}, p={p};
  const vis=e=>e&&e.getClientRects().length>0&&getComputedStyle(e).visibility!=='hidden'&&getComputedStyle(e).display!=='none';
  const inputs=Array.from(document.querySelectorAll('input')).filter(vis);
  const pw=inputs.find(i=>(i.type||'').toLowerCase()==='password');
  let user=inputs.find(i=>/user|email|login|account|phone/.test(((i.name||'')+' '+(i.id||'')+' '+(i.autocomplete||'')).toLowerCase()));
  if(!user) user=inputs.find(i=>['text','email','tel',''].includes((i.type||'').toLowerCase()));
  const set=(el,v)=>{{
    const d=Object.getOwnPropertyDescriptor(HTMLInputElement.prototype,'value');
    if(d&&d.set)d.set.call(el,v); else el.value=v;
    el.dispatchEvent(new Event('input',{{bubbles:true}}));
    el.dispatchEvent(new Event('change',{{bubbles:true}}));
  }};
  if(user) set(user,u);
  if(pw) set(pw,p);
  let btn=document.querySelector('button[type="submit"],input[type="submit"]');
  if(!btn) btn=Array.from(document.querySelectorAll('button')).find(b=>vis(b)&&/^(log ?in|sign ?in|submit|continue|next)$/i.test((b.textContent||'').trim()));
  if(btn) btn.click(); else if(pw&&pw.form&&pw.form.requestSubmit) pw.form.requestSubmit();
  return {{ok:!!(user&&pw)}};
}})()"#,
            u = quote_js(user),
            p = quote_js(pass)
        ))?;
        if res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
            thread::sleep(Duration::from_millis(500));
            let info = self.info()?;
            Ok(format!("ok login -> {}", info.compact_line()))
        } else {
            Err("login form fields not found on page".to_string())
        }
    }

    pub fn close_browser(&mut self) {
        let _ = self.call_raw(None, "Browser.close", Json::Obj(vec![]), Duration::from_millis(250));
    }
}

fn diff_status_parts(before: &[String], after: &[String]) -> String {
    let mut changed = Vec::new();
    for p in after {
        if !before.contains(p) {
            changed.push(p.as_str());
        }
    }
    changed.join(" | ")
}

fn compact_whitespace(s: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max_chars + 32));
    let mut blank_run = 0;
    for line in s.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            blank_run += 1;
            if blank_run == 1 && !out.is_empty() {
                out.push('\n');
            }
        } else {
            blank_run = 0;
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(trimmed);
        }
        if out.len() >= max_chars {
            break;
        }
    }
    let trimmed = out.trim();
    if trimmed.len() > max_chars {
        format!("{}…[truncated]", &trimmed[..trimmed.floor_char_boundary(max_chars)])
    } else {
        trimmed.to_string()
    }
}

fn csv_cell(s: &str) -> String {
    if s.contains(',') || s.contains('"') || s.contains('\n') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}
