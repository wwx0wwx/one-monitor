// Rosélune's Stranding status page, adapted to Monitor metrics.
import { t, tCount } from '../../i18n.ts'
import { nodeHistory, nodeLatency, type ProbeLatency, type Reading } from '../../monitor'
import { type Land, landImage, setRain } from './sdland'
import { applyBgm, bgmButton, type BgmOptions } from './sdaudio'
import { layoutSrv } from './srvlayout'
import { createScrollGuard } from './scrollguard'
import { citiesLoaded, cityOfServer, loadCities, scatterAround, type CitySpot } from './sdplaces'
import landUrl from '../../assets/status/land.json?url'
import coastUrl from '../../assets/status/coast.json?url'
import bordersUrl from '../../assets/status/borders.json?url'
import citiesUrl from '../../assets/status/cities.json?url'
import { clear, h, s, setText } from './dom'
import { bytes, dayLabel, dur, hm, isoLong, now, pctText, placeOf, rate, regionName } from './fmt'
import type { StatusPayload, StatusServer } from './types'

// ================================================================ theme settings

// What the hub's theme configuration may set; everything optional with a default.
export interface ThemeSettings {
  announcement: string
  footerText: string
  showMap: boolean
  showWeather: boolean
  showLog: boolean
  showServers: boolean
  rain: boolean
  ambient: boolean
  wallClear: string
  wallRain: string
  bgm: BgmOptions
  serverView: 'cards' | 'list'
  serverSort: 'name' | 'status'
}

const DEFAULT_SETTINGS: ThemeSettings = {
  announcement: '',
  footerText: '',
  showMap: true,
  showWeather: true,
  showLog: true,
  showServers: true,
  rain: true,
  ambient: true,
  wallClear: '',
  wallRain: '',
  bgm: { urls: [], shuffle: false, volume: 60, autostart: false },
  serverView: 'cards',
  serverSort: 'name',
}

let settings: ThemeSettings = { ...DEFAULT_SETTINGS, bgm: { ...DEFAULT_SETTINGS.bgm } }
let lastConfig = ''

// Whether the page's ambient animation runs at all: off from the settings or
// the system's own reduce-motion request. Everything decorative — dust,
// handprints, pulses, eased zooms — follows this one answer.
let ambientOn = true

const still = () => !ambientOn || window.matchMedia('(prefers-reduced-motion: reduce)').matches
const TAU = Math.PI * 2
const clamp = (v: number, a: number, b: number) => Math.min(b, Math.max(a, v))

// ================================================================ over the land: dust, handprints

interface Mote {
  x: number
  y: number
  vy: number
  r: number
  ph: number
}
interface Print {
  x: number
  y: number
  rot: number
  sc: number
  born: number
  left: boolean
}

function drawHand(g: CanvasRenderingContext2D, sc: number, alpha: number) {
  // a wet rim of light, so the black reads on dark ground too
  g.shadowColor = `rgba(215, 205, 185, ${0.45 * alpha})`
  g.shadowBlur = 7
  g.fillStyle = `rgba(3, 3, 4, ${0.9 * alpha})`
  g.beginPath()
  g.ellipse(0, 0, 11 * sc, 13 * sc, 0, 0, TAU)
  g.fill()
  const fingers: [number, number, number, number][] = [
    [-8, -10, -0.26, 15],
    [-3, -12, -0.08, 19],
    [2.5, -12, 0.07, 20],
    [7.5, -10, 0.24, 16],
  ]
  for (const [fx, fy, a, len] of fingers) {
    g.save()
    g.translate(fx * sc, fy * sc)
    g.rotate(a)
    g.beginPath()
    g.roundRect(-2.7 * sc, -len * sc, 5.4 * sc, len * sc + 4 * sc, 2.7 * sc)
    g.fill()
    g.restore()
  }
  g.save()
  g.translate(10 * sc, 3 * sc)
  g.rotate(0.95)
  g.beginPath()
  g.roundRect(-3 * sc, -15 * sc, 6 * sc, 17 * sc, 3 * sc)
  g.fill()
  g.restore()
  g.shadowBlur = 0
  // the shine of tar, and what runs from it
  g.strokeStyle = `rgba(255, 255, 255, ${0.22 * alpha})`
  g.lineWidth = 1
  g.beginPath()
  g.ellipse(-2 * sc, -1 * sc, 7 * sc, 8 * sc, 0, Math.PI * 1.1, Math.PI * 1.55)
  g.stroke()
  g.strokeStyle = `rgba(3, 3, 4, ${0.6 * alpha})`
  for (const dx of [-5, 1, 6]) {
    g.beginPath()
    g.moveTo(dx * sc, 11 * sc)
    g.lineTo(dx * sc, (16 + Math.abs(dx)) * sc)
    g.stroke()
  }
}

function overlay(c: HTMLCanvasElement) {
  const g = c.getContext('2d')
  // one soft blue glow, drawn once and stamped for every mote
  const glow = document.createElement('canvas')
  glow.width = glow.height = 32
  const gg = glow.getContext('2d')
  if (gg) {
    const rg = gg.createRadialGradient(16, 16, 0, 16, 16, 16)
    rg.addColorStop(0, 'rgba(225, 238, 255, 1)')
    rg.addColorStop(0.18, 'rgba(160, 200, 255, .9)')
    rg.addColorStop(0.45, 'rgba(90, 150, 255, .28)')
    rg.addColorStop(1, 'rgba(90, 150, 255, 0)')
    gg.fillStyle = rg
    gg.fillRect(0, 0, 32, 32)
  }
  let motes: Mote[] = []
  const prints: Print[] = []
  const walk = { x: 0, y: 0, dir: 0, next: 0, left: false, steps: 0 }
  const size = () => {
    const dpr = Math.min(window.devicePixelRatio || 1, 1.5)
    const w = window.innerWidth
    const ht = window.innerHeight
    c.width = Math.round(w * dpr)
    c.height = Math.round(ht * dpr)
    g?.setTransform(dpr, 0, 0, dpr, 0, 0)
    motes = Array.from({ length: Math.min(65, Math.round((w * ht) / 22000)) }, () => ({
      x: Math.random() * w,
      y: Math.random() * ht,
      vy: 6 + Math.random() * 16,
      r: 0.5 + Math.random() * 1.6,
      ph: Math.random() * TAU,
    }))
  }
  const restartWalk = (w: number, ht: number) => {
    walk.x = Math.random() < 0.5 ? -30 : w + 30
    walk.y = ht * (0.45 + Math.random() * 0.45)
    walk.dir = walk.x < 0 ? -0.15 + Math.random() * 0.3 : Math.PI - 0.15 + Math.random() * 0.3
    walk.steps = 0
  }
  size()
  return {
    size,
    draw(t: number, dt: number, dark: number, scroll: number) {
      if (!g) return
      const w = window.innerWidth
      const ht = window.innerHeight
      g.clearRect(0, 0, w, ht)
      // chiral dust, rising; there is less of it while a server is down
      g.save()
      for (const m of motes) {
        m.y -= m.vy * dt
        m.x += Math.sin(t * 0.6 + m.ph) * 6 * dt
        if (m.y < -10) {
          m.y = ht + 10
          m.x = Math.random() * w
        }
        g.globalAlpha = Math.max(0, (0.35 + 0.35 * Math.sin(t * 1.7 + m.ph)) * (1 - dark * 0.7))
        const sz = m.r * 9
        if (glow) g.drawImage(glow, m.x - sz / 2, m.y - sz / 2, sz, sz)
      }
      g.restore()
      // handprints, while a server is down
      if (dark > 0.3 && t > walk.next) {
        if (!walk.steps || walk.x < -60 || walk.x > w + 60 || walk.y < ht * 0.3 || walk.y > ht + 40) restartWalk(w, ht)
        walk.x += Math.cos(walk.dir) * 110
        walk.y += Math.sin(walk.dir) * 110
        walk.dir += (Math.random() - 0.5) * 0.35
        walk.left = !walk.left
        walk.steps++
        const side = walk.left ? -1 : 1
        prints.push({
          x: walk.x + Math.cos(walk.dir + Math.PI / 2) * 40 * side,
          y: walk.y + Math.sin(walk.dir + Math.PI / 2) * 40 * side,
          rot: walk.dir + Math.PI / 2 + (Math.random() - 0.5) * 0.4,
          sc: 1.7 + Math.random() * 0.6,
          born: t,
          left: walk.left,
        })
        if (prints.length > 30) prints.shift()
        walk.next = t + 0.55 + Math.random() * 0.4 - dark * 0.15
      }
      for (let i = prints.length - 1; i >= 0; i--) {
        const p = prints[i]
        const age = t - p.born
        const a = age < 0.5 ? age / 0.5 : age < 5 ? 1 : 1 - (age - 5) / 2.5
        if (a <= 0) {
          prints.splice(i, 1)
          continue
        }
        g.save()
        g.translate(p.x, p.y)
        g.rotate(p.rot)
        if (p.left) g.scale(-1, 1)
        drawHand(g, p.sc, a)
        g.restore()
      }
    },
  }
}

// ================================================================ the world: land and overlay, one loop

let mood = 0 // 0 calm .. 1 a storm (servers down)
// the land scene, for the wallpaper to be swapped on a settings change
let landRef: Land | null = null
// each visit picks one picture at random, the valley or Timefall; while a server is down it is Timefall
const fair = Math.random() < 0.5
const weather = () => (mood > 0 || !fair ? 1 : 0) // 0 clear .. 1 Timefall
let repaint: (() => void) | null = null // draws the still again when the weather turns and nothing moves

function world() {
  let host: HTMLElement | null = null
  let land: Land | null = null
  let fx: ReturnType<typeof overlay> | null = null
  let raf = 0
  let last = 0
  let dark = 0
  let wx = weather()
  let fxAcc = 0
  const t0 = performance.now()
  const frame = (ms: number) => {
    raf = requestAnimationFrame(frame)
    const t = (ms - t0) / 1000
    const dt = Math.min(0.05, last ? (ms - last) / 1000 : 0.016)
    last = ms
    dark += (mood - dark) * Math.min(1, dt * 0.6)
    wx += (weather() - wx) * Math.min(1, dt * 0.5)
    land?.draw(t, dt, wx)
    fxAcc += dt
    if (fxAcc >= 1 / 30) {
      fx?.draw(t, Math.min(0.1, fxAcc), dark, window.scrollY)
      fxAcc = 0
    }
  }
  const once = () => {
    dark = mood
    wx = weather()
    land?.draw(30, 0, wx)
    // with nothing moving, a short trail of handprints is left where it passed
    for (let k = 0; k < 9; k++) fx?.draw(20 + k * 0.7, k ? 0.7 : 0, dark, window.scrollY)
  }
  repaint = () => {
    if (!raf && host) once()
  }
  const stop = () => {
    if (raf) cancelAnimationFrame(raf)
    raf = 0
    last = 0
  }
  const sync = () => {
    if (!host) {
      host = h('div.sd-world', { 'aria-hidden': 'true' })
      const oc = h('canvas.sd-fx') as HTMLCanvasElement
      land = landImage()
      landRef = land
      host.append(land.el, oc)
      document.body.prepend(host)
      fx = overlay(oc)
    }
    if (document.hidden || still()) {
      stop()
      once()
    } else if (!raf) raf = requestAnimationFrame(frame)
  }
  let rt = 0
  window.addEventListener('resize', () => {
    clearTimeout(rt)
    rt = window.setTimeout(() => {
      land?.resize()
      fx?.size()
      if (still()) once()
    }, 120)
  })
  document.addEventListener('visibilitychange', sync)
  window.matchMedia('(prefers-reduced-motion: reduce)').addEventListener('change', sync)
  sync()
}

// ================================================================ the page

// id, numeral, title — only the chapters the settings leave open
function chapterList(): [string, string, string][] {
  const out: [string, string, string][] = [['sdTitle', '', 'Title']]
  if (settings.showMap) out.push(['sdMapCh', 'I', 'The map'])
  if (settings.showWeather) out.push(['sdWeatherCh', 'II', 'The weather'])
  if (settings.showLog) out.push(['sdLogCh', 'III', 'The log'])
  if (settings.showServers) out.push(['sdServersCh', 'IV', 'The servers'])
  return out
}

