//! oc-lsp — Rust replacement for `oc-lsp-gate` + `oc-lsp-hook` (Python).
//!
//!   oc-lsp gate   PreToolUse:  deny only on LSP infrastructure failure.
//!   oc-lsp hook   PostToolUse: diagnostics after edit as additionalContext.
//!
//! Same stdin/stdout JSON contract and verdicts as the Python scripts. Speedups:
//!   * gate: a full `lsp-diag` preflight runs once per extension; a healthy verdict
//!     is cached for OC_LSP_GATE_TTL seconds (default 600) and later edits only
//!     check that the warm daemon socket answers (~1 ms instead of 0.3-18 s);
//!   * hook: talks to the warm lsp-daemon socket directly (no python3 + bun
//!     start-up); falls back to `lsp-diag` when the daemon cannot answer.

use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DEFAULT_TTL_MS: u64 = 10 * 60_000;
const WARM_READ_TIMEOUT: Duration = Duration::from_secs(120);

const EDIT_TOOLS: [&str; 5] = ["Edit", "Write", "MultiEdit", "NotebookEdit", "Update"];
const ASM_EXT: [&str; 2] = [".asm", ".s"];
const ASM_TIMEOUT_MS: u64 = 4_000;
const GATE_TIMEOUT_MS: u64 = 15_000;
const GATE_SUBPROCESS: Duration = Duration::from_secs(20);
const HOOK_SUBPROCESS: Duration = Duration::from_secs(45);
const NEVER_GATE_EXT: [&str; 33] = [
    ".log", ".lock", ".bak", ".orig", ".rej", ".patch", ".diff", ".tmp", ".png", ".jpg", ".jpeg",
    ".gif", ".webp", ".ico", ".pdf", ".zip", ".gz", ".xz", ".zst", ".tar", ".so", ".o", ".a",
    ".bin", ".db", ".sqlite", ".woff", ".woff2", ".ttf", ".otf", ".mp4", ".mp3", "",
];
const HOOK_EXT_FALLBACK: [&str; 37] = [
    ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".py", ".go", ".rs", ".c", ".h", ".cpp", ".hpp",
    ".java", ".sh", ".bash", ".zsh", ".json", ".yaml", ".yml", ".toml", ".sql", ".php", ".rb",
    ".lua", ".md", ".asm", ".s", ".tf", ".zig", ".vue", ".svelte", ".clj", ".pl", ".f90", ".rst",
    ".vim",
];

// ------------------------------------------------------------- path resolution
//
// One resolution order shared with `daemon/*.ts` and `plugin/lsp-activator.ts`:
//   data home:   $OC_LSP_HOME          -> $XDG_DATA_HOME/oc-lsp   -> ~/.local/share/oc-lsp
//   config home: $OC_LSP_CONFIG        -> $XDG_CONFIG_HOME/oc-lsp -> ~/.config/oc-lsp
//   socket:      $OC_LSP_SOCK (or legacy $LSP_SOCKET) -> <data>/lsp-daemon.sock
//   daemon:      $OC_LSP_DAEMON        -> <data>/lsp-daemon.ts
//   diag client: $OC_LSP_DIAG          -> <data>/lsp-diag.ts
//   servers:     $OC_LSP_SERVERS (or legacy $LSP_JSON) -> <config>/servers.json -> ./servers.json
//   intents:     $OC_LSP_INTENTS       -> <config>/intents.json

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var(key)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
}

fn home_dir() -> PathBuf {
    env_path("HOME").unwrap_or_else(|| PathBuf::from("."))
}

fn data_home() -> PathBuf {
    if let Some(p) = env_path("OC_LSP_HOME") {
        return p;
    }
    match env_path("XDG_DATA_HOME") {
        Some(p) => p.join("oc-lsp"),
        None => home_dir().join(".local/share/oc-lsp"),
    }
}

fn config_home() -> PathBuf {
    if let Some(p) = env_path("OC_LSP_CONFIG") {
        return p;
    }
    match env_path("XDG_CONFIG_HOME") {
        Some(p) => p.join("oc-lsp"),
        None => home_dir().join(".config/oc-lsp"),
    }
}

fn daemon_sock() -> PathBuf {
    env_path("OC_LSP_SOCK")
        .or_else(|| env_path("LSP_SOCKET")) // backwards compatibility
        .unwrap_or_else(|| data_home().join("lsp-daemon.sock"))
}

fn daemon_script() -> PathBuf {
    env_path("OC_LSP_DAEMON").unwrap_or_else(|| data_home().join("lsp-daemon.ts"))
}

fn diag_script() -> PathBuf {
    env_path("OC_LSP_DIAG").unwrap_or_else(|| data_home().join("lsp-diag.ts"))
}

fn servers_path() -> PathBuf {
    if let Some(p) = env_path("OC_LSP_SERVERS").or_else(|| env_path("LSP_JSON")) {
        return p;
    }
    let cfg = config_home().join("servers.json");
    if cfg.exists() {
        return cfg;
    }
    PathBuf::from("servers.json")
}

fn intents_path() -> PathBuf {
    env_path("OC_LSP_INTENTS").unwrap_or_else(|| config_home().join("intents.json"))
}

fn daemon_log() -> PathBuf {
    env_path("OC_LSP_LOG").unwrap_or_else(|| data_home().join("lsp-daemon.log"))
}

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// `$OC_LSP_BUN` -> `bun` on PATH.
fn bun_bin() -> String {
    env_or("OC_LSP_BUN", "bun")
}

/// PATH lookup without a shell; a value containing `/` is used as a path.
fn program_exists(program: &str) -> bool {
    if program.contains('/') {
        return Path::new(program).is_file();
    }
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(program).is_file()))
        .unwrap_or(false)
}

/// `lsp-diag` is a bun script in the data home; a custom `$OC_LSP_DIAG` may be a binary.
fn diag_command() -> Command {
    let script = diag_script();
    let is_script = script
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("ts") || e.eq_ignore_ascii_case("mts"));
    if is_script {
        let mut cmd = Command::new(bun_bin());
        cmd.arg(&script);
        cmd
    } else {
        Command::new(&script)
    }
}

fn load_servers() -> Map<String, Value> {
    std::fs::read_to_string(servers_path())
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn code_ext(servers: &Map<String, Value>) -> HashSet<String> {
    servers
        .values()
        .filter_map(|s| s.get("extensionToLanguage")?.as_object())
        .flat_map(|m| m.keys().map(|k| k.to_lowercase()))
        .collect()
}

/// `.ext` like Python `os.path.splitext` / Node `extname` (dotfiles have none).
fn ext_of(path: &Path) -> String {
    path.extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default()
}

/// Tool name match for gate/hook: OpenCode and Claude Code send lowercase
/// (`edit`, `write`), the lsp-gate plugin normalises to `Edit`. Case-insensitive
/// so both callers are handled.
fn is_edit_tool(tool: &str) -> bool {
    EDIT_TOOLS.iter().any(|t| t.eq_ignore_ascii_case(tool))
}

fn tool_path(input: &Value) -> Option<PathBuf> {
    let raw = ["file_path", "notebook_path", "path"]
        .iter()
        .filter_map(|k| input.get(*k)?.as_str())
        .find(|s| !s.is_empty())?;
    let expanded = match raw.strip_prefix("~/") {
        Some(rest) => PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(rest),
        None => PathBuf::from(raw),
    };
    let abs = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir().ok()?.join(expanded)
    };
    Some(normalize(&abs))
}

/// Lexical normalisation like `os.path.abspath` (no symlink resolution).
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn daemon_alive() -> bool {
    let sock = daemon_sock();
    sock.exists() && UnixStream::connect(&sock).is_ok()
}

struct RunOut {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// Run a command with a hard timeout; `None` = timed out (child killed).
fn run_with_timeout(cmd: &mut Command, limit: Duration) -> std::io::Result<Option<RunOut>> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut out_pipe = child.stdout.take().expect("piped stdout");
    let mut err_pipe = child.stderr.take().expect("piped stderr");
    let out_t = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out_pipe.read_to_string(&mut s);
        s
    });
    let err_t = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err_pipe.read_to_string(&mut s);
        s
    });
    let deadline = Instant::now() + limit;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break Some(st);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let stdout = out_t.join().unwrap_or_default();
    let stderr = err_t.join().unwrap_or_default();
    Ok(status.map(|st| RunOut {
        code: st.code(),
        stdout,
        stderr,
    }))
}

