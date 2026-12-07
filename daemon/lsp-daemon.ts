#!/usr/bin/env bun
/**
 * lsp-daemon — teplý LSP daemon pro lsp-diag.
 *
 * Drží jazykové servery naživu (inicializace + načtení projektu = ta pomalá
 * část, 3–5 s), takže opakovaná volání `lsp-diag` (PostToolUse hook po každém
 * Edit/Write) místo studeného spawnu jen pošlou didOpen/didChange a čeká na
 * publishDiagnostics. Měřeno: studeně 4,6 s (TS) / 3,1 s (PY) → teple
 * ~1,5 s (z toho fixní grace 1,2 s na dopublishování).
 *
 * Socket: $OC_LSP_SOCK, jinak <data home>/lsp-daemon.sock (viz lsp-diag.ts).
 * Klient (lsp-diag.ts) se při startu připojí; když daemon neběží, spustí ho
 * sám (detached). Když socket drží jiná instance, nová instance skončí
 * (EADDRINUSE → exit 0).
 *
 * Pohár: pool per (server, kořen projektu), servery se nechávají běžet
 * LSP_DAEMON_IDLE_MS (výchozí 10 min) od posledního použití, pak se
 * vypnou. Operace `warm` umí TTL přebít (prompt plugin), `kill` ukončí
 * server hned, `list` vrátí pool včetně TTL. Diagnostika se bere jako
 * poslední publish v okně grace (stejná logika jako studená cesta
 * v lsp-diag.ts).
 */
import { spawn, type ChildProcessWithoutNullStreams } from 'node:child_process'
import { existsSync, readFileSync, statSync, unlinkSync } from 'node:fs'
import { createServer, connect, type Server, type Socket } from 'node:net'
import { extname, resolve as resolvePath } from 'node:path'
import { pathToFileURL } from 'node:url'
import {
  DAEMON_SOCK,
  LspConnection,
  findRootDir,
  loadServers,
  pickServer,
  type Diag,
  type LspServerCfg,
} from './lsp-diag.ts'

type Req = {
  file?: string
  server?: string
  root?: string
  ttlMs?: number
  all?: boolean
  timeoutMs?: number
  graceMs?: number
  op?: 'diag' | 'status' | 'sleep' | 'warm' | 'kill' | 'list'
}
type EntryInfo = {
  server: string
  root: string
  idleSec: number
  ttlMs: number
  requests: number
  docs: number
  /** PID jazykového serveru; null pro spící/pending entry (ještě nespawnutý). */
  pid: number | null
}
type Reply = {
  ok?: boolean
  diags?: Diag[]
  error?: string
  entries?: EntryInfo[]
  server?: string
  root?: string
  pid?: number | null
  ms?: number
  killed?: number
  idleMs?: number
}

type PoolEntry = {
  conn: LspConnection
  proc: ChildProcessWithoutNullStreams
  crashed: string
  stderrTail: string
  docs: Map<string, number> // uri -> poslední odeslaná verze
  versions: Map<string, number> // uri -> poslední použitá verze (monotónně roste)
  queue: Promise<unknown> // serializace požadavků na jeden server
  lastUsed: number
  requests: number // kolik požadavků už entry přežil (0 = ještě studený)
  idleTimer: ReturnType<typeof setTimeout> | null
  /** TTL z `warm` (přebíjí IDLE_MS); undefined = výchozí idle timeout. */
  ttlMs?: number
}

let servers: Record<string, LspServerCfg> = {}
const pool = new Map<string, Promise<PoolEntry>>()
/** poslední publish diagnostik per uri + generace (čísla se jen zvětšují) */
const latest = new Map<string, { diags: Diag[]; gen: number }>()
let genCounter = 0
const IDLE_MS = Number(process.env.LSP_DAEMON_IDLE_MS ?? 10 * 60_000)
/** Když je pool prázdný, daemon chvíli posedí (rychlé opakované volání) a pak usne. */
const DAEMON_LINGER_MS = Number(process.env.LSP_DAEMON_LINGER_MS ?? 60_000)
/** Instance serveru (kvůli uspání daemona z armIdle). */
let serverInstance: Server | null = null
let daemonSleepTimer: ReturnType<typeof setTimeout> | null = null
/**
 * Teplý grace: po prvním publish už se nečeká plných grace (výchozí 1,2 s),
 * ale jen potřebná část — jinak je hook po Editu pořád ~1,3 s. Hodnoty jsou
 * naměřené sweepem (5× každá hodnota, soubor s chybami, warm entry):
 *
 *   - typescript-language-server: po reopen publishne rychle PRVNÍ (prázdný/
 *     stale) publish a KOREKTNÍ až ~360 ms — při grace 300 chyba (0/5),
 *     při 500 správně 5/5 → bereme 600 s rezervou.
 *   - pyright/basedpyright: první publish je kompletní (správně 5/5 už při
 *     grace 0 = 31 ms) → 150 ms s rezervou.
 *   - Ostatní servery: bez důkazu → plný grace (parita se studenou cestou).
 *
 * LSP_WARM_GRACE_MS (globálně) přepíše tabulku pro všechny servery.
 */