type Level = (sv: StatusServer) => string

// the servers chapter's own controls, living across the list's redraws so
// typing in the search box never costs the box its focus
const srv = { q: '', group: '', state: 'all', sort: 'name' as 'name' | 'status', view: 'cards' as 'cards' | 'list' }
const srvNodes = new Map<number, HTMLElement>()
const srvRows = new Map<number, HTMLElement>()

let app: HTMLElement | null = null
let last: StatusPayload | null = null
// Viewport gating: skip heavy off-screen map pin layouts and 150-row server
// table updates while the visitor is reading another chapter, flushing the
// latest snapshot immediately when the chapter scrolls within 400px.
let mapNear = true
let serversNear = true
let mapDirty = false
let serversDirty = false
let chapterIo: IntersectionObserver | null = null
let viewportIo: IntersectionObserver | null = null

const words = ['no', 'one', 'two', 'three', 'four', 'five', 'six', 'seven', 'eight', 'nine', 'ten', 'eleven', 'twelve']
const count = (n: number) => (n < words.length ? words[n] : String(n))
const cap = (x: string) => x.charAt(0).toUpperCase() + x.slice(1)

function chapterHead(num: string, title: string, sub: string) {
  return h('header.sd-ch-h', h('span.sd-num', { 'aria-hidden': 'true' }, num), h('div', h('h2', title), h('p', sub)))
}

function build(): HTMLElement {
  const chTitle = (title: string) => t(title)
  const chapters = chapterList()
  const where = h('span.sd-where', t('Title'))
  const nav = h(
    'nav.sd-chap-nav',
    { 'aria-label': t('Chapters') },
    chapters.map(([id, num, title]) =>
      h('button', { type: 'button', 'data-to': id, title: chTitle(title) }, h('i', { 'aria-hidden': 'true' }), h('span', num ? `${num} · ${chTitle(title)}` : chTitle(title))),
    ),
  )
  // where the title page's single button leads: the first chapter still shown
  const firstChapter = chapters.find((c) => c[1])?.[0] || 'sdTitle'
  const viewBtn = (v: 'cards' | 'list', glyph: string, label: string) =>
    h(`button.sd-srv-view${srv.view === v ? '.on' : ''}`, { type: 'button', 'data-view': v, title: label, 'aria-label': label, 'aria-pressed': srv.view === v ? 'true' : 'false' }, glyph)
  const el = h(
    'div#sdApp.sd-app',
    h('footer.sd-hud', h('div.sd-hud-l', h('i.sd-diamond', { 'aria-hidden': 'true' }), where, h('span.sd-clock#sdClock'), h('span.sd-connection#sdConnection', { role: 'status' })), h('div.sd-hud-r.sd-tools', bgmButton(), h('a.pill-btn', { href: '/admin' }, t('Admin')))),
    nav,
    h(
      'div.sd-chapters',
      // the title
      h(
        'section.sd-ch.sd-title#sdTitle',
        { 'aria-labelledby': 'sdName' },
        h('p.sd-eyebrow#sdDate'),
        h('h1.sd-name#sdName'),
        h('i.sd-rule', { 'aria-hidden': 'true' }),
        h('p.sd-verdict#sdVerdict', { 'aria-live': 'polite' }, t('Reading the network…')),
        settings.announcement ? h('p.sd-note#sdNote', settings.announcement) : null,
        h('dl.sd-figs#sdFigs'),
        h('button.sd-begin', { type: 'button', 'data-to': firstChapter }, h('span', t('See the map')), h('i', { 'aria-hidden': 'true' })),
      ),
      settings.showMap
        ? h(
            'section.sd-ch#sdMapCh',
            { 'aria-label': t('The map') },
            chapterHead('I', t('The map'), t('Choose a country or a server. Map pins show approximate locations.')),
            h(
              'div.sd-mapwrap',
              h(
                'div.sd-map',
                h('canvas#sdMapCanvas', { 'aria-hidden': 'true' }),
                s('svg', { class: 'sd-links', 'aria-hidden': 'true', preserveAspectRatio: 'none' }),
                h('div.sd-pins#sdPins'),
                h('button.sd-map-back', { type: 'button', hidden: true, onclick: () => zoomOut() }, h('i', { 'aria-hidden': 'true' }), h('span')),
              ),
              h('p.sd-nowhere#sdNowhere', { hidden: true }),
            ),
          )
        : null,
      settings.showWeather
        ? h(
            'section.sd-ch#sdWeatherCh',
            { 'aria-label': t('The weather') },
            chapterHead('II', t('The weather'), t('How much data is moving through all servers, over the last half hour.')),
            h('dl.sd-readouts#sdReadouts'),
            h('div.sd-ridge', h('canvas#sdRidge', { role: 'img', 'aria-label': t('Throughput of all servers over the last 30 minutes') }), h('p.sd-ridge-note#sdRidgeNote', t('Reading the weather…'))),
          )
        : null,
      settings.showLog
        ? h(
            'section.sd-ch#sdLogCh',
            { 'aria-label': t('The log') },
            chapterHead('III', t('The log'), t('Status changes observed since this page opened.')),
            h('div.sd-log', h('ol.sd-trail#sdTrail')),
          )
        : null,
      settings.showServers
        ? h(
            'section.sd-ch#sdServersCh',
            { 'aria-label': t('The servers') },
            chapterHead('IV', t('The servers'), t('Every server, with its load and its traffic. Choose one to find it on the map.')),
            h(
              'div.sd-srv-bar',
              h('input#sdSrvQ', { type: 'search', placeholder: t('Search'), 'aria-label': t('Search'), value: srv.q }),
              h('select#sdSrvGroup', { 'aria-label': t('Group') }),
              h(
                'select#sdSrvState',
                { 'aria-label': t('Status') },
                h('option', { value: 'all' }, t('All')),
                h('option', { value: 'online' }, t('Up')),
                h('option', { value: 'offline' }, t('Down')),
              ),
              h(
                'select#sdSrvSort',
                { 'aria-label': t('Sort') },
                h('option', { value: 'name' }, t('Name')),
                h('option', { value: 'status' }, t('Status')),
              ),
              h('span.sd-srv-views', viewBtn('cards', '▦', t('Cards')), viewBtn('list', '☰', t('List'))),
            ),
            h('div.sd-srv#sdSrv'),
          )
        : null,
      settings.footerText ? h('p.sd-footer#sdFooter', settings.footerText) : null,
    ),
  )
  // the servers chapter's controls drive its own list, never rebuilding the bar
  const q = el.querySelector('#sdSrvQ') as HTMLInputElement | null
  q?.addEventListener('input', () => {
    srv.q = q.value
    if (last) renderServers(last)
  })
  el.querySelector('#sdSrvGroup')?.addEventListener('change', (e) => {
    srv.group = (e.target as HTMLSelectElement).value
    if (last) renderServers(last)
  })
  el.querySelector('#sdSrvState')?.addEventListener('change', (e) => {
    srv.state = (e.target as HTMLSelectElement).value
    if (last) renderServers(last)
  })
  el.querySelector('#sdSrvSort')?.addEventListener('change', (e) => {
    srv.sort = (e.target as HTMLSelectElement).value as 'name' | 'status'
    if (last) renderServers(last)
  })
  el.querySelectorAll('.sd-srv-view').forEach((b) =>
    b.addEventListener('click', () => {
      srv.view = (b as HTMLElement).dataset.view === 'list' ? 'list' : 'cards'
      el.querySelectorAll('.sd-srv-view').forEach((x) => {
        const on = (x as HTMLElement).dataset.view === srv.view
        x.classList.toggle('on', on)
        x.setAttribute('aria-pressed', on ? 'true' : 'false')
      })
      if (last) renderServers(last)
    }),
  )
  // chapters: buttons scroll; the bar and the marks follow the reading
  el.addEventListener('click', (e) => {
    const b = (e.target as Element).closest('[data-to]') as HTMLElement | null
    if (!b) return
    document.getElementById(b.dataset.to || '')?.scrollIntoView({ behavior: still() ? 'auto' : 'smooth', block: 'start' })
  })
  chapterIo?.disconnect()
  chapterIo = new IntersectionObserver(
    (ents) => {
      for (const en of ents) {
        if (!en.isIntersecting) continue
        const id = (en.target as HTMLElement).id
        const ch = chapters.find((c) => c[0] === id)
        if (!ch) continue
        setText(where, ch[1] ? `${ch[1]} · ${t(ch[2])}` : t(ch[2]))
        nav.querySelectorAll('button').forEach((x) => x.toggleAttribute('aria-current', x.dataset.to === id))
      }
    },
    { rootMargin: '-45% 0px -50% 0px' },
  )
  chapters.forEach(([id]) => {
    const sec = el.querySelector(`#${id}`)
    if (sec) chapterIo?.observe(sec)
  })
  viewportIo?.disconnect()
  mapNear = true
  serversNear = true
  mapDirty = false
  serversDirty = false
  if (typeof IntersectionObserver === 'function') {
    viewportIo = new IntersectionObserver(
      (ents) => {
        for (const en of ents) {
          const id = (en.target as HTMLElement).id
          if (id === 'sdMapCh') {
            mapNear = en.isIntersecting
            if (mapNear && mapDirty && last) {
              mapDirty = false
              renderMap(last, warnLevel)
            }
          } else if (id === 'sdServersCh') {
            serversNear = en.isIntersecting
            if (serversNear && serversDirty && last) {
              serversDirty = false
              renderServers(last)
            }
          }
        }
      },
      { rootMargin: '400px 0px' },
    )
    const mapSec = el.querySelector('#sdMapCh')
    if (mapSec) viewportIo.observe(mapSec)
    const srvSec = el.querySelector('#sdServersCh')
    if (srvSec) viewportIo.observe(srvSec)
  }
  return el
}

function mount() {
  if (app) return
  app = build()
  document.body.append(app)
  ro = new ResizeObserver(() => {
    if (last) {
      if (!zoomCc) view = homeView()
      drawMap()
      placeNodes()
      drawRidge()
      if (dos && openId !== null) drawSpark(dos.spark, openReadings)
    }
  })
  const mapEl = app.querySelector('.sd-map')
  if (mapEl) ro.observe(mapEl)
  const ridgeEl = app.querySelector('.sd-ridge')
  if (ridgeEl) ro.observe(ridgeEl)
  window.setInterval(tick, 1000)
  tick()
  void loadMask()
}

document.addEventListener('keydown', (e) => {
  if (e.key !== 'Escape' || !app || document.documentElement.classList.contains('drawer-open')) return
  if (openId != null) closeDossier()
  else if (zoomCc) zoomOut()
})
document.addEventListener(
  'pointerdown',
  (e) => {
    if (openId == null || !dos) return
    const t = e.target as Element | null
    if (t?.closest('.sd-dossier, .sd-pin, .sd-nowhere button, .drawer, .sd-hud, .pal-pop')) return
    closeDossier()
  },
  true,
)
const scrollGuard = createScrollGuard()

function mapInView(): boolean {
  const r = app?.querySelector('.sd-map')?.getBoundingClientRect()
  return !r || (r.bottom >= window.innerHeight * 0.15 && r.top <= window.innerHeight * 0.85)
}

// the panel stays on screen while the map does; once the map has scrolled away, it closes
window.addEventListener(
  'scroll',
  () => {
    if (openId == null) return
    const inView = mapInView()
    if (scrollGuard.active()) {
      scrollGuard.onScroll(inView)
      return
    }
    if (!inView) closeDossier()
  },
  { passive: true },
)

let ro: ResizeObserver | null = null

function tick() {
  const date = new Date()
  setText(app?.querySelector('#sdClock') || null, new Intl.DateTimeFormat(document.documentElement.lang, { timeStyle: 'short' }).format(date))
  setText(app?.querySelector('#sdDate') || null, new Intl.DateTimeFormat(document.documentElement.lang, { dateStyle: 'full' }).format(date))
}

export function startStranding() {
  world()
  mount()
}

