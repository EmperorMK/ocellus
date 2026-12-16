<p align="center">
  <img src="assets/logo.jpg" alt="Ocellus logo" width="640">
</p>

# Ocellus

<p align="center">
  <img src="https://img.shields.io/badge/Rust-pure%2C%20zero%20crates-orange" alt="Pure Rust, zero crates">
  <img src="https://img.shields.io/badge/binary-~1%20MB%20static-blue" alt="~1 MB static binary">
  <img src="https://img.shields.io/badge/protocol-CDP-green" alt="Chrome DevTools Protocol">
  <img src="https://img.shields.io/badge/license-PolyForm%20Noncommercial-lightgrey" alt="PolyForm Noncommercial">
</p>

**Ocellus** drives a real Chromium browser over the Chrome DevTools Protocol (CDP) from the shell, built specifically for AI agents and automation scripts that need fast, deterministic browser control with minimal context-window overhead.

`ocellus` (`v0.3.0`) is a complete pure-Rust rewrite (zero external crates) of the original Go implementation (`v0.1.4`), solving critical agent blockers around file uploads, verification, latency, memory footprint, and token efficiency. The Rust rewrite landed in `v0.2.0`; `v0.3.0` removed a hidden 100 ms floor from every warm command, leaned the headless Chrome tree to two processes, and added authenticated proxy support.

> **Note:** The original Go variant (`ocellus-go`) has been made private. Based on the performance benchmarks, memory measurements, token efficiency gains, and end-to-end reliability observations documented below, this Rust implementation (`ocellus`) is the superior replacement for both interactive scripts and long-horizon AI agents.

---

## Quickstart

Install the latest release (linux-amd64/arm64, checksum-verified):

```bash
curl -fsSL https://ocellus.auxlo.xyz/install.sh | sh
```

Or build it (Rust toolchain only, zero external crates to fetch):

```bash
git clone https://github.com/EmperorMK/ocellus
cd ocellus
cargo build --release
cp target/release/ocellus ~/.local/bin/
```

Drive a real page. The first command starts a warm daemon and a lean
headless Chromium; every command after that is a millisecond-scale RPC
against the live session:

```console
$ ocellus open https://auxlo.xyz --wait 1500
ok https://auxlo.xyz/ | "Auxlo XYZ | Competitive Intelligence for Brands That Need to Stay Ahead"

$ ocellus snapshot --max 12
https://auxlo.xyz/ | Auxlo XYZ | Competitive Intelligence for Brands That Need to Stay Ahead
nav: @1 Auxlo.xyz | @2 PROCESS | @3 PRICING | @4 BLOG | @5 Sign in
@6 a~13f1bd39 "Get Started"
@7 btn~5737a39e "View sample report"
@8 btn~9d68f8cc "LEARN MORE"
# Never miss another l e a d .

$ ocellus click @3 --wait 800        # PRICING, by snapshot ref
$ ocellus verify text "Service Tiers"
ok text "Service Tiers"
$ ocellus shot pricing.png
ok shot pricing.png (68.7 KB, 1280x800 desktop)
$ ocellus close
browser closed
```

Refs like `@3` come from `snapshot` and stay stable across commands, so an
agent never has to dump raw HTML or guess selectors. Chain a whole
sequence into one call with `flow`, upload through hidden file inputs with
`upload`, and check real outcomes with `verify` instead of trusting clicks.

---

## What Is Ocellus?

**Ocellus** is a standalone, single-binary (`953 KB` static Rust) browser automation CLI and persistent Unix-socket daemon that drives a real Chromium / `chrome-headless-shell` instance directly over the **Chrome DevTools Protocol (CDP)**, with no Node.js runtime, Python wrapper, Playwright server, or browser extension required.

Instead of treating browser control like a heavy test framework, Ocellus exposes a compact, shell-first command set (`open`, `snapshot`, `click`, `type`, `upload`, `verify`, `flow`, `extract`, `download`, `frame`, `eval`, `shot`, `auth`) backed by a warm background daemon (`ocellus __daemon`). Every command executes in milliseconds against the live browser session and prints dense, deterministic, agent-friendly output.

