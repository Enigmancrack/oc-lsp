# oc-lsp

Teplá LSP diagnostika pro kódovací agenty: Rust CLI, Bun daemon, který drží jazykové servery
zahřáté, a jedno-souborový plugin pro OpenCode, který server zahřeje ještě před tím, než ho model
potřebuje.

Tento repozitář nahrazuje soukromé `Enigmancrack/lsp-tools` (skripty v `~/.local/share/lsp-tools`
a config `~/.config/oc-lsp`) — stejný protokol daemonu, zobecněné cesty, jeden instalátor.

## Jak to funguje — tři vrstvy

| Vrstva | Co to je | Kam se instaluje |
|---|---|---|
| **CLI** | `oc-lsp` (Rust, bez runtime závislostí) — `on/off/list/suggest/gc/status` + JSON kontrakty `gate`/`hook` | `~/.local/bin/oc-lsp` |
| **Daemon** | `lsp-daemon.ts` + `lsp-diag.ts` (Bun) — jeden jazykový server na `(server, kořen projektu)`, komunikace přes unix socket, `lsp-diag <soubor>` | `~/.local/share/oc-lsp/` |
| **Plugin** | `lsp-activator.ts` (jeden soubor, žádné importy) — přečte prompt, zeptá se `oc-lsp suggest`, zahřeje server na N minut | `~/.config/opencode/plugins/lsp-activator.ts` |

Studený `typescript-language-server` potřebuje ~3–5 s na první diagnostiku (načtení projektu).
Daemon to zaplatí jednou a pak opakované `lsp-diag` volání odpovídá za ~0,1–0,5 s — to je rozdíl,
který dělá smyčku „uprav → zkontroluj" pro každý soubor použitelnou i pro agenta.

## Požadavky