const warnLevel: Level = (sv) => (sv.bandwidth && sv.bandwidth.used / sv.bandwidth.limit >= 0.9) ||
  Math.max(sv.sys?.cpu ?? 0, sv.sys?.mem ?? 0, sv.sys?.disk ?? 0) >= 90 ? 'warn' : 'good'

export function strandingUpdate(p: StatusPayload | null, message?: string) {
  if (!app) return
  last = p
  const down = p?.servers.filter(x => !x.online).length ?? 0
  const was = mood
  mood = down ? clamp(0.6 + down * 0.15, 0, 1) : 0
  if (mood !== was) repaint?.()
  app.classList.toggle('sd-private', !p)
  renderTitle(p, warnLevel, message)
  if (!p) {
    closeDossier()
    hist.length = 0
    mapServers = []
    mapDirty = false
    serversDirty = false
    renderServers(null)
    return
  }
  mapServers = p.servers
  mapLevel = warnLevel
  mapHub = p.hub?.loc ? { lat: p.hub.loc[0], lon: p.hub.loc[1] } : null
  if (mapNear || openId != null) {
    mapDirty = false
    renderMap(p, warnLevel)
  } else {
    mapDirty = true
  }
  record(p)
  renderReadouts(p)
  drawRidge()
  renderLog(p)
  if (serversNear) {
    serversDirty = false
    renderServers(p)
  } else {
    serversDirty = true
  }
}

// The hub's theme configuration arrived (or changed): everything reads it on
// the way up, so the page is simply raised again — except music and wallpaper,
// which apply to the living scene at once.
export function strandingApplyConfig(raw: Record<string, unknown>) {
  const text = JSON.stringify(raw)
  if (text === lastConfig) return
  lastConfig = text
  const str = (k: string) => (typeof raw[k] === 'string' ? (raw[k] as string).trim() : '')
  const bool = (k: string, d: boolean) => (typeof raw[k] === 'boolean' ? (raw[k] as boolean) : d)
  const vol = Number(raw.bgm_volume)
  settings = {
    ...settings,
    announcement: str('announcement'),
    footerText: str('footer_text'),
    showMap: bool('show_map_chapter', true),
    showWeather: bool('show_weather_chapter', true),
    showLog: bool('show_log_chapter', true),
    showServers: bool('show_servers_chapter', true),
    rain: bool('rain_effect', true),
    ambient: bool('ambient_fx', true),
    wallClear: str('wallpaper_clear_url'),
    wallRain: str('wallpaper_rain_url'),
    bgm: {
      urls: str('bgm_urls').split('\n').map((x) => x.trim()).filter(Boolean),
      shuffle: bool('bgm_shuffle', false),
      volume: Number.isFinite(vol) ? clamp(vol, 0, 100) : 60,
      autostart: bool('bgm_autostart', false),
    },
    serverView: raw.default_server_view === 'list' ? 'list' : 'cards',
    serverSort: raw.server_sort === 'status' ? 'status' : 'name',
  }
  ambientOn = settings.ambient
  setRain(settings.rain)
  landRef?.wallpapers(settings.wallClear, settings.wallRain)
  applyBgm(settings.bgm.urls.length ? settings.bgm : null)
  if (app) {
    scrollGuard.clear()
    ro?.disconnect()
    ro = null
    chapterIo?.disconnect()
    chapterIo = null
    viewportIo?.disconnect()
    viewportIo = null
    app.remove()
    app = null
    dos = null
    openId = null
    openFrom = null
    srvNodes.clear()
    nodes.clear()
    srv.sort = settings.serverSort
    srv.view = settings.serverView
    mount()
    if (last) strandingUpdate(last)
  }
}

export function setConnection(text: string) {
  const label = app?.querySelector('#sdConnection') || null
  setText(label, text)
}

// ---------------------------------------------------------------- the title

function sumRate(p: StatusPayload, direction: 'up' | 'down') {
  let total: number | undefined
  for (const server of p.servers) {
    const value = server.speed?.[direction]
    if (value !== undefined) total = (total ?? 0) + value
  }
  return total
}

function renderTitle(p: StatusPayload | null, level: Level, message?: string) {
  if (!app) return
  const name = (p?.title || document.title || t('Status')).trim()
  setText(app.querySelector('#sdName'), name)
  const vd = app.querySelector('#sdVerdict') as HTMLElement
  const figs = app.querySelector('#sdFigs') as HTMLElement
  if (!p) {
    vd.dataset.level = ''
    setText(vd, message || t('Reading the network…'))
    clear(figs)
    return
  }
  const down = p.servers.filter((x) => !x.online)
  const warn = p.servers.filter((x) => x.online && level(x) === 'warn')
  const n = p.servers.length
  let text = ''
  if (!n) text = t('No servers yet')
  else if (down.length === 1) text = t('{name} is offline', { name: down[0].name })
  else if (down.length > 1) text = t('{n} servers are offline', { n: cap(count(down.length)) })
  else if (warn.length === 1) text = t('{name} needs a look', { name: warn[0].name })
  else if (warn.length > 1) text = t('{n} servers need a look', { n: cap(count(warn.length)) })
  else text = n === 1 ? t('The server is connected') : t('All {n} servers are connected', { n: count(n) })
  vd.dataset.level = down.length ? 'crit' : warn.length ? 'warn' : 'good'
  setText(vd, text)
  const up = sumRate(p, 'up')
  const dn = sumRate(p, 'down')
  const fig = (k: string, v: string, lv = '') => h('div', { 'data-level': lv }, h('dt', k), h('dd', v))
  clear(figs).append(
    fig(t('Connected'), `${p.totals.online} / ${p.totals.servers}`, down.length ? 'crit' : ''),
    fig(t('Offline'), String(down.length), down.length ? 'crit' : ''),
    fig(t('Moving now'), rate(up === undefined && dn === undefined ? undefined : (up ?? 0) + (dn ?? 0))),
    fig(t('Carried today'), bytes(p.totals.today)),
  )
}

// ---------------------------------------------------------------- I. the map

// the world flat (equirectangular), its land as dots from the globe's own mask; it zooms into a country
interface View {
  lon0: number
  lon1: number
  lat0: number // bottom
  lat1: number // top
}
const WORLD: View = { lon0: -180, lon1: 180, lat0: -58, lat1: 80 }
let view: View = { ...WORLD }
// the map's width over its height (its degrees are square on the screen)
const mapAspect = () => {
  const m = app?.querySelector('.sd-map') as HTMLElement | null
  return m && m.clientHeight ? m.clientWidth / m.clientHeight : 360 / 138
}
// the view it opens with: the whole world where it fits; on a narrow screen, the part with the servers
function homeView(): View {
  const a = mapAspect()
  if (a > 2.2) return { ...WORLD }
  const pts = mapServers.filter((x) => x.loc).map((x) => x.loc!)
  if (mapHub) pts.push([mapHub.lat, mapHub.lon])
  if (!pts.length) return { ...WORLD }
  return fitView(pts, 60, a)
}
function fitView(pts: [number, number][], minLon: number, a: number): View {
  if (!pts.length) return { ...WORLD }
  const lats = pts.map((x) => x[0])
  const lons = pts.map((x) => x[1])
  const cLat = (Math.min(...lats) + Math.max(...lats)) / 2
  const cLon = (Math.min(...lons) + Math.max(...lons)) / 2
  let lonSpan = Math.max(minLon, (Math.max(...lons) - Math.min(...lons)) * 1.5)
  let latSpan = lonSpan / a
  const needLat = Math.max(minLon / a, (Math.max(...lats) - Math.min(...lats)) * 1.6)
  if (latSpan < needLat) {
    latSpan = needLat
    lonSpan = latSpan * a
  }
  latSpan = Math.min(latSpan, 150)
  const lat1 = clamp(cLat + latSpan / 2, -60 + latSpan, 85)
  return { lon0: cLon - lonSpan / 2, lon1: cLon + lonSpan / 2, lat0: lat1 - latSpan, lat1 }
}
let zoomCc: string | null = null
// the city zoomed into within that country, as `CC:City` — null at world and country level
let zoomCity: string | null = null
// its shown name, for the back button while it stays open
let zoomCityName = ''
const mapX = (lon: number) => (lon - view.lon0) / (view.lon1 - view.lon0)
const mapY = (lat: number) => (view.lat1 - lat) / (view.lat1 - view.lat0)

interface Mask {
  res: number
  h: number
  edges: Int32Array[]
}
let mask: Mask | null = null
let maskAsked = false
// [lon, lat, lon, lat ...] per line, with its bounds (lon0, lat0, lon1, lat1)
type Lines = { pts: Float32Array; box: [number, number, number, number] }[]
let coast: Lines | null = null
let coastAsked = false
// the borders between countries, in the same encoding, drawn closer in
let borders: Lines | null = null
let bordersAsked = false

function decodeLines(d: { q: number; lines: number[][] }): Lines {
  return d.lines.map((l) => {
    const out = new Float32Array(l.length)
    const box: [number, number, number, number] = [Infinity, Infinity, -Infinity, -Infinity]
    let x = 0
    let y = 0
    for (let i = 0; i + 1 < l.length; i += 2) {
      x += l[i]
      y += l[i + 1]
      out[i] = x / d.q
      out[i + 1] = y / d.q
      box[0] = Math.min(box[0], out[i])
      box[1] = Math.min(box[1], out[i + 1])
      box[2] = Math.max(box[2], out[i])
      box[3] = Math.max(box[3], out[i + 1])
    }
    return { pts: out, box }
  })
}

async function loadMask() {
  if (mask || maskAsked) return
  maskAsked = true
  try {
    const r = await fetch(landUrl)
    if (!r.ok) return
    const d = (await r.json()) as { kind?: string; res: number; h: number; rows: number[][] }
    if (d.kind !== 'mask' || !Array.isArray(d.rows)) return
    mask = {
      res: d.res,
      h: d.h,
      edges: d.rows.map((runs) => {
        const e = new Int32Array(runs.length)
        let c = 0
        runs.forEach((n, i) => {
          c += n
          e[i] = c
        })
        return e
      }),
    }
    drawMap()
  } catch {
    /* the map is drawn without land */
  }
}

// the coastlines, for a closer look: each line a start and then steps, in hundredths of a degree
async function loadCoast() {
  if (coast || coastAsked) return
  coastAsked = true
  try {
    const r = await fetch(coastUrl)
    if (!r.ok) return
    const d = (await r.json()) as { kind?: string; q: number; lines: number[][] }
    if (d.kind !== 'coast' || !Array.isArray(d.lines)) return
    coast = decodeLines(d)
    drawMap()
  } catch {
    /* the dots alone */
  }
}

// the borders between countries, drawn dashed beside the coast when zoomed in
async function loadBorders() {
  if (borders || bordersAsked) return
  bordersAsked = true
  try {
    const r = await fetch(bordersUrl)
    if (!r.ok) return
    const d = (await r.json()) as { kind?: string; q: number; lines: number[][] }
    if (d.kind !== 'borders' || !Array.isArray(d.lines)) return
    borders = decodeLines(d)
    drawMap()
  } catch {
    /* the coast alone */
  }
}

// a column is land when an odd number of its row's edges lie at or before it
function isLand(lat: number, lon: number) {
  if (!mask) return false
  const row = Math.floor((90 - lat) / mask.res)
  if (row < 0 || row >= mask.h) return false
  const col = Math.floor((((lon + 180) % 360) + 360) % 360 / mask.res)
  const e = mask.edges[row]
  let lo = 0
  let hi = e.length
  while (lo < hi) {
    const m = (lo + hi) >> 1
    if (e[m] <= col) lo = m + 1
    else hi = m
  }
  return lo % 2 === 1
}

