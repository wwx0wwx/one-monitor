// City-level placement. The map knows each country's centre alone; a server's
// own city is guessed from its name against a bundled city list (GeoNames,
// names in their CJK and English spellings), and a server the list cannot
// place is spread around its country's centre on a fixed spiral.

import { currentLang, type Lang } from '../../i18n.ts'

export interface CitySpot {
  key: string
  name: string
  lat: number
  lon: number
}

interface CityEntry {
  en: string
  zh: string[]
  lat: number
  lon: number
}

const KANA_OR_HANGUL = /[\u3040-\u30ff\uac00-\ud7af]/

let byCountry: Map<string, CityEntry[]> | null = null
let loading: Promise<boolean> | null = null

export function citiesLoaded(): boolean {
  return byCountry !== null
}

export async function loadCities(url = '/status/cities.json'): Promise<boolean> {
  if (byCountry) return true
  if (loading) return loading
  loading = (async () => {
    try {
      const r = await fetch(url)
      if (!r.ok) return false
      const d = (await r.json()) as { kind?: string; countries?: Record<string, unknown> }
      if (d.kind !== 'cities' || !d.countries) return false
      const m = new Map<string, CityEntry[]>()
      for (const [cc, raw] of Object.entries(d.countries)) {
        if (!Array.isArray(raw)) continue
        const list: CityEntry[] = []
        // compact rows: [en, zh?, lat, lon] — the zh array present only when the
        // city has a CJK spelling, so the numbers shift along when it is absent
        for (const c of raw) {
          if (!Array.isArray(c) || typeof c[0] !== 'string' || !c[0]) continue
          const zh = Array.isArray(c[1]) ? c[1].filter((x): x is string => typeof x === 'string') : []
          const at = zh.length ? 2 : 1
          const lat = Number(c[at])
          const lon = Number(c[at + 1])
          if (!Number.isFinite(lat) || !Number.isFinite(lon)) continue
          list.push({ en: c[0], zh, lat, lon })
        }
        if (list.length) m.set(cc, list)
      }
      byCountry = m
      cache.clear()
      return true
    } catch {
      /* servers fall back to their country's centre; next attempt may retry */
      return false
    } finally {
      loading = null
    }
  })()
  return loading
}

// ASCII word-boundary match so a 3-letter city like "Ota" never matches "total"
// while still matching "jp-ota-01", "Tokyo01" or "Los Angeles-02".
function containsAsciiWord(hay: string, needle: string): boolean {
  let idx = hay.indexOf(needle)
  while (idx !== -1) {
    const before = idx > 0 ? hay.charCodeAt(idx - 1) : 0
    const after = idx + needle.length < hay.length ? hay.charCodeAt(idx + needle.length) : 0
    const beforeLetter = before >= 97 && before <= 122
    const afterLetter = after >= 97 && after <= 122
    if (!beforeLetter && !afterLetter) return true
    idx = hay.indexOf(needle, idx + 1)
  }
  return false
}

function displayCityName(entry: CityEntry, lang: Lang): string {
  if (lang === 'en') return entry.en
  const han = entry.zh.find((z) => !KANA_OR_HANGUL.test(z))
  return han || entry.en
}

// The city in the server's own country whose CJK or English name appears in the
// server's name, the longest name winning so 洛杉矶 beats 杉矶.
const cache = new Map<number, { cc: string; name: string; lang: Lang; spot: CitySpot | null }>()

export function cityOfServer(id: number, name: string, cc: string): CitySpot | null {
  // Never cache before cities.json arrives: zooming early would otherwise lock
  // every server in that country to null for the rest of the session.
  if (!byCountry) return null
  const lang = currentLang()
  const was = cache.get(id)
  if (was && was.cc === cc && was.name === name && was.lang === lang) return was.spot
  const list = byCountry.get(cc)
  let spot: CitySpot | null = null
  if (list) {
    const hayEn = name.toLowerCase()
    let best: { entry: CityEntry; len: number } | null = null
    for (const c of list) {
      let n = 0
      for (const zh of c.zh) if (zh.length >= 2 && name.includes(zh)) n = Math.max(n, zh.length)
      const en = c.en.toLowerCase()
      if (en.length >= 3 && containsAsciiWord(hayEn, en)) n = Math.max(n, en.length)
      if (n && (!best || n > best.len)) best = { entry: c, len: n }
    }
    if (best) spot = { key: `${cc}:${best.entry.en}`, name: displayCityName(best.entry, lang), lat: best.entry.lat, lon: best.entry.lon }
  }
  cache.set(id, { cc, name, lang, spot })
  return spot
}

// A server the city list could not place, spread around its country's centre:
// the same server always lands on the same spot of the spiral.
export function scatterAround(lat: number, lon: number, index: number): [number, number] {
  const a = index * 2.399963229728653 // the golden angle
  const r = 0.9 * Math.sqrt(index + 0.5)
  return [lat + Math.sin(a) * r * 0.7, lon + Math.cos(a) * r]
}