const WARM_GRACE_MS = process.env.LSP_WARM_GRACE_MS !== undefined
  ? Number(process.env.LSP_WARM_GRACE_MS)
  : null
const SERVER_WARM_GRACE: Record<string, number> = {
  typescript: 600,
  pyright: 150,
  basedpyright: 150,
}

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms))
}

function mapDiags(raw: unknown): Diag[] {
  const p = raw as {
    diagnostics?: Array<{
      severity?: number
      range?: { start?: { line?: number; character?: number }; end?: { line?: number; character?: number } }
      message?: string
      code?: unknown
    }>
  }
  return (p.diagnostics ?? []).map((d) => ({
    severity: d.severity ?? 1,
    line: (d.range?.start?.line ?? 0) + 1,
    start: (d.range?.start?.character ?? 0) + 1,
    end: (d.range?.end?.character ?? 0) + 1,
    msg: d.message ?? '',
    code: d.code === undefined ? undefined : String(d.code),
  }))
}

function armIdle(key: string, entry: PoolEntry): void {
  if (entry.idleTimer) clearTimeout(entry.idleTimer)
  // TTL z `warm` má přednost před globálním IDLE_MS (nikdy naopak).
  const ttl = entry.ttlMs ?? IDLE_MS
  // Zbývající čas, ne plný timeout — jinak entry použitá 9 min zpět žije dalších 10.
  const remaining = Math.max(1_000, ttl - (Date.now() - entry.lastUsed))
  entry.idleTimer = setTimeout(() => {
    if (Date.now() - entry.lastUsed < ttl - 1_000) {
      armIdle(key, entry)
      return
    }
    pool.delete(key)
    killEntry(entry)
    scheduleDaemonSleep()
  }, remaining)
  entry.idleTimer.unref()
}

function killEntry(entry: PoolEntry): void {
  killTree(entry.proc, 'SIGTERM')
  setTimeout(() => {
    if (entry.proc.exitCode === null) killTree(entry.proc, 'SIGKILL')
  }, 1_000).unref()
}

/** Ukončí server i jeho procesní skupinu (childy jako tsserver / proc-macro-srv). */
function killTree(proc: ChildProcessWithoutNullStreams, signal: NodeJS.Signals): void {
  if (proc.pid !== undefined) {
    try {
      process.kill(-proc.pid, signal)
      return
    } catch { /* skupina neexistuje → zkus přímo proces */ }
  }
  try { proc.kill(signal) } catch { /* už mrtvý */ }
}

/** Žádný server v poolu → daemon po LINGER usne (proces zmizí, socket se smaže). */
function scheduleDaemonSleep(): void {
  if (pool.size > 0) return
  if (daemonSleepTimer) return
  daemonSleepTimer = setTimeout(() => {
    daemonSleepTimer = null
    if (pool.size > 0) return
    if (serverInstance) shutdown(serverInstance)
    else process.exit(0)
  }, DAEMON_LINGER_MS)
  daemonSleepTimer.unref()
}

