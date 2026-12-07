#!/usr/bin/env bun
/**
 * lsp-diag — LSP diagnostic client (agent tool).
 *
 * Opens a file through a language server (configuration is read from
 * `servers.json`) and prints diagnostics (errors/warnings).
 *
 * Speed: it first asks the warm lsp-daemon.ts over a unix socket (server is
 * already initialized → ~4-5× faster repeated calls); when the daemon is
 * missing (or dies) it falls back to the cold path that spawns a server per call.
 *
 * Usage:
 *   lsp-diag <file> [file...]         diagnostics (exit 1 = there are errors)
 *   lsp-diag --list                   list available servers
 *   lsp-diag --server typescript f.ts force a server
 *   lsp-diag --timeout 60000 f.ts     custom timeout for first diagnostics [ms]
 *   lsp-diag --no-daemon f.ts         force the cold path (A/B, debugging)
 *
 * Env: OC_LSP_SERVERS (legacy LSP_JSON), OC_LSP_SOCK (legacy LSP_SOCKET),
 *      OC_LSP_HOME, OC_LSP_CONFIG, OC_LSP_DAEMON, OC_LSP_BUN,
 *      LSP_TIMEOUT_MS, LSP_GRACE_MS, LSP_NO_DAEMON=1 (same as --no-daemon)
 *
 * Exit codes: 0 = clean, 1 = error diagnostics found, 2 = usage/server error.
 */
import { spawn, type ChildProcessWithoutNullStreams } from 'node:child_process'
import { existsSync, readFileSync } from 'node:fs'
import { connect, type Socket } from 'node:net'
import { homedir } from 'node:os'
import { basename, dirname, extname, resolve } from 'node:path'
import { pathToFileURL } from 'node:url'

// ---------------------------------------------------------------- konfigurace

export type LspServerCfg = {
  command: string
  args?: string[]
  extensionToLanguage?: Record<string, string>
  /** Předá se serveru v `initialize` (např. astro-ls potřebuje typescript.tsdk). */
  initializationOptions?: unknown
}

type CliOpts = {
  files: string[]
  server?: string
  timeoutMs: number
  graceMs: number
  verbose: boolean
  list: boolean
  noDaemon: boolean
}

// ------------------------------------------------------------------- cesty
// Stejné pořadí jako `src/main.rs` a `plugin/lsp-activator.ts`:
//   data:   $OC_LSP_HOME   -> $XDG_DATA_HOME/oc-lsp   -> ~/.local/share/oc-lsp
//   config: $OC_LSP_CONFIG -> $XDG_CONFIG_HOME/oc-lsp -> ~/.config/oc-lsp

const HOME = process.env.HOME ?? homedir()

/** Datový adresář (socket, daemon, log). */
export function dataHome(): string {
  if (process.env.OC_LSP_HOME) return resolve(process.env.OC_LSP_HOME)
  if (process.env.XDG_DATA_HOME) return resolve(process.env.XDG_DATA_HOME, 'oc-lsp')
  return resolve(HOME, '.local/share/oc-lsp')
}

/** Konfigurační adresář (servers.json, intents.json). */
export function configHome(): string {
  if (process.env.OC_LSP_CONFIG) return resolve(process.env.OC_LSP_CONFIG)
  if (process.env.XDG_CONFIG_HOME) return resolve(process.env.XDG_CONFIG_HOME, 'oc-lsp')
  return resolve(HOME, '.config/oc-lsp')
}

/** Socket teplého daemonu (sdílený s lsp-daemon.ts). */
export const DAEMON_SOCK =
  process.env.OC_LSP_SOCK ||
  process.env.LSP_SOCKET || // legacy alias
  resolve(dataHome(), 'lsp-daemon.sock')

/** Skript daemonu (spouští se přes `$OC_LSP_BUN`). */
export function daemonScript(): string {
  return process.env.OC_LSP_DAEMON || resolve(dataHome(), 'lsp-daemon.ts')
}