fn emit(v: &Value) {
    let mut o = std::io::stdout().lock();
    let _ = writeln!(o, "{v}");
}

fn read_stdin_json() -> Option<Value> {
    let mut s = String::new();
    std::io::stdin().read_to_string(&mut s).ok()?;
    serde_json::from_str(&s).ok()
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

// ------------------------------------------------------------------- gate

fn allow(note: &str) {
    let mut out = Map::new();
    if !note.is_empty() {
        out.insert("systemMessage".into(), note.into());
    }
    emit(&Value::Object(out));
}

fn deny(reason: &str) {
    let first = reason.lines().next().unwrap_or("");
    emit(&json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": reason,
        },
        "systemMessage": format!("LSP gate denied edit: {first}"),
    }));
}

/// `lsp-diag` prints `<file>  (<server>: <N> diagnostik)` as the first line when
/// it really produced diagnostics. Exit code 1 therefore means "diagnostics in
/// the file", **not** a crashed server — and diagnostic text itself may
/// legitimately contain strings like `ENOENT` or `Bun`. Denying the edit on
/// such text deadlocked the gate: the edit that fixes the error was refused.
fn looks_like_diagnostics(out: &str) -> bool {
    out.lines()
        .next()
        .is_some_and(|line| line.contains(" diagnostik)"))
}

/// Text hint that `lsp-diag` itself died (no diagnostics header present).
fn looks_like_crash(out: &str) -> bool {
    out.contains("ENOENT") || out.contains("at spawn") || out.contains("Bun v")
}

fn cache_path() -> PathBuf {
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(dir).join("oc-lsp-gate-ok.json")
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn read_cache() -> Map<String, Value> {
    std::fs::read_to_string(cache_path())
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn cache_fresh(ext: &str) -> bool {
    let ttl = env_u64("OC_LSP_GATE_TTL", 600);
    ttl > 0
        && read_cache()
            .get(ext)
            .and_then(Value::as_u64)
            .is_some_and(|t| now_secs().saturating_sub(t) < ttl)
}

fn cache_ok(ext: &str) {
    let mut m = read_cache();
    m.insert(ext.into(), now_secs().into());
    let tmp = cache_path().with_extension(format!("tmp{}", std::process::id()));
    if std::fs::write(&tmp, Value::Object(m).to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, cache_path());
    }
}

fn gate() {
    if matches!(
        std::env::var("LSP_GATE")
            .unwrap_or_default()
            .to_lowercase()
            .as_str(),
        "off" | "0" | "false"
    ) {
        return allow("");
    }
    let Some(data) = read_stdin_json() else {
        return allow("LSP gate: unreadable hook input, edit passed through.");
    };
    if !data.is_object() {
        return allow("LSP gate: unexpected hook input shape, edit passed through.");
    }
    if data.get("hook_event_name").and_then(Value::as_str) != Some("PreToolUse") {
        return;
    }
    let tool = data.get("tool_name").and_then(Value::as_str).unwrap_or("");
    if !is_edit_tool(tool) {
        return;
    }
    let Some(input) = data.get("tool_input").filter(|v| v.is_object()) else {
        return;
    };
    let Some(path) = tool_path(input) else {
        return allow("LSP gate: no path in tool input, edit passed through.");
    };
    let ext = ext_of(&path).to_lowercase();
    if NEVER_GATE_EXT.contains(&ext.as_str()) {
        return allow("");
    }
    if !code_ext(&load_servers()).contains(&ext) {
        return allow(&format!(
            "LSP gate: no LSP server in servers.json for '{ext}' — edit of {} passed through without check.",
            file_name(&path)
        ));
    }
    if !path.is_file() {
        return allow(&format!(
            "LSP gate: {} does not exist yet — check will run after write (PostToolUse).",
            file_name(&path)
        ));
    }
    // Fast path: this extension's server was verified recently and the daemon is up.
    if cache_fresh(&ext) && daemon_alive() {
        return; // same as a clean lsp-diag run (exit 0): no output
    }

    let timeout = if ASM_EXT.contains(&ext.as_str()) {
        ASM_TIMEOUT_MS
    } else {
        GATE_TIMEOUT_MS
    };
    let mut cmd = diag_command();
    cmd.arg("--timeout").arg(timeout.to_string()).arg(&path);
    let res = match run_with_timeout(&mut cmd, GATE_SUBPROCESS) {
        Ok(Some(r)) => r,
        Ok(None) => {
            return allow(&format!(
                "LSP gate: lsp-diag for {} did not complete in {} s — edit passed through.",
                file_name(&path),
                GATE_SUBPROCESS.as_secs()
            ));
        }
        Err(e) => {
            return allow(&format!(
                "LSP gate: lsp-diag failed ({e}) — edit passed through."
            ))
        }
    };
    let out = match res.stdout.trim() {
        "" => res.stderr.trim().to_string(),
        s => s.to_string(),
    };
    let silent_ok = out.contains("žádná diagnostika do");
    match res.code {
        Some(1) if !out.is_empty() => {
            if !looks_like_diagnostics(&out) && looks_like_crash(&out) {
                return deny(&format!(
                    "LSP server for '{ext}' crashed on start — gate is fail-closed ({}).\nFix servers.json/binary, or use `LSP_GATE=off`.",
                    out.lines().next().unwrap_or("no output")
                ));
            }
            cache_ok(&ext);
            allow(&format!(
                "LSP: target file already contains errors — allowing corrective edit; post-edit state reported by PostToolUse hook. Previous lsp-diag finding:\n{out}"
            ))
        }
        Some(124) => {
            cache_ok(&ext);
            allow(&format!(
                "LSP gate: server for '{ext}' responds but emits no diagnostics — edit of {} passed through.",
                file_name(&path)
            ))
        }
        Some(2) if silent_ok => {
            cache_ok(&ext);
            allow(&format!(
                "LSP gate: server for '{ext}' responds but emits no diagnostics — edit of {} passed through.",
                file_name(&path)
            ))
        }
        Some(2) => deny(&format!(
            "LSP server for '{ext}' not available ({}) — gate is fail-closed. Use `LSP_GATE=off` only exceptionally.",
            if out.is_empty() { "no output" } else { &out }
        )),
        Some(0) => cache_ok(&ext),
        _ => {}
    }
}

// ------------------------------------------------------------------- hook

fn pick_server(servers: &Map<String, Value>, ext: &str) -> Option<String> {
    servers.iter().find_map(|(name, cfg)| {
        cfg.get("extensionToLanguage")?
            .get(ext)
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
            .map(|_| name.clone())
    })
}

/// Ask the warm daemon directly. `None` = daemon unavailable or refused.
fn diags_via_daemon(
    file: &Path,
    server: &str,
    timeout_ms: u64,
    grace_ms: u64,
) -> Option<Vec<Value>> {
    let sock = daemon_sock();
    let mut stream = UnixStream::connect(&sock).ok()?;
    let limit = Duration::from_millis(timeout_ms + grace_ms + 10_000).min(HOOK_SUBPROCESS);
    stream.set_read_timeout(Some(limit)).ok()?;
    let req = json!({
        "file": file.to_string_lossy(),
        "server": server,
        "timeoutMs": timeout_ms,
        "graceMs": grace_ms,
    });
    writeln!(stream, "{req}").ok()?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).ok()?;
    let reply: Value = serde_json::from_str(line.trim()).ok()?;
    if reply.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    reply.get("diags")?.as_array().cloned()
}

/// Same text as `lsp-diag` stdout for one file.
fn format_diags(file: &Path, server: &str, diags: &mut [Value]) -> String {
    const SEV: [&str; 5] = ["?", "error", "warning", "info", "hint"];
    let num = |d: &Value, k: &str| d.get(k).and_then(Value::as_i64).unwrap_or(0);
    diags.sort_by_key(|d| (num(d, "line"), num(d, "start")));
    let mut s = format!("{}  ({server}: {} diagnostik)", file.display(), diags.len());
    for d in diags.iter() {
        let (line, start, end) = (num(d, "line"), num(d, "start"), num(d, "end"));
        let sev = SEV
            .get(num(d, "severity") as usize)
            .copied()
            .unwrap_or("info");
        let code = match d.get("code") {
            Some(Value::String(c)) if !c.is_empty() => format!(" [{c}]"),
            Some(Value::Number(c)) => format!(" [{c}]"),
            _ => String::new(),
        };
        let range = if end > start + 1 {
            format!("{line}:{start}-{end}")
        } else {
            format!("{line}:{start}")
        };
        let msg = d
            .get("msg")
            .and_then(Value::as_str)
            .unwrap_or("")
            .lines()
            .next()
            .unwrap_or("");
        s.push_str(&format!("\n  {range:<12} {sev:<8} {msg}{code}"));
    }
    s
}

