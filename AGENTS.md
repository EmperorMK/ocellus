# Ocellus Agent Field Guide (`AGENTS.md`)

`ocellus` is a fast, low-context Chromium CLI built for long-horizon AI agents. It keeps a single headless/headed Chromium process and CDP WebSocket warm behind a lightweight Unix-socket daemon (`$OCELLUS_HOME/browser/daemon.sock`) so every command runs in milliseconds and prints minimal, high-signal output.

---

## Core Principles for Agents

1. **Batch multi-step interactions with `flow`**: Prefer `ocellus flow "step1 ; step2 ; ..."` over separate shell calls whenever you already know the sequence (e.g., open → type → upload → verify). It runs in a single RPC call (~170 ms warm) and halts immediately on the first failed step.
2. **Use `snapshot` once, then `snapshot --diff`**: The first `snapshot` assigns `@1`, `@2`, ... DOM refs and caches the page state. After an interaction, run `ocellus snapshot --diff` to receive only `+`/`-` deltas instead of re-reading the entire page.
3. **Avoid `html` and `text` unless needed**: `snapshot` already gives actionable controls (`@refs`), headings, `[status]`/`[alert]` banners, and table headers. Only call `text` (or `snapshot --full`) when you need prose paragraphs, and `extract --tables`/`--links` for structured lists.
4. **Always verify side effects**: Use `upload --submit <btn>` or follow mutations with `ocellus verify text|selector|url|file|status ...` instead of blindly sleeping or dumping the whole page.
5. **Close when finished**: Run `ocellus close` at the end of a workflow to free Chromium immediately (otherwise it auto-exits after `OCELLUS_BROWSER_IDLE`, default `1800s`).

---

## Feature-by-Feature Command Reference

### 1. Navigating & Opening Pages (`open`, `reload`, `back`, `forward`, `status`, `close`)
- **Open HTTP/HTTPS URL**:
  ```bash
  ocellus open https://example.com
  ```
- **Open localhost / private network** (blocked by `netguard` unless `--allow-local` or `OCELLUS_ALLOW_PRIVATE_NET` is set):
  ```bash
  ocellus open http://127.0.0.1:3000/ --allow-local
  ```
- **Open local HTML file**:
  ```bash
  ocellus open --file ./report.html
  ```
- **Clean session storage + reload**:
  ```bash
  ocellus open https://example.com --fresh
  ocellus reload --fresh
  ```
- **Wait or set viewport on open**:
  ```bash
  ocellus open https://example.com --mobile --viewport 390x844 --dpr 2 --wait 300
  ```
- **History & lifecycle**:
  ```bash
  ocellus back
  ocellus forward
  ocellus status
  ocellus close
  ```

---

### 2. Inspecting the Page (`snapshot`, `text`, `html`, `extract`)
- **Default compact snapshot** (packs `<nav>` on one line, includes hidden `<input type="file">` marked `(hid)` and Shadow DOM controls):
  ```bash
  ocellus snapshot
  ```
- **Diff snapshot** (only `+`/`-` changes since last snapshot):
  ```bash
  ocellus snapshot --diff
  ```
- **Scoped / full / JSON snapshot**:
  ```bash
  ocellus snapshot --selector "#main-form" --max 80
  ocellus snapshot --full --text-max 4000
  ocellus snapshot --json
  ```
- **Read visible text or sanitized HTML**:
  ```bash
  ocellus text                  # full body text (capped at 4000 chars)
  ocellus text "#status"        # single element or @ref
  ocellus html "#results"       # stripped HTML (use --raw for unstripped, --max N to cap)
  ```
- **Extract links & tables cleanly**:
  ```bash
  ocellus extract --tables --csv
  ocellus extract --links --md
  ocellus extract --json
  ```

---

### 3. File Upload & End-to-End Verification (`upload`, `verify`)
`upload` handles hidden inputs, custom buttons/dropzones, `<label>` triggers, dynamic unattached `document.createElement('input')` elements, Shadow DOM inputs, and iframes—and automatically verifies DOM attachment, triggered `POST`/`PUT`/`PATCH` responses, and changed UI status banners.

- **Click an upload button or dropzone** (intercepts the browser file chooser—works even for dynamically created unattached `<input type="file">`):
  ```bash
  ocellus upload "#chooseBtn" ./document.pdf
  ```
- **Upload + submit in one command** (attaches file(s), clicks submit, waits for `POST`/`PUT`/`PATCH` completion, errors on HTTP >= 400 or network failure, reports diffed UI status):
  ```bash
  ocellus upload "#chooseBtn" ./document.pdf --submit "#submitBtn"
  ```