/** Konfigurace serverů: $OC_LSP_SERVERS -> legacy $LSP_JSON -> <config>/servers.json -> ./servers.json */
export function serversPath(): string {
  const explicit = process.env.OC_LSP_SERVERS || process.env.LSP_JSON
  if (explicit) return resolve(explicit)
  const cfg = resolve(configHome(), 'servers.json')
  if (existsSync(cfg)) return cfg
  return resolve('servers.json')
}

const PROJECT_MARKERS = ['package.json', 'tsconfig.json', 'jsconfig.json', '.git']

function parseArgs(argv: string[]): CliOpts {
  const opts: CliOpts = {
    files: [],
    timeoutMs: Number(process.env.LSP_TIMEOUT_MS ?? 30000),
    graceMs: Number(process.env.LSP_GRACE_MS ?? 1200),
    verbose: false,
    list: false,
    noDaemon: process.env.LSP_NO_DAEMON === '1',
  }
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i]
    if (a === '--list') opts.list = true
    else if (a === '-v' || a === '--verbose') opts.verbose = true
    else if (a === '--no-daemon') opts.noDaemon = true
    else if (a === '--server') opts.server = argv[++i]
    else if (a === '--timeout') opts.timeoutMs = Number(argv[++i])
    else if (a === '--grace') opts.graceMs = Number(argv[++i])
    else if (a?.startsWith('-')) fail(`neznámý příznak: ${a}`)
    else if (a) opts.files.push(a)
  }
  if (!opts.list && opts.files.length === 0)
    fail('použití: lsp-diag <soubor>… | --list | --server <name> <soubor>')
  return opts
}

function fail(msg: string): never {
  throw new UsageError(msg)
}

/** Chyba použití/konfigurace: končí v hlavičce main() tiskem + exit 2. */
export class UsageError extends Error {}

export function loadServers(): Record<string, LspServerCfg> {
  const path = serversPath()
  if (!existsSync(path)) fail(`konfigurace LSP nenalezena: ${path}`)
  try {
    return JSON.parse(readFileSync(path, 'utf8')) as Record<string, LspServerCfg>
  } catch (e) {
    fail(`konfigurace LSP nejde přečíst (${path}): ${String(e)}`)
  }
}

export function pickServer(
  servers: Record<string, LspServerCfg>,
  file: string,
  forced?: string,
): [name: string, cfg: LspServerCfg] {
  if (forced) {
    const cfg = servers[forced]
    if (!cfg) fail(`server '${forced}' není v konfiguraci (--list pro seznam)`)
    return [forced, cfg]
  }
  const ext = extname(file)
  for (const [name, cfg] of Object.entries(servers)) {
    if (cfg.extensionToLanguage?.[ext]) return [name, cfg]
  }
  fail(`pro příponu '${ext || '(žádná)'}' není žádný LSP server (--list)`)
}

/** Nejbližší adresář výše, který vypadá jako kořen projektu. */
export function findRootDir(file: string): string {
  let dir = dirname(resolve(file))
  for (;;) {
    if (PROJECT_MARKERS.some((m) => existsSync(`${dir}/${m}`))) return dir
    const parent = dirname(dir)
    if (parent === dir) return dirname(resolve(file))
    dir = parent
  }
}

// ------------------------------------------------------------ LSP přenos (stdio)

type RpcMessage = {
  jsonrpc: '2.0'
  id?: number | string
  method?: string
  params?: unknown
  result?: unknown
  error?: { code: number; message: string }
}

/** Server→klient odpovědi na jeho požadavky (musíme odpovědět, jinak visí). */
function autoRespond(req: RpcMessage): unknown {
  switch (req.method) {
    case 'workspace/configuration':
      return ((req.params as { items?: unknown[] })?.items ?? []).map(() => ({}))
    case 'client/registerCapability':
    case 'window/workDoneProgress/create':
      return null
    case 'workspace/applyEdit':
      return { applied: false }
    default:
      return null
  }
}

export class LspConnection {
  private buf = Buffer.alloc(0)
  private nextId = 1
  private pending = new Map<number, { resolve: (m: RpcMessage) => void; reject: (e: Error) => void }>()
  readonly inbound: (m: RpcMessage) => void = () => {}
  onInbound: (m: RpcMessage) => void = () => {}
  onCrash: (msg: string) => void = () => {}