/** Spustí server, inicializuje ho (ta pomalá část) a vloží do poolu. */
async function startEntry(key: string, cfg: LspServerCfg, rootDir: string): Promise<PoolEntry> {
  const proc = spawn(cfg.command, cfg.args ?? [], {
    cwd: rootDir,
    stdio: ['pipe', 'pipe', 'pipe'],
    env: process.env,
    // Vlastní process group → SIGKILL(-pid) vezme i childy (tsserver, proc-macro-srv…).
    detached: true,
  })
  const conn = new LspConnection(proc)
  const entry: PoolEntry = {
    conn,
    proc,
    crashed: '',
    stderrTail: '',
    docs: new Map(),
    versions: new Map(),
    queue: Promise.resolve(),
    lastUsed: Date.now(),
    requests: 0,
    idleTimer: null,
  }
  conn.onStderr = (s) => { entry.stderrTail = (entry.stderrTail + s).slice(-2048) }
  conn.onCrash = (m) => {
    entry.crashed = `${m}${entry.stderrTail ? ` | stderr: ${entry.stderrTail.slice(-400)}` : ''}`
    // Entry záměrně zůstává v poolu i s mrtvým pid — `acquire` ho při dalším
    // použití zahodí a respawnuje (`entry.crashed` → delete + retry) a
    // `oc-lsp gc` ho uklidí podle `kill(pid, 0)`. Kdybychom ho smazali hned,
    // gc by mrtvý pid po `kill -9` nikdy neviděl.
    console.error(`[lsp-daemon] entry ${key.split('\0')[0]} spadl: ${entry.crashed}`)
  }
  conn.onInbound = (m) => {
    if (m.method !== 'textDocument/publishDiagnostics') return
    const p = m.params as { uri?: string }
    if (!p.uri) return
    latest.set(p.uri, { diags: mapDiags(m.params), gen: ++genCounter })
  }
  await conn.request('initialize', {
    processId: process.pid,
    clientInfo: { name: 'lsp-daemon', version: '1.0.0' },
    rootUri: pathToFileURL(rootDir).href,
    workspaceFolders: [{ uri: pathToFileURL(rootDir).href, name: rootDir.split('/').pop() ?? rootDir }],
    capabilities: {
      workspace: { configuration: true, workspaceFolders: true },
      textDocument: {
        publishDiagnostics: { relatedInformation: false, versionSupport: true },
        synchronization: { didSave: false },
      },
      window: { workDoneProgress: true },
    },
    initializationOptions: cfg.initializationOptions ?? {},
  }, 60_000).catch((e: unknown) => {
    // Neúspěšná inicializace dřív nechala proces viset navždy (leak).
    killTree(proc, 'SIGKILL')
    throw e
  })
  conn.notify('initialized', {})
  entry.lastUsed = Date.now()
  armIdle(key, entry)
  return entry
}

/** Získej živý pool entry (single-flight: první volající spustí server, ostatní čekají). */
async function acquire(name: string, cfg: LspServerCfg, rootDir: string, isRetry = false): Promise<PoolEntry> {
  const key = `${name}\0${rootDir}`
  let pending = pool.get(key)
  if (!pending) {
    if (daemonSleepTimer) {
      clearTimeout(daemonSleepTimer)
      daemonSleepTimer = null
    }
    pending = startEntry(key, cfg, rootDir)
    pool.set(key, pending)
    pending.catch(() => {
      if (pool.get(key) === pending) pool.delete(key)
    })
  }
  let entry: PoolEntry
  try {
    entry = await pending
  } catch (e) {
    if (!isRetry) return acquire(name, cfg, rootDir, true)
    throw e
  }
  if (entry.crashed) {
    pool.delete(key)
    if (!isRetry) return acquire(name, cfg, rootDir, true)
    throw new Error(entry.crashed)
  }
  entry.lastUsed = Date.now()
  return entry
}

/** didOpen/didChange + čekání na publish (stejná logika jako studená cesta). */
async function diagnosticsFor(
  entry: PoolEntry,
  abs: string,
  langId: string,
  timeoutMs: number,
  graceMs: number,
): Promise<Diag[]> {
  const uri = pathToFileURL(abs).href
  const genBefore = latest.get(uri)?.gen ?? 0
  const text = readFileSync(abs, 'utf8')
  // Znovuotevření místo didChange: typové servery (ověřeno na ts-ls) po
  // didChange publishnou JEN když se diagnostika obsahově změní — bežný edit
  // „bez chyby" by tady visel do timeoutu. didClose+didOpen publishne vždycky
  // a je to přesně stejná semantika jako studená cesta (ta otevírá soubor
  // znovu na každé volání), jen se neplatí studená inicializace projektu.
  if (entry.docs.has(uri)) {
    entry.conn.notify('textDocument/didClose', { textDocument: { uri } })
    entry.docs.delete(uri)
  }
  // Verze musí růst (LSP spec): server, který dostane didOpen s nižší verzí,
  // obsah ignoruje a publishne staré diagnostiky → stale výsledek v daemonu.
  const version = (entry.versions.get(uri) ?? 0) + 1
  entry.versions.set(uri, version)
  entry.conn.notify('textDocument/didOpen', {
    textDocument: { uri, languageId: langId, version, text },
  })
  entry.docs.set(uri, version)

  const deadline = Date.now() + timeoutMs
  for (;;) {
    if (entry.crashed) throw new Error(entry.crashed)
    const now = latest.get(uri)
    if (now && now.gen > genBefore) break
    if (Date.now() >= deadline) throw new Error(`žádná diagnostika do ${timeoutMs} ms`)
    await sleep(30)
  }
  if (graceMs > 0) await sleep(graceMs) // dopublishování projektu
  if (entry.crashed) throw new Error(entry.crashed)
  return latest.get(uri)?.diags ?? []
}