fn hook() {
    let Some(data) = read_stdin_json() else {
        return;
    };
    if !data.is_object() {
        return;
    }
    match data.get("hook_event_name") {
        None | Some(Value::Null) => {}
        Some(v) if v.as_str() == Some("PostToolUse") => {}
        _ => return,
    }
    let tool = data.get("tool_name").and_then(Value::as_str).unwrap_or("");
    if !is_edit_tool(tool) {
        return;
    }
    let Some(input) = data.get("tool_input").filter(|v| v.is_object()) else {
        return;
    };
    let Some(path) = tool_path(input) else { return };
    if !path.is_file() {
        return;
    }
    let servers = load_servers();
    let mut exts = code_ext(&servers);
    if exts.is_empty() {
        exts = HOOK_EXT_FALLBACK.iter().map(|s| s.to_string()).collect();
    }
    let ext = ext_of(&path);
    let ext_lower = ext.to_lowercase();
    if !exts.contains(&ext_lower) {
        return;
    }
    let is_asm = ASM_EXT.contains(&ext_lower.as_str());

    // Fast path: warm daemon over the unix socket.
    if std::env::var("LSP_NO_DAEMON").is_err() {
        if let Some(server) = pick_server(&servers, &ext) {
            let timeout = if is_asm {
                ASM_TIMEOUT_MS
            } else {
                env_u64("LSP_TIMEOUT_MS", 30_000)
            };
            let grace = env_u64("LSP_GRACE_MS", 1_200);
            if let Some(mut diags) = diags_via_daemon(&path, &server, timeout, grace) {
                let errors = diags
                    .iter()
                    .filter(|d| d.get("severity").and_then(Value::as_i64) == Some(1))
                    .count();
                if errors > 0 {
                    report(&format_diags(&path, &server, &mut diags));
                }
                return;
            }
        }
    }

    // Fallback: the bun client (starts the daemon or uses the cold path).
    let mut cmd = diag_command();
    if is_asm {
        cmd.arg("--timeout").arg(ASM_TIMEOUT_MS.to_string());
    }
    cmd.arg(&path);
    let Ok(Some(res)) = run_with_timeout(&mut cmd, HOOK_SUBPROCESS) else {
        return;
    };
    if res.code != Some(1) {
        return;
    }
    let out = match res.stdout.trim() {
        "" => res.stderr.trim(),
        s => s,
    };
    if !out.is_empty() {
        report(out);
    }
}

// ------------------------------------------------------- daemon: status/sleep

/// Jeden požadavek na teplý daemon (stejný protokol jako `lsp-diag`).
fn daemon_call(req: &Value) -> Option<Value> {
    daemon_call_timeout(req, Duration::from_secs(5))
}

/// `oc-lsp status` — který server právě nespí (a jak dlouho je idle).
fn status() {
    let Some(reply) = daemon_call(&json!({"op": "status"})) else {
        println!(
            "lsp-daemon neběží — všechny LSP servery spí (probudí se prvním lsp-diag voláním)."
        );
        return;
    };
    let idle_s = reply.get("idleMs").and_then(Value::as_u64).unwrap_or(0) / 1000;
    let entries = reply
        .get("entries")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if entries.is_empty() {
        println!("pool prázdný — všechny LSP servery spí (idle timeout {idle_s} s).");
        return;
    }
    println!("běžící LSP servery (idle timeout {idle_s} s):");
    for e in &entries {
        println!(
            "  {:<12} root={}  idle={}s  requests={} docs={}",
            e.get("server").and_then(Value::as_str).unwrap_or("?"),
            e.get("root").and_then(Value::as_str).unwrap_or("?"),
            e.get("idleSec").and_then(Value::as_i64).unwrap_or(-1),
            e.get("requests").and_then(Value::as_u64).unwrap_or(0),
            e.get("docs").and_then(Value::as_u64).unwrap_or(0),
        );
    }
}

/// `oc-lsp sleep` — okamžitě uspí všechny jazykové servery (daemon sám usne do minuty).
fn sleep_all() {
    match daemon_call(&json!({"op": "sleep"})) {
        Some(reply) => {
            let killed = reply.get("killed").and_then(Value::as_u64).unwrap_or(0);
            println!("uspáno: {killed} serverů (procesy ukončeny, daemon sám usne do 60 s).");
        }
        None => println!("lsp-daemon neběží — už spí."),
    }
}

// -------------------------------------------------- activator: on/off/list/suggest

/// `300`/`300s`/`10m`/`2h` → ms. Holé číslo = sekundy. `None` = neplatné.
fn parse_ttl(raw: &str) -> Option<u64> {
    let s = raw.trim().to_lowercase();
    if s.is_empty() {
        return None;
    }
    let (digits, mult) = match s.chars().last()? {
        'h' => (&s[..s.len() - 1], 3_600_000u64),
        'm' => (&s[..s.len() - 1], 60_000u64),
        's' => (&s[..s.len() - 1], 1_000u64),
        _ => (s.as_str(), 1_000u64),
    };
    let value: u64 = digits.parse().ok()?;
    if value == 0 {
        return None;
    }
    value.checked_mul(mult)
}

/// 600000 → `10m`, 10000 → `10s`, 250 → `250ms` (čitelné TTL v `on`/`list`).
fn human_duration(ms: u64) -> String {
    if ms % 3_600_000 == 0 {
        format!("{}h", ms / 3_600_000)
    } else if ms % 60_000 == 0 {
        format!("{}m", ms / 60_000)
    } else if ms % 1_000 == 0 {
        format!("{}s", ms / 1_000)
    } else {
        format!("{ms}ms")
    }
}

/// Jeden požadavek na daemon s vlastním read timeoutem (warm může inicializovat minutu).
fn daemon_call_timeout(req: &Value, read_timeout: Duration) -> Option<Value> {
    let sock = daemon_sock();
    let mut stream = UnixStream::connect(&sock).ok()?;
    stream.set_read_timeout(Some(read_timeout)).ok()?;
    writeln!(stream, "{req}").ok()?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).ok()?;
    serde_json::from_str(line.trim()).ok()
}

/// Cesta k intents (env override jako u `suggest`).
fn intents_json() -> Value {
    std::fs::read_to_string(intents_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({"settings": {"score_floor": 2}, "servers": {}}))
}