  constructor(private proc: ChildProcessWithoutNullStreams) {
    proc.stdout.on('data', (chunk: Buffer) => this.feed(chunk))
    proc.on('exit', (code, signal) => {
      const why = `server ukončen (code=${code}, signal=${signal})`
      for (const p of this.pending.values()) p.reject(new Error(why))
      this.pending.clear()
      this.onCrash(why)
    })
    // spawn ENOENT/EACCES na binárce serveru — bez tohohle by daemon spadl.
    proc.on('error', (e: Error) => {
      const why = `server nejde spustit: ${e.message}`
      for (const p of this.pending.values()) p.reject(new Error(why))
      this.pending.clear()
      this.onCrash(why)
    })
    proc.stdin.on('error', () => {}) // EPIPE po pádu serveru
    proc.stderr.on('data', (b: Buffer) => this.onStderr?.(b.toString('utf8')))
  }
  onStderr: ((s: string) => void) | null = null

  private feed(chunk: Buffer): void {
    this.buf = Buffer.concat([this.buf, chunk])
    for (;;) {
      const headerEnd = this.buf.indexOf('\r\n\r\n')
      if (headerEnd === -1) return
      const header = this.buf.subarray(0, headerEnd).toString('ascii')
      const m = /content-length:\s*(\d+)/i.exec(header)
      if (!m) { this.buf = this.buf.subarray(headerEnd + 4); continue }
      const len = Number(m[1])
      const bodyStart = headerEnd + 4
      if (this.buf.length < bodyStart + len) return
      const body = this.buf.subarray(bodyStart, bodyStart + len).toString('utf8')
      this.buf = this.buf.subarray(bodyStart + len)
      let msg: RpcMessage
      try { msg = JSON.parse(body) as RpcMessage } catch { continue }
      if (msg.id !== undefined && msg.method !== undefined) {
        // požadavek serveru → odpověď automaticky
        const resp = { jsonrpc: '2.0', id: msg.id, result: autoRespond(msg) }
        this.writeRaw(resp)
        continue
      }
      if (msg.id !== undefined && this.pending.has(Number(msg.id))) {
        const p = this.pending.get(Number(msg.id))!
        this.pending.delete(Number(msg.id))
        if (msg.error) p.reject(new Error(`${msg.error.code}: ${msg.error.message}`))
        else p.resolve(msg)
        continue
      }
      this.onInbound(msg)
    }
  }

  private writeRaw(obj: unknown): void {
    const body = Buffer.from(JSON.stringify(obj), 'utf8')
    this.proc.stdin.write(`Content-Length: ${body.length}\r\n\r\n`)
    this.proc.stdin.write(body)
  }

  request(method: string, params: unknown, timeoutMs: number): Promise<RpcMessage> {
    const id = this.nextId++
    return new Promise((resolve, reject) => {
      const t = setTimeout(() => {
        this.pending.delete(id)
        reject(new Error(`timeout ${timeoutMs} ms na ${method}`))
      }, timeoutMs)
      this.pending.set(id, {
        resolve: (m) => { clearTimeout(t); resolve(m) },
        reject: (e) => { clearTimeout(t); reject(e) },
      })
      this.writeRaw({ jsonrpc: '2.0', id, method, params })
    })
  }

  notify(method: string, params: unknown): void {
    this.writeRaw({ jsonrpc: '2.0', method, params })
  }
}

// ------------------------------------------------------------------ diagnostika

export type Diag = { severity: number; line: number; start: number; end: number; msg: string; code?: string }
const SEV = ['?', 'error', 'warning', 'info', 'hint'] as const

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms))
}

