# Building Ocellus from Source (`BUILD.md`)

This guide documents the exact toolchain, compiler flags, directory layout, binary placement, and runtime dependencies required to build and run `ocellus` (`v0.2.0`) from source.

---

## 1. Required Tools & Toolchain Versions

`ocellus` uses **pure Rust (`edition = "2021"`) with zero external crates** (`Cargo.toml` has no `[dependencies]`), so builds require **no crate registry access** and work offline once the Rust toolchain is installed.

- **Verified Toolchain**:
  - `rustc 1.100.1 (20ddd0171 2026-11-25)` (or any recent stable Rust supporting 2021 edition)
  - `cargo 1.100.1 (3acc79c0c 2026-11-05)`
  - `rustup` (for adding the static `musl` target)
- **System Linker / Build Tools**:
  - Standard C linker (`gcc` / `cc`) when building for the host GNU target (`x86_64-unknown-linux-gnu`)
  - No `musl-gcc`, `pkg-config`, or OpenSSL headers needed for `x86_64-unknown-linux-musl` (Rust ships `rust-lld` + `musl` libc in the `rust-std` component)
- **Runtime Tools (only if auto-downloading Chrome for Testing or running headed without a display)**:
  - `curl` and `unzip` (only used if no system/Playwright Chromium binary is found and `ocellus` downloads Chrome for Testing)
  - `Xvfb` (only used when `OCELLUS_HEADED=1` and `DISPLAY` is unset)

### Install Rust & Static `musl` Target

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
export PATH="$HOME/.cargo/bin:$PATH"

# Add static musl target (produces the 953 KB dependency-free binary)
rustup target add x86_64-unknown-linux-musl
```

---

## 2. Source Directory Layout

Cargo expects the manifest and source tree in the repository root as follows:

```text
ocellus/
├── Cargo.toml          # Package metadata & [profile.release] optimization flags
├── Cargo.lock          # Lockfile (version 4, zero external dependencies)
├── .gitignore          # Excludes target/, /ocellus binary, dist/
├── LICENSE
├── README.md
├── AGENTS.md
├── BUILD.md
├── assets/
│   └── logo.jpg
└── src/
    ├── main.rs         # CLI vs `__daemon` entrypoint dispatch
    ├── cli.rs          # Argument parser, flag splitter, `flow` batch runner
    ├── daemon.rs       # Single-threaded poll() Unix socket daemon
    ├── cdp.rs          # CDP driver, 4-strategy upload, verify, snapshot, forms
    ├── chrome.rs       # Chromium discovery, launch flags, process-group reaping
    ├── ws.rs           # Pure-Rust localhost HTTP/1.1 & RFC 6455 WebSocket client
    ├── json.rs         # Recursive-descent JSON parser & compact/pretty serializer
    ├── netguard.rs     # http/https + SSRF private-network/metadata guard
    ├── auth.rs         # 0600 credential store (`auth add/list/remove`)
    └── util.rs         # Paths, Base64, SHA-1, PRNG, libc FFI (setsid/kill/poll)
```

---

## 3. Exact Build & Profile Flags

### Release Profile Flags (`Cargo.toml`)

These flags are embedded in `Cargo.toml` under `[profile.release]`:

```toml
[profile.release]
opt-level = 3
lto = true
codegen-units = 1
panic = "abort"
strip = true
```

| Flag | Purpose |
| --- | --- |
| `opt-level = 3` | Maximum speed optimization across all modules |
| `lto = true` | Whole-program link-time optimization across crates/units |
| `codegen-units = 1` | Single codegen unit for best inlining and smallest code size |
| `panic = "abort"` | Eliminates unwinding tables (shrinks binary and RSS) |
| `strip = true` | Strips debug symbols from final release binary |

### Build Commands

From inside the `ocellus/` repository root (or using `--manifest-path path/to/Cargo.toml`):

1. **Recommended Static `musl` Build** (`953 KB` binary, `~2.0–2.8 MB` daemon RSS, zero `libc.so` dependency):
   ```bash
   cargo build --release --target x86_64-unknown-linux-musl
   ```
   Output binary:
   ```text
   target/x86_64-unknown-linux-musl/release/ocellus
   ```

2. **Host Dynamic GNU Build** (`~827 KB` binary, links against host `glibc`/`libgcc_s`):
   ```bash
   cargo build --release
   ```
   Output binary:
   ```text
   target/release/ocellus
   ```

3. **Offline / Locked Build** (strict verification with no network access):
   ```bash
   cargo build --release --offline --locked --target x86_64-unknown-linux-musl
   ```

4. **Run Unit Tests**:
   ```bash
   cargo test
   ```
   Expected: `5 passed; 0 failed` (`cli::tests::*`, `json::tests::*`, `netguard::tests::*`, `util::tests::*`).

---

## 4. Binary & Runtime Directory Placement

### Installing the Compiled `ocellus` Binary

Place the built executable somewhere on `$PATH` (never commit `target/` or the compiled binary into Git; both are ignored in `.gitignore`):

```bash
# User-local install (recommended)
mkdir -p ~/.local/bin
install -m 0755 target/x86_64-unknown-linux-musl/release/ocellus ~/.local/bin/ocellus

