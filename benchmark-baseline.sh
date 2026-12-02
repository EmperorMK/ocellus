#!/usr/bin/env bash
set -euo pipefail

# Self-contained baseline benchmark suite for Ocellus.
# Measures cold/warm workflow latency, daemon + Chrome RSS memory,
# token/char footprint, batch `flow` speed, and the 5-pattern upload matrix.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
OCELLUS_BIN="${OCELLUS_BIN:-}"
OUTPUT_JSON=0

usage() {
  cat <<'EOF'
Usage: ./benchmark-baseline.sh [--bin <path>] [--json] [-h|--help]

Runs a self-contained local benchmark against the Ocellus binary on this machine
using an isolated temporary OCELLUS_HOME and an ephemeral local HTTP fixture server.

Options:
  --bin <path>   Path to the ocellus binary (defaults to ./ocellus,
                 ./target/*/release/ocellus, or `command -v ocellus`)
  --json         Print machine-readable JSON instead of formatted tables
  -h, --help     Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --bin)
      [[ $# -ge 2 ]] || { echo "error: --bin requires a path" >&2; exit 2; }
      OCELLUS_BIN="$2"
      shift 2
      ;;
    --bin=*)
      OCELLUS_BIN="${1#--bin=}"
      shift
      ;;
    --json)
      OUTPUT_JSON=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

resolve_bin() {
  if [[ -n "$OCELLUS_BIN" ]]; then
    if [[ ! -x "$OCELLUS_BIN" ]]; then
      echo "error: specified binary is not executable: $OCELLUS_BIN" >&2
      exit 1
    fi
    return
  fi

  local candidates=(
    "$SCRIPT_DIR/ocellus"
    "$SCRIPT_DIR/target/x86_64-unknown-linux-musl/release/ocellus"
    "$SCRIPT_DIR/target/aarch64-unknown-linux-musl/release/ocellus"
    "$SCRIPT_DIR/target/release/ocellus"
  )
  for c in "${candidates[@]}"; do
    if [[ -x "$c" ]]; then
      OCELLUS_BIN="$c"
      return
    fi
  done

  if command -v ocellus >/dev/null 2>&1; then
    OCELLUS_BIN="$(command -v ocellus)"
    return
  fi

  echo "error: could not find an ocellus executable (build with 'cargo build --release' or pass --bin <path>)" >&2
  exit 1
}

if ! command -v python3 >/dev/null 2>&1; then
  echo "error: python3 is required to run the local benchmark fixture server and high-resolution timer" >&2
  exit 1
fi

resolve_bin
OCELLUS_BIN="$(cd "$(dirname "$OCELLUS_BIN")" && pwd)/$(basename "$OCELLUS_BIN")"

WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/ocellus-bench.XXXXXX")"
cleanup() {
  OCELLUS_HOME="$WORK_DIR/home" "$OCELLUS_BIN" close >/dev/null 2>&1 || true
  rm -rf "$WORK_DIR"
}
trap cleanup EXIT

export OCELLUS_BIN
export OCELLUS_WORK_DIR="$WORK_DIR"
export OCELLUS_BENCH_JSON="$OUTPUT_JSON"

python3 - <<'PY'
import http.server
import json
import math
import os
import platform
import shutil
import socketserver
import subprocess
import threading
import time

BIN = os.environ["OCELLUS_BIN"]
WORK_DIR = os.environ["OCELLUS_WORK_DIR"]
JSON_MODE = os.environ["OCELLUS_BENCH_JSON"] == "1"
HOME_DIR = os.path.join(WORK_DIR, "home")
os.makedirs(HOME_DIR, exist_ok=True)

UPLOAD_FILE = os.path.join(WORK_DIR, "q4-audit-report.pdf")
with open(UPLOAD_FILE, "wb") as f:
    f.write(b"%PDF-1.4\n% Ocellus baseline benchmark fixture\n1 0 obj<<>>endobj\ntrailer<<>>\n%%EOF\n")

PORTAL_HTML = """<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>Ocellus Benchmark Portal</title></head>
<body>
  <nav>
    <a href="#overview">Overview</a>
    <a href="#reports">Reports</a>
    <a href="#uploads">Uploads</a>
    <a href="#audit">Audit Log</a>
    <a href="#team">Team</a>
    <a href="#billing">Billing</a>
    <a href="#keys">API Keys</a>
    <a href="#settings">Settings</a>
  </nav>
  <main>
    <h1>Document Submission Portal</h1>
    <p>Submit compliance packages and verify receipt status in real time.</p>
    <form id="uploadForm" onsubmit="return false;">
      <label for="titleInput">Submission Title</label>
      <input id="titleInput" type="text" placeholder="Enter title">
      <label for="catSelect">Category</label>
      <select id="catSelect">
        <option value="finance">Quarterly Finance</option>
        <option value="security">Security Audit</option>
        <option value="legal">Legal Compliance</option>
      </select>
      <input id="hiddenFile" type="file" style="display:none">
      <button id="chooseBtn" type="button" onclick="document.getElementById('hiddenFile').click()">Choose Document</button>
      <button id="dynBtn" type="button">Dynamic Upload</button>
      <label id="lblFile" for="hiddenFile">Pick via Label</label>
      <button id="submitBtn" type="button">Submit Package</button>
    </form>
    <div id="status" role="status" aria-live="polite">Ready</div>
    <table id="recentTable">
      <thead><tr><th>ID</th><th>Document</th><th>Owner</th><th>Status</th></tr></thead>
      <tbody>
        <tr><td>101</td><td>q1-ledger.pdf</td><td>alice</td><td>Verified</td></tr>
        <tr><td>102</td><td>q2-ledger.pdf</td><td>bob</td><td>Verified</td></tr>
        <tr><td>103</td><td>q3-ledger.pdf</td><td>carol</td><td>Verified</td></tr>
        <tr><td>104</td><td>soc2-evidence.zip</td><td>dave</td><td>Pending</td></tr>
        <tr><td>105</td><td>iso27001-map.csv</td><td>erin</td><td>Verified</td></tr>
        <tr><td>106</td><td>pen-test-2026.pdf</td><td>frank</td><td>Verified</td></tr>
        <tr><td>107</td><td>vendor-risk.xlsx</td><td>grace</td><td>Review</td></tr>
        <tr><td>108</td><td>gdpr-dpa.pdf</td><td>heidi</td><td>Verified</td></tr>
        <tr><td>109</td><td>access-matrix.json</td><td>ivan</td><td>Verified</td></tr>
        <tr><td>110</td><td>dr-drill-notes.md</td><td>judy</td><td>Verified</td></tr>
        <tr><td>111</td><td>iam-policy-diff.txt</td><td>karl</td><td>Verified</td></tr>
        <tr><td>112</td><td>sbom-release.spdx</td><td>laura</td><td>Verified</td></tr>
        <tr><td>113</td><td>cert-renewal.pem</td><td>mallory</td><td>Verified</td></tr>
      </tbody>
    </table>
    <iframe name="subFrame" src="/frame" width="400" height="120"></iframe>
  </main>
  <script>
    const hiddenFile = document.getElementById('hiddenFile');
    const statusEl = document.getElementById('status');
    document.getElementById('submitBtn').addEventListener('click', async () => {
      const f = hiddenFile.files && hiddenFile.files[0];
      const title = document.getElementById('titleInput').value || 'untitled';
      const fd = new FormData();
      if (f) fd.append('file', f);
      fd.append('title', title);
      const res = await fetch('/api/upload', { method: 'POST', body: fd });
      const data = await res.json();
      statusEl.textContent = 'Uploaded ' + (data.filename || (f ? f.name : 'none')) + ' (' + title + ')';
    });
    document.getElementById('dynBtn').addEventListener('click', () => {
      const inp = document.createElement('input');
      inp.type = 'file';
      inp.onchange = async () => {
        const f = inp.files && inp.files[0];
        if (!f) return;
        const fd = new FormData();
        fd.append('file', f);
        const res = await fetch('/api/upload', { method: 'POST', body: fd });
        const data = await res.json();
        statusEl.textContent = 'Dynamic uploaded ' + data.filename;
      };
      inp.click();
    });
  </script>
</body>
</html>
"""

FRAME_HTML = """<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>Nested Upload Frame</title></head>
<body>
  <input id="fFile" type="file">
  <div id="fStatus">Waiting</div>
  <script>
    document.getElementById('fFile').addEventListener('change', (e) => {
      const f = e.target.files && e.target.files[0];
      document.getElementById('fStatus').textContent = f ? ('Frame attached ' + f.name) : 'None';
    });
  </script>
</body>
</html>
"""

DOCS_SECTIONS = "\n".join(
    f"<section id='s{i}'><h2>Section {i}: Endpoint Reference v{i}</h2>"
    f"<p>Deterministic CDP transport specification for endpoint group {i}. "
    f"Use compact selectors and verification polling to avoid context bloat across multi-turn agent sessions.</p></section>"
    for i in range(1, 13)
)

DOCS_HTML = f"""<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>Ocellus API Documentation</title></head>
<body>
  <nav>
    <a href="#s1">Auth</a><a href="#s2">Sessions</a><a href="#s3">Snapshots</a>
    <a href="#s4">Uploads</a><a href="#s5">Verify</a><a href="#s6">Flows</a>
    <a href="#s7">Frames</a><a href="#s8">Downloads</a>
  </nav>
  <main>
    <h1>Ocellus Developer API Reference</h1>
    <button id="copySpecBtn" type="button">Copy OpenAPI Spec</button>
    <a id="downloadSdkLink" href="#sdk">Download SDK</a>
    <table>
      <thead><tr><th>Command</th><th>Purpose</th><th>Latency Target</th></tr></thead>
      <tbody>
        <tr><td>open</td><td>Navigate to URL</td><td>&lt;100 ms warm</td></tr>
        <tr><td>snapshot</td><td>Compact @ref view</td><td>&lt;20 ms</td></tr>
        <tr><td>upload</td><td>Attach &amp; verify file</td><td>&lt;120 ms</td></tr>
        <tr><td>verify</td><td>Poll DOM/HTTP state</td><td>&lt;15 ms</td></tr>
      </tbody>
    </table>
    {DOCS_SECTIONS}
  </main>
</body>
</html>
"""


class BenchHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, format, *args):
        pass

    def do_GET(self):
        if self.path.startswith("/portal"):
            body = PORTAL_HTML.encode()
        elif self.path.startswith("/frame"):
            body = FRAME_HTML.encode()
        elif self.path.startswith("/docs"):
            body = DOCS_HTML.encode()
        else:
            body = b"ok"
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0") or 0)
        raw = self.rfile.read(length) if length > 0 else b""
        filename = "q4-audit-report.pdf"
        text_preview = raw.decode("latin1", errors="ignore")
        marker = 'filename="'
        if marker in text_preview:
            part = text_preview.split(marker, 1)[1]
            filename = part.split('"', 1)[0] or filename
        payload = json.dumps({"ok": True, "filename": filename, "bytes": len(raw)}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)


class ReusableTCPServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True


server = ReusableTCPServer(("127.0.0.1", 0), BenchHandler)
port = server.server_address[1]
threading.Thread(target=server.serve_forever, daemon=True).start()
BASE_URL = f"http://127.0.0.1:{port}"


def run_cli(*args, check=True):
    env = os.environ.copy()
    env["OCELLUS_HOME"] = HOME_DIR
    t0 = time.perf_counter()
    proc = subprocess.run([BIN, *args], env=env, capture_output=True, text=True)
    ms = round((time.perf_counter() - t0) * 1000)
    out = (proc.stdout or "").strip()
    err = (proc.stderr or "").strip()
    if check and proc.returncode != 0:
        raise RuntimeError(f"command failed ({proc.returncode}): ocellus {' '.join(args)}\nstdout: {out}\nstderr: {err}")
    return {
        "ms": ms,
        "code": proc.returncode,
        "out": out,
        "err": err,
        "chars": len(out),
        "tokens_est": math.ceil(len(out) / 4) if out else 0,
    }


def read_proc_status(pid):
    path = f"/proc/{pid}/status"
    info = {}
    if os.path.exists(path):
        with open(path, "r") as f:
            for line in f:
                if ":" in line:
                    k, v = line.split(":", 1)
                    info[k.strip()] = v.strip()
        def kb(field):
            raw = info.get(field, "0 kB").split()[0]
            return int(raw) if raw.isdigit() else 0
        return {
            "rss_kb": kb("VmRSS"),
            "vmdata_kb": kb("VmData"),
            "threads": int(info.get("Threads", "1")),
        }
    # macOS / BSD fallback via ps
    p = subprocess.run(["ps", "-o", "rss=", "-p", str(pid)], capture_output=True, text=True)
    rss = int(p.stdout.strip()) if p.stdout.strip().isdigit() else 0
    return {"rss_kb": rss, "vmdata_kb": None, "threads": None}


def collect_descendants(root_pid):
    if not os.path.isdir("/proc"):
        return [root_pid]
    children_map = {}
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        stat_path = f"/proc/{entry}/stat"
        try:
            with open(stat_path, "r") as f:
                raw = f.read()
            rparen = raw.rfind(")")
            after = raw[rparen + 2 :].split()
            ppid = int(after[1])
            children_map.setdefault(ppid, []).append(int(entry))
        except Exception:
            continue
    seen = []
    stack = [root_pid]
    while stack:
        cur = stack.pop()
        if cur in seen or not os.path.exists(f"/proc/{cur}"):
            continue
        seen.append(cur)
        stack.extend(children_map.get(cur, []))
    return seen


def measure_memory():
    sess_file = os.path.join(HOME_DIR, "browser", "session.json")
    if not os.path.exists(sess_file):
        return None
    with open(sess_file, "r") as f:
        sess = json.load(f)
    chrome_pid = int(sess.get("pid", 0) or 0)
    daemon_pid = int(sess.get("daemon_pid", 0) or 0)
    d_stat = read_proc_status(daemon_pid) if daemon_pid else {}
    chrome_pids = collect_descendants(chrome_pid) if chrome_pid else []
    chrome_rss = sum(read_proc_status(p)["rss_kb"] for p in chrome_pids)
    return {
        "daemon_pid": daemon_pid,
        "daemon_rss_kb": d_stat.get("rss_kb", 0),
        "daemon_vmdata_kb": d_stat.get("vmdata_kb"),
        "daemon_threads": d_stat.get("threads"),
        "chrome_pid": chrome_pid,
        "chrome_procs": len(chrome_pids),
        "chrome_rss_kb": chrome_rss,
    }


def host_metadata():
    cpu_model = platform.processor() or platform.machine()
    mem_total_mb = None
    if os.path.exists("/proc/cpuinfo"):
        with open("/proc/cpuinfo", "r") as f:
            for line in f:
                if line.lower().startswith("model name"):
                    cpu_model = line.split(":", 1)[1].strip()
                    break
    if os.path.exists("/proc/meminfo"):
        with open("/proc/meminfo", "r") as f:
            for line in f:
                if line.startswith("MemTotal:"):
                    kb = int(line.split()[1])
                    mem_total_mb = round(kb / 1024)
                    break
    ver = run_cli("version", check=False)["out"]
    bin_bytes = os.path.getsize(BIN)
    return {
        "os": f"{platform.system()} {platform.release()} ({platform.machine()})",
        "cpu": cpu_model,
        "cpu_cores": os.cpu_count(),
        "ram_mb": mem_total_mb,
        "ocellus_version": ver,
        "binary_path": BIN,
        "binary_bytes": bin_bytes,
        "binary_kb": round(bin_bytes / 1024, 1),
    }


def reset_env():
    run_cli("close", check=False)
    shutil.rmtree(HOME_DIR, ignore_errors=True)
    os.makedirs(HOME_DIR, exist_ok=True)


meta = host_metadata()

# 1. Cold open + live memory footprint
reset_env()
cold_open = run_cli("open", f"{BASE_URL}/portal", "--allow-local")
memory = measure_memory()

# 2. Warm step-by-step workflow
warm_steps = {}
warm_steps["open_warm"] = run_cli("open", f"{BASE_URL}/portal", "--allow-local")
warm_steps["snapshot"] = run_cli("snapshot")
warm_steps["type"] = run_cli("type", "#titleInput", "Q4 Report 2026")
warm_steps["upload_submit"] = run_cli("upload", "#chooseBtn", UPLOAD_FILE, "--submit", "#submitBtn")
warm_steps["verify"] = run_cli("verify", "text", "Uploaded")
warm_steps["snapshot_diff"] = run_cli("snapshot", "--diff")
warm_steps["close"] = run_cli("close")

warm_total_ms = sum(v["ms"] for v in warm_steps.values())
warm_total_chars = sum(v["chars"] for v in warm_steps.values())

# 3. Cold batch `flow`
reset_env()
cold_flow = run_cli(
    "flow",
    f"open {BASE_URL}/portal --allow-local ; type #titleInput \"Q4 Report 2026\" ; upload #chooseBtn {UPLOAD_FILE} --submit #submitBtn ; verify text Uploaded ; close",
)

# 4. Warm batch `flow`
reset_env()
run_cli("open", f"{BASE_URL}/portal", "--allow-local")
warm_flow = run_cli(
    "flow",
    f"open {BASE_URL}/portal --allow-local ; snapshot ; type #titleInput \"Q4 Report 2026\" ; upload #chooseBtn {UPLOAD_FILE} --submit #submitBtn ; verify text Uploaded",
)
warm_flow_close = run_cli("close")

# 5. Docs token efficiency benchmark
run_cli("open", f"{BASE_URL}/docs", "--allow-local")
docs_bench = {
    "snapshot_default": run_cli("snapshot"),
    "snapshot_full": run_cli("snapshot", "--full"),
    "text": run_cli("text"),
    "extract_tables_csv": run_cli("extract", "--tables", "--csv"),
}
run_cli("close")

# 6. Functional 5-pattern upload verification matrix
upload_matrix = []

run_cli("open", f"{BASE_URL}/portal", "--allow-local")
r1 = run_cli("upload", "#chooseBtn", UPLOAD_FILE, "--submit", "#submitBtn")
upload_matrix.append({"pattern": "Button chooser + --submit", "ms": r1["ms"], "proof": r1["out"]})

run_cli("open", f"{BASE_URL}/portal", "--allow-local")
r2 = run_cli("upload", "#dynBtn", UPLOAD_FILE)
v2 = run_cli("verify", "text", "Dynamic uploaded")
upload_matrix.append({"pattern": "Dynamic JS createElement(input)", "ms": r2["ms"] + v2["ms"], "proof": r2["out"]})

run_cli("open", f"{BASE_URL}/portal", "--allow-local")
r3 = run_cli("upload", UPLOAD_FILE)
upload_matrix.append({"pattern": "Selectorless auto-discovery", "ms": r3["ms"], "proof": r3["out"]})

run_cli("open", f"{BASE_URL}/portal", "--allow-local")
r4 = run_cli("upload", "#lblFile", UPLOAD_FILE)
upload_matrix.append({"pattern": "Label trigger (<label for=...>)", "ms": r4["ms"], "proof": r4["out"]})

run_cli("open", f"{BASE_URL}/portal", "--allow-local")
r5 = run_cli("upload", "--frame", "subFrame", "#fFile", UPLOAD_FILE)
ft = run_cli("text", "--frame", "subFrame", "#fStatus")
upload_matrix.append({"pattern": "Iframe upload (--frame subFrame)", "ms": r5["ms"], "proof": f"{r5['out']} | {ft['out']}"})

run_cli("close")
server.shutdown()

report = {
    "host": meta,
    "cold_open": {"ms": cold_open["ms"], "chars": cold_open["chars"], "tokens_est": cold_open["tokens_est"]},
    "memory": memory,
    "warm_step_workflow": {
        "steps": {k: {"ms": v["ms"], "chars": v["chars"], "tokens_est": v["tokens_est"]} for k, v in warm_steps.items()},
        "total_ms": warm_total_ms,
        "total_chars": warm_total_chars,
        "total_tokens_est": math.ceil(warm_total_chars / 4),
    },
    "flow": {
        "cold_e2e_ms": cold_flow["ms"],
        "cold_e2e_chars": cold_flow["chars"],
        "cold_e2e_tokens_est": cold_flow["tokens_est"],
        "warm_ms": warm_flow["ms"],
        "warm_chars": warm_flow["chars"],
        "warm_tokens_est": warm_flow["tokens_est"],
        "warm_plus_close_ms": warm_flow["ms"] + warm_flow_close["ms"],
    },
    "docs_tokens": {
        k: {"ms": v["ms"], "chars": v["chars"], "tokens_est": v["tokens_est"]}
        for k, v in docs_bench.items()
    },
    "upload_matrix": upload_matrix,
}

if JSON_MODE:
    print(json.dumps(report, indent=2))
else:
    print("========================================================================")
    print(" Ocellus Machine Baseline Benchmark")
    print("========================================================================")
    print(f" Binary  : {meta['ocellus_version']} ({meta['binary_kb']} KB, {meta['binary_bytes']} B) -> {meta['binary_path']}")
    print(f" Host    : {meta['os']}")
    print(f" CPU/RAM : {meta['cpu']} ({meta['cpu_cores']} cores) | {meta['ram_mb']} MB RAM")
    print()
    print("1) Latency & Token Summary")
    print(f"  Cold launch + open             : {cold_open['ms']:>6} ms | {cold_open['chars']:>5} chars (~{cold_open['tokens_est']} tok)")
    print(f"  Warm step-by-step (7 calls)    : {warm_total_ms:>6} ms | {warm_total_chars:>5} chars (~{report['warm_step_workflow']['total_tokens_est']} tok)")
    print(f"  Warm batch `flow` (1 call)     : {warm_flow['ms']:>6} ms | {warm_flow['chars']:>5} chars (~{warm_flow['tokens_est']} tok)")
    print(f"  Cold batch `flow` (E2E)        : {cold_flow['ms']:>6} ms | {cold_flow['chars']:>5} chars (~{cold_flow['tokens_est']} tok)")
    print()
    print("2) Live Memory Footprint")
    if memory:
        vmdata = f", VmData {memory['daemon_vmdata_kb']} KB" if memory["daemon_vmdata_kb"] is not None else ""
        thr = f", Threads {memory['daemon_threads']}" if memory["daemon_threads"] is not None else ""
        print(f"  Daemon (`__daemon`)            : {memory['daemon_rss_kb']:>7} KB RSS{vmdata}{thr}")
        print(f"  Chrome tree                    : {memory['chrome_rss_kb']:>7} KB RSS ({memory['chrome_procs']} proc(s))")
    else:
        print("  (memory metrics unavailable)")
    print()
    print("3) Warm Step-by-Step Breakdown")
    for name, st in warm_steps.items():
        print(f"  {name:<16} {st['ms']:>6} ms | {st['chars']:>5} chars (~{st['tokens_est']} tok)")
    print()
    print("4) Docs Page Context Efficiency (12-section API docs)")
    for name, st in docs_bench.items():
        print(f"  {name:<20} {st['ms']:>5} ms | {st['chars']:>5} chars (~{st['tokens_est']} tok)")
    print()
    print("5) Functional Upload Verification Matrix (5/5 passed)")
    for item in upload_matrix:
        proof = item["proof"].replace("\n", " / ")
        if len(proof) > 72:
            proof = proof[:69] + "..."
        print(f"  [PASS] {item['pattern']:<34} {item['ms']:>4} ms | {proof}")
    print("========================================================================")
PY
