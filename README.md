# oc-lsp

Warm LSP diagnostics for coding agents: a Rust CLI, a Bun daemon that keeps language servers
hot, and a single-file OpenCode plugin that pre-warms the right server before the model needs it.

This repository supersedes the private `Enigmancrack/lsp-tools` setup (the `~/.local/share/lsp-tools`
scripts and `~/.config/oc-lsp` config) — same daemon protocol, generalised paths, one installer.

## How it works — three layers

| Layer | What it is | Where it lives after install |
|---|---|---|
| **CLI** | `oc-lsp` (Rust, no runtime deps) — `on/off/list/suggest/gc/status` plus the `gate`/`hook` JSON contracts | `~/.local/bin/oc-lsp` |
| **Daemon** | `lsp-daemon.ts` + `lsp-diag.ts` (Bun) — holds one language server per `(server, project root)`, answers over a unix socket, exposes `lsp-diag <file>` | `~/.local/share/oc-lsp/` |
| **Plugin** | `lsp-activator.ts` (one file, no imports) — reads the prompt, asks `oc-lsp suggest`, arms the server for N minutes | `~/.config/opencode/plugins/lsp-activator.ts` |

A cold `typescript-language-server` needs ~3–5 s before the first diagnostic (project load). The
daemon pays that once and then answers repeated `lsp-diag` calls in ~0.1–0.5 s, which is what makes
an "edit → check" loop per file practical for an agent.

## Requirements

