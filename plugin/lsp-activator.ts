/**
 * LSP activator for OpenCode — warms the right language server before the model request.
 *
 * Single-file plugin: the decision core is inlined at the bottom, so installing it is a plain
 * file copy (no `lib/` next to it). Same hook split as `mcp-activator.ts`: the `prompt` hook
 * captures the text the user typed, the `context` hook decides, acts and pushes one system line
 * into the request being assembled. This layer only pre-warms the `lsp-daemon` pool
 * (`oc-lsp on <server> --ttl <n>m`) so the first `lsp-diag` of the turn skips the 3-5 s init.
 *
 * Modes: LSP_ACTIVATOR=auto|hint|off (default auto); the presence of
 * ~/.config/opencode/lsp-activator.off forces off. `hint` prints the line without warming.
 *
 * Decision data lives in `<config home>/intents.json` (`OC_LSP_INTENTS` overrides) where
 * config home is `$OC_LSP_CONFIG` -> `$XDG_CONFIG_HOME/oc-lsp` -> `~/.config/oc-lsp`.
 * `oc-lsp suggest` already applies keywords/negatives/no_auto, and this plugin only compares
 * the top score with `settings.score_floor`. Cooldown, per-session cap and the "already warm"
 * check mirror the MCP activator; state lives in `$OC_LSP_STATE` ->
 * `$XDG_STATE_HOME/oc-lsp/activator.json` -> `~/.local/state/oc-lsp/activator.json`.
 *
 * Safety: fail-open, bounded subprocess (suggest 1.5 s hard timeout), one decision per prompt,
 * never throws, never warms twice for the same session+server.
 */

import { execFileSync, spawn } from "node:child_process"
import { appendFileSync, existsSync, mkdirSync, readFileSync, renameSync, writeFileSync } from "node:fs"
import { homedir } from "node:os"
import { dirname, join, resolve } from "node:path"

// ------------------------------------------------------------------ locations
// Resolution order matches `src/main.rs` and `daemon/lsp-diag.ts`.

const HOME = process.env.HOME || homedir()

/** Data home: socket, daemon, diag client, log. */
function dataHome(): string {
  if (process.env.OC_LSP_HOME) return resolve(process.env.OC_LSP_HOME)
  if (process.env.XDG_DATA_HOME) return resolve(process.env.XDG_DATA_HOME, "oc-lsp")
  return resolve(HOME, ".local/share/oc-lsp")
}

/** Config home: servers.json, intents.json. */
function configHome(): string {
  if (process.env.OC_LSP_CONFIG) return resolve(process.env.OC_LSP_CONFIG)
  if (process.env.XDG_CONFIG_HOME) return resolve(process.env.XDG_CONFIG_HOME, "oc-lsp")
  return resolve(HOME, ".config/oc-lsp")
}

/** OpenCode config dir (plugin off-switch lives here, not in the oc-lsp config home). */
function opencodeConfig(): string {
  if (process.env.XDG_CONFIG_HOME) return resolve(process.env.XDG_CONFIG_HOME, "opencode")
  return resolve(HOME, ".config/opencode")
}

const INTENTS = process.env.OC_LSP_INTENTS || join(configHome(), "intents.json")
const OFF_FILE = process.env.LSP_ACTIVATOR_OFF_FILE || join(opencodeConfig(), "lsp-activator.off")
const LOG = process.env.LSP_ACTIVATOR_LOG || join(dataHome(), "lsp-activator.log")
const STATE_DIR =
  process.env.OC_LSP_STATE ||
  (process.env.XDG_STATE_HOME ? join(process.env.XDG_STATE_HOME, "oc-lsp") : join(HOME, ".local/state/oc-lsp"))
const STATE_FILE = process.env.LSP_ACTIVATOR_STATE || join(STATE_DIR, "activator.json")

const DEFAULT_SUGGEST_TIMEOUT_MS = 1_500
const DEFAULT_TTL_MINUTES = 10
const MAX_TRACKED = 500

/** Minimal Bun surface used here; the harness runs Bun, plain node lacks it. */
type BunSyncResult = { exitCode: number; stdout: Uint8Array | null }
type BunSubprocess = { pid: number; unref: () => void }
type BunLike = {
  spawn: (cmd: string[], opts?: Record<string, unknown>) => BunSubprocess
  spawnSync?: (cmd: string[], opts?: Record<string, unknown>) => BunSyncResult
}

