#!/usr/bin/env node
// Adds a Simplified-Chinese spelling to each city's CJK names when only the
// Traditional one is listed (聖荷西 -> 圣荷西), so a server named 圣何塞-边缘
// still finds its city. Run after make-map-data.py, then re-run the build.
//
//   npm install opencc-js   # somewhere require() can find it, e.g. NODE_PATH
//   node scripts/add-simplified-names.mjs public/status/cities.json
import { readFileSync, writeFileSync } from 'node:fs'
import { createRequire } from 'node:module'
const require = createRequire(process.env.NODE_PATH ? process.env.NODE_PATH + '/' : import.meta.url)
const OpenCC = require('opencc-js')
const conv = OpenCC.Converter({ from: 't', to: 'cn' })

const file = process.argv[2]
const data = JSON.parse(readFileSync(file, 'utf8'))
let added = 0
for (const cities of Object.values(data.countries)) {
  for (const city of cities) {
    // compact rows: [en, zh?, lat, lon]; rows without a zh array get one
    const zhAt = Array.isArray(city[1]) ? 1 : -1
    const zh = zhAt === 1 ? city[1] : []
    const extra = []
    for (const name of zh) {
      const simple = conv(name)
      if (simple !== name && !zh.includes(simple) && !extra.includes(simple)) extra.push(simple)
    }
    if (extra.length) {
      const merged = [...zh, ...extra].slice(0, 8)
      if (zhAt === 1) city[1] = merged
      else city.splice(1, 0, merged)
      added += extra.length
    }
  }
}
writeFileSync(file, JSON.stringify(data))
console.log(`${added} simplified spellings added, ${(require('node:fs')).statSync(file).size >> 10} KiB`)