# Verify
ocellus version
# -> ocellus 0.2.0
```

Or system-wide:

```bash
sudo install -m 0755 target/x86_64-unknown-linux-musl/release/ocellus /usr/local/bin/ocellus
```

### Browser Discovery Order & Placement

`ocellus` searches for Chromium in the following exact order (`src/chrome.rs::resolve_browser_binary`):

1. **`OCELLUS_BROWSER`** environment variable (explicit path to `chrome`, `chromium`, or `chrome-headless-shell`).
2. **System paths**:
   - `/opt/google/chrome/chrome`
   - `/usr/bin/google-chrome`, `/usr/bin/google-chrome-stable`
   - `/usr/bin/chromium`, `/usr/bin/chromium-browser`, `/snap/bin/chromium`
   - macOS `/Applications/Google Chrome.app/Contents/MacOS/Google Chrome`, `/Applications/Chromium.app/Contents/MacOS/Chromium`
3. **`$PATH`**: `google-chrome`, `google-chrome-stable`, `chromium`, `chromium-browser`, `chrome-headless-shell`.
4. **Playwright caches**:
   - `$PLAYWRIGHT_BROWSERS_PATH`
   - `/ms-playwright`
   - `$HOME/.cache/ms-playwright`
   (checks `chrome-linux64/chrome`, `chrome-linux/chrome`, `chrome-headless-shell-linux64/chrome-headless-shell`, and Mac equivalents).
5. **Cached Chrome for Testing**: `$OCELLUS_HOME/browser/cft-*` or `chromium-*`.
6. **Auto-download fallback**: Fetches Stable Chrome for Testing index via `curl` and extracts into `$OCELLUS_HOME/browser/cft-<version>/` using `unzip`.

### Runtime State Directories (`$OCELLUS_HOME`)

Default base directory is `~/.config/ocellus` (override with `OCELLUS_HOME`):

| Path (under `$OCELLUS_HOME`) | Contents |
| --- | --- |
| `browser/daemon.sock` | `0600` Unix domain socket for the warm daemon |
| `browser/session.json` | Active Chrome PID, daemon PID, timestamp |
| `browser/profile/` | Persistent Chrome `--user-data-dir` (override via `OCELLUS_PROFILE_DIR`; falls back to `/tmp/ocellus-chrome-<pid>` if locked) |
| `browser/browser.log` | Appended Chromium stderr logs |
| `browser/libs/` | Optional shared-library override directory added to `LD_LIBRARY_PATH` (also checks `~/.local/chrome-libs/root/usr/lib/<arch>` and `OCELLUS_BROWSER_LD_LIBRARY_PATH`) |
| `browser-shots/` | Default `shot` PNG output directory |
| `browser-downloads/` | Default `download` destination directory |
| `credentials.json` | `0600` credential store (override via `OCELLUS_CREDENTIALS`) |

---

## 5. Post-Build Verification Checklist

```bash
# 1. Verify binary is static (for musl builds) and reports version
file ~/.local/bin/ocellus
ocellus version

# 2. Smoke-test help & clean status (does not launch Chrome)
ocellus --help
ocellus status

# 3. End-to-end localhost smoke test (if a local server or HTML file exists)
ocellus flow 'open http://127.0.0.1:8080/ --allow-local ; snapshot ; close'
```

## Runtime dependencies (Linux)

The `open` action runs a one-shot preflight before launch:

- `curl` and `unzip` must be on PATH (they fetch the browser on first run).
  Missing? `apt-get install -y curl unzip`
- The browser binary's shared libraries are checked with `ldd` before launch.
  Missing libraries print the exact apt line to run:
  `apt-get install -y libnss3 libatk1.0-0 libatk-bridge2.0-0 libcups2 libdrm2 libxkbcommon0 libxcomposite1 libxdamage1 libxfixes3 libxrandr2 libgbm1 libasound2 libpango-1.0-0 libcairo2`
  (or your distro's equivalent), or set `OCELLUS_BROWSER` to another binary.
- The download cache lives under `OCELLUS_HOME` (`~/.cache/ocellus`), never `/tmp`,
  so the fetched browser survives reboots.