- Rust (stable, `cargo`) — builds the CLI
- [Bun](https://bun.sh) ≥ 1.1 — runs the daemon (`$OC_LSP_BUN` or `bun` on `PATH`)
- At least one language server on `PATH` (e.g. `pyright-langserver`, `typescript-language-server`)

## Install

```bash
git clone https://github.com/Enigmancrack/oc-lsp.git
cd oc-lsp
./install.sh                     # CLI -> ~/.local/bin, daemon + config -> XDG dirs
```

Flags:

| Flag | Effect |
|---|---|
| `--prefix DIR` | install the `oc-lsp` binary to `DIR` (default `~/.local/bin`) |
| `--no-plugin` | skip the OpenCode plugin copy |
| `--force` | overwrite an existing `servers.json` / `intents.json` / `lsp-diag` wrapper |
| `--dry-run` | print every action, write nothing (no build, no copy) |

The installer is idempotent and never uses `sudo`. Existing config files are left untouched
unless you pass `--force`. It also writes a tiny `lsp-diag` wrapper next to the binary, so both
`oc-lsp` and `lsp-diag` end up on your `PATH`.

Paths are resolved the same way in all three layers, first match wins:

```text
data home    $OC_LSP_HOME   -> $XDG_DATA_HOME/oc-lsp   -> ~/.local/share/oc-lsp
config home  $OC_LSP_CONFIG -> $XDG_CONFIG_HOME/oc-lsp -> ~/.config/oc-lsp
```

## Quick start

```bash
oc-lsp suggest "oprav typescript chybu v src/app.tsx"   # -> typescript  (score 6, floor 2)
oc-lsp on typescript --root ~/projekty/app --ttl 10m   # warm it for ten minutes
lsp-diag ~/projekty/app/src/app.tsx                    # ~0.2 s instead of ~4 s
oc-lsp list                                            # what is warm right now
oc-lsp off typescript                                  # drop it
```

The first `lsp-diag` call starts the daemon itself if nothing is running.

## Commands

| Command | Description |
|---|---|
| `oc-lsp on <server> [--root DIR] [--ttl 10m\|600s\|600] [--json] [--force]` | Warm a server for a project root. Skips (exit 0, no daemon wake-up) when that server already runs for the root, unless `--force`. |
| `oc-lsp off [<server>] [--all]` | Kill one server or every server in the pool. |
| `oc-lsp list [--json]` | Pool contents: server, root, pid, idle seconds, TTL, request count. |
| `oc-lsp gc [--json]` | Drop entries whose process died. |
| `oc-lsp suggest "<text>" [--json] [--top N]` | Score the text against `intents.json` and print the best servers. |
| `oc-lsp status` | Daemon + pool status. |
| `oc-lsp sleep` | Ask the daemon to exit once the pool is empty. |
| `oc-lsp gate` | Harness contract: reads a PreToolUse JSON event on stdin, prints allow/deny. Fail-closed when a server crashes on start. `LSP_GATE=off` disables it. |
| `oc-lsp hook` | Harness contract: reads a PostToolUse JSON event on stdin, prints diagnostics as extra context. |

### TTL, skip-if-running, `--force`

- `--ttl` accepts `600` (seconds), `600s`, `10m`, `2h`; default is 10 minutes.
- A warm entry is kept at least for its TTL; the daemon also honours `LSP_DAEMON_IDLE_MS`
  (default 10 min) and lingers `LSP_DAEMON_LINGER_MS` (default 60 s) after the pool empties.
- `on` for a server+root that is already warm is a no-op, so a plugin that repeats itself costs
  nothing. `--force` re-warms anyway (useful after a config change).

## `servers.json`

`config/servers.example.json` is a ready-to-use map of 41 language servers, copied to
`<config home>/servers.json` on first install. Commands are bare names resolved through `PATH`;
replace them with absolute paths if your setup needs it.

```json
{
  "pyright": { "command": "pyright-langserver", "args": ["--stdio"],
               "extensionToLanguage": { ".py": "python", ".pyi": "python" } }
}
```

Resolution order for the file: `$OC_LSP_SERVERS` → legacy `$LSP_JSON` →
`<config home>/servers.json` → `./servers.json`.

Pruning: delete entries for servers you do not have installed, and keep the first entry whose
`extensionToLanguage` covers an extension — the first match wins. Entry `php` is intentionally
absent from the example (it needs `intelephense`, which is not shipped with the common language
packs); add it back if you install the binary.

## `intents.json` and scoring

`config/intents.json` maps prompts to servers. `oc-lsp suggest` scores with:

- keyword hit: **+2**
- weak hit: **+1**
- server named explicitly in the prompt: **+5** (also unlocks `no_auto` entries)
- a `negative_keywords` hit only suppresses a server whose score stays below 5

Servers at or above `settings.score_floor` are candidates. The plugin additionally applies
`settings.cap` (servers armed per session), `settings.ttl_minutes` and `settings.cooldown_minutes`.

## Plugin (OpenCode)

`lsp-activator.ts` hooks into the OpenCode session:

- `prompt` — remembers the text the user typed
- `context` — one decision per prompt: `oc-lsp suggest` (1.5 s budget) → floor/cooldown/cap checks
  → `oc-lsp on <server> --root <worktree> --ttl <n>m` detached, plus one system line
- `session_end` — turns off what this session armed and stamps a cooldown

Modes and switches:

```bash
export LSP_ACTIVATOR=auto   # auto (default) | hint (announce only) | off
touch ~/.config/opencode/lsp-activator.off   # hard off switch, no restart needed
```

State (cooldown + armed servers) lives in `$OC_LSP_STATE` → `$XDG_STATE_HOME/oc-lsp/activator.json`
→ `~/.local/state/oc-lsp/activator.json`. Log: `<data home>/lsp-activator.log`.
The plugin is fail-open: a missing binary, a slow `suggest` or a broken state file never blocks a
turn.

## Environment variables

| Variable | Default | Meaning |
|---|---|---|
| `OC_LSP_HOME` | `$XDG_DATA_HOME/oc-lsp` → `~/.local/share/oc-lsp` | data dir: socket, daemon, diag client, log |
| `OC_LSP_CONFIG` | `$XDG_CONFIG_HOME/oc-lsp` → `~/.config/oc-lsp` | config dir: `servers.json`, `intents.json` |
| `OC_LSP_SOCK` | `<data home>/lsp-daemon.sock` | daemon socket (legacy `LSP_SOCKET` still read) |
| `OC_LSP_DAEMON` | `<data home>/lsp-daemon.ts` | daemon script |
| `OC_LSP_DIAG` | `<data home>/lsp-diag.ts` | diag client |
| `OC_LSP_SERVERS` | `<config home>/servers.json` | server map (legacy `LSP_JSON` still read) |
| `OC_LSP_INTENTS` | `<config home>/intents.json` | intent map |
| `OC_LSP_LOG` | `<data home>/lsp-daemon.log` | daemon log |
| `OC_LSP_BUN` | `bun` on `PATH` | bun binary |
| `OC_LSP_BIN` | `oc-lsp` on `PATH` | CLI used by the plugin |
| `OC_LSP_STATE` | `$XDG_STATE_HOME/oc-lsp` → `~/.local/state/oc-lsp` | plugin state dir |
| `LSP_GATE` | unset | `off` disables the PreToolUse gate |
| `LSP_ACTIVATOR` | `auto` | `auto` / `hint` / `off` |
| `LSP_DAEMON_IDLE_MS` | `600000` | idle timeout per pooled server |
| `LSP_DAEMON_LINGER_MS` | `60000` | how long an empty daemon stays up |

## Directory layout after install

```text
~/.local/bin/oc-lsp                     CLI
~/.local/bin/lsp-diag                   wrapper -> bun <data home>/lsp-diag.ts
~/.local/share/oc-lsp/lsp-daemon.ts     daemon
~/.local/share/oc-lsp/lsp-diag.ts       diag client
~/.local/share/oc-lsp/{package.json,bun.lock,node_modules}  daemon deps (typescript)
~/.config/oc-lsp/servers.json           language servers
~/.config/oc-lsp/intents.json           prompt -> server intents
~/.config/opencode/plugins/lsp-activator.ts   plugin (unless --no-plugin)
```

## Troubleshooting

**`daemon nenalezen: … — spusť install.sh`** — the daemon script or `bun` is missing. Re-run
`./install.sh`, or point `OC_LSP_BUN` at your bun binary.

**`bun install` skipped** — bun was not found during install; the daemon still runs, but
`typescript` (used by the daemon's own tooling) is missing. Install bun and re-run.

**`konfigurace LSP nenalezena`** — no `servers.json`. Copy `config/servers.example.json` to
`<config home>/servers.json`, or set `OC_LSP_SERVERS`.

**`pro příponu '.xyz' není žádný LSP server`** — add an entry with that extension to
`servers.json`.

**Diagnostics are empty or stale** — the server may publish late. Raise the client timeout:
`lsp-diag --timeout 60000 file.ts`. Use `--no-daemon` to compare against the cold path, `-v` to
see server stderr.

**Gate blocks every edit after a server crash** — that is deliberate (fail-closed). Fix the
binary/`servers.json` entry, or set `LSP_GATE=off` for one session.

**Stale socket after a crash** — the daemon removes its own socket on exit; if a killed daemon
left one, delete `<data home>/lsp-daemon.sock` (or run `oc-lsp gc`).

**Plugin does nothing** — check `<data home>/lsp-activator.log`, `LSP_ACTIVATOR=auto`, and that
`oc-lsp` is on the plugin's `PATH` (`OC_LSP_BIN` overrides).

## License

MIT — see [LICENSE](LICENSE).