/** Stav poolu ve tvaru, který vrací `status` i `list` (list navíc nese ttlMs). */
async function poolEntries(): Promise<EntryInfo[]> {
  return Promise.all(
    [...pool.entries()].map(async ([key, pending]) => {
      const [server, root] = key.split('\0')
      const entry = await pending.catch(() => null)
      return {
        server: server ?? '?',
        root: root ?? '?',
        idleSec: entry ? Math.round((Date.now() - entry.lastUsed) / 1000) : -1,
        ttlMs: entry?.ttlMs ?? IDLE_MS,
        requests: entry?.requests ?? 0,
        docs: entry?.docs.size ?? 0,
        pid: entry?.proc.pid ?? null,
      }
    }),
  )
}

/** Warm: probudí server podle jména z .lsp.json a nastaví mu TTL. */
async function warm(req: Req): Promise<Reply> {
  const name = String(req.server ?? '')
  const cfg = servers[name]
  if (!cfg) return { ok: false, error: `unknown server ${name || '(prázdné jméno)'}` }
  const rootDir = req.root ? resolvePath(req.root) : process.cwd()
  let isDir = false
  try {
    isDir = statSync(rootDir).isDirectory()
  } catch {
    isDir = false
  }
  if (!isDir) return { ok: false, error: `root není existující adresář: ${rootDir}` }
  const rawTtl = Number(req.ttlMs ?? IDLE_MS)
  const ttlMs = Number.isFinite(rawTtl) ? Math.min(Math.max(Math.round(rawTtl), 5_000), 24 * 3_600_000) : IDLE_MS
  const t0 = Date.now()
  const entry = await acquire(name, cfg, rootDir)
  entry.ttlMs = ttlMs
  armIdle(`${name}\0${rootDir}`, entry)
  console.error(`[lsp-daemon] warm ${name} root=${rootDir} ttl=${ttlMs} ms=${Date.now() - t0}`)
  return {
    ok: true,
    server: name,
    root: rootDir,
    pid: entry.proc?.pid ?? null,
    ms: Date.now() - t0,
  }
}

/** Kill: ukončí jeden server (nebo všechny) a pool uklidí. */
async function kill(req: Req): Promise<Reply> {
  const all = req.all === true
  const name = String(req.server ?? '')
  let killed = 0
  for (const [key, pending] of [...pool.entries()]) {
    const [server] = key.split('\0')
    if (!all && server !== name) continue
    const entry = await pending.catch(() => null)
    if (entry) {
      if (entry.idleTimer) clearTimeout(entry.idleTimer)
      entry.idleTimer = null
      killEntry(entry)
      killed += 1
    }
    pool.delete(key)
  }
  if (pool.size === 0) scheduleDaemonSleep()
  console.error(`[lsp-daemon] kill all=${all} server=${name || '-'} killed=${killed}`)
  return { ok: true, killed }
}