export async function diagnoseFile(
  file: string,
  serverName: string,
  cfg: LspServerCfg,
  opts: CliOpts,
): Promise<Diag[]> {
  const abs = resolve(file)
  if (!existsSync(abs)) fail(`soubor nenalezen: ${abs}`)
  const rootDir = findRootDir(abs)
  const langId = cfg.extensionToLanguage?.[extname(abs)] ?? 'plaintext'
  const uri = pathToFileURL(abs).href

  const proc = spawn(cfg.command, cfg.args ?? [], {
    cwd: rootDir,
    stdio: ['pipe', 'pipe', 'pipe'],
    env: process.env,
  })
  const conn = new LspConnection(proc)
  if (opts.verbose) {
    conn.onStderr = (s) => process.stderr.write(`[${serverName} stderr] ${s}`)
    console.error(`lsp-diag: ${serverName} (${cfg.command}) root=${rootDir}`)
  }

  let crashed = ''
  conn.onCrash = (m) => { crashed = m }

  // výběr diagnostik pro náš soubor (poslední publish vyhrává)
  let diags: Diag[] | null = null
  let gotFirst = false
  conn.onInbound = (m) => {
    if (m.method === 'textDocument/publishDiagnostics') {
      const p = m.params as { uri: string; diagnostics?: Array<{ severity?: number; range: { start: { line: number; character: number }; end: { character: number } }; message: string; code?: unknown }> }
      if (p.uri !== uri) return
      diags = (p.diagnostics ?? []).map((d) => ({
        severity: d.severity ?? 1,
        line: (d.range?.start?.line ?? 0) + 1,
        start: (d.range?.start?.character ?? 0) + 1,
        end: (d.range?.end?.character ?? 0) + 1,
        msg: d.message,
        code: d.code === undefined ? undefined : String(d.code),
      }))
      gotFirst = true
    }
  }

  const initTimeout = Math.max(opts.timeoutMs, 60000)
  try {
    await conn.request('initialize', {
      processId: process.pid,
      clientInfo: { name: 'lsp-diag', version: '1.0.0' },
      rootUri: pathToFileURL(rootDir).href,
      workspaceFolders: [{ uri: pathToFileURL(rootDir).href, name: basename(rootDir) }],
      capabilities: {
        workspace: { configuration: true, workspaceFolders: true },
        textDocument: {
          publishDiagnostics: { relatedInformation: false, versionSupport: true },
          synchronization: { didSave: false },
        },
        window: { workDoneProgress: true },
      },
      initializationOptions: cfg.initializationOptions ?? {},
    }, initTimeout)
    conn.notify('initialized', {})
    conn.notify('textDocument/didOpen', {
      textDocument: { uri, languageId: langId, version: 1, text: readFileSync(abs, 'utf8') },
    })

    const deadline = Date.now() + opts.timeoutMs
    while (!gotFirst && !crashed && Date.now() < deadline) await sleep(100)
    if (crashed) throw new Error(crashed)
    if (!gotFirst) throw new Error(`žádná diagnostika do ${opts.timeoutMs} ms`)
    if (opts.graceMs > 0) await sleep(opts.graceMs) // dopublishování projektu
  } finally {
    try { await conn.request('shutdown', null, 2000) } catch { /* ignore */ }
    conn.notify('exit', null)
    await sleep(300)
    if (proc.exitCode === null) proc.kill('SIGKILL')
  }
  return diags ?? []
}

// ------------------------------------------------------------- teplý daemon

type DaemonReply = { ok?: boolean; diags?: Diag[]; error?: string }

type DaemonReq = { file: string; server: string; timeoutMs: number; graceMs: number }

/** Je na socketu daemon naživu? (probe spojení se rovnou zavře) */
function daemonAlive(timeoutMs = 400): Promise<boolean> {
  return new Promise((done) => {
    let sock: Socket
    try {
      sock = connect(DAEMON_SOCK)
    } catch {
      done(false)
      return
    }
    const fin = (ok: boolean) => {
      sock.removeAllListeners()
      sock.destroy()
      done(ok)
    }
    const timer = setTimeout(() => fin(false), timeoutMs)
    sock.once('connect', () => { clearTimeout(timer); fin(true) })
    sock.once('error', () => { clearTimeout(timer); fin(false) })
  })
}

/** Zajistí běžící daemon; když se ho nepodaří získat, vrátí false. */
async function ensureDaemon(): Promise<boolean> {
  if (await daemonAlive()) return true
  if (process.env.LSP_NO_DAEMON === '1') return false
  const script = daemonScript()
  if (!existsSync(script)) return false
  const bun = process.env.OC_LSP_BUN || process.execPath
  try {
    spawn(bun, [script], { detached: true, stdio: 'ignore' }).unref()
  } catch {
    return false
  }
  const deadline = Date.now() + 5_000
  while (Date.now() < deadline) {
    await sleep(100)
    if (await daemonAlive()) return true
  }
  return false
}