function drawMap() {
  const c = app?.querySelector('#sdMapCanvas') as HTMLCanvasElement | null
  if (!c) return
  const w = c.clientWidth
  const ht = c.clientHeight
  if (!w || !ht) return
  const dpr = Math.min(window.devicePixelRatio || 1, 2)
  if (c.width !== Math.round(w * dpr) || c.height !== Math.round(ht * dpr)) {
    c.width = Math.round(w * dpr)
    c.height = Math.round(ht * dpr)
  }
  const g = c.getContext('2d')
  if (!g) return
  g.setTransform(dpr, 0, 0, dpr, 0, 0)
  g.clearRect(0, 0, w, ht)
  const span = view.lon1 - view.lon0
  // lines of latitude and longitude: every 30 degrees on the world, closer when
  // zoomed in — down to a tenth of a degree in a city's view, where a coarser
  // step would leave the frame without a single line
  const grid = span > 150 ? 30 : span > 60 ? 10 : span > 20 ? 5 : span > 5 ? 1 : span > 1.5 ? 0.5 : 0.1
  g.lineWidth = 1
  for (let lon = Math.ceil(view.lon0 / grid) * grid; lon <= view.lon1; lon += grid) {
    g.strokeStyle = Math.abs(lon) < 1e-6 ? 'rgba(140, 180, 245, .16)' : 'rgba(140, 180, 245, .07)'
    const x = Math.round(mapX(lon) * w) + 0.5
    g.beginPath()
    g.moveTo(x, 0)
    g.lineTo(x, ht)
    g.stroke()
  }
  for (let lat = Math.ceil(view.lat0 / grid) * grid; lat <= view.lat1; lat += grid) {
    g.strokeStyle = Math.abs(lat) < 1e-6 ? 'rgba(140, 180, 245, .16)' : 'rgba(140, 180, 245, .07)'
    const y = Math.round(mapY(lat) * ht) + 0.5
    g.beginPath()
    g.moveTo(0, y)
    g.lineTo(w, y)
    g.stroke()
  }
  if (!mask) return
  // land as dots a few pixels apart, at any zoom (never finer than the mask)
  const deg = Math.max(mask.res, (span / w) * 5.2)
  const r = clamp((deg / span) * w * 0.3, 0.6, 1.7)
  g.fillStyle = span > 150 ? 'rgba(160, 196, 250, .52)' : 'rgba(160, 196, 250, .36)'
  g.beginPath()
  for (let lat = view.lat1 - deg / 2; lat > view.lat0; lat -= deg) {
    const y = mapY(lat) * ht
    for (let lon = Math.floor(view.lon0 / deg) * deg + deg / 2; lon < view.lon1; lon += deg) {
      if (!isLand(lat, lon)) continue
      const x = mapX(lon) * w
      g.moveTo(x + r, y)
      g.arc(x, y, r, 0, TAU)
    }
  }
  g.fill()
  // closer in, the coast as a line, and dashed between countries
  const strokeLines = (lines: Lines) => {
    g.beginPath()
    for (const { pts: l, box } of lines) {
      // only the lines that reach into the view
      if (box[2] < view.lon0 || box[0] > view.lon1 || box[3] < view.lat0 || box[1] > view.lat1) continue
      let drawn = false
      for (let i = 0; i + 1 < l.length; i += 2) {
        const x = mapX(l[i]) * w
        const y = mapY(l[i + 1]) * ht
        const far = x < -w || x > 2 * w || y < -ht || y > 2 * ht
        if (!drawn || far) g.moveTo(x, y)
        else g.lineTo(x, y)
        drawn = !far
      }
    }
    g.stroke()
  }
  if (span < 110 && (coast || borders)) {
    g.lineWidth = 1
    g.lineJoin = 'round'
    if (coast) {
      g.strokeStyle = `rgba(170, 205, 255, ${span < 40 ? 0.5 : 0.32})`
      strokeLines(coast)
    }
    if (borders) {
      g.save()
      g.setLineDash([4, 5])
      g.strokeStyle = `rgba(198, 222, 255, ${span < 40 ? 0.42 : 0.28})`
      strokeLines(borders)
      g.restore()
    }
  }
}

// what stands on the map: a country's servers as one point on the world, a
// city's servers as one point inside the country, each server once zoomed in
interface MapNode {
  key: string
  el: HTMLButtonElement
  ids: number[]
  lat: number
  lon: number
  dx: number
  dy: number
  level: string
  cityKey?: string
  cityName?: string
}
const nodes = new Map<string, MapNode>()
let mapServers: StatusServer[] = []
let mapLevel: Level = () => 'good'
let mapHub: { lat: number; lon: number } | null = null

const stateText = (sv: StatusServer, lv: string) =>
  !sv.online
    ? sv.since
      ? t('Offline for {dur}', { dur: dur(now() - sv.since) })
      : t('Offline')
    : lv === 'warn'
      ? t('Needs a look')
      : t('Connected')
const levelOf = (sv: StatusServer) => (!sv.online ? 'crit' : mapLevel(sv))
const worst = (lv: string[]) => (lv.includes('crit') ? 'crit' : lv.includes('warn') ? 'warn' : 'good')
const countryName = (cc: string) => regionName(cc) || cc.toUpperCase()

function renderMap(p: StatusPayload, level: Level) {
  // while the map moves, an update would snap it or swap its points mid-way: it waits for the end
  if (zoomRaf) {
    pendingMap = [p, level]
    return
  }
  mapServers = p.servers
  mapLevel = level
  mapHub = p.hub?.loc ? { lat: p.hub.loc[0], lon: p.hub.loc[1] } : null
  if (zoomCc && !p.servers.some((x) => x.cc === zoomCc && x.loc)) {
    zoomCity = null
    zoomCityName = ''
    zoomOut(true)
  } else if (zoomCity && !p.servers.some((x) => x.cc === zoomCc && cityOfServer(x.id, x.name, x.cc)?.key === zoomCity)) {
    zoomOut(true)
  }
  if (!zoomCc) {
    const home = homeView()
    if (Math.abs(home.lon0 - view.lon0) + Math.abs(home.lon1 - view.lon1) + Math.abs(home.lat0 - view.lat0) > 0.5) {
      view = home
      drawMap()
    }
  }
  buildNodes()
  // the servers that have no place on the map
  const nowhere = app?.querySelector('#sdNowhere') as HTMLElement | null
  if (nowhere) {
    const list = p.servers.filter((x) => !x.loc)
    nowhere.hidden = !list.length
    const key = list.map(sv => sv.id).join(',')
    if (nowhere.dataset.nodes !== key) {
      nowhere.dataset.nodes = key
      clear(nowhere)
      if (list.length) nowhere.append(h('small', t('Without a place on the map')))
      for (const sv of list) {
        const button = h('button', { type: 'button', onclick: () => openDossier(sv.id, button) })
        nowhere.append(button)
      }
    }
    nowhere.querySelectorAll('button').forEach((button, index) => {
      const sv = list[index]
      setText(button, sv.name)
      button.dataset.level = levelOf(sv)
    })
  }
  if (openId != null) fillDossier()
}

// what a point is sending and receiving right now, added up over its connected servers
function pinRate(label: HTMLElement, svs: StatusServer[]) {
  const box = label.querySelector('.sd-pin-rate') as HTMLElement | null
  if (!box) return
  const on = svs.filter(x => x.speed?.up !== undefined || x.speed?.down !== undefined)
  box.hidden = !on.length
  if (!on.length) return
  setText(box.querySelector('.up'), `↑ ${rate(on.reduce((a, x) => a + (x.speed?.up || 0), 0))}`)
  setText(box.querySelector('.down'), `↓ ${rate(on.reduce((a, x) => a + (x.speed?.down || 0), 0))}`)
}

function buildNodes() {
  const layer = app?.querySelector('#sdPins') as HTMLElement | null
  if (!layer) return
  const want: Omit<MapNode, 'el'>[] = []
  const located = mapServers.filter((x) => x.loc)
  if (!zoomCc) {
    const byCc = new Map<string, StatusServer[]>()
    for (const sv of located) byCc.set(sv.cc || '?', [...(byCc.get(sv.cc || '?') || []), sv])
    for (const [cc, list] of byCc) {
      if (list.length === 1) want.push({ key: `s${list[0].id}`, ids: [list[0].id], lat: list[0].loc![0], lon: list[0].loc![1], dx: 0, dy: 0, level: levelOf(list[0]) })
      else
        want.push({
          key: `c${cc}`,
          ids: list.map((x) => x.id),
          lat: list.reduce((a, x) => a + x.loc![0], 0) / list.length,
          lon: list.reduce((a, x) => a + x.loc![1], 0) / list.length,
          dx: 0,
          dy: 0,
          level: worst(list.map(levelOf)),
        })
    }
  } else if (!zoomCity) {
    // the country's servers by city: a cluster where a city holds more than one,
    // a lone server on its city, and the unplaced spread around the centre
    const { byCity, unplaced } = countryLayout(zoomCc)
    for (const [, { spot, list }] of byCity) {
      if (list.length === 1) want.push({ key: `s${list[0].id}`, ids: [list[0].id], lat: spot.lat, lon: spot.lon, dx: 0, dy: 0, level: levelOf(list[0]), cityKey: spot.key, cityName: spot.name })
      else want.push({ key: `t${spot.key}`, ids: list.map((x) => x.id), lat: spot.lat, lon: spot.lon, dx: 0, dy: 0, level: worst(list.map((x) => levelOf(x))), cityKey: spot.key, cityName: spot.name })
    }
    for (const { sv, lat, lon } of unplaced) {
      want.push({ key: `s${sv.id}`, ids: [sv.id], lat, lon, dx: 0, dy: 0, level: levelOf(sv) })
    }
  } else {
    // one city: fan servers out in concentric rings sized to the map so 20+
    // nodes in one city stay legible instead of collapsing onto one 46px circle
    const list = located.filter((x) => x.cc === zoomCc && cityOfServer(x.id, x.name, x.cc)?.key === zoomCity)
    const map = app?.querySelector('.sd-map') as HTMLElement | null
    const maxRx = map ? Math.max(46, Math.min(map.clientWidth * 0.38, 340)) : 140
    const maxRy = map ? Math.max(46, Math.min(map.clientHeight * 0.4, 175)) : 100
    const offsets = cityRingOffsets(list.length, maxRx, maxRy)
    list.forEach((sv, k) => {
      const spot = cityOfServer(sv.id, sv.name, sv.cc)!
      const [dx, dy] = offsets[k]
      want.push({ key: `s${sv.id}`, ids: [sv.id], lat: spot.lat, lon: spot.lon, dx, dy, level: levelOf(sv), cityKey: zoomCity!, cityName: spot.name })
    })
  }
  const keep = new Set(want.map((x) => x.key))
  for (const [k, n] of nodes) {
    if (!keep.has(k)) {
      n.el.remove()
      nodes.delete(k)
      lastSpot.delete(k)
    }
  }
  for (const w of want) {
    let n = nodes.get(w.key)
    if (!n) {
      const cluster = w.key[0] !== 's' // a country's or a city's servers as one point
      const el = h(
        cluster ? 'button.sd-pin.sd-cluster' : 'button.sd-pin',
        { type: 'button' },
        h('i.sd-pin-ring', { 'aria-hidden': 'true' }),
        h('i.sd-pin-core', { 'aria-hidden': 'true' }),
        cluster ? h('b.sd-count', { 'aria-hidden': 'true' }) : null,
        h('i.sd-pin-lead', { 'aria-hidden': 'true', hidden: true }),
        h('span.sd-pin-l', h('b'), h('small'), h('span.sd-pin-rate', h('i.up'), h('i.down'))),
      ) as HTMLButtonElement
      n = { ...w, el }
      const node = n
      const warmCities = () => {
        if (node.key[0] === 'c' && !citiesLoaded()) {
          void loadCities(citiesUrl)
        }
      }
      el.addEventListener('pointerenter', warmCities, { passive: true })
      el.addEventListener('focus', warmCities)
      el.addEventListener('click', (e) => {
        e.stopPropagation()
        if (node.key[0] === 'c') zoomTo(node.key.slice(1))
        else if (node.key[0] === 't') zoomToCity(node.cityKey!, node.cityName || '')
        else openDossier(node.ids[0], el)
      })
      nodes.set(w.key, n)
      layer.append(el)
    }
    Object.assign(n, w)
    const svs = n.ids.map((id) => mapServers.find((x) => x.id === id)!).filter(Boolean)
    const label = n.el.querySelector('.sd-pin-l') as HTMLElement
    n.el.dataset.level = n.level
    if (n.key[0] === 'c') {
      const cc = n.key.slice(1)
      setText(n.el.querySelector('.sd-count'), String(svs.length))
      setText(label.children[0], countryName(cc))
      setText(label.children[1], t('{total} · {on} connected', { total: tCount(svs.length, '{n} server', '{n} servers'), on: svs.filter((x) => x.online).length }))
      pinRate(label, svs)
      n.el.setAttribute('aria-label', t('{country}: {servers}. Zoom in to see each.', { country: countryName(cc), servers: tCount(svs.length, '{n} server', '{n} servers') }))
      n.el.removeAttribute('aria-pressed')
    } else if (n.key[0] === 't') {
      setText(n.el.querySelector('.sd-count'), String(svs.length))
      setText(label.children[0], n.cityName || '')
      setText(label.children[1], t('{total} · {on} connected', { total: tCount(svs.length, '{n} server', '{n} servers'), on: svs.filter((x) => x.online).length }))
      pinRate(label, svs)
      n.el.setAttribute('aria-label', t('{city}: {servers}. Zoom in to see each.', { city: n.cityName || '', servers: tCount(svs.length, '{n} server', '{n} servers') }))
      n.el.removeAttribute('aria-pressed')
    } else {
      const sv = svs[0]
      setText(label.children[0], sv.name)
      setText(label.children[1], n.cityName || placeOf(sv.city, sv.cc))
      pinRate(label, svs)
      n.el.classList.toggle('approx', true)
      n.el.setAttribute('aria-label', t('{name}, {place}: {state}. Show its details.', { name: sv.name, place: placeOf(sv.city, sv.cc) || t('unknown place'), state: stateText(sv, n.level) }))
      n.el.toggleAttribute('aria-pressed', openId === sv.id)
    }
  }
  // where the panel is
  let hub = layer.querySelector('.sd-hub') as HTMLElement | null
  if (mapHub && !hub) {
    hub = h('span.sd-hub', { 'aria-hidden': 'true' }, h('i'), h('small', t('Panel')))
    layer.append(hub)
  } else if (!mapHub) hub?.remove()
  const back = app?.querySelector('.sd-map-back') as HTMLElement | null
  if (back) {
    back.hidden = !zoomCc
    setText(
      back.querySelector('span'),
      zoomCc ? (zoomCity ? t('{city} · back to {country}', { city: zoomCityName, country: countryName(zoomCc) }) : t('{country} · back to the world', { country: countryName(zoomCc) })) : '',
    )
  }
  placeNodes()
}