### Purpose: Why Ocellus Exists

1. **Give AI Agents a Native Browser Without Blowing the Context Window**
   Long-horizon coding and research agents degrade rapidly when browser tools dump raw HTML, full accessibility trees, or repetitive navigation chrome on every step. Ocellus compacts pages into numbered interactive handles (`@1`, `@2`, ...), one-line navigation summaries, header-only table previews, and `--diff` deltas, cutting per-turn token usage dramatically while preserving everything needed to act.
2. **Eliminate Multi-Turn Friction & Silent Workflow Stalls**
   Real web apps rely on hidden `<input type="file">` elements, custom upload buttons/dropzones, dynamically injected inputs, Shadow DOM, iframes, and React/Vue controlled forms. Ocellus handles these patterns natively and lets agents verify real outcomes (`POST`/`PUT`/`PATCH` status, DOM state, changed `[role="status"]`/`[aria-live]` banners, `verify ...`) or chain entire sequences into a single `flow` call.
3. **Run Fast, Lean, and Safe in Any Shell or Container**
   By pairing a single-threaded `poll()` Rust daemon (`~2.7 MB` RSS) with lean Chromium flags (a two-process browser + renderer tree, roughly `200 MB` summed RSS / `136 MB` PSS measured in a Linux sandbox) and built-in SSRF/private-network guards (`netguard`, opt-in `--allow-local`), Ocellus fits comfortably inside constrained CI runners, sandboxes, and multi-agent environments without draining memory or startup budgets.

---

## Executive Summary: `v0.1.4` (Go) vs Rust Rewrite

Benchmarks below were measured at `v0.2.0`, the first Rust release; `v0.3.0` is faster still on warm commands.

| Metric | `v0.1.4` (Go) | `v0.2.0` (Rust Static `musl`) | Improvement |
| --- | --- | --- | --- |
| **Cold Launch + Open** | `13,047 ms` | `344 ms` | **37.93x faster** |
| **Warm Step-by-Step Flow** | `2,864 ms` | `213 ms` | **13.45x faster** |
| **Warm Batch `flow` Mode** | `2,864 ms` | `169 ms` (cold E2E: `479 ms`) | **16.95x faster** |
| **Helper / Daemon RSS** | `18,260 KB` (`browser-reap`) | `2,752 KB` (`__daemon`, `48 KB` data) | **6.64x less RSS** |
| **Chrome Tree Footprint** | `2,996,048 KB` (14 procs) | `~203,000 KB` (2 procs) | **~14.7x less RSS** |
| **Binary Size** | `10.70 MB` (`11,223,040 B`) | `953 KB` | **11.50x smaller** |
| **Docs Page `snapshot` Tokens** | `3,952 chars` (~988 tok) | `274 chars` (~69 tok) | **14.42x fewer tokens** |
| **Batch `flow` Output Tokens** | `1,970 chars` (~493 tok) | `316 chars` (~79 tok) | **6.23x fewer tokens** |
| **Portal `snapshot` Tokens** | `1,637 chars` (~409 tok) | `508 chars` (~127 tok) | **3.22x fewer tokens** |
| **Button / Dynamic File Upload** | Failed (`-32000`) | Works + DOM/HTTP/UI verified | **Solved (30m+ stall → <100ms)** |

---

## Problems Observed in `v0.1.4` (Root-Cause Analysis)

During agent workflows (notably file upload + confirmation flows that previously stalled for 30+ minutes), benchmarking and source inspection of `v0.1.4` exposed seven root causes:

1. **Hidden `<input type="file">` Invisible in `snapshot`**: `snapshot` skipped every element with `rect.width === 0`, `display: none`, or `visibility: hidden`. Modern portals hide the real file `<input>` and expose a styled `<button>`, `<label>`, or dropzone, leaving agents unable to discover the input ref.
2. **`upload` Failed on Triggers & Dynamic Inputs**: `v0.1.4` only ran `DOM.querySelector` + `DOM.setFileInputFiles`. Passing an upload button, label, or dropzone failed with `devtools error -32000: Node is not a file input element`. Clicking a button that creates an unattached `document.createElement('input')` could never be targeted by selector at all.
3. **No Upload Verification or Frame/Shadow DOM Support**: `upload` returned success without verifying `input.files.length`, whether `input`/`change` listeners triggered a network `POST`/`PUT`/`PATCH`, or whether UI/DOM state updated. It also ignored iframes (`--frame`) and Shadow DOM.
4. **Per-Invocation Browser Handshake & Heavy Reaper**: Every CLI command spawned an ~18 MB Go binary, re-parsed session state, opened a fresh HTTP/WebSocket handshake to Chrome, re-attached the target, re-injected stealth JS + emulation overrides, and left an ~18 MB `browser-reap` daemon running.
5. **Slow Cold Discovery & Process Sprawl**: `v0.1.4` missed Playwright-cached Chromium binaries (`/ms-playwright`), polled `/json/version` over HTTP, and launched Chrome without `--no-zygote` or `--renderer-process-limit=1`, spawning 14 processes (~3.0 GB aggregate RSS across processes).
6. **Hardcoded Human Delays on Every Action**: Default `type` slept `28–85 ms` per character (`1,124–1,623 ms` for 14–19 chars) and `click` ran 6–28 mouse interpolation steps plus an unconditional `250 ms` sleep (`776–792 ms` per click).
7. **Token Bloat in `snapshot` and `eval`**: `snapshot` dumped up to `4,000` characters of raw `innerText` (duplicating nav links, buttons, and full table cells already listed in `@refs`), `eval` pretty-printed JSON, and there was no batch runner, forcing multi-round agent turns.

---

## Architecture & Engineering Decisions

### 1. Zero-Dependency Pure-Rust Core (`musl` Static Binary)
- **Decision**: Implemented JSON parsing/serialization (`src/json.rs`), RFC 6455 WebSocket + localhost HTTP (`src/ws.rs`), SHA-1 & Base64 (`src/util.rs`), SSRF network guard (`src/netguard.rs`), credential store (`src/auth.rs`), CDP driver (`src/cdp.rs`), Chrome launcher (`src/chrome.rs`), Unix daemon (`src/daemon.rs`), and CLI (`src/cli.rs`) using **only Rust `std` + thin `libc` FFI (`setsid`, `kill`, `poll`)**.
- **Observation**: Zero external crates compiles cleanly in ~15s and produces a **953 KB** static `x86_64-unknown-linux-musl` binary with zero runtime shared-library overhead. Switching from glibc dynamic linking (`3,984 KB` idle RSS) to static `musl` cut daemon RSS down to **`2,040 KB` idle / `2,752 KB` active** (`48 KB` `VmData`).

### 2. Single-Threaded `poll()` Daemon + Lean CDP State
- **Decision**: Instead of connecting a fresh WebSocket per CLI command (and running a separate Go `browser-reap` watcher), `ocellus __daemon` binds `$DATA_DIR/browser/daemon.sock` (`0600`) and keeps Chromium + the flattened CDP session warm across invocations.
- **Observation**: A single-threaded `poll(&lfd, 1, 10_000)` event loop (plus one Chrome stderr reader thread) eliminates the watchdog thread stack/TLS/arena entirely (`0%` idle CPU). Early builds buffered 256 full parsed CDP `Json` event trees and waited 2s on a zombie Chrome PID during `close` (`2,071 ms`) because `kill(pid, 0)` succeeded on unreaped child zombies. Fixing both, retaining only 16 `Page.*` method names + 32 compact `NetEntry` records, and calling `child.try_wait()` with process-group `SIGTERM`/`SIGKILL` (`kill_chrome_child`), cut `close` from `2,071 ms` to **`47 ms`** and kept daemon memory at **`2,752 KB`**.

