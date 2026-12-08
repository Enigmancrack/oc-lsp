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
oc-lsp suggest "oprav typescript chybu v src/app.tsx"   # -> typescript  (score 22, floor 2)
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
| `oc-lsp suggest "<text>" [--json] [--top N] [--explain]` | Score the text against `intents.json` and print the best servers. `--explain` appends the per-signal score breakdown. |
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

### `suggest --explain`

`oc-lsp suggest "oprav chybu v main.py" --explain` prints the suggestions as usual and then the
full breakdown for every server that produced any signal: `total`, the points per signal
(`keyword`, `weak`, `extension`, `filename`, `name`, `negative`, `priority`) and a
`[picked]` / `[skip: <reason>]` marker (`no_auto` — armed only when named explicitly, negative
under floor, no signal). Candidates are ordered by total, so the first line is what wins.

Verbatim output of the command above (8 lines, blank line included):

```text
pyright 15

score breakdown (floor 2):
  pyright total=15 keyword=2 weak=0 extension=3 filename=4 name=0 negative=0 priority=6  [picked]
  ty total=14 keyword=2 weak=0 extension=3 filename=4 name=0 negative=0 priority=5  [skip: no_auto]
  basedpyright total=13 keyword=2 weak=0 extension=3 filename=4 name=0 negative=0 priority=4  [skip: no_auto]
  pylsp total=12 keyword=2 weak=0 extension=3 filename=4 name=0 negative=0 priority=3  [skip: no_auto]
  jedi-language-server total=11 keyword=2 weak=0 extension=3 filename=4 name=0 negative=0 priority=2  [skip: no_auto]
```

## `servers.json`

`config/servers.example.json` is a ready-to-use map of 44 language servers, copied to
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
`extensionToLanguage` covers an extension — the first match wins. Every entry in the example map
also has an `intents.json` record (a unit test asserts the two sets are equal), so a server you
keep is reachable from `suggest` as well.

### Supported servers

44 entries, all present in both `servers.example.json` and `intents.json`:

| Server | Command | Extensions |
|---|---|---|
| `pyright` | `pyright-langserver` | `.py`, `.pyi` |
| `basedpyright` | `basedpyright-langserver` | `.py`, `.pyi` |
| `pylsp` | `pylsp` | `.py`, `.pyi` |
| `jedi-language-server` | `jedi-language-server` | `.py`, `.pyi` |
| `ty` | `ty` | `.py`, `.pyi` |
| `typescript` | `typescript-language-server` | `.ts`, `.tsx`, `.js`, `.jsx`, `.mjs`, `.cjs` |
| `vue` | `vue-language-server` | `.vue` |
| `svelte` | `svelteserver` | `.svelte` |
| `eslint` | `vscode-eslint-language-server` | `.js`, `.jsx`, `.mjs`, `.cjs`, `.ts`, `.tsx`, `.vue`, `.svelte` |
| `clangd` | `clangd` | `.c`, `.h`, `.cpp`, `.hpp`, `.cc`, `.cxx`, `.hh` |
| `jdtls` | `jdtls` | `.java` |
| `kotlin` | `kotlin-language-server` | `.kt`, `.kts` |
| `asm-lsp` | `asm-lsp` | `.asm`, `.s` |
| `bash` | `bash-language-server` | `.sh`, `.bash` |
| `yaml` | `yaml-language-server` | `.yaml`, `.yml` |
| `ansible` | `ansible-language-server` | `.yaml`, `.yml` |
| `json` | `vscode-json-language-server` | `.json` |
| `html` | `vscode-html-language-server` | `.html`, `.htm` |
| `css` | `vscode-css-language-server` | `.css`, `.scss`, `.sass`, `.less` |
| `css-language-server` | `css-language-server` | `.css`, `.scss`, `.sass`, `.less` |
| `tailwindcss` | `tailwindcss-language-server` | `.html`, `.htm`, `.css`, `.scss`, `.less`, `.js`, `.jsx`, `.ts`, `.tsx`, `.vue`, `.svelte` |
| `lua` | `lua-language-server` | `.lua` |
| `rust` | `rust-analyzer` | `.rs` |
| `terraform` | `terraform-ls` | `.tf`, `.tfvars` |
| `gopls` | `gopls` | `.go` |
| `php` | `phpactor` | `.php`, `.phtml` |
| `ruby` | `ruby-lsp` | `.rb`, `.rake`, `.gemspec`, `.ru` |
| `zls` | `zls` | `.zig` |
| `taplo` | `taplo` | `.toml` |
| `sqls` | `sqls` | `.sql` |
| `markdown` | `vscode-markdown-language-server` | `.md`, `.markdown`, `.mdown`, `.mkd`, `.mdc` |
| `marksman` | `marksman` | `.mdx` |
| `esbonio` | `esbonio` | `.rst`, `.rest` |
| `clojure-lsp` | `clojure-lsp` | `.clj`, `.cljs`, `.cljc`, `.edn` |
| `perlnavigator` | `perlnavigator` | `.pl`, `.pm`, `.t` |
| `fortls` | `fortls` | `.f`, `.for`, `.f77`, `.f90`, `.f95`, `.f03`, `.f08` |
| `docker-langserver` | `docker-langserver` | `.dockerfile`, `.containerfile` |
| `vim-language-server` | `vim-language-server` | `.vim`, `.vimrc` |
| `prisma` | `prisma-language-server` | `.prisma` |
| `csharp` | `csharp-ls` | `.cs` |
| `astro` | `astro-ls` | `.astro` |
| `texlab` | `texlab` | `.tex`, `.bib`, `.cls`, `.sty`, `.ltx` |
| `xml` | `lemminx` | `.xml`, `.xsd`, `.xsl`, `.xslt`, `.csproj`, `.props`, `.targets`, `.plist` |
| `biome` | `biome` | `.jsonc`, `.json5` |