// positions follow the view, every frame of a zoom
function placeNodes(animating = false) {
  const map = app?.querySelector('.sd-map') as HTMLElement | null
  if (!map) return
  const W = map.clientWidth
  const H = map.clientHeight
  const pt = (n: { lat: number; lon: number; dx?: number; dy?: number }) => ({ x: mapX(n.lon) * W + (n.dx || 0), y: mapY(n.lat) * H + (n.dy || 0) })
  // points of neighbouring countries would sit on each other: each is moved apart just enough.
  // During a zoom the frame budget is tight and the layout barely changes, so the
  // untangling waits for the still frame at the end — measured at 3.4ms for 80
  // pins and 16.9ms for 150, which every animation frame cannot afford.
  const at = new Map<MapNode, { x: number; y: number }>()
  for (const n of nodes.values()) at.set(n, pt(n))
  if (!animating) spread(at)
  for (const [n, p] of at) {
    n.el.style.transform = `translate(${p.x.toFixed(1)}px, ${p.y.toFixed(1)}px)`
    n.el.style.visibility = p.x < -30 || p.x > W + 30 || p.y < -30 || p.y > H + 30 ? 'hidden' : ''
  }
  const hub = map.querySelector('.sd-hub') as HTMLElement | null
  const hp = mapHub ? pt(mapHub) : null
  if (hub && hp) hub.style.transform = `translate(${hp.x.toFixed(1)}px, ${hp.y.toFixed(1)}px)`
  placeLabels(at, W, H, hp, animating)
  // the strands: from the panel to every point, lit while the far end is connected
  const svg = map.querySelector('svg.sd-links') as SVGSVGElement | null
  if (!svg) return
  svg.setAttribute('viewBox', `0 0 ${W} ${H}`)
  const arc = (a: { x: number; y: number }, b: { x: number; y: number }) => {
    const mx = (a.x + b.x) / 2
    const my = (a.y + b.y) / 2 - Math.hypot(b.x - a.x, b.y - a.y) * 0.18
    return `M${a.x.toFixed(1)},${a.y.toFixed(1)} Q${mx.toFixed(1)},${my.toFixed(1)} ${b.x.toFixed(1)},${b.y.toFixed(1)}`
  }
  const list = [...nodes.values()]
  const links = new Map<string, [{ x: number; y: number }, { x: number; y: number }, string]>()
  // zoomed into a country: only its own strands, not those passing through the frame to elsewhere;
  // zoomed into a city: the strands of that city alone
  const shown = zoomCity ? list.filter((n) => n.cityKey === zoomCity) : zoomCc ? list.filter((n) => mapServers.find((x) => x.id === n.ids[0])?.cc === zoomCc) : list
  if (hp) for (const n of shown) links.set(n.key, [hp, at.get(n)!, n.level])
  else if (list.length > 1) {
    // no panel on the map: Prim's MST in O(N^2) so 100+ nodes animate smoothly
    const ps = list.map((n) => at.get(n)!)
    const count = ps.length
    const inTree = new Uint8Array(count)
    const minD = new Float64Array(count).fill(Infinity)
    const parent = new Int32Array(count).fill(-1)
    inTree[0] = 1
    for (let j = 1; j < count; j++) {
      minD[j] = Math.hypot(ps[0].x - ps[j].x, ps[0].y - ps[j].y)
      parent[j] = 0
    }
    for (let step = 1; step < count; step++) {
      let u = -1
      let best = Infinity
      for (let j = 1; j < count; j++) {
        if (!inTree[j] && minD[j] < best) {
          best = minD[j]
          u = j
        }
      }
      if (u === -1) break
      inTree[u] = 1
      const p = parent[u]
      links.set(`${list[p].key}~${list[u].key}`, [ps[p], ps[u], worst([list[p].level, list[u].level])])
      for (let j = 1; j < count; j++) {
        if (inTree[j]) continue
        const d = Math.hypot(ps[u].x - ps[j].x, ps[u].y - ps[j].y)
        if (d < minD[j]) {
          minD[j] = d
          parent[j] = u
        }
      }
    }
  }
  for (const [k, st] of strands) {
    if (links.has(k) && st.base.parentNode === svg) continue
    st.base.remove()
    st.pulse?.remove()
    strands.delete(k)
  }
  for (const [k, [a, b, lv]] of links) {
    let st = strands.get(k)
    if (st && st.lv !== lv) {
      st.base.setAttribute('class', `sd-link ${lv}`)
      if (lv === 'crit' || still()) {
        st.pulse?.remove()
        st.pulse = null
      } else if (!st.pulse) st.base.after((st.pulse = pulse()))
      st.lv = lv
    }
    if (!st) {
      const base = s('path', { class: `sd-link ${lv}` })
      const p = lv === 'crit' || still() ? null : pulse()
      svg.append(base)
      if (p) svg.append(p)
      st = { base, pulse: p, lv }
      strands.set(k, st)
    }
    const d = arc(a, b)
    st.base.setAttribute('d', d)
    st.pulse?.setAttribute('d', d)
  }
}
const pinR = (n: MapNode) => (n.key[0] === 's' ? 14 : 21)

// points closer than their rings allow are pushed apart, a little each round, the bigger ones less
function spread(at: Map<MapNode, { x: number; y: number }>) {
  const list = [...at.entries()]
  // a crowded field settles for a coarser pass: 150 pins stop mattering at full polish
  const rounds = list.length > 60 ? 10 : 24
  for (let round = 0; round < rounds; round++) {
    let moved = false
    for (let i = 0; i < list.length; i++)
      for (let j = i + 1; j < list.length; j++) {
        const [na, a] = list[i]
        const [nb, b] = list[j]
        const need = pinR(na) + pinR(nb) + 6
        let dx = b.x - a.x
        let dy = b.y - a.y
        let d = Math.hypot(dx, dy)
        if (d >= need) continue
        if (d < 0.01) {
          // the same spot: apart along a slant, the same way each time
          dx = Math.cos(j * 2.4)
          dy = Math.sin(j * 2.4)
          d = 1
        }
        const push = (need - d) / 2 + 0.5
        const ux = dx / d
        const uy = dy / d
        a.x -= ux * push
        a.y -= uy * push
        b.x += ux * push
        b.y += uy * push
        moved = true
      }
    if (!moved) break
  }
}

interface Box {
  x0: number
  y0: number
  x1: number
  y1: number
}
const lastSpot = new Map<string, [[number, number], number]>()
const labelSizeCache = new WeakMap<MapNode, { full: [number, number]; name: [number, number] }>()
const LABEL_DIRS_RIGHT: readonly [number, number][] = [
  [1, 0],
  [-1, 0],
  [0.71, 0.71],
  [0.71, -0.71],
  [-0.71, 0.71],
  [-0.71, -0.71],
  [0, 1],
  [0, -1],
]
const LABEL_DIRS_LEFT: readonly [number, number][] = [
  [-1, 0],
  [1, 0],
  [0.71, 0.71],
  [0.71, -0.71],
  [-0.71, 0.71],
  [-0.71, -0.71],
  [0, 1],
  [0, -1],
]
const sameDir = (a: readonly [number, number], b: readonly [number, number]) => a[0] === b[0] && a[1] === b[1]
const hits = (a: Box, b: Box) => a.x0 < b.x1 && b.x0 < a.x1 && a.y0 < b.y1 && b.y0 < a.y1

