// The Stranding look's music: one Audio element over a playlist of direct
// URLs, started from a HUD button. Browsers refuse to play before the page
// has been touched, so an autostart request waits for the first pointerdown.

import { t } from '../../i18n'

export interface BgmOptions {
  urls: string[]
  shuffle: boolean
  volume: number // 0..100
  autostart: boolean
}

let audio: HTMLAudioElement | null = null
let opts: BgmOptions = { urls: [], shuffle: false, volume: 60, autostart: false }
let playing = false
// how many tracks in a row refused to load; the button gives up past the whole list
let failures = 0
// the button is rebuilt with the page; the element lives on
let buttons: HTMLElement[] = []

const attach = (b: HTMLElement) => {
  buttons.push(b)
  sync(b)
}

const sync = (b: HTMLElement) => {
  b.hidden = !opts.urls.length
  b.setAttribute('aria-label', playing ? t('Pause the music') : t('Play the music'))
  b.classList.toggle('on', playing)
}

const syncAll = () => {
  buttons = buttons.filter((b) => b.isConnected)
  for (const b of buttons) sync(b)
}

const pick = (): number => {
  const was = audio ? Number(audio.dataset.at ?? -1) : -1
  if (!opts.shuffle || opts.urls.length < 2) return was + 1 >= opts.urls.length ? 0 : was + 1
  let n = Math.floor(Math.random() * opts.urls.length)
  if (n === was) n = (n + 1) % opts.urls.length
  return n
}

const ensure = () => {
  if (audio) return audio
  audio = new Audio()
  audio.preload = 'none'
  audio.volume = Math.min(1, Math.max(0, opts.volume / 100))
  audio.addEventListener('ended', () => void step())
  audio.addEventListener('error', () => void step())
  return audio
}

const step = async () => {
  if (!opts.urls.length) return
  if (failures >= opts.urls.length) {
    // every track refused to load: stop trying, take the button away
    stop()
    buttons.forEach((b) => (b.hidden = true))
    return
  }
  const a = ensure()
  const at = pick()
  a.dataset.at = String(at)
  a.src = opts.urls[at]
  try {
    await a.play()
    failures = 0
    playing = true
  } catch {
    // NotAllowedError before any click, or the file refused: only the latter
    // counts against the track, and either way the button still offers a try.
    failures++
    playing = false
  }
  syncAll()
}

const stop = () => {
  audio?.pause()
  playing = false
  syncAll()
}

export function toggleBgm() {
  if (playing) {
    stop()
    return
  }
  failures = 0
  void step()
}

// A fresh playlist from the theme settings; stops whatever was playing and
// takes the button away entirely when no URL is configured.
export function applyBgm(next: BgmOptions | null) {
  opts = next ?? { urls: [], shuffle: false, volume: 60, autostart: false }
  failures = 0
  if (audio) {
    audio.pause()
    audio.removeAttribute('src')
  }
  playing = false
  if (audio) audio.volume = Math.min(1, Math.max(0, opts.volume / 100))
  if (opts.urls.length && opts.autostart) {
    // the browser will refuse until the page has been touched; retry on the first pointerdown
    void step().then(() => {
      if (!playing) {
        const retry = () => {
          window.removeEventListener('pointerdown', retry)
          if (opts.autostart && !playing && opts.urls.length) void step()
        }
        window.addEventListener('pointerdown', retry)
      }
    })
  }
  syncAll()
}

// The HUD button; the element it toggles is shared by every copy of the button
export function bgmButton(): HTMLElement {
  const b = document.createElement('button')
  b.type = 'button'
  b.className = 'pill-btn sd-bgm'
  b.textContent = '♪'
  b.addEventListener('click', toggleBgm)
  attach(b)
  return b
}