/// `settings.skip_if_running` — default true, jen explicitní `false` vypíná.
fn skip_if_running() -> bool {
    intents_json()
        .pointer("/settings/skip_if_running")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

/// `command` v `.lsp.json` je string i pole → basename prvního tokenu.
fn server_binary(servers: &Map<String, Value>, name: &str) -> Option<String> {
    let raw = match servers.get(name)?.get("command")? {
        Value::String(s) => s.as_str(),
        Value::Array(a) => a.first()?.as_str()?,
        _ => return None,
    };
    let base = raw.rsplit('/').next().unwrap_or(raw);
    if base.is_empty() {
        None
    } else {
        Some(base.to_string())
    }
}

/// PIDy, které drží náš daemon v poolu (`list` → `pid`) — ty se za „cizí" nepovažují.
fn own_pool_pids() -> Vec<u32> {
    if !daemon_alive() {
        return Vec::new();
    }
    daemon_call(&json!({"op": "list"}))
        .and_then(|r| r.get("entries").and_then(Value::as_array).cloned())
        .map(|entries| {
            entries
                .iter()
                .filter_map(|e| e.get("pid").and_then(Value::as_u64))
                .filter_map(|p| u32::try_from(p).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// `kill(pid, 0)` bez libc: /bin/kill -0 (procps), fallback /proc.
fn pid_alive(pid: u32) -> bool {
    if let Ok(st) = Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        return st.success();
    }
    Path::new(&format!("/proc/{pid}")).exists()
}

fn base_name(tok: &str) -> &str {
    tok.rsplit('/').next().unwrap_or(tok)
}

/// Interprety, u kterých je server v `argv[1]` (shebang: `python3 /path/script`).
const INTERPRETERS: [&str; 13] = [
    "python", "python3", "node", "nodejs", "bun", "deno", "sh", "bash", "zsh", "ruby", "perl",
    "php", "java",
];

/// Shoda jen na přesný basename tokenu (žádný substring): argv[0], a u interpretu
/// také argv[1] (`python3 /x/pyright-langserver`) nebo argv[2] za `-jar`/`-m`.
fn argv_matches(target: &str, argv: &[&str]) -> bool {
    let Some(a0) = argv.first() else { return false };
    if base_name(a0) == target {
        return true;
    }
    if !INTERPRETERS.contains(&base_name(a0)) {
        return false;
    }
    let Some(a1) = argv.get(1) else { return false };
    if base_name(a1) == target {
        return true;
    }
    if matches!(*a1, "-jar" | "-m") {
        if let Some(a2) = argv.get(2) {
            return base_name(a2) == target;
        }
    }
    false
}

/// Projde `ps -eo pid=,args=` výstup, vrátí nejnižší cizí PID se shodným basename.
/// Vyloučí vlastní proces a PIDy z našeho poolu.
fn find_pid_in_ps(out: &str, target: &str, own: &[u32], self_pid: u32) -> Option<u32> {
    let mut found: Option<u32> = None;
    for line in out.lines() {
        let toks: Vec<&str> = line.split_whitespace().collect();
        if toks.len() < 2 {
            continue;
        }
        let Ok(pid) = toks[0].parse::<u32>() else {
            continue;
        };
        if pid == self_pid || own.contains(&pid) {
            continue;
        }
        if argv_matches(target, &toks[1..]) && found.is_none_or(|f| pid < f) {
            found = Some(pid);
        }
    }
    found
}

/// Najde server běžící mimo náš pool (OpenCode `lsp` blok) podle basename binárky.
fn running_outside_pool(target: &str, own: &[u32]) -> Option<u32> {
    let self_pid = std::process::id();
    if cfg!(target_os = "linux") {
        let out = Command::new("ps")
            .args(["-eo", "pid=,args="])
            .stdin(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        find_pid_in_ps(&String::from_utf8_lossy(&out.stdout), target, own, self_pid)
    } else {
        // Mimo Linux: pgrep -f na plnou cestu by mohl chytit i shell; basename
        // stačí, protože jde jen o rozhodnutí „nezahřívat".
        let out = Command::new("pgrep").arg("-x").arg(target).output().ok()?;
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.trim().parse::<u32>().ok())
            .find(|p| *p != self_pid && !own.contains(p))
    }
}

/// Spustí daemon, když socket chybí; čeká max 5 s na socket. Jen pro `on`.
/// Spustí daemon, když socket chybí; čeká max 5 s na socket. Jen pro `on`.
fn ensure_daemon() -> Result<(), String> {
    if daemon_alive() {
        return Ok(());
    }
    let bun = bun_bin();
    let script = daemon_script();
    let missing = || format!("daemon nenalezen: {} — spusť install.sh", script.display());
    if !script.is_file() || !program_exists(&bun) {
        return Err(missing());
    }
    let log = daemon_log();
    if let Some(dir) = log.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let log_out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .ok();
    let log_err = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .ok();
    let mut cmd = Command::new(&bun);
    cmd.arg(&script)
        .stdin(Stdio::null())
        .stdout(log_out.map(Stdio::from).unwrap_or_else(Stdio::null))
        .stderr(log_err.map(Stdio::from).unwrap_or_else(Stdio::null));
    if cmd.spawn().is_err() {
        return Err(missing());
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if daemon_alive() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(format!(
        "lsp-daemon se nepodařilo spustit (log {})",
        log.display()
    ))
}

/// `oc-lsp on <server> [--root <dir>] [--ttl 10m] [--json] [--force]`
fn cmd_on(args: &[String]) {
    let mut server: Option<String> = None;
    let mut root: Option<String> = None;
    let mut ttl_ms = DEFAULT_TTL_MS;
    let mut as_json = false;
    let mut force = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => as_json = true,
            "--force" => force = true,
            "--root" => {
                i += 1;
                match args.get(i) {
                    Some(v) => root = Some(v.clone()),
                    None => usage_exit("on: --root potřebuje cestu"),
                }
            }
            "--ttl" => {
                i += 1;
                match args.get(i).and_then(|v| parse_ttl(v)) {
                    Some(v) => ttl_ms = v,
                    None => usage_exit("on: --ttl potřebuje 300|300s|10m|2h"),
                }
            }
            flag if flag.starts_with("--") => usage_exit(&format!("on: neznámý přepínač {flag}")),
            value => {
                if server.is_some() {
                    usage_exit("on: více serverů najednou nejde");
                }
                server = Some(value.to_string());
            }
        }
        i += 1;
    }
    let Some(server) = server else {
        usage_exit("on: chybí <server>")
    };
    let root_dir = match root {
        Some(dir) => dir,
        None => std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
    };
    if !Path::new(&root_dir).is_dir() {
        eprintln!("oc-lsp on: root není adresář: {root_dir}");
        std::process::exit(1);
    }
    // Single-pool: server, který už běží mimo nás (OpenCode `lsp` blok), nezahřívat.
    // `--force` tenhle krok přeskakuje úplně.
    if !force && skip_if_running() {
        let servers = load_servers();
        if let Some(bin) = server_binary(&servers, &server) {
            let own = own_pool_pids();
            if let Some(pid) = running_outside_pool(&bin, &own) {
                if as_json {
                    println!(
                        "{}",
                        json!({"ok": true, "skipped": true, "reason": "already_running", "pid": pid})
                    );
                } else {
                    println!("{server} už běží mimo náš pool (pid {pid}) — přeskakuji");
                }
                eprintln!("skip already_running server={server} pid={pid}");
                return; // exit 0 — nezahříváme, daemona vůbec nebudíme
            }
        }
    }
    if let Err(why) = ensure_daemon() {
        eprintln!("oc-lsp on: {why}");
        std::process::exit(1);
    }
    let req = json!({"op": "warm", "server": server, "root": root_dir, "ttlMs": ttl_ms});
    let Some(reply) = daemon_call_timeout(&req, WARM_READ_TIMEOUT) else {
        eprintln!("oc-lsp on: daemon neodpověděl");
        std::process::exit(1);
    };
    if as_json {
        println!("{reply}");
        if reply.get("ok").and_then(Value::as_bool) != Some(true) {
            std::process::exit(1);
        }
        return;
    }
    if reply.get("ok").and_then(Value::as_bool) != Some(true) {
        eprintln!(
            "oc-lsp on: {}",
            reply
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("neznámá chyba")
        );
        std::process::exit(1);
    }
    let pid = reply
        .get("pid")
        .and_then(Value::as_i64)
        .map(|p| p.to_string())
        .unwrap_or_else(|| "?".into());
    let root_out = reply
        .get("root")
        .and_then(Value::as_str)
        .unwrap_or(&root_dir);
    println!(
        "{} warm root={} pid={} ({})",
        server,
        root_out,
        pid,
        human_duration(ttl_ms)
    );
}

/// `oc-lsp off [<server> | --all]` — bez daemona jen zpráva, exit 0.
fn cmd_off(args: &[String]) {
    let mut server: Option<String> = None;
    let mut all = false;
    for arg in args {
        match arg.as_str() {
            "--all" => all = true,
            flag if flag.starts_with("--") => usage_exit(&format!("off: neznámý přepínač {flag}")),
            value => {
                if server.is_some() {
                    usage_exit("off: více serverů najednou nejde (nebo --all)");
                }
                server = Some(value.to_string());
            }
        }
    }
    if !all && server.is_none() {
        usage_exit("off: zadej <server> nebo --all");
    }
    if !daemon_alive() {
        println!("lsp-daemon neběží — nic k vypnutí.");
        return;
    }
    let req = if all {
        json!({"op": "kill", "all": true})
    } else {
        json!({"op": "kill", "server": server.unwrap_or_default()})
    };
    match daemon_call(&req) {
        Some(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
            let killed = reply.get("killed").and_then(Value::as_u64).unwrap_or(0);
            println!("killed:{killed}");
        }
        Some(reply) => {
            eprintln!(
                "oc-lsp off: {}",
                reply
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("chyba")
            );
            std::process::exit(1);
        }
        None => println!("lsp-daemon neběží — nic k vypnutí."),
    }
}

/// `oc-lsp list [--json]` — tabulka poolu včetně TTL; daemona nebudí.
fn cmd_list(args: &[String]) {
    let as_json = args.iter().any(|a| a == "--json");
    let reply = if daemon_alive() {
        daemon_call(&json!({"op": "list"}))
    } else {
        None
    };
    if as_json {
        match reply {
            Some(value) => println!("{value}"),
            None => println!(
                "{}",
                json!({"ok": true, "entries": [], "idleMs": 0, "daemon": false})
            ),
        }
        return;
    }
    let Some(reply) = reply else {
        println!("nic");
        println!("lsp-daemon neběží — žádný server nespí.");
        return;
    };
    let entries = reply
        .get("entries")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if entries.is_empty() {
        println!("nic");
        return;
    }
    println!(
        "{:<14} {:<32} {:>6} {:>6} {:>5} {:>5}",
        "server", "root", "idle", "ttl", "reqs", "docs"
    );
    for e in &entries {
        let ttl = e.get("ttlMs").and_then(Value::as_u64).unwrap_or(0);
        println!(
            "{:<14} {:<32} {:>6} {:>6} {:>5} {:>5}",
            e.get("server").and_then(Value::as_str).unwrap_or("?"),
            e.get("root").and_then(Value::as_str).unwrap_or("?"),
            format!(
                "{}s",
                e.get("idleSec").and_then(Value::as_i64).unwrap_or(-1)
            ),
            human_duration(ttl),
            e.get("requests").and_then(Value::as_u64).unwrap_or(0),
            e.get("docs").and_then(Value::as_u64).unwrap_or(0),
        );
    }
}

/// `oc-lsp gc [--json]` — uklidí pool entry s mrtvým PID (po `kill -9`, restartu…).
fn cmd_gc(args: &[String]) {
    let as_json = args.iter().any(|a| a == "--json");
    for arg in args {
        if arg.starts_with("--") && arg != "--json" {
            usage_exit(&format!("gc: neznámý přepínač {arg}"));
        }
    }
    let reply = if daemon_alive() {
        daemon_call(&json!({"op": "list"}))
    } else {
        None
    };
    let Some(reply) = reply else {
        println!("gc: daemon spí, nic k úklidu");
        return;
    };
    let entries = reply
        .get("entries")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut removed: Vec<(String, u32)> = Vec::new();
    let mut alive = 0usize;
    for e in &entries {
        let server = e
            .get("server")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_string();
        match e
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|p| u32::try_from(p).ok())
        {
            None => alive += 1, // spící/pending entry — žádný mrtvý pid
            Some(pid) if pid_alive(pid) => alive += 1,
            Some(pid) => removed.push((server, pid)),
        }
    }
    for (server, pid) in &removed {
        let _ = daemon_call(&json!({"op": "kill", "server": server}));
        if !as_json {
            println!("gc: odstraněn {server} (mrtvý pid {pid})");
        }
    }
    if as_json {
        let rows: Vec<Value> = removed
            .iter()
            .map(|(s, p)| json!({"server": s, "pid": p}))
            .collect();
        println!(
            "{}",
            json!({"ok": true, "removed": rows, "dead": removed.len(), "alive": alive})
        );
    } else if removed.is_empty() {
        println!("gc: vše živé ({alive})");
    } else {
        println!("gc: {} mrtvých, {} živých", removed.len(), alive);
    }
}

/// Lowercase + ASCII fold (čeština/němčina) pro shodu klíčových slov.
fn fold_ascii(input: &str) -> String {
    input
        .to_lowercase()
        .chars()
        .map(|c| match c {
            'á' | 'à' | 'ä' | 'â' | 'ã' | 'å' => 'a',
            'č' | 'ç' => 'c',
            'ď' | 'ð' => 'd',
            'é' | 'è' | 'ě' | 'ë' | 'ê' => 'e',
            'í' | 'ì' | 'î' | 'ï' | 'ı' => 'i',
            'ň' | 'ñ' => 'n',
            'ó' | 'ò' | 'ö' | 'ô' | 'õ' => 'o',
            'ř' => 'r',
            'š' | 'ś' => 's',
            'ß' => 's',
            'ť' | 'þ' => 't',
            'ú' | 'ů' | 'ù' | 'ü' | 'û' => 'u',
            'ý' | 'ÿ' => 'y',
            'ž' | 'ź' | 'ż' => 'z',
            other => other,
        })
        .collect()
}

fn words(input: &str) -> Vec<String> {
    fold_ascii(input)
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// Filename-ish tokens (`main.py`, `lsp-daemon.ts`) — the dot is kept so extensions survive.
fn file_tokens(input: &str) -> HashSet<String> {
    fold_ascii(input)
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '.')
        .filter(|t| t.contains('.') && t.len() > 1)
        .map(str::to_string)
        .collect()
}

/// Klíčové slovo sedí, když v textu jsou všechny jeho alfanumerické části (`.py` → `py`).
fn kw_hit(text_words: &HashSet<String>, keyword: &str) -> bool {
    let parts = words(keyword);
    !parts.is_empty() && parts.iter().all(|p| text_words.contains(p))
}

fn mentions_name(text_words: &HashSet<String>, server: &str) -> bool {
    let parts = words(server);
    !parts.is_empty() && parts.iter().all(|p| text_words.contains(p))
}

fn hits(text_words: &HashSet<String>, list: Option<&Value>) -> u64 {
    list.and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .filter(|kw| kw_hit(text_words, kw))
                .count() as u64
        })
        .unwrap_or(0)
}

