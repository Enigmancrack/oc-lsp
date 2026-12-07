#!/usr/bin/env bash
# oc-lsp installer — builds the CLI, installs the daemon + config and (optionally) the
# OpenCode plugin. Idempotent, no sudo, never touches a running daemon's config.
#
#   ./install.sh [--prefix DIR] [--no-plugin] [--dry-run] [--force]
#
#   --prefix DIR  kam instalovat binárku oc-lsp (výchozí ~/.local/bin)
#   --no-plugin   neninstalovat plugin do <opencode config>/plugins
#   --dry-run     jen vypsat, co by se udělalo (nic nezapisuje)
#   --force       přepsat existující servers.json / intents.json
#
# Cesty (stejné pořadí jako binárka, daemon a plugin):
#   data:   $OC_LSP_HOME   -> $XDG_DATA_HOME/oc-lsp   -> ~/.local/share/oc-lsp
#   config: $OC_LSP_CONFIG -> $XDG_CONFIG_HOME/oc-lsp -> ~/.config/oc-lsp
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)

PREFIX=""
NO_PLUGIN=0
DRY_RUN=0
FORCE=0

usage() {
  sed -n '2,16p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

while [ $# -gt 0 ]; do
  case "$1" in
    --prefix)
      [ $# -ge 2 ] || { echo "install.sh: --prefix potřebuje cestu" >&2; exit 2; }
      PREFIX="$2"
      shift 2
      ;;
    --prefix=*)
      PREFIX="${1#*=}"
      shift
      ;;
    --no-plugin)
      NO_PLUGIN=1
      shift
      ;;
    --dry-run | -n)
      DRY_RUN=1
      shift
      ;;
    --force)
      FORCE=1
      shift
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    *)
      echo "install.sh: neznámý argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

: "${HOME:?install.sh: HOME není nastaven}"

PREFIX="${PREFIX:-$HOME/.local/bin}"
DATA_HOME="${OC_LSP_HOME:-${XDG_DATA_HOME:-$HOME/.local/share}/oc-lsp}"
CONFIG_HOME="${OC_LSP_CONFIG:-${XDG_CONFIG_HOME:-$HOME/.config}/oc-lsp}"
PLUGIN_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/opencode/plugins"
BUN_BIN="${OC_LSP_BUN:-}"
if [ -z "$BUN_BIN" ]; then
  BUN_BIN=$(command -v bun || true)
fi

say() { printf '%s\n' "$*"; }
plan() { say "  [dry-run] $*"; }

# mkdir/cp/install that respects --dry-run.
do_mkdir() {
  if [ "$DRY_RUN" = 1 ]; then plan "mkdir -p $1"; else mkdir -p "$1"; fi
}
do_cp() { # src dst mode
  if [ "$DRY_RUN" = 1 ]; then plan "cp $1 -> $2 (chmod $3)"; else cp "$1" "$2" && chmod "$3" "$2"; fi
}

say "oc-lsp installer"
say "  binárka:  $PREFIX/oc-lsp"
say "  daemon:   $DATA_HOME"
say "  config:   $CONFIG_HOME"
if [ "$NO_PLUGIN" = 1 ]; then
  say "  plugin:   (přeskočen, --no-plugin)"
else
  say "  plugin:   $PLUGIN_DIR/lsp-activator.ts"
fi
if [ -n "$BUN_BIN" ]; then
  say "  bun:      $BUN_BIN"
else
  say "  bun:      NENALEZEN — daemon nepoběží, dokud bun nenainstaluješ (nebo nenastavíš OC_LSP_BUN)"
fi
say ""

# 1) binárka
if [ "$DRY_RUN" = 1 ]; then
  plan "cargo build --release (v $SCRIPT_DIR)"
else
  say "==> cargo build --release"
  (cd "$SCRIPT_DIR" && cargo build --release)
fi
do_mkdir "$PREFIX"
# Zápis přes tempfile + rename: `cp` přímo na cíl selže na ETXTBSY, když zrovna
# běží `oc-lsp gate`/`hook` (LSP gate na každý edit).
do_bin() { # src dst
  if [ "$DRY_RUN" = 1 ]; then plan "install $1 -> $2"; else
    cp "$1" "$2.tmp.$$" && chmod 0755 "$2.tmp.$$" && mv -f "$2.tmp.$$" "$2"
  fi
}
do_bin "$SCRIPT_DIR/target/release/oc-lsp" "$PREFIX/oc-lsp"

