import { detectBrowserLang, loadLang, t } from './i18n'
import { adaptSnapshot, countryPosition, createStreamDecoder, HttpError, readJSON, visitorPreview } from './monitor'
import { setConnection, startStranding, strandingApplyConfig, strandingUpdate } from './themes/stranding/stranding'
import type { StatusEvent } from './themes/stranding/types'
import './themes/stranding/stranding.css'

type Site = { site_name?: string; public_page?: boolean }
type Config = Record<string, unknown> & { hub_country?: string }

let site: Site = {}
let hub: [number, number] | undefined
let states = new Map<number, boolean>()
let events: StatusEvent[] = []
let updateTimer = 0
let watchdog = 0
let stream: WebSocket | undefined
let generation = 0
let read: AbortController | undefined
let hasData = false

function render(data: unknown) {
  const now = Date.now() / 1000
  const { servers, totals } = adaptSnapshot(data, now)
  const current = new Map(servers.map(n => [n.id, n.online]))
  const changes: StatusEvent[] = []
  for (const [id, online] of current) {
    if (states.has(id) && states.get(id) !== online) changes.push({ server_id: id, t: now, kind: online ? 'online' : 'offline' })
  }
  events = [...changes, ...events.filter(e => current.has(e.server_id))].slice(0, 14)
  states = current
  strandingUpdate({ title: document.title, servers, totals, events, hub: hub && { loc: hub } })
  hasData = true
  setConnection('')
}

function restricted() {
  states.clear()
  events = []
  hasData = false
  strandingUpdate(null, t('Sign in to view the status page'))
  setConnection('')
}

function stopStream() {
  const current = stream
  stream = undefined
  clearTimeout(watchdog)
  current?.close()
}

function connect(run: number) {
  const gzip = typeof DecompressionStream === 'function' ? '&gzip' : ''
  const url = new URL(`/api/ws?v=2${gzip}`, location.href)
  url.protocol = location.protocol === 'https:' ? 'wss:' : 'ws:'
  const socket = new WebSocket(url)
  stream = socket
  const decoder = createStreamDecoder()
  let queue = Promise.resolve()
  const active = () => generation === run && socket === stream
  const fallback = () => {
    if (!active()) return
    stopStream()
    void poll(run, 1)
  }
  const resetWatchdog = () => {
    clearTimeout(watchdog)
    watchdog = window.setTimeout(fallback, 20000)
  }
  resetWatchdog()
  socket.onclose = fallback
  socket.onerror = fallback
  socket.onmessage = event => {
    queue = queue.then(async () => {
      if (!active()) return
      const text = typeof event.data === 'string' ? event.data
        : await new Response((event.data as Blob).stream().pipeThrough(new DecompressionStream('gzip'))).text()
      if (!active()) return
      const applied = decoder.apply(JSON.parse(text))
      if (applied === 'resync') {
        stopStream()
        connect(run)
        return
      }
      if (!applied) return
      render(applied)
      resetWatchdog()
    }).catch(() => {
      // The watchdog reconnects if the hub stops sending valid snapshots.
    })
  }
}

async function poll(run: number, attempts: number) {
  if (run !== generation) return
  try {
    const data = await readJSON('/api/nodes', read?.signal)
    if (run !== generation) return
    render(data)
    if (!visitorPreview && (attempts === 0 || attempts % 6 === 0)) {
      connect(run)
      return
    }
  } catch (error) {
    if (run !== generation) return
    if (error instanceof HttpError && error.status === 401) {
      restricted()
      return
    }
    if (hasData) setConnection(t('Reconnecting…'))
    else strandingUpdate(null, t('Status unavailable. Retrying…'))
  }
  updateTimer = window.setTimeout(() => { void poll(run, attempts + 1) }, 5000)
}

async function resume() {
  generation++
  clearTimeout(updateTimer)
  stopStream()
  read?.abort()
  if (document.hidden) return
  const run = generation
  read = new AbortController()
  const signal = read.signal
  const [brand, config] = await Promise.allSettled([
    readJSON('/api/me', signal) as Promise<Site>,
    readJSON('/api/themes/roselune-lite-stranding/config', signal) as Promise<Config>,
  ])
  if (run !== generation) return
  if (brand.status === 'fulfilled' && brand.value) site = brand.value
  const name = typeof site.site_name === 'string' ? site.site_name.trim() : ''
  document.title = name || 'Death Stranding'
  if (config.status === 'fulfilled' && config.value) {
    strandingApplyConfig(config.value)
    const hubCountry = config.value.hub_country
    hub = typeof hubCountry === 'string' ? countryPosition(hubCountry) : undefined
  }
  void poll(run, 0)
}

async function boot() {
  const language = detectBrowserLang()
  await loadLang(language)
  document.documentElement.lang = language
  startStranding()
  strandingUpdate(null)
  document.addEventListener('visibilitychange', () => { void resume() })
  void resume()
}

void boot()