/// Vypnuté/meta dotazy: nesmí armovat server (T3b).
const DEFAULT_META_KEYWORDS: &[&str] = &[
    "vypni", "vypnout", "vypnuty", "vypni ho", "stop", "zastav", "status", "stav", "proc", "bezi",
    "kolik", "why", "disable", "kill", "restart", "running", "still", "uz",
];
/// Akční slovesa: přebíjejí meta-guard („oprav chybu…“ není dotaz na stav).
const DEFAULT_ACTION_KEYWORDS: &[&str] = &[
    "oprav",
    "opravit",
    "fix",
    "refaktor",
    "refaktoruj",
    "napis",
    "vytvor",
    "pridej",
    "uprav",
    "zmen",
    "implementuj",
    "debuguj",
    "analyzuj",
    "zkontroluj",
    "otestuj",
    "build",
    "sestav",
    "review",
    "dopln",
    "vysvetli",
];

fn setting_i64(settings: Option<&Value>, key: &str, default: i64) -> i64 {
    settings
        .and_then(|s| s.get(key))
        .and_then(Value::as_i64)
        .unwrap_or(default)
}

/// Klíčová slova ze settings, nebo vestavěný default když klíč chybí.
fn setting_keywords(settings: Option<&Value>, key: &str, default: &[&str]) -> Vec<String> {
    match settings.and_then(|s| s.get(key)).and_then(Value::as_array) {
        Some(items) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        None => default.iter().map(|kw| (*kw).to_string()).collect(),
    }
}

fn any_kw_hit(text_words: &HashSet<String>, list: &[String]) -> bool {
    list.iter().any(|kw| kw_hit(text_words, kw))
}

/// Jedna shoda přípony souboru za server (T3c/T3d) — ne za každou příponu.
fn ext_hit(files: &HashSet<String>, extensions: Option<&Value>) -> bool {
    extensions
        .and_then(Value::as_array)
        .map(|items| {
            items.iter().filter_map(Value::as_str).any(|ext| {
                let mut dotted = fold_ascii(ext);
                if !dotted.starts_with('.') {
                    dotted.insert(0, '.');
                }
                files.iter().any(|token| token.ends_with(&dotted))
            })
        })
        .unwrap_or(false)
}

#[derive(Debug, PartialEq)]
struct Suggestion {
    server: String,
    score: i64,
}

/// Rozpad skóre jednoho serveru — `--explain` ho vypíše, ranking používá `score`.
#[derive(Debug)]
struct ScoredCandidate {
    server: String,
    keyword_points: i64,
    weak_points: i64,
    extension_points: i64,
    filename_points: i64,
    name_points: i64,
    negative_points: i64,
    priority_points: i64,
    score: i64,
    reject: Option<&'static str>,
}

impl ScoredCandidate {
    fn has_signal(&self) -> bool {
        self.keyword_points != 0
            || self.weak_points != 0
            || self.extension_points != 0
            || self.filename_points != 0
            || self.name_points != 0
            || self.negative_points != 0
    }
}