// every point's words where they cover nothing: the first free place of eight around it (the busiest
// points choose first); where none is free, the name alone; where even that is not, nothing until the
// point is pointed at or chosen
function placeLabels(at: Map<MapNode, { x: number; y: number }>, W: number, H: number, hp: { x: number; y: number } | null, animating = false) {
  const taken: Box[] = []
  for (const [n, p] of at) {
    const r = pinR(n)
    taken.push({ x0: p.x - r, y0: p.y - r, x1: p.x + r, y1: p.y + r })
  }
  if (hp) taken.push({ x0: hp.x - 6, y0: hp.y - 7, x1: hp.x + 48, y1: hp.y + 7 })
  // sizes first, all at once (reused across zoom animation frames to avoid per-frame reflow)
  const size = new Map<MapNode, { full: [number, number]; name: [number, number] }>()
  const needMeasure: MapNode[] = []
  for (const n of at.keys()) {
    const cached = animating ? labelSizeCache.get(n) : undefined
    if (cached) size.set(n, cached)
    else needMeasure.push(n)
  }
  if (needMeasure.length) {
    for (const n of needMeasure) n.el.classList.remove('tight', 'quiet')
    for (const n of needMeasure) {
      const l = n.el.querySelector('.sd-pin-l') as HTMLElement
      const b = l.firstElementChild as HTMLElement
      const measured = { full: [l.offsetWidth, l.offsetHeight] as [number, number], name: [b.offsetWidth, b.offsetHeight] as [number, number] }
      labelSizeCache.set(n, measured)
      size.set(n, measured)
    }
  }
  for (const n of at.keys()) n.el.classList.remove('tight', 'quiet')
  // the chosen point first, then the most servers; by key after that, so updates never reshuffle them
  const weight = (n: MapNode) => (n.el.hasAttribute('aria-pressed') ? 1e6 : 0) + n.ids.length
  const order = [...at.keys()].sort((a, b) => weight(b) - weight(a) || a.key.localeCompare(b.key))
  for (const n of order) {
    const p = at.get(n)!
    const r = pinR(n)
    const l = n.el.querySelector('.sd-pin-l') as HTMLElement
    const sz = size.get(n)!
    if (!sz.full[0]) continue
    const dirs = p.x > W * 0.72 ? LABEL_DIRS_LEFT : LABEL_DIRS_RIGHT
    const spot = (w: number, h: number, [ux, uy]: readonly [number, number], d: number): [number, number, string, number, number, number] => {
      const ax = ux * d
      const ay = uy * d
      const x = ux > 0.3 ? ax : ux < -0.3 ? ax - w : ax - w / 2
      const y = uy > 0.3 ? ay : uy < -0.3 ? ay - h : ay - 7
      return [x, y, ux > 0.3 ? 'right' : ux < -0.3 ? 'left' : 'mid', d, ux, uy]
    }
    // where its words were last time comes first, so they stay put while that place is free
    const was = lastSpot.get(n.key)
    const padX = W < 500 || at.size > 12 ? 5 : 10
    const padY = W < 500 || at.size > 12 ? 3 : 4
    const fit = (w: number, h: number, d: number) => {
      const tries = was && was[1] === d ? [was[0], ...dirs.filter((x) => !sameDir(x, was[0]))] : dirs
      for (const dir of tries) {
        const sp = spot(w, h, dir, d)
        // room around words, more across (side by side, two names would read as one)
        const box = { x0: p.x + sp[0] - padX, y0: p.y + sp[1] - padY, x1: p.x + sp[0] + w + padX, y1: p.y + sp[1] + h + padY }
        if (box.x0 < 0 || box.y0 < 0 || box.x1 > W || box.y1 > H) continue
        if (taken.some((t) => hits(t, box))) continue
        taken.push(box)
        lastSpot.set(n.key, [[dir[0], dir[1]], d])
        return sp
      }
      return null
    }
    const rings = [r + 3, r + 26, r + 52].sort((x, y) => (y === was?.[1] ? 1 : 0) - (x === was?.[1] ? 1 : 0))
    let place: [number, number, string, number, number, number] | null = null
    // In dense views (>12 pins), prefer compact name labels so every server stays readable
    // instead of a few wide throughput blocks crowding neighbours into .quiet.
    if (at.size <= 12) {
      for (const d of rings) if (!place) place = fit(sz.full[0], sz.full[1], d)
    }
    if (!place)
      for (const d of rings)
        if (!place) {
          place = fit(sz.name[0], sz.name[1], d)
          if (place) n.el.classList.add('tight')
        }
    if (!place) {
      n.el.classList.add('quiet')
      // shown on pointing, to the side away from the nearer edge
      place = spot(sz.full[0], sz.full[1], p.x > W * 0.72 ? [-1, 0] : [1, 0], r + 3)
    }
    // further out, a line from the point's ring to its words
    const lead = n.el.querySelector('.sd-pin-lead') as HTMLElement | null
    if (lead) {
      const far = place[3] > r + 3
      lead.hidden = !far
      if (far) {
        lead.style.left = `${(place[4] * r).toFixed(1)}px`
        lead.style.top = `${(place[5] * r).toFixed(1)}px`
        lead.style.width = `${(place[3] - r - 2).toFixed(1)}px`
        lead.style.transform = `rotate(${Math.atan2(place[5], place[4]).toFixed(3)}rad)`
      }
    }
    l.style.left = `${place[0].toFixed(1)}px`
    l.style.top = `${place[1].toFixed(1)}px`
    n.el.dataset.side = place[2]
  }
}

const strands = new Map<string, { base: SVGElement; pulse: SVGElement | null; lv: string }>()
let strandN = 0
// the light running along a strand; each starts at its own point of the run
const pulse = () => s('path', { class: 'sd-link-pulse', pathLength: '100', style: `animation-delay:-${((strandN++ * 1.13) % 3.2).toFixed(2)}s` })

let zoomRaf = 0
let pendingMap: [StatusPayload, Level] | null = null
let pendingCityRefresh = false
function animateView(to: View, done?: () => void) {
  cancelAnimationFrame(zoomRaf)
  zoomRaf = 0
  const from = { ...view }
  const t0 = performance.now()
  const ms = still() ? 0 : 750
  const ease = (x: number) => (x < 0.5 ? 4 * x * x * x : 1 - Math.pow(-2 * x + 2, 3) / 2)
  const tick = () => {
    const k = ms ? Math.min(1, (performance.now() - t0) / ms) : 1
    const e = ease(k)
    view = { lon0: from.lon0 + (to.lon0 - from.lon0) * e, lon1: from.lon1 + (to.lon1 - from.lon1) * e, lat0: from.lat0 + (to.lat0 - from.lat0) * e, lat1: from.lat1 + (to.lat1 - from.lat1) * e }
    drawMap()
    placeNodes(k < 1)
    if (k < 1) {
      zoomRaf = requestAnimationFrame(tick)
      return
    }
    zoomRaf = 0
    done?.()
    if (pendingMap) {
      const [p, lv] = pendingMap
      pendingMap = null
      renderMap(p, lv)
    }
    if (pendingCityRefresh) {
      pendingCityRefresh = false
      refreshCountryAfterCities()
    }
  }
  tick()
}

function cityRingOffsets(count: number, maxRx: number, maxRy: number): [number, number][] {
  if (count <= 1) return [[0, 0]]
  if (count <= 8) {
    const r = Math.min(26 + count * 3.5, Math.min(54, maxRy))
    return Array.from({ length: count }, (_, k) => {
      const a = (k / count) * TAU - Math.PI / 2
      return [Math.cos(a) * r, Math.sin(a) * r]
    })
  }
  // Concentric ellipses sized to the map's aspect ratio: inner capacities 8, 14, 20, ...
  const rings: number[] = []
  let left = count
  for (let cap = 8; left > 0; cap += 6) {
    const take = Math.min(left, cap)
    rings.push(take)
    left -= take
  }
  const stepX = Math.min(110, maxRx / rings.length)
  const stepY = Math.min(58, maxRy / rings.length)
  const out: [number, number][] = []
  rings.forEach((n, ri) => {
    const rx = (ri + 1) * stepX
    const ry = (ri + 1) * stepY
    const phase = (ri % 2) * (Math.PI / n) - Math.PI / 2
    for (let k = 0; k < n; k++) {
      const a = (k / n) * TAU + phase
      out.push([Math.cos(a) * rx, Math.sin(a) * ry])
    }
  })
  return out
}

// Single source of truth for a country's rendered coordinates so buildNodes()
// and countryView() always agree — keeping coastal cities (LA, NYC, Beijing,
// Shanghai, London, Sydney...) inside the viewport instead of clipped out.
function countryLayout(cc: string) {
  const ours = mapServers.filter((x) => x.cc === cc && x.loc)
  const byCity = new Map<string, { spot: CitySpot; list: StatusServer[] }>()
  const rawUnplaced: StatusServer[] = []
  for (const sv of ours) {
    const spot = cityOfServer(sv.id, sv.name, sv.cc)
    if (!spot) {
      rawUnplaced.push(sv)
      continue
    }
    const was = byCity.get(spot.key)
    if (was) was.list.push(sv)
    else byCity.set(spot.key, { spot, list: [sv] })
  }
  rawUnplaced.sort((a, b) => a.id - b.id)
  const unplaced = rawUnplaced.map((sv, i) => {
    const [lat, lon] = scatterAround(sv.loc![0], sv.loc![1], i)
    return { sv, lat, lon }
  })
  const points: [number, number][] = []
  for (const { spot } of byCity.values()) points.push([spot.lat, spot.lon])
  for (const u of unplaced) points.push([u.lat, u.lon])
  return { byCity, unplaced, points }
}

function countryView(cc: string | null = zoomCc): View {
  if (!cc) return homeView()
  const { points } = countryLayout(cc)
  return points.length ? fitView(points, 14, mapAspect()) : homeView()
}

function refreshCountryAfterCities() {
  if (!zoomCc || zoomCity) return
  if (zoomRaf) {
    pendingCityRefresh = true
    return
  }
  pendingCityRefresh = false
  buildNodes()
  animateView(countryView(zoomCc))
}

function zoomTo(cc: string) {
  const list = mapServers.filter((x) => x.cc === cc && x.loc)
  if (!list.length) return
  closeDossier()
  void loadCoast()
  void loadBorders()
  const hadCities = citiesLoaded()
  zoomCc = cc
  zoomCity = null
  zoomCityName = ''
  buildNodes()
  animateView(countryView(cc))
  if (!hadCities) {
    void loadCities(citiesUrl).then((ok) => {
      if (ok && zoomCc === cc && !zoomCity) refreshCountryAfterCities()
    })
  }
  ;(app?.querySelector('.sd-map-back') as HTMLElement | null)?.focus({ preventScroll: true })
}

// the third level: one city of the zoomed country, its servers around its place
function zoomToCity(cityKey: string, name: string) {
  const list = mapServers.filter((x) => x.loc && cityOfServer(x.id, x.name, x.cc)?.key === cityKey)
  if (!list.length) return
  closeDossier()
  zoomCity = cityKey
  zoomCityName = name
  buildNodes()
  const pts = list.map((x) => {
    const s = cityOfServer(x.id, x.name, x.cc)!
    return [s.lat, s.lon] as [number, number]
  })
  animateView(fitView(pts, 0.8, mapAspect()))
  ;(app?.querySelector('.sd-map-back') as HTMLElement | null)?.focus({ preventScroll: true })
}

function zoomOut(quiet = false) {
  if (zoomCity) {
    const city = zoomCity
    zoomCity = null
    zoomCityName = ''
    closeDossier()
    animateView(countryView(), () => {
      buildNodes()
      if (!quiet) nodes.get(`t${city}`)?.el.focus({ preventScroll: true })
    })
    return
  }
  if (!zoomCc) return
  const cc = zoomCc
  zoomCc = null
  closeDossier()
  animateView(homeView(), () => {
    buildNodes()
    if (!quiet) nodes.get(`c${cc}`)?.el.focus({ preventScroll: true })
  })
}

// ---------------------------------------------------------------- a server, opened

let openId: number | null = null
let openFrom: HTMLElement | null = null
interface Dossier {
  root: HTMLElement
  state: HTMLElement
  index: HTMLElement
  name: HTMLElement
  place: HTMLElement
  up: HTMLElement
  down: HTMLElement
  spark: HTMLCanvasElement
  holds: { bar: HTMLElement; val: HTMLElement }[]
  sys: HTMLElement
  bw: HTMLElement
  bwBar: HTMLElement
  bwSub: HTMLElement
  historyNote: HTMLElement
  latency: HTMLElement
  facts: HTMLElement
}
let dos: Dossier | null = null

function buildDossier(): Dossier {
  const up = h('b')
  const down = h('b')
  const spark = h('canvas.sd-dos-spark', { role: 'img', 'aria-label': t('Network throughput over the last hour') }) as HTMLCanvasElement
  const holds = [t('CPU'), t('Memory'), t('Disk')].map((label) => ({ label, bar: h('i'), val: h('b') }))
  const bw = h('b')
  const bwBar = h('i')
  const bwSub = h('small')
  const historyNote = h('p.sd-dos-sys', { role: 'status' })
  const latency = h('p.sd-dos-sys', '—')
  const facts = h('dl.sd-dos-facts')
  const state = h('span.sd-dos-state')
  const index = h('span.sd-dos-index')
  const name = h('h3#sdDosName')
  const place = h('p.sd-dos-place')
  const btn = (cls: string, label: string, on: () => void, kids?: Node | string) => {
    const b = h(`button.${cls}`, { type: 'button', 'aria-label': label, title: label }, kids || '') as HTMLButtonElement
    b.addEventListener('click', on)
    return b
  }
  const root = h(
    'section.sd-dossier',
    { role: 'dialog', 'aria-labelledby': 'sdDosName', hidden: true },
    h(
      'header.sd-dos-top',
      state,
      index,
      h(
        'span.sd-dos-nav',
        btn('sd-dos-prev', t('Previous server'), () => step(-1), '‹'),
        btn('sd-dos-next', t('Next server'), () => step(1), '›'),
        btn('sd-dos-close', t('Close'), () => closeDossier(), '×'),
      ),
    ),
    h('div.sd-dos-head', name, place),
    h('div.sd-dos-sec', h('h4', t('Moving now')), h('div.sd-dos-rates', h('span', h('small', t('Sending')), up), h('span', h('small', t('Receiving')), down))),
    h(
      'div.sd-dos-sec',
      h('h4', t('Load')),
      h(
        'div.sd-dos-holds',
        holds.map((x) => h('div', h('span', h('small', x.label), x.val), h('span.sd-dos-bar', x.bar))),
      ),
      h('p.sd-dos-sys', ''),
    ),
    h('div.sd-dos-sec', h('h4', t('Bandwidth this month')), h('div.sd-dos-bw', bw, h('span.sd-dos-bar', bwBar), bwSub)),
    h('div.sd-dos-sec', h('h4', t('Last hour')), historyNote, spark),
    h('div.sd-dos-sec.sd-dos-lat', h('h4', t('Latency')), latency),
    facts,
  )
  const sys = root.querySelector('.sd-dos-sys') as HTMLElement
  return { root, state, index, name, place, up, down, spark, holds: holds.map((x) => ({ bar: x.bar, val: x.val })), sys, bw, bwBar, bwSub, historyNote, latency, facts }
}