- Rust (stable, `cargo`) — staví CLI
- [Bun](https://bun.sh) ≥ 1.1 — spouští daemon (`$OC_LSP_BUN` nebo `bun` v `PATH`)
- alespoň jeden jazykový server v `PATH` (např. `pyright-langserver`, `typescript-language-server`)

## Instalace

```bash
git clone https://github.com/Enigmancrack/oc-lsp.git
cd oc-lsp
./install.sh                     # CLI -> ~/.local/bin, daemon + config -> XDG adresáře
```

Přepínače:

| Přepínač | Účinek |
|---|---|
| `--prefix DIR` | instalovat binárku do `DIR` (výchozí `~/.local/bin`) |
| `--no-plugin` | nekopírovat plugin do OpenCode |
| `--force` | přepsat existující `servers.json` / `intents.json` / obálku `lsp-diag` |
| `--dry-run` | jen vypsat, co by se udělalo; nic nezapisuje (ani build, ani kopie) |

Instalátor je idempotentní a nikdy nepoužívá `sudo`. Existující configy nechává být, dokud
nepředáš `--force`. Zároveň vedle binárky vytvoří malou obálku `lsp-diag`, takže v `PATH` skončí
`oc-lsp` i `lsp-diag`.

Cesty se ve všech třech vrstvách řeší stejně, vyhrává první shoda:

```text
data home    $OC_LSP_HOME   -> $XDG_DATA_HOME/oc-lsp   -> ~/.local/share/oc-lsp
config home  $OC_LSP_CONFIG -> $XDG_CONFIG_HOME/oc-lsp -> ~/.config/oc-lsp
```

## Rychlý start

```bash
oc-lsp suggest "oprav typescript chybu v src/app.tsx"   # -> typescript  (skóre 12, floor 2)
oc-lsp on typescript --root ~/projekty/app --ttl 10m   # zahřát na deset minut
lsp-diag ~/projekty/app/src/app.tsx                    # ~0,2 s místo ~4 s
oc-lsp list                                            # co je právě teplé
oc-lsp off typescript                                  # uvolnit
```

Když nic neběží, první `lsp-diag` si daemon spustí sám.

## Příkazy

| Příkaz | Popis |
|---|---|
| `oc-lsp on <server> [--root DIR] [--ttl 10m\|600s\|600] [--json] [--force]` | Zahřeje server pro kořen projektu. Když už server pro ten kořen běží, přeskočí (exit 0, daemona vůbec nebudí), leda `--force`. |
| `oc-lsp off [<server>] [--all]` | Ukončí jeden server nebo celý pool. |
| `oc-lsp list [--json]` | Obsah poolu: server, root, pid, idle sekundy, TTL, počet požadavků. |
| `oc-lsp gc [--json]` | Zahodí záznamy, jejichž proces už nežije. |
| `oc-lsp suggest "<text>" [--json] [--top N] [--explain]` | Oskóruje text proti `intents.json` a vypíše nejlepší servery. `--explain` přidá rozpad skóre po signálech. |
| `oc-lsp status` | Stav daemona a poolu. |
| `oc-lsp sleep` | Požádá daemona, aby po vyprázdnění poolu skončil. |
| `oc-lsp gate` | Kontrakt pro harness: na stdin PreToolUse JSON, na stdout allow/deny. Při pádu serveru na startu je fail-closed. `LSP_GATE=off` vypne. |
| `oc-lsp hook` | Kontrakt pro harness: na stdin PostToolUse JSON, na stdout diagnostika jako dodatkový kontext. |

### TTL, skip-if-running, `--force`

- `--ttl` bere `600` (sekundy), `600s`, `10m`, `2h`; výchozí 10 minut.
- Teplý záznam drží minimálně svůj TTL; daemon navíc respektuje `LSP_DAEMON_IDLE_MS`
  (výchozí 10 min) a po vyprázdnění poolu posedí `LSP_DAEMON_LINGER_MS` (výchozí 60 s).
- `on` pro už teplý server+root nic nedělá, takže opakování z pluginu nic nestojí. `--force`
  zahřeje znovu (užitečné po změně configu).

### `suggest --explain`

`oc-lsp suggest "oprav chybu v main.py" --explain` vypíše návrhy jako obvykle a pod ně rozpad
skóre pro každý server, který dal jakýkoli signál: `total` a body po jednotlivých signálech
(`keyword`, `weak`, `extension`, `filename`, `name`, `negative`, `priority`), plus značku
`[picked]` / `[skip: <důvod>]` (`no_auto` — zahřeje se jen při explicitním jmenování, negativ
pod floorem, žádný signál). Kandidáti jsou seřazeni podle `total`, takže první řádek je vítěz.

Doslovný výstup výše uvedeného příkazu (8 řádků, včetně prázdného):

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

`config/servers.example.json` je hotová mapa 44 jazykových serverů, při první instalaci se
zkopíruje do `<config home>/servers.json`. Commandy jsou holá jména rozřešená přes `PATH`; pokud
potřebuješ absolutní cestu, klidně ji tam dej.

```json
{
  "pyright": { "command": "pyright-langserver", "args": ["--stdio"],
               "extensionToLanguage": { ".py": "python", ".pyi": "python" } }
}
```

Pořadí hledání souboru: `$OC_LSP_SERVERS` → legacy `$LSP_JSON` → `<config home>/servers.json` →
`./servers.json`.

Prořezávání: smaž záznamy serverů, které nemáš nainstalované, a nech první záznam, jehož
`extensionToLanguage` pokrývá danou příponu — vyhrává první shoda. Každý záznam v ukázkové mapě má
i protějšek v `intents.json` (unit test hlídá, že množiny sedí), takže server, který si necháš, je
dosažitelný i přes `suggest`.

### Podporované servery

44 záznamů, všechny v `servers.example.json` i `intents.json`:

| Server | Command | Přípony |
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

`kotlin`, `ruby` a `php` míří na `kotlin-language-server`, `ruby-lsp` a `phpactor` (starší verze
záznam `php` záměrně neměly — potřeboval `intelephense`, který v běžných jazykových balíčcích není).

**`ruby` je jen „warm only".** `ruby-lsp` je pull-model server: diagnostiku vrátí jen tehdy, když si
o ni klient řekne (`textDocument/diagnostic`), sám `publishDiagnostics` neposílá vůbec. Daemon umí
jen push model, takže jednorázový `lsp-diag soubor.rb` doběhne do timeoutu bez diagnostiky (rc=0,
server přitom naběhl správně). Zahřátí `ruby` má smysl pro klienta, který si diagnostiku vyžádá
(pull); holý jednorázový `lsp-diag` na Ruby nic neukáže.

## `intents.json` a skórování

`config/intents.json` mapuje prompty na servery. Záznam má `keywords` (jména jazyků, ekosystémů a
nástrojů), `weak` (slabé signály — žádné přípony), `extensions` (přípony s tečkou),
`negative_keywords` (jazyky, které server nesmí vyhrát) a volitelně `no_auto` (zahřeje se jen při
explicitním jmenování).

`oc-lsp suggest` skóruje každý záznam:

| Signál | Body |
|---|---|
| shoda v `keywords` (za každé odpovídající klíčové slovo) | **+2** |
| shoda ve `weak` (za každý token) | **+1** |
| přípona ze `extensions` odpovídá názvu souboru v promptu, jednou za server | **+3** (`settings.extension_score`) |
| záznam z `filenames` odpovídá souborovému tokenu v promptu (`main.py`, `*.py`, `pyproject.toml`, `Cargo.toml`), jednou za server | **+4** (`settings.filename_score`) |
| `priority` serveru (per-server v `intents.json`) | **+`priority` × `settings.priority_weight`** (výchozí `1`), a to jen u kandidátů, jejichž base skóre je už **> 0**. Je to čistě aditivní bod, **ne tie-break** — sám o sobě nikdy server nezahřeje |
| jméno serveru je v promptu | **+5**, odemkne i záznamy s `no_auto` |
| shoda v `negative_keywords` | **−1** (`settings.negative_penalty`); záznam vypadne, jen když pak spadne pod `score_floor` |

Bonus za soubor a za `priority` rozhodují těsné případy mezi servery stejného jazyka:
`oprav chybu v main.py` dá `pyright 15` (keyword +2, přípona +3, filename +4, priority +6).
Shoda ve `filenames` přidá `settings.filename_score` bodů jednou za server a `priority` se přičítá
jen kandidátům, kteří už mají base skóre **> 0** — aditivně, ne jako tie-break, takže rozšiřuje
náskok, místo aby řadil servery, které nic neskórovaly. Všech pět pythoních serverů dostane stejné
body za keyword/příponu/filename (`ty` 14, `basedpyright` 13, `pylsp` 12, `jedi-language-server` 11),
takže je odděluje `priority` — a nic jiného; čtyři `no_auto` zůstanou `[skip: no_auto]`, dokud je
explicitně nejmenuješ. Negativ je relativní — už neskóruje na nulu, takže smíšený prompt pořád něco
vrátí; explicitní jméno (+5) odečet přežije.

**Meta-guard.** Ještě před skórováním: když text obsahuje slovo ze `settings.meta_keywords` (stav,
„proč to běží", vypnutí/zastavení) **a** zároveň žádné sloveso ze `settings.action_keywords`,
`suggest` vrátí prázdný seznam a nic se nezahřeje. Akční sloveso guard přebije, takže
„vypni a oprav typescript" se skóruje normálně.

Kandidáti jsou servery na `settings.score_floor` (výchozí **2**) a výš; plugin navíc aplikuje
`settings.cap` (servery zahřáté za session), `settings.ttl_minutes` a `settings.cooldown_minutes`.

### `settings`

Výchozí hodnoty jsou v `config/intents.json` a zároveň zabudované v CLI, takže chybějící klíč nevadí:

| Klíč | Výchozí | Význam |
|---|---|---|
| `score_floor` | `2` | minimální skóre kandidáta |
| `extension_score` | `3` | body za jednu shodu přípony, nejvýš jednou za server |
| `filename_score` | `4` | body za jednu shodu v `filenames` (`main.py`, `*.py`, `pyproject.toml`), nejvýš jednou za server |
| `priority_weight` | `1` | násobek `priority` serveru; prioritní body se přičítají jen kandidátům s base skóre > 0 — aditivně, ne tie-break |
| `negative_penalty` | `1` | body odečtené za shodu v `negative_keywords` |
| `meta_keywords` | slova stavu/vypnutí (`vypni`, `stop`, `status`, `proč`, `why`, `running`, …) | bez akčního slovesa blokují zahřátí |
| `action_keywords` | akční slovesa (`oprav`, `fix`, `refaktor`, `napiš`, `implementuj`, `build`, `review`, …) | přebíjejí meta-guard |
| `cap` | `2` | servery zahřáté za session (plugin) |
| `ttl_minutes` | `10` | TTL serveru zahřátého pluginem |
| `cooldown_minutes` | `10` | jak dlouho se stejný server nezahřívá znovu |
| `suggest_timeout_ms` | `1500` | limit jednoho `suggest` volání v pluginu |
| `skip_if_running` | `true` | už teplý server se nezahřívá znovu |

Co to znamená v praxi:

| Prompt | Výsledek |
|---|---|
| `oprav chybu v main.py` | `pyright` 15 |
| `plugins/mcp-activator.ts` | `typescript` 15 |
| `oprav chybu v daemon/lsp-daemon.ts a python skript` | `typescript` 14, `pyright` 8 |
| `kotlin` / `ruby` / `php endpoint` | `kotlin` 12 / `ruby` 12 / `php` 12 |
| `proč běží pyright` | prázdno (meta-guard) |
| `vypni typescript server` | prázdno (meta-guard) |
| `makefile pro build` | prázdno — všechny servery zůstanou pod floorem, takže se nic nezahřeje |

## Evaluace

`config/eval-prompts.json` je trénovací a evaluační sada pro `oc-lsp suggest`: **142 promptů** česky
i anglicky (18 meta, 124 skórovaných), rozdělených po jazykových rodinách. Záznam má tvar
`{"text": "...", "expect": "<server>"}`, kde `expect` je server, který musí prompt vyhrát na top-1;
meta prompty („proč běží pyright", „vypni typescript") mají `"expect": null` a nesmí nic zahřát.
Sada pokrývá všechny servery z `intents.json` — přirozené prompty, prompty s příponou souboru,
prompty s diakritikou i bez, meta prompty a negativní prompt, kde jiný jazyk figuruje jen jako
kontext.

Integrační test `eval_golden_accuracy` (Rust, cesta přes `env!("CARGO_MANIFEST_DIR")`) spustí
stejnou skórovací funkci jako `suggest` a assertuje:

- top-1 přesnost **≥ 95 %**,
- **0** zahřátých serverů na meta promptech s `"expect": null`,
- při selhání vypíše prvních 10 chyb na stdout.

Spuštění a vypsaná přesnost:

```bash
cargo test -- --nocapture eval_golden_accuracy
```

Aktuální výsledek na `config/intents.json` ve v1.2.1:

```text
golden accuracy: 100.00% (124/124), meta_armed=0/18
```

Sada má 142 promptů, z toho 18 meta a 124 skórovaných — všech 124 trefí očekávaný server na top-1
a žádný meta prompt nic nezahřeje. Test ten řádek `golden accuracy` vypisuje při každém běhu, takže
je to číslo, které se cituje po každé změně `intents.json`; pokles pod 95 % nebo jediný zahřátý meta
prompt shodí build.

## Plugin (OpenCode)

`lsp-activator.ts` se věší do session OpenCode:

- `prompt` — zapamatuje si text, který uživatel napsal
- `context` — jedno rozhodnutí na prompt: `oc-lsp suggest` (limit 1,5 s) → kontroly
  floor/cooldown/cap → `oc-lsp on <server> --root <worktree> --ttl <n>m` detached + jeden řádek
  do system promptu
- `session_end` — vypne, co session zahřála, a orazítkuje cooldown

Režimy a vypínače:

```bash
export LSP_ACTIVATOR=auto   # auto (výchozí) | hint (jen oznámí) | off
touch ~/.config/opencode/lsp-activator.off   # tvrdý vypínač, bez restartu
```

Stav (cooldown + zahřáté servery) leží v `$OC_LSP_STATE` → `$XDG_STATE_HOME/oc-lsp/activator.json`
→ `~/.local/state/oc-lsp/activator.json`. Log: `<data home>/lsp-activator.log`.
Plugin je fail-open: chybějící binárka, pomalý `suggest` ani rozbitý stavový soubor nikdy nezablokují
turn.

## Proměnné prostředí

| Proměnná | Výchozí | Význam |
|---|---|---|
| `OC_LSP_HOME` | `$XDG_DATA_HOME/oc-lsp` → `~/.local/share/oc-lsp` | datový adresář: socket, daemon, diag klient, log |
| `OC_LSP_CONFIG` | `$XDG_CONFIG_HOME/oc-lsp` → `~/.config/oc-lsp` | config: `servers.json`, `intents.json` |
| `OC_LSP_SOCK` | `<data home>/lsp-daemon.sock` | socket daemona (legacy `LSP_SOCKET` se pořád čte) |
| `OC_LSP_DAEMON` | `<data home>/lsp-daemon.ts` | skript daemona |
| `OC_LSP_DIAG` | `<data home>/lsp-diag.ts` | diag klient |
| `OC_LSP_SERVERS` | `<config home>/servers.json` | mapa serverů (legacy `LSP_JSON` se pořád čte) |
| `OC_LSP_INTENTS` | `<config home>/intents.json` | mapa intentů |
| `OC_LSP_LOG` | `<data home>/lsp-daemon.log` | log daemona |
| `OC_LSP_BUN` | `bun` v `PATH` | bun binárka |
| `OC_LSP_BIN` | `oc-lsp` v `PATH` | CLI, které volá plugin |
| `OC_LSP_STATE` | `$XDG_STATE_HOME/oc-lsp` → `~/.local/state/oc-lsp` | stavový adresář pluginu |
| `LSP_GATE` | ne Nastaveno | `off` vypne PreToolUse gate |
| `LSP_ACTIVATOR` | `auto` | `auto` / `hint` / `off` |
| `LSP_DAEMON_IDLE_MS` | `600000` | idle timeout jednoho serveru v poolu |
| `LSP_DAEMON_LINGER_MS` | `60000` | jak dlouho zůstane prázdný daemon běžet |

## Rozložení po instalaci

```text
~/.local/bin/oc-lsp                     CLI
~/.local/bin/lsp-diag                   obálka -> bun <data home>/lsp-diag.ts
~/.local/share/oc-lsp/lsp-daemon.ts     daemon
~/.local/share/oc-lsp/lsp-diag.ts       diag klient
~/.local/share/oc-lsp/{package.json,bun.lock,node_modules}  závislosti daemona (typescript)
~/.config/oc-lsp/servers.json           jazykové servery
~/.config/oc-lsp/intents.json           prompt -> server
~/.config/opencode/plugins/lsp-activator.ts   plugin (leda --no-plugin)
```

## Řešení problémů

**`daemon nenalezen: … — spusť install.sh`** — chybí skript daemona nebo `bun`. Spusť znovu
`./install.sh`, nebo nastav `OC_LSP_BUN` na svou bun binárku.

**`bun install` přeskočeno** — při instalaci nebyl bun; daemon poběží, ale chybí `typescript`
(pro vlastní tooling daemona). Doinstaluj bun a spusť instalaci znovu.

**`konfigurace LSP nenalezena`** — není `servers.json`. Zkopíruj `config/servers.example.json` do
`<config home>/servers.json`, nebo nastav `OC_LSP_SERVERS`.

**`pro příponu '.xyz' není žádný LSP server`** — přidej do `servers.json` záznam s tou příponou.

**Diagnostika je prázdná nebo stará** — server může publikovat pozdě. Zvedni timeout klienta:
`lsp-diag --timeout 60000 soubor.ts`. `--no-daemon` porovná se studenou cestou, `-v` ukáže stderr
serveru.

**Gate blokuje každý edit po pádu serveru** — to je záměr (fail-closed). Oprav binárku/záznam v
`servers.json`, nebo na jednu session nastav `LSP_GATE=off`.

**Zaseknutý socket po pádu** — daemon si socket při ukončení uklidí; když po zabití zůstal, smaž
`<data home>/lsp-daemon.sock` (nebo spusť `oc-lsp gc`).

**Plugin nic nedělá** — koukni do `<data home>/lsp-activator.log`, ověř `LSP_ACTIVATOR=auto` a že
plugin vidí `oc-lsp` v `PATH` (`OC_LSP_BIN` to přebije).

## Licence

MIT — viz [LICENSE](LICENSE).