/// Jeden filename hint za server: `*.py` sedí na koncovku souborového tokenu,
/// přesný název (`Cargo.toml`, `Dockerfile`) na token nebo slovo v promptu.
fn filename_hit(
    text_words: &HashSet<String>,
    files: &HashSet<String>,
    filenames: Option<&Value>,
) -> bool {
    filenames
        .and_then(Value::as_array)
        .map(|items| {
            items.iter().filter_map(Value::as_str).any(|name| {
                let folded = fold_ascii(name);
                match folded.strip_prefix('*') {
                    Some(suffix) => {
                        let suffix = if suffix.starts_with('.') {
                            suffix.to_string()
                        } else {
                            format!(".{suffix}")
                        };
                        files.iter().any(|token| token.ends_with(&suffix))
                    }
                    None => files.contains(&folded) || text_words.contains(&folded),
                }
            })
        })
        .unwrap_or(false)
}

/// Ohodnotí všechny servery a u každého si nechá rozpad i důvod vyřazení.
/// `priority` se přičítá jen kandidátům, kteří už mají kladný signál — jinak by
/// samotné pořadí serveru armovalo cokoliv. Meta-guard: dotaz na stav/vypnutí
/// bez akčního slovesa neohodnotí nic.
fn evaluate_intents(intents: &Value, text: &str) -> (Vec<ScoredCandidate>, i64, bool) {
    let settings = intents.get("settings");
    let floor = setting_i64(settings, "score_floor", 2);
    let ext_score = setting_i64(settings, "extension_score", 3);
    let neg_penalty = setting_i64(settings, "negative_penalty", 1);
    let filename_score = setting_i64(settings, "filename_score", 4);
    let priority_weight = setting_i64(settings, "priority_weight", 1);
    let text_words: HashSet<String> = words(text).into_iter().collect();
    let files = file_tokens(text);
    let meta = setting_keywords(settings, "meta_keywords", DEFAULT_META_KEYWORDS);
    let action = setting_keywords(settings, "action_keywords", DEFAULT_ACTION_KEYWORDS);
    if any_kw_hit(&text_words, &meta) && !any_kw_hit(&text_words, &action) {
        return (Vec::new(), floor, true);
    }
    let mut out: Vec<ScoredCandidate> = Vec::new();
    if let Some(servers) = intents.get("servers").and_then(Value::as_object) {
        for (name, cfg) in servers {
            let mentioned = mentions_name(&text_words, name);
            let keyword_points = 2 * hits(&text_words, cfg.get("keywords")) as i64;
            let weak_points = hits(&text_words, cfg.get("weak")) as i64;
            let extension_points = if ext_hit(&files, cfg.get("extensions")) {
                ext_score
            } else {
                0
            };
            let filename_points = if filename_hit(&text_words, &files, cfg.get("filenames")) {
                filename_score
            } else {
                0
            };
            let name_points = if mentioned { 5 } else { 0 };
            let negative_points = if hits(&text_words, cfg.get("negative_keywords")) > 0 {
                -neg_penalty
            } else {
                0
            };
            let base = keyword_points
                + weak_points
                + extension_points
                + filename_points
                + name_points
                + negative_points;
            let priority_points =
                cfg.get("priority").and_then(Value::as_i64).unwrap_or(0) * priority_weight;
            let reject = if cfg.get("no_auto").and_then(Value::as_bool) == Some(true) && !mentioned
            {
                Some("no_auto")
            } else if negative_points < 0 && base < floor {
                Some("negative under floor")
            } else if base <= 0 {
                Some("below floor / no signal")
            } else {
                None
            };
            let score = if base > 0 {
                base + priority_points
            } else {
                base
            };
            out.push(ScoredCandidate {
                server: name.clone(),
                keyword_points,
                weak_points,
                extension_points,
                filename_points,
                name_points,
                negative_points,
                priority_points,
                score,
                reject,
            });
        }
    }
    (out, floor, false)
}

/// Seřadí kandidáty bez důvodu vyřazení; stabilní sort drží pořadí z intents.json.
fn rank_candidates(candidates: Vec<ScoredCandidate>, top: usize) -> Vec<Suggestion> {
    let mut out: Vec<Suggestion> = candidates
        .into_iter()
        .filter(|c| c.reject.is_none())
        .map(|c| Suggestion {
            server: c.server,
            score: c.score,
        })
        .collect();
    out.sort_by(|a, b| b.score.cmp(&a.score));
    out.truncate(top);
    out
}

/// Skóre intents: `2*hits(keywords) + 1*hits(weak) + extension_score za příponu`,
/// `+filename_score` za filename hint, +5 za jméno serveru, `-negative_penalty` za
/// negativní shodu a `+priority*priority_weight` pro kandidáty s kladným signálem.
/// Negativa jsou relativní (T3a): server vypadne jen když spadne pod `score_floor`.
/// Meta-guard (T3b): dotaz na stav/vypnutí bez akčního slovesa nevrací nic.
fn score_intents(intents: &Value, text: &str, top: usize) -> (Vec<Suggestion>, i64) {
    let (candidates, floor, _) = evaluate_intents(intents, text);
    (rank_candidates(candidates, top), floor)
}

/// `oc-lsp suggest "<text>" [--json] [--top <n>] [--explain]` — vždy exit 0, i bez návrhu.
fn cmd_suggest(args: &[String]) {
    let mut parts: Vec<String> = Vec::new();
    let mut as_json = false;
    let mut explain = false;
    let mut top = 3usize;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => as_json = true,
            "--explain" => explain = true,
            "--top" => {
                i += 1;
                match args.get(i).and_then(|v| v.parse::<usize>().ok()) {
                    Some(v) => top = v,
                    None => usage_exit("suggest: --top potřebuje číslo"),
                }
            }
            flag if flag.starts_with("--") => {
                usage_exit(&format!("suggest: neznámý přepínač {flag}"))
            }
            value => parts.push(value.to_string()),
        }
        i += 1;
    }
    let text = parts.join(" ");
    let intents = intents_json();
    let (suggestions, floor) = score_intents(&intents, &text, top);
    if as_json {
        let rows: Vec<Value> = suggestions
            .iter()
            .map(|s| json!({"server": s.server, "score": s.score}))
            .collect();
        println!("{}", json!({"suggestions": rows, "floor": floor}));
    } else {
        for s in &suggestions {
            println!("{} {}", s.server, s.score);
        }
    }
    if explain {
        let (candidates, _, meta_blocked) = evaluate_intents(&intents, &text);
        print_breakdown(&candidates, floor, meta_blocked, &suggestions);
    }
}

/// `--explain`: rozpad skóre všech kandidátů se signálem + důvod vyřazení.
fn print_breakdown(
    candidates: &[ScoredCandidate],
    floor: i64,
    meta_blocked: bool,
    picked: &[Suggestion],
) {
    println!();
    println!("score breakdown (floor {floor}):");
    if meta_blocked {
        println!("  meta-guard: status/shutdown wording without an action verb — nothing armed");
        return;
    }
    let mut rows: Vec<&ScoredCandidate> = candidates.iter().filter(|c| c.has_signal()).collect();
    rows.sort_by(|a, b| b.score.cmp(&a.score));
    for c in rows {
        let status = match c.reject {
            Some(reason) => format!("  [skip: {reason}]"),
            None if picked.iter().any(|p| p.server == c.server) => "  [picked]".to_string(),
            None => String::new(),
        };
        println!(
            "  {} total={} keyword={} weak={} extension={} filename={} name={} negative={} priority={}{status}",
            c.server,
            c.score,
            c.keyword_points,
            c.weak_points,
            c.extension_points,
            c.filename_points,
            c.name_points,
            c.negative_points,
            c.priority_points,
        );
    }
}

fn usage_exit(message: &str) -> ! {
    eprintln!("oc-lsp: {message}");
    std::process::exit(2);
}

fn report(diag_text: &str) {
    emit(&json!({
        "hookSpecificOutput": {
            "hookEventName": "PostToolUse",
            "additionalContext": format!(
                "LSP diagnostika po úpravě (oprav chyby, pokud souvisí s tvou změnou):\n{diag_text}"
            ),
        },
    }));
}