`kotlin`, `ruby` and `php` are wired to `kotlin-language-server`, `ruby-lsp` and `phpactor`
(earlier releases shipped no `php` entry because `intelephense` is not part of the common
language packs).

**`ruby` is warm-only.** `ruby-lsp` is a pull-model server: it answers diagnostics only when the
client asks for them (`textDocument/diagnostic`) and never sends `publishDiagnostics` on its own.
The daemon implements the push model only, so a one-shot `lsp-diag file.rb` runs into its timeout
and reports no diagnostics (rc=0, the server itself started fine). Pre-warming `ruby` still helps a
client that pulls diagnostics; a bare one-shot check will show you nothing on Ruby.

## `intents.json` and scoring

`config/intents.json` maps prompts to servers. Each record has `keywords` (language, ecosystem and
tool names), `weak` (weak signals — no file extensions), `extensions` (dotted extensions),
`negative_keywords` (languages this server must not win) and optionally `no_auto` (armed only when
named explicitly).

`oc-lsp suggest` scores every record:

| Signal | Points |
|---|---|
| `keywords` hit (per matching keyword) | **+2** |
| `weak` hit (per matching token) | **+1** |
| a `extensions` entry matches a file name in the prompt, counted once per server | **+3** (`settings.extension_score`) |
| a `filenames` entry matches a file token in the prompt (`main.py`, `*.py`, `pyproject.toml`, `Cargo.toml`), counted once per server | **+4** (`settings.filename_score`) |
| the server's `priority` (per-server in `intents.json`) | **+`priority` × `settings.priority_weight`** (default `1`), added only to candidates whose base score is already **> 0**. It is plain addition, **not a tie-break**, so it never arms a server on its own |
| the server name appears in the prompt | **+5**, also unlocks `no_auto` records |
| `negative_keywords` hit | **−1** (`settings.negative_penalty`); the record is only dropped when it then falls below `score_floor` |

The filename hint plus `priority` are what decide close calls between servers of the same language:
`oprav chybu v main.py` scores `pyright 15` (keyword +2, extension +3, filename +4, priority +6).
A `filenames` match adds `settings.filename_score` points once per server, and `priority` is added
only to candidates whose base score is already **> 0** — the addition is additive, not a tie-break,
so it widens the margin instead of ordering servers that scored nothing. All five Python servers
get the same keyword/extension/filename points (`ty` 14, `basedpyright` 13, `pylsp` 12,
`jedi-language-server` 11), so `priority` — and nothing else — separates them; the four `no_auto`
ones stay `[skip: no_auto]` unless named explicitly.
A negative hit is relative — it no longer zeroes the score, so a mixed prompt still returns
something; an explicit name (+5) survives the subtraction for free.

