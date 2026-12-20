// City-level placement. The map knows each country's centre alone; a server's
// own city is guessed from its name against a bundled city list (GeoNames,
// names in their CJK and English spellings), and a server the list cannot
// place is spread around its country's centre on a fixed spiral.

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

let byCountry: Map<string, CityEntry[]> | null = null
let asked = false

export async function loadCities(): Promise<void> {
  if (byCountry || asked) return
  asked = true
  try {
    const r = await fetch('/status/cities.json')
    if (!r.ok) return
    const d = (await r.json()) as { kind?: string; countries?: Record<string, unknown> }
    if (d.kind !== 'cities' || !d.countries) return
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
  } catch {
    /* servers fall back to their country's centre */
  }
}

// The city in the server's own country whose CJK or English name appears in the
// server's name, the longest name winning so 洛杉矶 beats 杉矶.
const cache = new Map<number, { name: string; spot: CitySpot | null }>()

export function cityOfServer(id: number, name: string, cc: string): CitySpot | null {
  const was = cache.get(id)
  if (was && was.name === name) return was.spot
  const list = byCountry?.get(cc)
  let spot: CitySpot | null = null
  if (list) {
    const hayEn = name.toLowerCase()
    let best: { entry: CityEntry; len: number } | null = null
    for (const c of list) {
      let n = 0
      for (const zh of c.zh) if (zh.length >= 2 && name.includes(zh)) n = Math.max(n, zh.length)
      const en = c.en.toLowerCase()
      if (en.length >= 3 && hayEn.includes(en)) n = Math.max(n, en.length)
      if (n && (!best || n > best.len)) best = { entry: c, len: n }
    }
    if (best) spot = { key: `${cc}:${best.entry.en}`, name: best.entry.zh[0] || best.entry.en, lat: best.entry.lat, lon: best.entry.lon }
  }
  cache.set(id, { name, spot })
  return spot
}

// A server the city list could not place, spread around its country's centre:
// the same server always lands on the same spot of the spiral.
export function scatterAround(lat: number, lon: number, index: number): [number, number] {
  const a = index * 2.399963229728653 // the golden angle
  const r = 0.9 * Math.sqrt(index + 0.5)
  return [lat + Math.sin(a) * r * 0.7, lon + Math.cos(a) * r]
}