fn main() {
    let mut argv = std::env::args().skip(1);
    match argv.next().as_deref() {
        Some("gate") => gate(),
        Some("hook") => hook(),
        Some("status") => status(),
        Some("sleep") => sleep_all(),
        Some("on") => cmd_on(&argv.collect::<Vec<_>>()),
        Some("off") => cmd_off(&argv.collect::<Vec<_>>()),
        Some("list") => cmd_list(&argv.collect::<Vec<_>>()),
        Some("suggest") => cmd_suggest(&argv.collect::<Vec<_>>()),
        Some("gc") => cmd_gc(&argv.collect::<Vec<_>>()),
        _ => {
            eprintln!(
                "usage: oc-lsp <gate|hook|status|sleep|on|off|list|suggest|gc>\n  \
                 on <server> [--root <dir>] [--ttl 10m|600s|600] [--json] [--force]\n  \
                 off [<server> | --all]\n  list [--json]\n  gc [--json]\n  \
                 suggest \"<text>\" [--json] [--top <n>] [--explain]"
            );
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        find_pid_in_ps, fold_ascii, human_duration, is_edit_tool, looks_like_crash,
        looks_like_diagnostics, parse_ttl, score_intents, Suggestion,
    };
    use serde_json::json;

    /// Regression: pyright reports `"ENOENT" is not defined`; the gate used to
    /// read the word ENOENT as a crashed server and denied the fixing edit.
    const DIAG_WITH_ENOENT: &str = "/tmp/x/enoent_case.py  (pyright: 1 diagnostik)\n  6:7        error    \"ENOENT\" is not defined [reportUndefinedVariable]";

    #[test]
    fn diagnostics_header_wins_over_crash_words() {
        assert!(looks_like_diagnostics(DIAG_WITH_ENOENT));
        assert!(looks_like_crash(DIAG_WITH_ENOENT));
        // gate() only denies when the header is missing -> must not deny here
        assert!(!(!looks_like_diagnostics(DIAG_WITH_ENOENT) && looks_like_crash(DIAG_WITH_ENOENT)));
    }

    #[test]
    fn bun_panic_without_header_is_a_crash() {
        let panic = "panic: Segmentation fault at address 0x0\nBun v1.2.20";
        assert!(!looks_like_diagnostics(panic));
        assert!(looks_like_crash(panic));
    }

    #[test]
    fn spawn_failure_is_a_crash() {
        let out = "lsp-diag: /tmp/x.py: spawn ENOENT";
        assert!(!looks_like_diagnostics(out));
        assert!(looks_like_crash(out));
    }

    #[test]
    fn clean_or_unrelated_output_is_not_a_crash() {
        for out in [
            "",
            "lsp-diag: čisto (0 chyb, 0 varování)",
            "/tmp/x.py  (rust: 0 diagnostik)",
        ] {
            assert!(!looks_like_crash(out), "unexpected crash hint in {out:?}");
        }
    }

    #[test]
    fn ttl_parsing_covers_all_units() {
        assert_eq!(parse_ttl("300"), Some(300_000));
        assert_eq!(parse_ttl("300s"), Some(300_000));
        assert_eq!(parse_ttl("10m"), Some(600_000));
        assert_eq!(parse_ttl("2h"), Some(7_200_000));
        assert_eq!(parse_ttl(" 15M "), Some(900_000));
        assert_eq!(parse_ttl("0"), None);
        assert_eq!(parse_ttl(""), None);
        assert_eq!(parse_ttl("abc"), None);
        assert_eq!(parse_ttl("10x"), None);
    }

    #[test]
    fn ttl_is_printed_human_readable() {
        assert_eq!(human_duration(600_000), "10m");
        assert_eq!(human_duration(10_000), "10s");
        assert_eq!(human_duration(7_200_000), "2h");
        assert_eq!(human_duration(250), "250ms");
    }

    #[test]
    fn edit_tool_names_are_case_insensitive() {
        assert!(is_edit_tool("edit"));
        assert!(is_edit_tool("Edit"));
        assert!(is_edit_tool("WRITE"));
        assert!(!is_edit_tool("bash"));
        assert!(!is_edit_tool(""));
    }

    #[test]
    fn ascii_fold_handles_czech() {
        assert_eq!(fold_ascii("Příliš žluťoučký kůň"), "prilis zlutoucky kun");
        assert_eq!(fold_ascii("Python SKRIPT"), "python skript");
    }

    fn intents_fixture() -> serde_json::Value {
        json!({
            "settings": {"score_floor": 2},
            "servers": {
                "pyright": {
                    "keywords": ["python", "pytest"],
                    "weak": ["skript"],
                    "extensions": [".py", ".pyi"],
                    "negative_keywords": ["typescript", "javascript"]
                },
                "typescript": {
                    "keywords": ["typescript", "react"],
                    "weak": ["tsx"],
                    "extensions": [".ts", ".tsx"],
                    "negative_keywords": ["python"]
                },
                "bash": {"keywords": ["bash", "shell"], "weak": ["skript"]},
                "jdtls": {"keywords": ["java", "spring"], "no_auto": true}
            }
        })
    }

    /// Real config shipped in the repo — suggest must behave on it, not only on the fixture.
    fn repo_intents() -> serde_json::Value {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/config/intents.json");
        let raw = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path}: {e}"));
        serde_json::from_str(&raw).unwrap_or_else(|e| panic!("parse {path}: {e}"))
    }

    fn repo_registry() -> serde_json::Value {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/config/servers.example.json");
        let raw = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path}: {e}"));
        serde_json::from_str(&raw).unwrap_or_else(|e| panic!("parse {path}: {e}"))
    }

    fn score_of(rows: &[Suggestion], server: &str) -> Option<i64> {
        rows.iter().find(|r| r.server == server).map(|r| r.score)
    }

    #[test]
    fn czech_python_prompt_scores_pyright() {
        let (rows, floor) = score_intents(
            &intents_fixture(),
            "napiš mi python skript na parsing logů",
            3,
        );
        assert_eq!(floor, 2);
        assert_eq!(
            rows[0],
            Suggestion {
                server: "pyright".into(),
                score: 3
            }
        );
        // typescript nemá kladný signál a po negativní penalizaci padá pod floor (T3a)
        assert!(
            !rows.iter().any(|r| r.server == "typescript"),
            "negative penalty must keep typescript out"
        );
    }

    #[test]
    fn typescript_prompt_skips_pyright() {
        let (rows, _) = score_intents(
            &intents_fixture(),
            "oprav typescript typy v React komponentě",
            3,
        );
        assert_eq!(
            rows[0],
            Suggestion {
                server: "typescript".into(),
                score: 9
            }
        );
        assert!(
            !rows.iter().any(|r| r.server == "pyright"),
            "pyright drops below floor after negative penalty"
        );
    }

    #[test]
    fn mixed_prompt_keeps_both_stacks() {
        // T3a: dřív „null, score 0“ — negativa nesmí tvrdě vynulovat smíšený prompt.
        let (rows, floor) = score_intents(
            &intents_fixture(),
            "oprav chybu v daemon/lsp-daemon.ts a python skript",
            3,
        );
        assert!(!rows.is_empty(), "mixed prompt must not be empty");
        assert!(
            matches!(rows[0].server.as_str(), "typescript" | "pyright"),
            "top must be typescript or pyright, got {rows:?}"
        );
        assert!(rows[0].score >= floor, "{rows:?}");
        assert_eq!(score_of(&rows, "pyright"), Some(3)); // 2*python + weak skript
        assert_eq!(score_of(&rows, "typescript"), Some(2)); // extension .ts 3 - negative python 1
    }

    #[test]
    fn meta_guard_blocks_status_and_shutdown_questions() {
        for text in ["proč běží pyright", "vypni typescript server"] {
            let (rows, _) = score_intents(&intents_fixture(), text, 3);
            assert!(
                rows.is_empty(),
                "{text:?} must not arm anything, got {rows:?}"
            );
        }
    }

    #[test]
    fn meta_guard_yields_to_action_verb() {
        let (rows, _) = score_intents(&intents_fixture(), "vypni a oprav typescript", 3);
        assert!(
            rows.iter().any(|r| r.server == "typescript"),
            "action verb must bypass the guard: {rows:?}"
        );
    }

    #[test]
    fn negative_penalty_is_relative_not_fatal() {
        // pyright 3 - 1 = 2 (na flooru přežije), typescript 2 - 1 = 1 (pod floorem vypadne)
        let (rows, floor) = score_intents(&intents_fixture(), "python skript javascript react", 3);
        assert_eq!(floor, 2);
        assert_eq!(
            score_of(&rows, "pyright"),
            Some(2),
            "relative penalty keeps pyright: {rows:?}"
        );
        assert!(
            !rows.iter().any(|r| r.server == "typescript"),
            "penalized ts falls below floor: {rows:?}"
        );
    }

    #[test]
    fn server_name_mention_survives_negative() {
        // +5 za jméno zůstává nad floorem i po penalizaci (staré chování pro score >= 5)
        let (rows, _) = score_intents(&intents_fixture(), "pyright typescript", 3);
        assert_eq!(score_of(&rows, "pyright"), Some(4));
    }

    #[test]
    fn extension_score_gives_margin_over_floor() {
        let (rows, floor) = score_intents(&intents_fixture(), "oprav chybu v main.py", 3);
        assert_eq!(rows[0].server, "pyright");
        assert_eq!(
            rows[0].score, 3,
            "extension must add extension_score, not sit on the floor"
        );
        assert!(rows[0].score >= floor);
    }

    #[test]
    fn real_mixed_prompt_is_not_empty() {
        let (rows, floor) = score_intents(
            &repo_intents(),
            "oprav chybu v daemon/lsp-daemon.ts a python skript",
            3,
        );
        assert!(
            !rows.is_empty(),
            "mixed prompt must not be empty on the shipped intents"
        );
        assert!(
            matches!(rows[0].server.as_str(), "typescript" | "pyright"),
            "top must be typescript or pyright, got {rows:?}"
        );
        assert!(rows[0].score >= floor, "{rows:?}");
    }

    #[test]
    fn real_status_questions_arm_nothing() {
        let intents = repo_intents();
        for text in ["proč běží pyright", "vypni typescript server"] {
            let (rows, _) = score_intents(&intents, text, 3);
            assert!(
                rows.is_empty(),
                "{text:?} must not arm anything, got {rows:?}"
            );
        }
    }

    #[test]
    fn real_makefile_does_not_arm_clangd() {
        let (rows, floor) = score_intents(&repo_intents(), "makefile pro build", 3);
        assert!(
            rows.iter().all(|r| r.score < floor),
            "makefile must not arm clangd: {rows:?}"
        );
    }

    #[test]
    fn real_python_file_scores_pyright_with_margin() {
        let (rows, _) = score_intents(&repo_intents(), "oprav chybu v main.py", 3);
        assert_eq!(rows[0].server, "pyright", "{rows:?}");
        assert!(rows[0].score >= 3, "extension margin missing: {rows:?}");
    }

    #[test]
    fn real_ts_file_scores_typescript_with_margin() {
        let (rows, _) = score_intents(&repo_intents(), "plugins/mcp-activator.ts", 3);
        assert_eq!(rows[0].server, "typescript", "{rows:?}");
        assert!(rows[0].score >= 3, "extension margin missing: {rows:?}");
    }

    #[test]
    fn real_language_names_pick_their_server() {
        let intents = repo_intents();
        for (text, expected) in [
            ("kotlin", "kotlin"),
            ("ruby", "ruby"),
            ("php endpoint", "php"),
        ] {
            let (rows, _) = score_intents(&intents, text, 3);
            assert_eq!(
                rows.first().map(|r| r.server.as_str()),
                Some(expected),
                "{text:?}: {rows:?}"
            );
        }
    }

    /// T1: golden eval set — top-1 přesnost na reálném `suggest` pathu a 0 armnutí
    /// na meta promptech (`expect: null`). Dataset vlastní jiný worker; test ho jen čte.
    #[test]
    fn eval_golden_accuracy() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/config/eval-prompts.json");
        let raw = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path}: {e}"));
        let doc: serde_json::Value =
            serde_json::from_str(&raw).unwrap_or_else(|e| panic!("parse {path}: {e}"));
        let intents = repo_intents();
        let prompts = doc
            .get("prompts")
            .and_then(serde_json::Value::as_array)
            .expect("eval-prompts.json must carry a prompts array");

        let mut hits = 0usize;
        let mut total = 0usize;
        let mut meta_total = 0usize;
        let mut meta_armed = 0usize;
        let mut failures: Vec<String> = Vec::new();
        for prompt in prompts {
            let text = prompt
                .get("text")
                .or_else(|| prompt.get("prompt"))
                .and_then(serde_json::Value::as_str)
                .expect("every eval prompt needs text");
            let expect = prompt
                .get("expect")
                .expect("every eval prompt needs expect")
                .as_str();
            let (rows, _) = score_intents(&intents, text, 3);
            match expect {
                None => {
                    meta_total += 1;
                    if !rows.is_empty() {
                        meta_armed += 1;
                        failures.push(format!("meta prompt armed: {text:?} -> {rows:?}"));
                    }
                }
                Some(want) => {
                    total += 1;
                    let got = rows.first().map(|r| r.server.as_str());
                    if got == Some(want) {
                        hits += 1;
                    } else {
                        failures.push(format!(
                            "{text:?} -> want {want}, got {} ({rows:?})",
                            got.unwrap_or("nothing")
                        ));
                    }
                }
            }
        }

        let accuracy = if total == 0 {
            0.0
        } else {
            100.0 * hits as f64 / total as f64
        };
        println!(
            "golden accuracy: {accuracy:.2}% ({hits}/{total}), meta_armed={meta_armed}/{meta_total}"
        );
        for line in failures.iter().take(10) {
            println!("  FAIL {line}");
        }

        assert!(
            total >= 120,
            "eval set needs >= 120 scored prompts, got {total}"
        );
        assert_eq!(meta_armed, 0, "meta prompts must arm nothing");
        assert!(
            accuracy >= 95.0,
            "golden top-1 accuracy {accuracy:.2}% < 95.00% ({hits}/{total}); first failures above"
        );
    }

    #[test]
    fn intents_and_registry_define_the_same_servers() {
        use std::collections::BTreeSet;
        let intents = repo_intents();
        let registry = repo_registry();
        let intent_set: BTreeSet<&str> = intents["servers"]
            .as_object()
            .expect("intents.servers")
            .keys()
            .map(String::as_str)
            .collect();
        let registry_set: BTreeSet<&str> = registry
            .as_object()
            .expect("servers.example.json must be an object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            intent_set, registry_set,
            "every server needs intents and vice versa"
        );
    }

    #[test]
    fn server_name_mention_scores_five() {
        let (rows, _) = score_intents(&intents_fixture(), "co dělá pyright", 3);
        assert_eq!(
            rows[0],
            Suggestion {
                server: "pyright".into(),
                score: 5
            }
        );
    }

    #[test]
    fn no_auto_server_needs_its_name() {
        let (rows, _) = score_intents(&intents_fixture(), "java spring projekt", 3);
        assert!(
            !rows.iter().any(|r| r.server == "jdtls"),
            "no_auto must stay hidden without its name"
        );
        let (rows, _) = score_intents(&intents_fixture(), "jdtls neodpovídá", 3);
        assert_eq!(
            rows[0],
            Suggestion {
                server: "jdtls".into(),
                score: 5
            }
        );
    }

    #[test]
    fn empty_text_returns_no_suggestions() {
        let (rows, floor) = score_intents(&intents_fixture(), "   ", 3);
        assert!(rows.is_empty());
        assert_eq!(floor, 2);
    }

    /// pyright-langserver je python skript → `ps` ukazuje `python3 /cesta/skript`.
    #[test]
    fn ps_finds_shebang_wrapped_server() {
        let out = "  100 /usr/bin/python3 /usr/local/bin/pyright-langserver --stdio\n";
        assert_eq!(
            find_pid_in_ps(out, "pyright-langserver", &[], 999),
            Some(100)
        );
    }

    #[test]
    fn ps_skips_own_pool_and_self() {
        let out =
            "  100 python3 /x/pyright-langserver --stdio\n  200 python3 /x/pyright-langserver\n";
        assert_eq!(find_pid_in_ps(out, "pyright-langserver", &[100], 200), None);
    }

    #[test]
    fn ps_matches_only_exact_basename() {
        let out = "  7 /x/pyright-langserver-wrapper --stdio\n  8 bash -lc echo pyright\n  9 oc-lsp on pyright --root /tmp\n";
        assert_eq!(find_pid_in_ps(out, "pyright-langserver", &[], 1), None);
        let node = "  11 /x/node /x/typescript-language-server --stdio\n";
        assert_eq!(
            find_pid_in_ps(node, "typescript-language-server", &[], 1),
            Some(11)
        );
    }
}