**Meta-guard.** Before scoring, if the text contains a `settings.meta_keywords` word (status,
"why is it running", disable/stop) **and** no `settings.action_keywords` verb, `suggest` returns an
empty list and nothing is armed. An action verb overrides the guard, so "vypni a oprav typescript"
still scores.

Servers at or above `settings.score_floor` (default **2**) are candidates; the plugin additionally
applies `settings.cap` (servers armed per session), `settings.ttl_minutes` and
`settings.cooldown_minutes`.

### `settings`

Defaults live in `config/intents.json` and are also compiled into the CLI, so a missing key is fine:

| Key | Default | Meaning |
|---|---|---|
| `score_floor` | `2` | minimum score for a candidate |
| `extension_score` | `3` | points for one extension match, at most once per server |
| `filename_score` | `4` | points for one `filenames` match (`main.py`, `*.py`, `pyproject.toml`), at most once per server |
| `priority_weight` | `1` | multiplier for a server's `priority`; priority points are added only to candidates with base score > 0 — additive, not a tie-break |
| `negative_penalty` | `1` | points subtracted per `negative_keywords` hit |
| `meta_keywords` | stop/status words (`vypni`, `stop`, `status`, `proč`, `why`, `running`, …) | with no action keyword, these block arming |
| `action_keywords` | action verbs (`oprav`, `fix`, `refaktor`, `napiš`, `implementuj`, `build`, `review`, …) | override the meta-guard |
| `cap` | `2` | servers armed per session (plugin) |
| `ttl_minutes` | `10` | TTL of a server armed by the plugin |
| `cooldown_minutes` | `10` | wait before the same server is re-armed |
| `suggest_timeout_ms` | `1500` | budget for one `suggest` call in the plugin |
| `skip_if_running` | `true` | do not re-arm a server that is already warm |

What the scoring means in practice:

| Prompt | Result |
|---|---|
| `oprav chybu v main.py` | `pyright` 15 |
| `plugins/mcp-activator.ts` | `typescript` 15 |
| `oprav chybu v daemon/lsp-daemon.ts a python skript` | `typescript` 14, `pyright` 8 |
| `kotlin` / `ruby` / `php endpoint` | `kotlin` 12 / `ruby` 12 / `php` 12 |
| `proč běží pyright` | nothing (meta-guard) |
| `vypni typescript server` | nothing (meta-guard) |
| `makefile pro build` | nothing — every server stays under the floor, so nothing gets armed |

## Evaluation

`config/eval-prompts.json` is the training/eval set for `oc-lsp suggest`: **142 prompts** in Czech
and English (18 meta, 124 scored), split by language family. Each entry is
`{"text": "...", "expect": "<server>"}`, where `expect` is the server the prompt must resolve to at
top-1; meta prompts ("why is pyright running", "vypni typescript") carry `"expect": null` and must
arm nothing. The set covers every server in `intents.json` — natural prompts, prompts naming a file
extension, prompts with and without Czech diacritics, meta prompts, and a negative prompt where
another language appears only as context.

The Rust integration test `eval_golden_accuracy` (path built from `env!("CARGO_MANIFEST_DIR")`)
runs the same scoring function as `suggest` and asserts:

- top-1 accuracy **≥ 95 %**,
- **0** armed servers on the `"expect": null` meta prompts,
- the first 10 misses printed to stdout when it fails.

Run it and read the accuracy it prints:

```bash
cargo test -- --nocapture eval_golden_accuracy
```

Current result on `config/intents.json` at v1.2.1:

```text
golden accuracy: 100.00% (124/124), meta_armed=0/18
```

142 prompts in the set, 18 of them meta, 124 scored — all 124 resolve to the expected server at
top-1 and no meta prompt arms anything. The test always prints that `golden accuracy` line, so it is
the number to quote after any change to `intents.json`; a drop below 95 % or a single armed meta
prompt fails the build.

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