### 3. Lean Chromium Discovery & Process Footprint
- **Decision**: Extended binary discovery in `src/chrome.rs` to check `OCELLUS_BROWSER`, system paths, `PATH`, **Playwright browser caches** (`PLAYWRIGHT_BROWSERS_PATH`, `/ms-playwright`, `~/.cache/ms-playwright`), cached Chrome-for-Testing directories, and `curl`+`unzip` fallback. Added stderr pipe parsing for `DevTools listening on ws://...` (eliminating `/json/version` polling) and lean flags (`--no-zygote`, `--renderer-process-limit=1`, `--js-flags=--max-old-space-size=128`, `--disable-background-networking`, `--disable-extensions`, `--disable-sync`, `--disable-component-update`, and in headless mode `--in-process-gpu`, `--disable-software-rasterizer`, `--enable-features=NetworkServiceInProcess2` so no separate GPU or network utility process spawns).
- **Observation**: Reusing `/ms-playwright/chrome-headless-shell` with lean flags dropped cold start + open from `13,047 ms` to **`344 ms` (37.9x)** and shrank the Chrome process tree from `14 procs / 2,996,048 KB` to **2 procs at roughly `203,000 KB` summed RSS (about 14.7x)**, measured with chrome-headless-shell in a Linux sandbox; PSS is lower still at roughly `136 MB` because summed RSS double-counts shared pages.

### 4. Universal 4-Strategy `upload` + Built-In Verification
- **Decision**: `CdpDriver::upload` (`src/cdp.rs`) runs a 4-strategy resolution pipeline plus automatic confirmation:
  1. **Direct `<input type="file">`** (visible or hidden, including `@ref` and Shadow DOM) via `Runtime.evaluate` → `objectId` → `DOM.setFileInputFiles`, then dispatches bubbling/composed `input` + `change` events.
  2. **Associated `<label>`** (`el.control` or `el.htmlFor`) resolved to its underlying file input.
  3. **Custom Upload Buttons / Dropzones / Dynamic Unattached Inputs**: Arms CDP `Page.setInterceptFileChooserDialog(true)`, clicks the target, catches `Page.fileChooserOpened`, and attaches files directly via `DOM.setFileInputFiles(backendNodeId)` or `Page.handleFileChooser(accept)`.
  4. **Nearby/Enclosing Fallback & Selectorless Auto-Discovery**: Checks descendant/form/parent `input[type="file"]` or scans main document + Shadow DOM automatically when no selector is provided (`ocellus upload file.txt`).
- **Verification**: Records pre-upload live status parts (`[role="status"]`, `[role="alert"]`, `[aria-live]`, `.status`, `#status`, etc.) and `net_seq`, attaches files, optionally clicks `--submit <sel>`, settles on pending `POST`/`PUT`/`PATCH` requests (failing loudly on network errors or HTTP `>= 400`), and reports **only newly changed** UI status text plus HTTP status or DOM filename presence.
- **Standalone `verify`**: Added `ocellus verify <text|selector|url|file|status> <expected> [--timeout ms] [--not]` to assert asynchronous outcomes without dumping whole pages.

### 5. Fast Direct Input by Default, `--human` Opt-In
- **Decision**: Default `click` dispatches immediate CDP mouse move/press/release with a `10 ms` microtask settle; default `type` clears the control and uses CDP `Input.insertText` with native prototype-setter verification (so React/Vue controlled inputs update reliably). Pass `--human` or `OCELLUS_HUMAN=1` when realistic Bezier mouse paths and randomized keystroke intervals are required.
- **Observation**: Reduced `type` from `1,623 ms` → **`17 ms`** and `click` from `792 ms` → **`~15–25 ms`**.