# 2) daemon + jeho závislosti do datového adresáře
do_mkdir "$DATA_HOME"
for file in lsp-daemon.ts lsp-diag.ts package.json tsconfig.json bun.lock; do
  if [ -f "$SCRIPT_DIR/daemon/$file" ]; then
    do_cp "$SCRIPT_DIR/daemon/$file" "$DATA_HOME/$file" 0644
  fi
done
if [ "$DRY_RUN" = 0 ]; then
  chmod 0755 "$DATA_HOME/lsp-daemon.ts" "$DATA_HOME/lsp-diag.ts"
fi

# 3) závislosti daemonu (typescript pro tsconfig strict + bun-types)
if [ -n "$BUN_BIN" ]; then
  if [ "$DRY_RUN" = 1 ]; then
    plan "(cd $DATA_HOME && $BUN_BIN install --frozen-lockfile)"
  else
    say "==> bun install --frozen-lockfile"
    (cd "$DATA_HOME" && "$BUN_BIN" install --frozen-lockfile)
  fi
else
  say "!! bun nenalezen — přeskočeno 'bun install'; daemon se nespustí, dokud bun nedoplníš"
fi

# 4) konfigurace (existující soubory se nepřepisují, leda --force)
do_mkdir "$CONFIG_HOME"

install_config() { # src dst label
  local src="$1" dst="$2"
  if [ -f "$dst" ] && [ "$FORCE" = 0 ]; then
    say "   existuje, nechávám: $dst"
    return 0
  fi
  do_cp "$src" "$dst" 0644
}

install_config "$SCRIPT_DIR/config/intents.json" "$CONFIG_HOME/intents.json"
install_config "$SCRIPT_DIR/config/servers.example.json" "$CONFIG_HOME/servers.json"

# 5) plugin pro OpenCode (jeden soubor, žádná lib/)
if [ "$NO_PLUGIN" = 0 ]; then
  do_mkdir "$PLUGIN_DIR"
  do_cp "$SCRIPT_DIR/plugin/lsp-activator.ts" "$PLUGIN_DIR/lsp-activator.ts" 0644
fi

# 6) obálka `lsp-diag` (jen když v PREFIXu ještě není; --force ji přepíše)
DIAG_WRAPPER="$PREFIX/lsp-diag"
if [ -e "$DIAG_WRAPPER" ] && [ "$FORCE" = 0 ]; then
  say "   existuje, nechávám: $DIAG_WRAPPER"
elif [ "$DRY_RUN" = 1 ]; then
  plan "zápis obálky $DIAG_WRAPPER -> $DATA_HOME/lsp-diag.ts"
else
  # Stará instalace dávala symlink; `cat >` by psal přes něj do cíle (starý
  # lsp-tools/lsp-diag.ts), takže symlink nejdřív sundáme.
  rm -f "$DIAG_WRAPPER"
  cat >"$DIAG_WRAPPER" <<EOF
#!/usr/bin/env bash
# Vygenerováno install.sh — spouští lsp-diag.ts přes bun.
exec "\${OC_LSP_BUN:-bun}" "\${OC_LSP_DIAG:-$DATA_HOME/lsp-diag.ts}" "\$@"
EOF
  chmod 0755 "$DIAG_WRAPPER"
fi

if [ "$DRY_RUN" = 1 ]; then
  say ""
  say "dry-run: nic se nezapsalo."
  exit 0
fi

say ""
say "Hotovo. Další kroky:"
say "  1) PATH:            export PATH=\"$PREFIX:\$PATH\""
say "  2) výběr serveru:   oc-lsp suggest \"typescript soubor\""
say "  3) zahřátí:         oc-lsp on typescript --ttl 10m"
say "  4) diagnostika:     lsp-diag src/main.rs"
say "  5) úklid:           oc-lsp off typescript  (nebo oc-lsp gc)"
if [ "$NO_PLUGIN" = 0 ]; then
  say ""
  say "Plugin lsp-activator je nainstalovaný; vypneš ho souborem:"
  say "  touch \"${XDG_CONFIG_HOME:-$HOME/.config}/opencode/lsp-activator.off\""
fi
say ""
say "Servery: $CONFIG_HOME/servers.json — uprav command/args podle sebe (README.md)."