/**
 * Diagnostika přes teplý daemon. null = daemon k dispozici nebyl (nebo
 * odmítl) → volající má použít studenou cestu s spawnem serveru.
 */
async function diagnoseViaDaemon(file: string, serverName: string, opts: CliOpts): Promise<Diag[] | null> {
  if (opts.noDaemon || opts.verbose) return null // verbose = stderr serveru → studená cesta
  try {
    if (!(await ensureDaemon())) return null
    const reply = await new Promise<DaemonReply>((res, rej) => {
      const sock = connect(DAEMON_SOCK)
      let buf = ''
      const timer = setTimeout(() => {
        sock.destroy()
        rej(new Error('daemon timeout'))
      }, opts.timeoutMs + opts.graceMs + 10_000)
      const finish = (fn: () => void) => {
        clearTimeout(timer)
        fn()
      }
      sock.once('connect', () => {
        const req: DaemonReq = {
          file: resolve(file),
          server: serverName,
          timeoutMs: opts.timeoutMs,
          graceMs: opts.graceMs,
        }
        sock.write(`${JSON.stringify(req)}\n`)
      })
      sock.on('data', (chunk) => {
        buf += chunk.toString('utf8')
        const nl = buf.indexOf('\n')
        if (nl === -1) return
        const line = buf.slice(0, nl)
        finish(() => {
          sock.destroy()
          try {
            res(JSON.parse(line) as DaemonReply)
          } catch (e) {
            rej(e as Error)
          }
        })
      })
      sock.once('error', (e) => finish(() => rej(e)))
      sock.once('close', () => finish(() => rej(new Error('daemon zavřel spojení bez odpovědi'))))
    })
    if (reply.ok && Array.isArray(reply.diags)) return reply.diags
    return null
  } catch {
    return null
  }
}

// ------------------------------------------------------------------------ main

export async function main(): Promise<void> {
  const opts = parseArgs(process.argv.slice(2))
  const servers = loadServers()

  if (opts.list) {
    for (const [name, cfg] of Object.entries(servers)) {
      const exts = Object.keys(cfg.extensionToLanguage ?? {}).join(',') || '-'
      console.log(`${name.padEnd(24)} ${cfg.command}  [${exts}]`)
    }
    return
  }

  let totalErrors = 0
  let totalWarn = 0
  for (const file of opts.files) {
    const [name, cfg] = pickServer(servers, file, opts.server)
    let diags: Diag[] | null = null
    if (!opts.noDaemon) diags = await diagnoseViaDaemon(file, name, opts)
    if (diags === null) {
      // Studená cesta (fallback): spawn serveru na každé volání.
      try {
        diags = await diagnoseFile(file, name, cfg, opts)
      } catch (e) {
        console.error(`lsp-diag: ${file}: ${(e as Error).message}`)
        process.exitCode = 2
        return
      }
    }
    const errors = diags.filter((d) => d.severity === 1).length
    const warns = diags.filter((d) => d.severity === 2).length
    totalErrors += errors
    totalWarn += warns
    console.log(`${file}  (${name}: ${diags.length} diagnostik)`)
    for (const d of diags.sort((a, b) => a.line - b.line || a.start - b.start)) {
      const sev = SEV[d.severity] ?? 'info'
      const code = d.code ? ` [${d.code}]` : ''
      const range = d.end > d.start + 1 ? `${d.line}:${d.start}-${d.end}` : `${d.line}:${d.start}`
      console.log(`  ${range.padEnd(12)} ${sev.padEnd(8)} ${d.msg.split('\n')[0]}${code}`)
    }
  }
  if (totalErrors > 0) process.exitCode = 1
  else console.error(`lsp-diag: čisto (0 chyb, ${totalWarn} varování)`)
}

if (import.meta.main) {
  main().catch((e: unknown) => {
    console.error(e instanceof UsageError ? `lsp-diag: ${e.message}` : `lsp-diag: ${String(e)}`)
    process.exit(2)
  })
}