### 6. Low-Token Output & Single-Call Batch `flow`
- **Decision**:
  - `snapshot` packs `<nav>` links onto a single compact line (`nav: @1 Label | @2 Label ...`), omits `<select>` option concatenation in control labels, shows hidden `input[type=file]` (`(hid)`), summarizes tables as `table(Nr): col1|col2|...` (headers only by default), omits verbose nav prose unless `--full` is passed, and supports `--diff` to output only `+`/`-` deltas against the cached prior snapshot.
  - `eval` emits compact single-line JSON by default (`--pretty` optional).
  - `flow` / `batch` executes semicolon-separated steps, JSON command arrays, `--file`, or stdin (`-`) inside a single daemon RPC round-trip, halting cleanly on the first failing step (or continuing with `--continue-on-error`).

---

## Full Benchmark Results (`v0.1.4` vs Rust, measured at `v0.2.0`)

Measured against a local HTTP portal (`PORTAL_HTML`: 8 nav links, form with title input, `<select>`, hidden `input[type=file]`, button/label/dynamic triggers, 13-row table, iframe) and a 12-section API docs page (`DOCS_HTML`):

### Step-by-Step Timing & Output Size (`PORTAL_HTML`)

| Step | `v0.1.4` Time | `v0.1.4` Output | `v0.2.0` Time | `v0.2.0` Output |
| --- | --- | --- | --- | --- |
| `open` (cold start) | `13,047 ms` | `95 chars` | `344 ms` | `57 chars` |
| `open` (warm tab) | `200 ms` | `95 chars` | `47 ms` | `63 chars` |
| `snapshot` | `34 ms` | `1,637 chars` | `11 ms` | `508 chars` |
| `type #titleInput "Q4 Report 2026"` | `1,623 ms` | `43 chars` | `17 ms` | `24 chars` |
| `upload` (+ `--submit #submitBtn`) | `47 ms` (`#hiddenFile` only; `#chooseBtn`/`#dynBtn` failed) | `35 chars` (unverified) | `84 ms` (`#chooseBtn` + submit + net/UI verify) | `150 chars` (full proof) |
| `click #submitBtn` | `792 ms` | `81 chars` | *(merged via `--submit`)* | n/a |
| `text #status` / `verify text` | `35 ms` | `65 chars` | `7 ms` | `41 chars` |
| `close` | `133 ms` | `14 chars` | `47 ms` | `14 chars` |
| **Warm Workflow Total** | **`2,864 ms`** | **`1,970 chars` (~493 tok)** | **`213 ms` (step) / `169 ms` (`flow`)** | **`800 chars` (step) / `316 chars` (`flow`)** |

### Functional Upload Matrix Verified in `v0.2.0`

| Upload Pattern | `v0.1.4` | `v0.2.0` Timing & Verification |
| --- | --- | --- |
| `upload #chooseBtn file --submit #submitBtn` | Failed (`-32000`) | `92 ms`: `POST /api/upload 200`, UI diff verified |
| `upload #dynBtn file` (unattached JS `createElement('input')`) | Failed (`-32000`) | `70 ms`: `POST /api/upload 200`, UI diff verified |
| `upload file` (selectorless auto-discover hidden input) | Unsupported | `49 ms`: `auto:input[file] \| files=1 \| dom=ok` |
| `upload #lblFile file` (`<label for=...>`) | Failed (`-32000`) | `54 ms`: `#lblFile->input[file] \| files=1 \| dom=ok` |
| `upload --frame subFrame #fFile file` (inside `<iframe>`) | Unsupported | `16 ms`: iframe `change` verified via `text --frame` |

---

## Build & Test

```bash
# Standard release build
cargo build --release

# Static musl release build (953 KB, zero runtime dependencies)
rustup target add x86_64-unknown-linux-musl
cargo build --release --target x86_64-unknown-linux-musl

# Run unit tests
cargo test

# Run the self-contained baseline benchmark on your machine (--json supported)
./benchmark-baseline.sh
```

The compiled binary is at `target/release/ocellus` (or `target/x86_64-unknown-linux-musl/release/ocellus`). Use `./benchmark-baseline.sh --bin <path>` to target a specific binary or `--json` for machine-readable output.

---

## Usage Overview