- **Auto-discover the file input without a selector** (finds visible or hidden `<input type="file">` in main DOM or Shadow DOM):
  ```bash
  ocellus upload ./document.pdf
  ```
- **Upload via `@ref`, CSS selector, `<label>`, or multiple files**:
  ```bash
  ocellus upload @12 ./a.pdf ./b.pdf --timeout 8000 --wait 200
  ```
- **Upload inside an iframe**:
  ```bash
  ocellus upload --frame subFrame "#fFile" ./document.pdf
  ```
- **Explicit assertions (`verify`)** (polls until condition passes or `--timeout ms` expires; default `5000 ms`):
  ```bash
  ocellus verify text "Upload complete"
  ocellus verify file ./document.pdf       # checks input.files or body text
  ocellus verify status 200                # checks main document or recent network status
  ocellus verify selector ".success-toast" # visible element check
  ocellus verify url "/dashboard"          # URL substring check
  ocellus verify text "Error" --not --timeout 2000
  ```

---

### 4. Clicking, Typing, Forms & Waiting (`click`, `type`, `select`, `press`, `hover`, `scroll`, `wait`, `clickat`, `locate`)
All target-based actions accept `@N` refs from `snapshot` (auto-retrying once if stale) or any CSS selector.

- **Click** (scrolls into view, uses CDP mouse press/release, falls back to `el.click()` if covered by an overlay; reports URL or UI status changes):
  ```bash
  ocellus click @4
  ocellus click "#saveBtn" --wait 250
  ocellus click "#btn" --human      # Bezier mouse path when human timing is needed
  ```
- **Type** (focuses, clears existing text, inserts via `Input.insertText` with native React/Vue setter fallback):
  ```bash
  ocellus type "#email" "agent@example.com"
  ocellus type "#search" "quarterly report" --submit   # presses Enter after typing
  ocellus type "#notes" "hello" --human                # key-by-key human typing
  ```
  *Note*: Passing file paths to `type` on an `<input type="file">` delegates automatically to `upload`.
- **Dropdowns, keys, hover, scroll, wait**:
  ```bash
  ocellus select "#country" "United States"   # matches option value or label (prefix fallback)
  ocellus press enter --to "#searchForm input"
  ocellus hover "#menuTrigger"
  ocellus scroll down --amount 800            # down | up | top | bottom | <@ref|selector>
  ocellus wait "#spinner" --hidden --timeout 10000
  ocellus wait ".results-ready" --timeout 5000
  ```
- **Coordinate helpers**:
  ```bash
  ocellus locate 320 240    # returns element tag, id, text, bounding box as compact JSON
  ocellus clickat 320 240   # clicks exact viewport coordinates
  ```

---

### 5. Multi-Step Batching (`flow` / `batch`)
Execute multiple commands sequentially inside the daemon in one process invocation:

- **Semicolon-separated string**:
  ```bash
  ocellus flow 'open http://127.0.0.1:3000/ --allow-local ; type #title "Q4 Audit" ; upload #chooseBtn ./report.pdf --submit #submitBtn ; verify text "Uploaded"'
  ```
- **JSON array** (avoids quoting issues with complex arguments):
  ```bash
  ocellus flow '[["open","http://127.0.0.1:3000/","--allow-local"],["type","#title","Q4 Audit"],["upload","#chooseBtn","./report.pdf","--submit","#submitBtn"],["verify","text","Uploaded"]]'
  ```
- **From file or stdin**:
  ```bash
  ocellus flow --file workflow.txt
  ocellus flow - < workflow.txt
  ```
- Add `--continue-on-error` to keep running remaining steps even if one step fails.

---

### 6. Iframes (`frame`, `--frame`)
Snapshot `@refs` only apply to the main document. To inspect or act inside iframes, list frames first and use CSS selectors with `--frame <name|index|url-substring>`:

```bash
ocellus frame list
ocellus click --frame paymentFrame "#payBtn"
ocellus type --frame 1 "#card" "4242"
ocellus upload --frame subFrame "#docInput" ./id.pdf
ocellus text --frame subFrame "#receipt"
ocellus eval --frame subFrame "document.title"
```

---

### 7. Downloads, Screenshots, Viewport, JavaScript & Auth
- **Download** (by clicking a link/button OR fetching a URL directly, waits until `.crdownload` disappears and file size stabilizes):
  ```bash
  ocellus download "#exportCsvBtn" --path ./downloads
  ocellus download --url https://example.com/data.csv --path ./downloads
  ```