function openDossier(id: number, from: HTMLElement) {
  const wrap = app?.querySelector('.sd-mapwrap') as HTMLElement | null
  if (!wrap) return
  if (!dos) {
    dos = buildDossier()
    wrap.append(dos.root)
  }
  const was = openId
  // opened again while it was closing: it opens anew
  const closing = dos.root.classList.contains('out')
  dos.root.classList.remove('out')
  openId = id
  openFrom = from
  if (dos.root.hidden || closing) {
    dos.root.hidden = false
    dos.root.classList.remove('in')
    void dos.root.offsetWidth
    dos.root.classList.add('in')
  } else if (was !== id) {
    dos.root.classList.remove('swap')
    void dos.root.offsetWidth
    dos.root.classList.add('swap')
  }
  fillDossier() // once it is shown, so the curve has its size
  void loadNodeHistory(id)
  void loadLatency(id)
  for (const n of nodes.values()) if (n.key.startsWith('s')) n.el.toggleAttribute('aria-pressed', n.ids[0] === id)
  ;(dos.root.querySelector('.sd-dos-close') as HTMLElement | null)?.focus({ preventScroll: true })
}

function closeDossier() {
  scrollGuard.clear()
  if (!dos || dos.root.hidden || dos.root.classList.contains('out')) return
  const root = dos.root
  historyRequest?.abort()
  openId = null
  for (const n of nodes.values()) n.el.removeAttribute('aria-pressed')
  const from = openFrom
  openFrom = null
  from?.focus({ preventScroll: true })
  if (still()) {
    root.hidden = true
    return
  }
  root.classList.remove('in', 'swap')
  void root.offsetWidth
  root.classList.add('out')
  const end = (e?: AnimationEvent) => {
    if (e && (e.target !== root || !e.animationName.startsWith('sd-close'))) return
    root.removeEventListener('animationend', end)
    clearTimeout(late)
    if (!root.classList.contains('out')) return
    root.classList.remove('out')
    root.hidden = true
  }
  const late = window.setTimeout(end, 700)
  root.addEventListener('animationend', end)
}

function step(d: number) {
  if (openId == null || !mapServers.length) return
  const i = mapServers.findIndex((x) => x.id === openId)
  const next = mapServers[(i + d + mapServers.length) % mapServers.length]
  const from = nodes.get(`s${next.id}`)?.el || nodes.get(`c${next.cc}`)?.el || (app?.querySelector('.sd-map') as HTMLElement)
  openDossier(next.id, from)
}

function fillDossier() {
  if (!dos || openId == null) return
  const i = mapServers.findIndex((x) => x.id === openId)
  const sv = mapServers[i]
  if (!sv) {
    closeDossier()
    return
  }
  const lv = levelOf(sv)
  dos.root.dataset.level = lv
  setText(dos.state, stateText(sv, lv))
  setText(dos.index, t('{i} of {n}', { i: i + 1, n: mapServers.length }))
  const spot = cityOfServer(sv.id, sv.name, sv.cc)
  setText(dos.name, sv.name)
  setText(dos.place, placeOf(spot?.name || sv.city, sv.cc) || t('No location'))
  setText(dos.up, rate(sv.speed?.up))
  setText(dos.down, rate(sv.speed?.down))
  const vals = [sv.sys?.cpu, sv.sys?.mem, sv.sys?.disk]
  vals.forEach((v, k) => {
    const pct = v == null || !sv.online ? 0 : clamp(v, 0, 100)
    dos!.holds[k].bar.style.width = `${pct}%`
    dos!.holds[k].bar.dataset.level = pct >= 90 ? 'crit' : pct >= 75 ? 'warn' : ''
    setText(dos!.holds[k].val, v == null || !sv.online ? '—' : pctText(v, 0))
  })
  const sysBits = [
    sv.sys?.load ? t('load {v}', { v: sv.sys.load.map((x) => x.toFixed(2)).join(' · ') }) : '',
    sv.sys?.cores ? tCount(sv.sys.cores, '{n} core', '{n} cores') : '',
    sv.sys?.uptime && sv.online ? t('up {dur}', { dur: dur(sv.sys.uptime) }) : '',
  ]
  setText(dos.sys, sv.online ? sysBits.filter(Boolean).join('   ') || t('Waiting for readings…') : t('No reading while it is offline'))
  const b = sv.bandwidth
  if (b && b.limit > 0) {
    const pct = clamp((b.used / b.limit) * 100, 0, 100)
    setText(dos.bw, t('{used} of {total}', { used: bytes(b.used, undefined, b.base), total: bytes(b.limit, undefined, b.base) }))
    dos.bwBar.style.width = `${pct}%`
    dos.bwBar.dataset.level = pct >= 90 ? 'crit' : pct >= 75 ? 'warn' : ''
    setText(dos.bwSub, t('{pct} used', { pct: pctText(pct, 0) }))
  } else {
    const cy = sv.cycle
    setText(dos.bw, cy ? t('{bytes} carried', { bytes: bytes(cy.up + cy.down, undefined, cy.base) }) : t('Not measured'))
    dos.bwBar.style.width = '0%'
    setText(dos.bwSub, cy ? `↑ ${bytes(cy.up, undefined, cy.base)}  ↓ ${bytes(cy.down, undefined, cy.base)}` : '')
  }
  clear(dos.facts)
  const fact = (k: string, v: string) => dos!.facts.append(h('div', h('dt', k), h('dd', v)))
  if (sv.os) fact(t('System'), sv.os)
  if (sv.price !== undefined) {
    const amount = `${sv.price}${sv.currency ? ` ${sv.currency}` : ''}`
    const cycle = sv.billing ? t(sv.billing) : ''
    const priceText = !cycle ? amount : sv.billing === 'once' ? `${amount} · ${cycle}` : `${amount} / ${cycle}`
    fact(t('Price'), priceText)
  }
  if (sv.expires) fact(t('Paid until'), isoLong(sv.expires))
  const pos: [number, number] | undefined = spot ? [spot.lat, spot.lon] : sv.loc
  if (pos)
    fact(
      t('Position'),
      `${Math.abs(pos[0]).toFixed(1)}° ${pos[0] >= 0 ? 'N' : 'S'}  ${Math.abs(pos[1]).toFixed(1)}° ${pos[1] >= 0 ? 'E' : 'W'}${t(' (approximate)')}`,
    )
  dos.facts.hidden = !dos.facts.children.length
}

function drawSpark(c: HTMLCanvasElement, pts: [number, number, number][]) {
  const w = c.clientWidth
  const ht = c.clientHeight
  if (!w || !ht) return
  const dpr = Math.min(window.devicePixelRatio || 1, 2)
  c.width = Math.round(w * dpr)
  c.height = Math.round(ht * dpr)
  const g = c.getContext('2d')
  if (!g) return
  g.setTransform(dpr, 0, 0, dpr, 0, 0)
  g.clearRect(0, 0, w, ht)
  if (pts.length < 2) return
  const t0 = pts[0][0]
  const t1 = pts[pts.length - 1][0]
  const max = Math.max(1, ...pts.map((x) => Math.max(x[1], x[2]))) * 1.12
  const X = (t: number) => ((t - t0) / Math.max(1, t1 - t0)) * w
  const Y = (v: number) => ht - 2 - (v / max) * (ht - 6)
  const line = (k: 1 | 2, col: string, fill: string | null) => {
    g.beginPath()
    pts.forEach((x, i) => (i ? g.lineTo(X(x[0]), Y(x[k])) : g.moveTo(X(x[0]), Y(x[k]))))
    if (fill) {
      g.lineTo(w, ht)
      g.lineTo(0, ht)
      g.closePath()
      g.fillStyle = fill
      g.fill()
      g.beginPath()
      pts.forEach((x, i) => (i ? g.lineTo(X(x[0]), Y(x[k])) : g.moveTo(X(x[0]), Y(x[k]))))
    }
    g.strokeStyle = col
    g.lineWidth = 1.3
    g.stroke()
  }
  line(2, '#7fb0ff', 'rgba(60, 120, 230, .18)')
  line(1, 'rgba(220, 230, 245, .55)', null)
}

// ---------------------------------------------------------------- II. the weather

const hist: Reading[] = []
let historyRequest: AbortController | undefined
let openReadings: Reading[] = []

async function loadNodeHistory(id: number) {
  historyRequest?.abort()
  const controller = new AbortController()
  historyRequest = controller
  openReadings = []
  const panel = dos
  if (!panel) return
  drawSpark(panel.spark, [])
  setText(panel.historyNote, t('Reading the history…'))
  try {
    const readings = await nodeHistory(id, controller.signal)
    if (controller.signal.aborted || openId !== id) return
    openReadings = readings
    drawSpark(panel.spark, readings)
    setText(panel.historyNote, readings.length < 2 ? t('Not enough history yet') : '')
  } catch {
    if (!controller.signal.aborted && openId === id) setText(panel.historyNote, t('History unavailable'))
  }
}

// The probes' latest medians, beside the hour's curve; shares the history request's
// controller so closing the dossier cancels both.
async function loadLatency(id: number) {
  const panel = dos
  const signal = historyRequest?.signal
  if (!panel) return
  setText(panel.latency, '—')
  try {
    const probes: ProbeLatency[] = await nodeLatency(id, signal)
    if (signal?.aborted || openId !== id) return
    setText(panel.latency, probes.length ? probes.map((p) => `${p.name} ${p.ms}ms`).join(' · ') : '—')
  } catch {
    if (!signal?.aborted && openId === id) setText(panel.latency, '—')
  }
}

function record(p: StatusPayload) {
  const t = now()
  if (hist.length && t - hist[hist.length - 1][0] < 4) return
  const measured = p.servers.some(x => x.speed?.up !== undefined || x.speed?.down !== undefined)
  if (measured) hist.push([t, sumRate(p, 'up') ?? 0, sumRate(p, 'down') ?? 0])
  while (hist.length && hist[0][0] < t - 1800) hist.shift()
}

function renderReadouts(p: StatusPayload) {
  const box = app?.querySelector('#sdReadouts') as HTMLElement | null
  if (!box) return
  const up = sumRate(p, 'up')
  const dn = sumRate(p, 'down')
  const peak = hist.length ? hist.reduce((a, x) => Math.max(a, x[1] + x[2]), (up ?? 0) + (dn ?? 0)) : undefined
  const fig = (k: string, v: string) => h('div', h('dt', k), h('dd', v))
  clear(box).append(fig(t('Sending now'), rate(up)), fig(t('Receiving now'), rate(dn)), fig(t('Peak, 30 minutes'), rate(peak)), fig(t('Carried today'), bytes(p.totals.today)))
}