async function handle(req: Req): Promise<Reply> {
  if (req.op === 'warm') return warm(req)
  if (req.op === 'kill') return kill(req)

  if (req.op === 'status' || req.op === 'list') {
    return { ok: true, entries: await poolEntries(), idleMs: IDLE_MS }
  }

  if (req.op === 'sleep') {
    let killed = 0
    for (const pending of pool.values()) {
      const entry = await pending.catch(() => null)
      if (!entry) continue
      if (entry.idleTimer) clearTimeout(entry.idleTimer)
      killEntry(entry)
      killed += 1
    }
    pool.clear()
    latest.clear()
    scheduleDaemonSleep()
    return { ok: true, killed }
  }

  if (!req.file) return { ok: false, error: 'chybí file (nebo op: status|sleep)' }
  const abs = resolvePath(req.file)
  if (!existsSync(abs)) return { ok: false, error: `soubor nenalezen: ${abs}` }
  const [name, cfg] = pickServer(servers, abs, req.server)
  const rootDir = findRootDir(abs)
  const langId = cfg.extensionToLanguage?.[extname(abs)] ?? 'plaintext'
  const timeoutMs = req.timeoutMs ?? 30_000
  const graceMs = req.graceMs ?? 1_200

  const entry = await acquire(name, cfg, rootDir)
  let grace = graceMs
  if (entry.requests > 0) {
    // Teplý entry: zkrácený grace dle tabulky (viz SERVER_WARM_GRACE).
    const warm = WARM_GRACE_MS ?? SERVER_WARM_GRACE[name] ?? null
    if (warm !== null) grace = Math.min(graceMs, warm)
  }
  const run = entry.queue.then(
    () => diagnosticsFor(entry, abs, langId, timeoutMs, grace),
    () => diagnosticsFor(entry, abs, langId, timeoutMs, grace),
  )
  entry.queue = run.then(() => undefined, () => undefined)
  const t0 = Date.now()
  try {
    const diags = await run
    entry.requests += 1
    console.error(`[lsp-daemon] ${name} ${abs} ${Date.now() - t0} ms ok diags=${diags.length}`)
    return { ok: true, diags }
  } catch (e) {
    console.error(`[lsp-daemon] ${name} ${abs} ${Date.now() - t0} ms FAIL: ${(e as Error).message}`)
    throw e
  }
}

/** Je na socketu už zdravý daemon? (pak tato instance skončí) */
function alreadyRunning(): Promise<boolean> {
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
    const timer = setTimeout(() => fin(false), 400)
    sock.once('connect', () => { clearTimeout(timer); fin(true) })
    sock.once('error', () => { clearTimeout(timer); fin(false) })
  })
}

function shutdown(server: Server): void {
  try { unlinkSync(DAEMON_SOCK) } catch { /* už smazáno */ }
  for (const pending of pool.values()) {
    void pending.then((entry) => killTree(entry.proc, 'SIGKILL'), () => { /* spawn selhal */ })
  }
  server.close(() => process.exit(0))
  setTimeout(() => process.exit(0), 1000).unref()
}

async function main(): Promise<void> {
  servers = loadServers()
  if (await alreadyRunning()) process.exit(0) // jiná instance už běží
  try { unlinkSync(DAEMON_SOCK) } catch { /* socket neexistuje */ }

  const server = createServer((sock) => {
    let buf = ''
    sock.setEncoding('utf8')
    sock.on('data', (chunk: string) => {
      buf += chunk
      const nl = buf.indexOf('\n')
      if (nl === -1) return
      const line = buf.slice(0, nl)
      buf = ''
      void (async () => {
        let reply: Reply
        try {
          reply = await handle(JSON.parse(line) as Req)
        } catch (e) {
          reply = { ok: false, error: (e as Error).message }
        }
        try {
          sock.write(`${JSON.stringify(reply)}\n`)
          sock.end()
        } catch { /* klient odešel */ }
      })()
    })
    sock.on('error', () => { /* probe spojení bez dat */ })
    sock.on('close', () => { /* klient zavřel */ })
  })
  server.on('error', (e: NodeJS.ErrnoException) => {
    if (e.code === 'EADDRINUSE') process.exit(0) // rvačka o bind — vyhrál jiný
    console.error(`[lsp-daemon] socket chyba: ${e.message}`)
    process.exit(1)
  })
  process.on('SIGTERM', () => shutdown(server))
  process.on('SIGINT', () => shutdown(server))
  process.on('exit', () => { try { unlinkSync(DAEMON_SOCK) } catch { /* ok */ } })
  serverInstance = server
  server.listen(DAEMON_SOCK, () => {
    console.error(`[lsp-daemon] poslouchám ${DAEMON_SOCK}`)
    scheduleDaemonSleep() // prázdný pool → po LINGER usne
  })
}

main().catch((e: unknown) => {
  console.error(`[lsp-daemon] ${e instanceof Error ? e.message : String(e)}`)
  process.exit(1)
})