function bunRuntime(): BunLike | null {
  const g = globalThis as unknown as { Bun?: BunLike }
  return g.Bun && typeof g.Bun.spawn === "function" ? g.Bun : null
}

/** `$OC_LSP_BIN` -> `oc-lsp` on PATH. */
function bin(): string {
  return process.env.OC_LSP_BIN || "oc-lsp"
}

function log(line: string): void {
  try {
    mkdirSync(dirname(LOG), { recursive: true })
    appendFileSync(LOG, `${new Date().toISOString()} ${line}\n`)
  } catch {
    /* logging must never break the turn */
  }
}

function quote(text: string): string {
  return String(text || "")
    .replace(/\s+/g, " ")
    .replace(/"/g, "'")
    .slice(0, 40)
}

function settings(): any {
  try {
    return JSON.parse(readFileSync(INTENTS, "utf8"))?.settings ?? {}
  } catch {
    return {}
  }
}

function numberSetting(key: string, fallback: number, min: number, max: number): number {
  const raw = settings()?.[key]
  const n = typeof raw === "number" ? raw : Number(raw)
  if (!Number.isFinite(n) || n < min) return fallback
  return Math.min(n, max)
}

function scoreFloor(): number {
  return normalizeScoreFloor(settings()?.score_floor)
}

function suggestTimeout(): number {
  return numberSetting("suggest_timeout_ms", DEFAULT_SUGGEST_TIMEOUT_MS, 200, 5_000)
}

function ttlMinutes(): number {
  return Math.floor(numberSetting("ttl_minutes", DEFAULT_TTL_MINUTES, 1, 24 * 60))
}

function cooldownMinutes(): number {
  return numberSetting("cooldown_minutes", 10, 0, 24 * 60)
}

function cap(): number {
  return normalizeCap(settings()?.cap)
}

function mode(): "auto" | "hint" | "off" {
  try {
    if (existsSync(OFF_FILE)) return "off"
  } catch {
    /* unreadable path -> fall through to env */
  }
  const raw = String(process.env.LSP_ACTIVATOR || "").trim().toLowerCase()
  return raw === "off" || raw === "hint" ? raw : "auto"
}

// ------------------------------------------------------------------ state file

type SessionState = { armed: string[]; at: number }
type State = { cooldown: Record<string, number>; sessions: Record<string, SessionState> }

function readState(): State {
  try {
    const parsed = JSON.parse(readFileSync(STATE_FILE, "utf8"))
    const cooldown: Record<string, number> = {}
    for (const [name, value] of Object.entries(parsed?.cooldown ?? {})) {
      const n = typeof value === "number" ? value : Number(value)
      if (name && Number.isFinite(n) && n > 0) cooldown[name] = n > 1e11 ? Math.floor(n / 1000) : Math.floor(n)
    }
    const sessions: Record<string, SessionState> = {}
    for (const [sid, value] of Object.entries(parsed?.sessions ?? {})) {
      const row = value as Partial<SessionState>
      if (!sid || !row || !Array.isArray(row.armed)) continue
      sessions[sid] = { armed: row.armed.map(String), at: Number(row.at) || 0 }
    }
    return { cooldown, sessions }
  } catch {
    return { cooldown: {}, sessions: {} }
  }
}

function writeState(state: State): void {
  try {
    mkdirSync(dirname(STATE_FILE), { recursive: true })
    const tmp = `${STATE_FILE}.tmp`
    writeFileSync(tmp, `${JSON.stringify(state, null, 2)}\n`)
    renameSync(tmp, STATE_FILE)
  } catch {
    /* state is an optimisation; never break the turn over it */
  }
}

/** Drop expired cooldowns and sessions older than a day. */
function pruneState(state: State): void {
  const now = Math.floor(Date.now() / 1000)
  const keepCooldown = now - Math.max(cooldownMinutes() * 60, 24 * 3600)
  for (const name of Object.keys(state.cooldown)) {
    if ((state.cooldown[name] ?? 0) < keepCooldown) delete state.cooldown[name]
  }
  for (const sid of Object.keys(state.sessions)) {
    if ((state.sessions[sid]?.at ?? 0) < now - 24 * 3600) delete state.sessions[sid]
  }
}

function coolingServers(state: State): string[] {
  const minutes = cooldownMinutes()
  const now = Math.floor(Date.now() / 1000)
  return Object.keys(state.cooldown).filter((name) => cooldownActive(name, state.cooldown, now, minutes))
}

// ------------------------------------------------------------------ CLI calls

type SuggestResult = { server: string | null; score: number; floor: number }

function parseSuggest(out: string): SuggestResult | null {
  try {
    const parsed = JSON.parse(out)
    const row = parsed?.suggestions?.[0]
    const floor = Number(parsed?.floor)
    const result: SuggestResult = {
      server: row && typeof row.server === "string" && row.server ? row.server : null,
      score: Number(row?.score) || 0,
      floor: Number.isFinite(floor) ? floor : scoreFloor(),
    }
    return result
  } catch {
    return null
  }
}

function decode(bytes: Uint8Array | null): string {
  if (!bytes) return ""
  try {
    return new TextDecoder().decode(bytes)
  } catch {
    return ""
  }
}

/**
 * `oc-lsp suggest <text> --json --top 1` with a hard 1.5 s budget. Synchronous on purpose:
 * the `context` hook is synchronous, and both spawn paths kill the child on timeout, so the
 * prompt never waits longer than the budget.
 */
function suggest(text: string): SuggestResult | null {
  const limit = suggestTimeout()
  const args = ["suggest", text, "--json", "--top", "1"]
  const bun = bunRuntime()
  if (bun?.spawnSync) {
    try {
      const res = bun.spawnSync([bin(), ...args], {
        stdin: "ignore",
        stdout: "pipe",
        stderr: "ignore",
        timeout: limit,
      })
      if (res.exitCode !== 0) return null
      return parseSuggest(decode(res.stdout))
    } catch {
      /* fall through to node path; absent binary lands here too */
    }
  }
  try {
    const out = execFileSync(bin(), args, {
      encoding: "utf8",
      timeout: limit,
      maxBuffer: 1024 * 1024,
      stdio: ["ignore", "pipe", "ignore"],
      env: process.env,
    })
    return parseSuggest(out)
  } catch {
    return null
  }
}

/** Servers already warm in the daemon (never auto-start it here). */
function warmServers(): string[] {
  try {
    const out = execFileSync(bin(), ["list", "--json"], {
      encoding: "utf8",
      timeout: 700,
      maxBuffer: 1024 * 1024,
      stdio: ["ignore", "pipe", "ignore"],
      env: process.env,
    })
    const entries = JSON.parse(out)?.entries
    if (!Array.isArray(entries)) return []
    return entries.map((entry: any) => String(entry?.server || "")).filter(Boolean)
  } catch {
    return []
  }
}

function activate(server: string, ttl: number, root: string): { ok: boolean; pid?: number } {
  const args = ["on", server, "--root", root, "--ttl", `${ttl}m`]
  const bun = bunRuntime()
  if (bun) {
    try {
      const child = bun.spawn([bin(), ...args], { stdin: "ignore", stdout: "ignore", stderr: "ignore" })
      child.unref()
      return { ok: true, pid: child.pid }
    } catch {
      return { ok: false }
    }
  }
  try {
    const child = spawn(bin(), args, { detached: true, stdio: "ignore", env: process.env })
    child.on("error", () => {})
    child.unref()
    return { ok: true, pid: child.pid }
  } catch {
    return { ok: false }
  }
}

function offDetached(server: string): void {
  const args = ["off", server]
  const bun = bunRuntime()
  try {
    if (bun) {
      const child = bun.spawn([bin(), ...args], { stdin: "ignore", stdout: "ignore", stderr: "ignore" })
      child.unref()
      return
    }
    const child = spawn(bin(), args, { detached: true, stdio: "ignore", env: process.env })
    child.on("error", () => {})
    child.unref()
  } catch {
    /* best-effort: the session is ending anyway */
  }
}

/**
 * Project root for `oc-lsp on --root`. Field used, in order: `ctx.worktree` (git worktree
 * root handed to the plugin), then `ctx.directory`, then the same two on the event, then
 * `process.cwd()`. Last resort is fine — the daemon accepts any existing directory.
 */
function projectRoot(ctx: any, event: any): string {
  const candidates = [
    ctx?.worktree,
    ctx?.directory,
    event?.worktree,
    event?.directory,
    event?.session?.directory,
  ]
  for (const candidate of candidates) {
    if (typeof candidate === "string" && candidate) return candidate
  }
  return process.cwd()
}

// ------------------------------------------------------------------ hooks

/** Last user message text out of the assembled request messages. */
function lastUserText(messages: unknown): string {
  if (!Array.isArray(messages) || !messages.length) return ""
  for (let i = messages.length - 1; i >= 0; i -= 1) {
    const message = messages[i] as { role?: string; content?: unknown }
    if (message?.role !== "user") continue
    const content = message.content
    if (typeof content === "string") return content
    if (Array.isArray(content)) {
      return content
        .map((part) =>
          part && typeof part === "object" && "text" in part ? String((part as { text: unknown }).text) : "",
        )
        .join(" ")
    }
    if (content && typeof content === "object" && "text" in content) {
      return String((content as { text: unknown }).text)
    }
  }
  return ""
}

function textHash(text: string): string {
  return `${text.length}:${text.slice(0, 64)}:${text.slice(-64)}`
}

/** Test harness entry point: same suggest + floor path the plugin uses per prompt. */
export function decidePrompt(text: string): { server: string | null; score: number; floor: number; arm: boolean } {
  const pick = suggest(text)
  const floor = pick?.floor ?? scoreFloor()
  return {
    server: pick?.server ?? null,
    score: pick?.score ?? 0,
    floor,
    arm: !!pick?.server && pick.score >= floor,
  }
}

export default {
  id: "lsp-activator",
  async setup(ctx: any): Promise<void> {
    const pending = new Map<string, { text: string }>()
    const seen = new Map<string, string>()

    const trim = (): void => {
      if (pending.size > MAX_TRACKED) pending.clear()
      if (seen.size > MAX_TRACKED) seen.clear()
    }

    const settle = (event: any, sid: string): { text: string; hash: string } | null => {
      // No per-turn "handled" flag: the engine calls the context hook more than once per turn
      // (title generation, compaction) and dedupe by text hash is what keeps one decision.
      const state = pending.get(sid)
      const text = state?.text || lastUserText(event?.messages)
      if (!text) return null
      const hash = textHash(text)
      if (sid && seen.get(sid) === hash) return null
      if (sid) seen.set(sid, hash)
      return { text, hash }
    }

    const systemLine = (server: string, ttl: number): string =>
      `[lsp-activator] ${server} warm (${ttl}m) — diagnostika bez studeného startu.`

    await ctx.session.hook("prompt", (event: any) => {
      try {
        const sid = String(event?.sessionID || "")
        const text = String(event?.prompt?.text || "")
        log(`phase=prompt sid=${sid} len=${text.length}`)
        if (sid && text) {
          pending.set(sid, { text })
          trim()
        }
      } catch {
        /* fail-open */
      }
    })

    await ctx.session.hook("context", (event: any) => {
      try {
        const current = mode()
        if (current === "off") return

        const sid = String(event?.sessionID || "")
        const turn = settle(event, sid)
        if (!turn) {
          log(`mode=${current} action=skip:no-text session=${sid}`)
          return
        }
        if (isHarnessText(turn.text)) {
          log(`mode=${current} action=skip:harness text="${quote(turn.text)}"`)
          return
        }

        const started = Date.now()
        const pick = suggest(turn.text)
        const ttl = ttlMinutes()
        const state = readState()
        pruneState(state)

        const used = state.sessions[sid]?.armed ?? []
        const decision = decideActivation({
          text: turn.text,
          mode: current,
          server: pick?.server ?? null,
          score: pick?.score ?? 0,
          used,
          core: [],
          active: warmServers(),
          stopped: [],
          scoreFloor: pick?.floor ?? scoreFloor(),
          cooldown: coolingServers(state),
          // Empty -> the core falls back to its built-in meta keywords; the
          // language-specific negatives are already applied inside `oc-lsp suggest`.
          negative: [],
          cap: cap(),
        })

        const ms = Date.now() - started
        const pickLabel = pick?.server ?? "-"
        if (decision.action !== "activate") {
          if (decision.action === "hint" && pick?.server) {
            event.system.push({
              type: "text",
              text: `[lsp-activator] ${pick.server} by se warmnul (${ttl}m) — ručně: oc-lsp on ${pick.server}`,
            })
          }
          log(
            `mode=${current} text="${quote(turn.text)}" pick=${pickLabel} score=${pick?.score ?? 0} ` +
              `action=skip:${decision.reason} ms=${ms}`,
          )
          return
        }

        const server = String(decision.server)
        event.system.push({ type: "text", text: systemLine(server, ttl) })
        const result = activate(server, ttl, projectRoot(ctx, event))
        if (!result.ok) {
          log(`mode=${current} pick=${server} action=activate-failed ms=${Date.now() - started}`)
          return
        }
        state.sessions[sid] = {
          armed: [...used.filter((name) => name !== server), server].slice(-Math.max(cap(), MAX_SESSION_ARMED)),
          at: Math.floor(Date.now() / 1000),
        }
        writeState(state)
        log(
          `mode=${current} text="${quote(turn.text)}" pick=${server} score=${pick?.score ?? 0} ` +
            `action=activate:pid=${result.pid} ttl=${ttl}m ms=${Date.now() - started}`,
        )
      } catch (error) {
        log(`mode=${mode()} action=error error="${quote(String(error))}"`)
      }
    })

    // Servers armed in this session are turned off when it ends, so a finished conversation
    // does not leave extra language servers (and RAM) behind. Best-effort, never awaited.
    const onSessionEnd = (event: any): void => {
      try {
        const sid = String(event?.sessionID || event?.session?.id || "")
        const state = readState()
        const armed = state.sessions[sid]?.armed ?? []
        delete state.sessions[sid]
        pending.delete(sid)
        seen.delete(sid)
        if (!armed.length) {
          writeState(state)
          return
        }
        const now = Math.floor(Date.now() / 1000)
        for (const server of armed) {
          offDetached(server)
          state.cooldown[server] = now
        }
        writeState(state)
        log(`phase=session_end sid=${sid} off="${armed.join(",")}"`)
      } catch (error) {
        log(`phase=session_end action=error error="${quote(String(error))}"`)
      }
    }

    try {
      await ctx.session.hook("session_end", onSessionEnd)
    } catch (error) {
      log(`phase=setup action=skip:session_end-unsupported error="${quote(String(error))}"`)
    }
  },
}

// ------------------------------------------------------- inlined decision core
//
// Pure functions: no filesystem, no processes, no clock, so the activation rules stay
// testable. Policy data (server names, keywords) never lives here; DEFAULT_NEGATIVE_KEYWORDS
// is only the fallback when the intent map ships no `negative_keywords` list.

const MAX_SESSION_ARMED = 2
const DEFAULT_SCORE_FLOOR = 3
const MAX_PROMPT_CHARS = 4000

/** Words that turn a server mention into a question/status/disable request. */
const DEFAULT_NEGATIVE_KEYWORDS: readonly string[] = [
  "kolik",
  "jeste",
  "still",
  "again",
  "why",
  "proc",
  "vypni",
  "vypnout",
  "vypnuty",
  "stop",
  "status",
  "stav",
  "zastav",
  "deaktiv",
]

type ActivationMode = "auto" | "hint" | "off"

interface ActivationInput {
  text: string
  mode: string
  server: string | null
  score: number
  used: readonly string[]
  core?: readonly string[]
  active?: readonly string[] | null
  stopped?: readonly string[]
  /** Minimum score that may arm a server. Comes from settings `score_floor`. */
  scoreFloor?: number
  /** Servers currently inside their cooldown window. */
  cooldown?: readonly string[]
  /** Negative keyword list (data-driven, from the intent map). */
  negative?: readonly string[]
  /** Max servers armed per session by the plugin. */
  cap?: number
}

type ActivationAction = "activate" | "skip" | "hint"

interface ActivationDecision {
  action: ActivationAction
  server: string | null
  line: string
  reason: string
}

function foldAscii(value: string): string {
  return String(value ?? "")
    .normalize("NFKD")
    .replace(/[\u0300-\u036f]/g, "")
    .toLowerCase()
}

function normalizeMode(value: unknown): string {
  return String(value ?? "")
    .trim()
    .toLowerCase()
}

/** Prompts pasted from the harness (templates, transcripts) must never arm anything. */
function isHarnessText(text: string): boolean {
  const t = String(text ?? "")
  if (!t.trim()) return true
  if (
    /<\/?[a-z][a-z0-9_-]*(?:\s[^<>]*)?>/i.test(t) &&
    /<\/(?:system|user|assistant|tools?|result)>/i.test(t)
  ) {
    return true
  }
  if (/^\s*(?:#{1,6}\s*)?(?:REPORT|DIFF|PATCH|SPEC|GOAL)\b/m.test(t) && t.split("\n").length > 20) {
    return true
  }
  return false
}

function wordPresent(haystackFolded: string, needle: string): boolean {
  const n = foldAscii(needle).trim()
  if (!n) return false
  const idx = haystackFolded.indexOf(n)
  if (idx < 0) return false
  if (idx === 0) return true
  return !/[a-z0-9]/.test(haystackFolded.charAt(idx - 1))
}

function mentionsServer(text: string, server: string): boolean {
  if (!server) return false
  return wordPresent(foldAscii(text), server)
}

/** A message that names a server and carries a negative keyword is never armed. */
function isNegative(
  text: string,
  server: string,
  keywords: readonly string[] = DEFAULT_NEGATIVE_KEYWORDS,
): boolean {
  if (!server) return false
  if (!mentionsServer(text, server)) return false
  const folded = foldAscii(text)
  return keywords.some((word) => wordPresent(folded, word))
}

function cooldownActive(
  server: string,
  cooldown: Readonly<Record<string, number>>,
  nowSeconds: number,
  minutes: number,
): boolean {
  if (!server) return false
  if (!Number.isFinite(minutes) || minutes <= 0) return false
  const stamp = cooldown[server]
  if (stamp === undefined || !Number.isFinite(stamp) || stamp <= 0) return false
  const seconds = stamp > 1e11 ? stamp / 1000 : stamp
  if (seconds > nowSeconds) {
    // Stamped in the future (clock jump): treat as active, it expires on its own.
    return true
  }
  return nowSeconds - seconds < minutes * 60
}

function normalizeScoreFloor(value: unknown): number {
  const n = typeof value === "number" ? value : Number(value)
  if (!Number.isFinite(n) || n < 0) return DEFAULT_SCORE_FLOOR
  return n
}

function normalizeCap(value: unknown): number {
  const n = typeof value === "number" ? value : Number(value)
  if (!Number.isFinite(n) || n < 1) return MAX_SESSION_ARMED
  return Math.floor(n)
}

function coreLine(server: string, ttlMinutes: number = DEFAULT_TTL_MINUTES): string {
  return `[lsp-activator] ${server} warm (${ttlMinutes}m).`
}

function capHintLine(server: string, capSize: number = MAX_SESSION_ARMED): string {
  return `[lsp-activator] ${server} zůstává studený (strop ${capSize} servery/session) — ručně: oc-lsp on ${server}`
}

function decideActivation(input: ActivationInput): ActivationDecision {
  const text = String(input.text ?? "").slice(0, MAX_PROMPT_CHARS)
  const server = input.server ?? null
  const score = Number.isFinite(input.score) ? input.score : 0
  const used = input.used ?? []
  const core = input.core ?? []
  const floor = normalizeScoreFloor(input.scoreFloor)
  const capSize = normalizeCap(input.cap)
  const current = normalizeMode(input.mode)
  const keywords =
    input.negative && input.negative.length > 0 ? input.negative : DEFAULT_NEGATIVE_KEYWORDS

  if (current !== "auto" && current !== "hint") {
    return { action: "skip", server, line: "", reason: "mode" }
  }
  if (!text.trim()) {
    return { action: "skip", server, line: "", reason: "empty" }
  }
  if (isHarnessText(text)) {
    return { action: "skip", server, line: "", reason: "harness" }
  }
  if (!server) {
    return { action: "skip", server: null, line: "", reason: "no-candidate" }
  }
  if (score < floor) {
    return { action: "skip", server, line: "", reason: "floor" }
  }
  if (isNegative(text, server, keywords)) {
    return { action: "skip", server, line: "", reason: "negative" }
  }
  if ((input.cooldown ?? []).includes(server)) {
    return { action: "skip", server, line: "", reason: "cooldown" }
  }
  if (core.includes(server)) {
    return { action: "skip", server, line: "", reason: "core" }
  }
  if ((input.stopped ?? []).includes(server)) {
    return { action: "skip", server, line: "", reason: "stopped" }
  }
  if ((input.active ?? []).includes(server)) {
    return { action: "skip", server, line: "", reason: "already-active" }
  }
  if (used.includes(server)) {
    return { action: "skip", server, line: "", reason: "session-used" }
  }
  if (used.length >= capSize) {
    return { action: "hint", server: null, line: capHintLine(server, capSize), reason: "cap" }
  }
  if (current === "hint") {
    return { action: "hint", server, line: coreLine(server), reason: "hint" }
  }
  return { action: "activate", server, line: coreLine(server), reason: "auto" }
}

/** Exported for tests/curiosity: the mode union the plugin accepts. */
export const MODES: readonly ActivationMode[] = ["auto", "hint", "off"]