- **Screenshots** (`shot`):
  ```bash
  ocellus shot                        # saved under $OCELLUS_HOME/browser-shots/
  ocellus shot ./page.png --full      # full scrollable page
  ocellus shot ./card.png --selector "#summaryCard"
  ```
- **Viewport emulation** (persists across commands):
  ```bash
  ocellus viewport 390x844 --mobile --dpr 2
  ocellus viewport 1280x800 --desktop
  ```
- **JavaScript evaluation** (`eval`):
  ```bash
  ocellus eval "document.querySelectorAll('tr').length"
  ocellus eval --pretty "({url: location.href, rows: document.querySelectorAll('tr').length})"
  ```
- **Credential store & login** (`0600` file at `$OCELLUS_HOME/credentials.json`):
  ```bash
  ocellus auth add portal.example.com alice@example.com "s3cret"
  ocellus auth list
  ocellus login https://portal.example.com
  ocellus login https://portal.example.com --user alice --pass s3cret
  ocellus auth remove portal.example.com
  ```

---

## Environment Variables

| Variable | Purpose |
| --- | --- |
| `OCELLUS_HOME` | Base state directory (default `~/.config/ocellus`) for socket, profile, shots, downloads, credentials |
| `OCELLUS_BROWSER` | Explicit path to Chrome / Chromium / `chrome-headless-shell` executable |
| `PLAYWRIGHT_BROWSERS_PATH` | Custom Playwright browser cache root scanned during browser discovery |
| `OCELLUS_PROFILE_DIR` | Override Chrome `--user-data-dir` path |
| `OCELLUS_CREDENTIALS` | Override credential store file path |
| `OCELLUS_ALLOW_PRIVATE_NET` | Comma-separated hosts, IPs, or CIDRs permitted without `--allow-local` |
| `OCELLUS_BROWSER_IDLE` | Daemon idle auto-shutdown timeout (e.g., `30m`, `600s`; default `1800s`) |
| `OCELLUS_HEADED` | Set `1`/`true` to launch a visible browser window (auto-starts `Xvfb` if no `DISPLAY`) |
| `OCELLUS_HUMAN` | Set `1`/`true` to enable human-paced mouse curves and keystroke timing globally |
| `OCELLUS_STEALTH` | Set `0`/`false` to disable stealth navigator/WebGL spoofing |
| `OCELLUS_UA` / `OCELLUS_LANG` / `OCELLUS_TZ` | Override User-Agent, `Accept-Language`/locale, or timezone ID |
| `OCELLUS_RSS_LOG` | Set `1`/`true` to sample peak Chrome tree RSS per command into `$OCELLUS_HOME/browser.log` (diagnostic only; off by default so warm commands stay in single-digit ms) |
| `OCELLUS_PROXY` | Proxy URL, e.g. `http://user:pass@proxy.example.com:3128` or `socks5://127.0.0.1:1080`. For authenticated http(s) proxies the daemon runs a loopback bridge that adds the credential preemptively; it is never placed in Chrome's argument list. `off`/`direct` forces no proxy. When unset, `ALL_PROXY`/`HTTPS_PROXY`/`HTTP_PROXY` (and lowercase) are honoured. Set it before the first command after `ocellus close`, the daemon reads it at browser launch |
| `OCELLUS_PROXY_BYPASS` | Comma or semicolon separated hosts that skip the proxy (falls back to `NO_PROXY`); `localhost` and `127.0.0.1` always bypass |
| `OCELLUS_IGNORE_CERT_ERRORS` | Set `1`/`true` to pass `--ignore-certificate-errors`, for MITM egress proxies whose CA Chrome does not trust or self-signed dev servers |
| `OCELLUS_MIN_BROWSER_VERSION` | Minimum Chrome version to drive (default `159.0.8154.58`, CVE-2026-147886 fix); older discovered browsers skipped, older `OCELLUS_BROWSER` refused |
| `OCELLUS_ALLOW_OLD_BROWSER` | Set `1`/`true` to bypass the minimum browser version floor |

---

## Troubleshooting Tips
- **Private/loopback URL refused**: Add `--allow-local` to `open`, `download`, or `login`. Local files must use `open --file <path>` (`file://` URLs are rejected by `netguard`).
- **`upload` says no `<input type="file">` found**: Pass the selector or `@ref` of the visible upload button, label, or dropzone (`ocellus upload "#uploadBtn" file.txt`) so `ocellus` clicks it with CDP file-chooser interception armed.
- **Stale `@ref`**: `ocellus` automatically re-stamps refs and retries once; if the DOM changed significantly, run `ocellus snapshot --diff` to see updated `@refs`.