```text
ocellus open <url>|--file <path> [--allow-local] [--fresh] [--wait ms] [--mobile|--viewport WxH]
ocellus snapshot [--max n] [--text-max n] [--selector s] [--diff] [--full] [--json]
ocellus text [sel] [--max n]
ocellus html [sel] [--raw] [--max n]
ocellus click <@ref|sel> [--human] [--wait ms]
ocellus type <@ref|sel> <text>... [--submit] [--human]
ocellus upload [@ref|sel] <file>... [--submit <@ref|sel>] [--wait ms] [--timeout ms]
ocellus verify <text|selector|url|file|status> <expected> [--timeout ms] [--not]
ocellus flow "open http://127.0.0.1:8080 --allow-local ; upload #chooseBtn doc.pdf --submit #go ; verify text Uploaded"
ocellus download [sel] [--url u] [--path dir] [--allow-local]
ocellus select <@ref|sel> <value> | press <key> [--to sel] | hover <@ref|sel> | scroll <dir|sel>
ocellus wait <@ref|sel> [--timeout ms] [--hidden] | back | forward | reload [--fresh]
ocellus extract [--links|--tables] [--csv|--md|--json]
ocellus frame list | ocellus <click|type|select|upload|text|html|eval> --frame <name|idx|url> ...
ocellus eval [--pretty] <js> | shot [path] [--full] [--selector s] | viewport [<WxH>]
ocellus auth <add|list|remove> ... | login [url] [--user u --pass p]
ocellus status | close | version
```

See [`BUILD.md`](BUILD.md) for exact build tools, flags, and directory placement, and [`AGENTS.md`](AGENTS.md) for agent usage patterns and environment variables.

## Proxies and Environment

Chrome ignores proxy env vars, so Ocellus reads them itself. Set these
before the first command after `ocellus close`; the daemon reads them at
browser launch.

```bash
export OCELLUS_PROXY=http://user:pass@proxy.example.com:3128
ocellus open https://example.com
```

| Variable | Meaning |
| --- | --- |
| `OCELLUS_PROXY` | Proxy URL (`http`, `https`, `socks4`, `socks5`; scheme optional). `off`/`direct` forces no proxy. When unset, `ALL_PROXY`/`HTTPS_PROXY`/`HTTP_PROXY` and lowercase variants are honoured |
| `OCELLUS_PROXY_BYPASS` | Bypass hosts, comma or semicolon separated (falls back to `NO_PROXY`); `localhost` and `127.0.0.1` always bypass |
| `OCELLUS_IGNORE_CERT_ERRORS` | `1` passes `--ignore-certificate-errors`, for MITM egress proxies and self-signed dev servers |
| `OCELLUS_MIN_BROWSER_VERSION` | Minimum Chrome version ocellus will drive (default `159.0.8154.58`, the CVE-2026-147886 fix); older discovered browsers are skipped for a fresh download, an older `OCELLUS_BROWSER` is refused |
| `OCELLUS_ALLOW_OLD_BROWSER` | `1` bypasses the minimum browser version floor |
| `OCELLUS_BROWSER` | Path to a specific Chromium / chrome-headless-shell binary |
| `OCELLUS_HOME` | State directory (default `~/.config/ocellus`) |
| `OCELLUS_HEADED` | `1` runs headed instead of headless |
| `OCELLUS_RSS_LOG` | `1` samples peak Chrome tree RSS per command into `$OCELLUS_HOME/browser.log` |

Authenticated http(s) proxies go through a small loopback bridge inside
the daemon that adds `Proxy-Authorization` preemptively, because some
egress proxies refuse the first unauthenticated CONNECT instead of
issuing a 407 challenge. The credential never appears in Chrome's
argument list. Full env reference in [`AGENTS.md`](AGENTS.md).

## Contributing

Issues and pull requests are welcome. Keep the zero-external-crates rule,
run `cargo test` and `./benchmark-baseline.sh` before and after a change,
and include the numbers in your PR description. Performance claims in this
README are measured, and yours should be too.

## License

PolyForm Noncommercial 1.0.0. See [`LICENSE`](LICENSE).