function drawRidge() {
  const c = app?.querySelector('#sdRidge') as HTMLCanvasElement | null
  if (!c) return
  const box = c.parentElement as HTMLElement
  const w = box.clientWidth
  const ht = box.clientHeight
  if (!w || !ht) return
  const dpr = Math.min(window.devicePixelRatio || 1, 2)
  c.width = Math.round(w * dpr)
  c.height = Math.round(ht * dpr)
  const g = c.getContext('2d')
  if (!g) return
  g.setTransform(dpr, 0, 0, dpr, 0, 0)
  g.clearRect(0, 0, w, ht)
  const note = app?.querySelector('#sdRidgeNote') as HTMLElement | null
  if (note) note.hidden = hist.length > 1
  if (hist.length < 2) return
  const t1 = hist[hist.length - 1][0]
  const t0 = Math.min(hist[0][0], t1 - 60)
  const max = Math.max(1, ...hist.map((x) => Math.max(x[1], x[2]))) * 1.15
  const X = (t: number) => ((t - t0) / (t1 - t0)) * w
  const Y = (v: number) => ht - 26 - (v / max) * (ht - 50)
  // the far ridge: data sent; the near one: data received
  const ridge = (k: 1 | 2, fillTop: string, fillLow: string, line: string, glow: boolean) => {
    g.beginPath()
    g.moveTo(0, ht)
    hist.forEach((x, i) => {
      const px = X(x[0])
      const py = Y(x[k])
      if (i === 0) g.lineTo(px, py)
      else {
        const prev = hist[i - 1]
        const cx = (X(prev[0]) + px) / 2
        g.bezierCurveTo(cx, Y(prev[k]), cx, py, px, py)
      }
    })
    g.lineTo(w, ht)
    g.closePath()
    const gr = g.createLinearGradient(0, 0, 0, ht)
    gr.addColorStop(0, fillTop)
    gr.addColorStop(1, fillLow)
    g.fillStyle = gr
    g.fill()
    g.beginPath()
    hist.forEach((x, i) => {
      const px = X(x[0])
      const py = Y(x[k])
      if (i === 0) g.moveTo(px, py)
      else {
        const prev = hist[i - 1]
        const cx = (X(prev[0]) + px) / 2
        g.bezierCurveTo(cx, Y(prev[k]), cx, py, px, py)
      }
    })
    g.save()
    if (glow) {
      g.shadowColor = 'rgba(90, 150, 255, .85)'
      g.shadowBlur = 10
    }
    g.strokeStyle = line
    g.lineWidth = glow ? 1.6 : 1
    g.stroke()
    g.restore()
  }
  ridge(1, 'rgba(150, 162, 160, .30)', 'rgba(60, 68, 66, .10)', 'rgba(205, 214, 212, .55)', false)
  ridge(2, 'rgba(60, 120, 230, .34)', 'rgba(8, 14, 26, .85)', '#8fbaff', true)
  // the time along the bottom, and the top of the scale
  g.fillStyle = 'rgba(236, 232, 223, .55)'
  g.font = '500 10px "Avenir Next", "Helvetica Neue", system-ui, sans-serif'
  g.textBaseline = 'bottom'
  g.fillText(hm(t0), 2, ht - 4)
  const r = hm(t1)
  g.fillText(r, w - g.measureText(r).width - 2, ht - 4)
  g.textBaseline = 'top'
  g.fillText(rate(max / 1.15), 2, 4)
}

// ---------------------------------------------------------------- III. the log

const HAND =
  'M12 21c-3.6 0-6.4-2.6-6.4-6.2 0-1.5.5-2.6 1.1-3.6L5.2 6.6a1.2 1.2 0 0 1 2.2-.8l1.5 3.9.4-6.3a1.2 1.2 0 0 1 2.4 0l.3 6 .9-6.6a1.2 1.2 0 0 1 2.3.4l-.5 6.6 1.6-4.8a1.2 1.2 0 0 1 2.2.9l-1.7 6.4c-.1.4-.1.8-.1 1.2C16.7 18.1 15.5 21 12 21z'

function renderLog(p: StatusPayload) {
  const trail = app?.querySelector('#sdTrail') as HTMLElement | null
  if (!trail) return
  const names = new Map(p.servers.map(x => [x.id, x.name]))
  clear(trail)
  if (!p.events.length) trail.append(h('li.sd-quiet', t('No status changes observed yet.')))
  for (const e of p.events.slice(0, 14)) {
    const offline = e.kind === 'offline'
    trail.append(h('li', { 'data-kind': e.kind },
      h('time', { datetime: new Date(e.t * 1000).toISOString() }, h('b', hm(e.t)), h('small', dayLabel(e.t))),
      offline ? s('svg', { class: 'sd-mark-hand', viewBox: '0 0 24 24', 'aria-hidden': 'true' }, s('path', { d: HAND })) : h('i.sd-mark-knot', { 'aria-hidden': 'true' }),
      h('div', h('b', t(offline ? '{name} went offline' : '{name} came back', { name: names.get(e.server_id) || t('A server') }))),
    ))
  }
}

// ---------------------------------------------------------------- IV. the servers

const srvHay = (sv: StatusServer) => [sv.name, sv.city, countryName(sv.cc), sv.group].join(' ').toLowerCase()

// The chapter's list: filtered, sorted and grouped by the bar's choices. Cards
// are kept and updated in place by node id, so the two-second snapshot refresh
// never flickers; the compact list view is rebuilt, its rows being cheap.
function renderServers(p: StatusPayload | null) {
  const box = app?.querySelector('#sdSrv') as HTMLElement | null
  if (!box) return
  if (!p) {
    srvNodes.clear()
    srvRows.clear()
    clear(box).append(h('p.sd-quiet', t('Reading the network…')))
    return
  }
  // the group choices follow the data; a choice still present is kept
  const sel = app?.querySelector('#sdSrvGroup') as HTMLSelectElement | null
  const groups = [...new Set(p.servers.map((x) => x.group).filter((g): g is string => !!g))].sort((a, b) => a.localeCompare(b))
  if (sel) {
    const key = `|${groups.join('|')}`
    if (sel.dataset.key !== key) {
      sel.dataset.key = key
      const was = srv.group
      clear(sel).append(h('option', { value: '' }, t('All groups')), ...groups.map((g) => h('option', { value: g }, g)))
      sel.value = groups.includes(was) ? was : ''
      srv.group = sel.value
    } else if (sel.value !== srv.group) {
      sel.value = srv.group
    }
  }
  const stateSel = app?.querySelector('#sdSrvState') as HTMLSelectElement | null
  if (stateSel && stateSel.value !== srv.state) stateSel.value = srv.state
  const sortSel = app?.querySelector('#sdSrvSort') as HTMLSelectElement | null
  if (sortSel && sortSel.value !== srv.sort) sortSel.value = srv.sort
  let list = p.servers.filter((x) => !srv.q || srvHay(x).includes(srv.q.toLowerCase()))
  if (srv.group) list = list.filter((x) => x.group === srv.group)
  if (srv.state === 'online') list = list.filter((x) => x.online)
  else if (srv.state === 'offline') list = list.filter((x) => !x.online)
  list.sort(srv.sort === 'status' ? (a, b) => Number(b.online) - Number(a.online) || a.name.localeCompare(b.name) : (a, b) => a.name.localeCompare(b.name))
  if (!list.length) {
    srvNodes.clear()
    srvRows.clear()
    clear(box).append(h('p.sd-quiet', t('No servers match.')))
    return
  }
  if (srv.view === 'list') {
    for (const el of srvNodes.values()) el.remove()
    let wrap = box.querySelector('.sd-srv-list') as HTMLElement | null
    if (!wrap) {
      wrap = h('div.sd-srv-list', h('div.sd-srv-row.sd-srv-head', h('b', t('Name')), h('b', t('Region')), h('b', t('Status')), h('b', 'CPU'), h('b', 'MEM'), h('b', 'DISK'), h('b', t('Throughput')))) as HTMLElement
      clear(box).append(wrap)
    }
    layoutSrv(wrap, list, (x) => x.id, srvRows, makeSrvRow, fillSrvRow)
    return
  }
  for (const el of srvRows.values()) el.remove()
  box.querySelector('.sd-srv-list')?.remove()
  layoutSrv(box, list, (x) => x.id, srvNodes, makeSrvCard, fillSrvCard)
}

// Rows or cards in the sorted order, the elements reused by node id: the
// two-second snapshot refresh costs text and width updates, never a rebuild —
// measured at ~1200 nodes rebuilt per refresh for a 150-row list otherwise.
function makeSrvCard(sv: StatusServer) {
  const el = h('button.sd-srv-card', { type: 'button' }) as HTMLElement
  el.dataset.id = String(sv.id)
  el.addEventListener('click', () => focusServer(sv.id))
  return el
}

function makeSrvRow(sv: StatusServer) {
  const el = h('div.sd-srv-row', { role: 'button', tabindex: '0', onclick: () => focusServer(sv.id) },
    h('b'), h('span'), h('span.sd-srv-state'), h('span'), h('span'), h('span'), h('span')) as HTMLElement
  el.dataset.id = String(sv.id)
  return el
}

function fillSrvRow(el: HTMLElement, sv: StatusServer) {
  const lv = levelOf(sv)
  el.classList.toggle('crit', lv === 'crit')
  const cell = (v?: number) => (v == null || !sv.online ? '—' : `${Math.round(v)}%`)
  const cells = el.children
  setText(cells[0] as HTMLElement, sv.name)
  setText(cells[1] as HTMLElement, placeOf(sv.city, sv.cc) || countryName(sv.cc))
  setText(cells[2] as HTMLElement, stateText(sv, lv))
  setText(cells[3] as HTMLElement, cell(sv.sys?.cpu))
  setText(cells[4] as HTMLElement, cell(sv.sys?.mem))
  setText(cells[5] as HTMLElement, cell(sv.sys?.disk))
  setText(cells[6] as HTMLElement, `${rate0(sv.speed?.up)} / ${rate0(sv.speed?.down)}`)
}

function fillSrvCard(el: HTMLElement, sv: StatusServer) {
  const lv = levelOf(sv)
  if (el.dataset.level !== lv) {
    el.dataset.level = lv
    el.setAttribute('aria-label', t('{name}, {place}: {state}.', { name: sv.name, place: placeOf(sv.city, sv.cc) || t('unknown place'), state: stateText(sv, lv) }))
    el.replaceChildren(
      h('div.sd-srv-top', h('b', sv.name), h('i', { 'aria-hidden': 'true' })),
      h('small', placeOf(sv.city, sv.cc) || countryName(sv.cc)),
      h('span.sd-srv-bars', [t('CPU'), t('Memory'), t('Disk')].map((label, i) => h('span.sd-srv-bar', { title: label }, h('i')))),
      h('span.sd-srv-rate', h('i.up'), h('i.down')),
    )
  }
  const vals = [sv.sys?.cpu, sv.sys?.mem, sv.sys?.disk]
  el.querySelectorAll('.sd-srv-bar i').forEach((bar, i) => {
    const v = vals[i]
    const pct = v == null || !sv.online ? 0 : clamp(v, 0, 100)
    const elBar = bar as HTMLElement
    const nextW = `${Math.round(pct)}%`
    if (elBar.style.width !== nextW) elBar.style.width = nextW
    const nextLv = pct >= 90 ? 'crit' : pct >= 75 ? 'warn' : ''
    if (elBar.dataset.level !== nextLv) elBar.dataset.level = nextLv
  })
  const rate = el.querySelector('.sd-srv-rate') as HTMLElement
  setText(rate.querySelector('.up'), `↑ ${rate0(sv.speed?.up)}`)
  setText(rate.querySelector('.down'), `↓ ${rate0(sv.speed?.down)}`)
}

const rate0 = (v?: number) => (v === undefined ? '—' : rate(v))


// From the servers chapter to the node on the map: into its country, with the
// node's dossier open beside it.
function focusServer(id: number) {
  const sv = mapServers.find((x) => x.id === id)
  const mapCh = document.getElementById('sdMapCh')
  if (!sv || !mapCh) return
  if (mapDirty && last) {
    mapDirty = false
    renderMap(last, warnLevel)
  }
  if (sv.loc && zoomCc !== sv.cc) zoomTo(sv.cc)
  const smooth = !still()
  if (smooth && !mapInView()) scrollGuard.begin()
  mapCh.scrollIntoView({ behavior: smooth ? 'smooth' : 'auto', block: 'start' })
  const from = nodes.get(`s${sv.id}`)?.el || (app?.querySelector('.sd-map') as HTMLElement | null)
  if (from) openDossier(sv.id, from)
}
