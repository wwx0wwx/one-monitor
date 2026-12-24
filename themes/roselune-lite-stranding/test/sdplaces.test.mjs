// City placement tests. The cities file is fetched like the browser would, so
// these also cover its compact [en, zh?, lat, lon] rows. Order matters: the
// first two cases run before the list has loaded, the rest share one load.
//
// Run through esbuild first (npm test does this): the sources are TypeScript,
// and the runner should not depend on the Node build knowing the dialect.
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import { setLang } from '../src/i18n.ts'
import { cityOfServer, loadCities, scatterAround } from '../src/themes/stranding/sdplaces.ts'

let failFetchOnce = true
globalThis.fetch = async (url) => {
  if (failFetchOnce) {
    failFetchOnce = false
    return { ok: false, status: 502, json: async () => ({}) }
  }
  const file = readFileSync(join(process.cwd(), 'src', 'assets', new URL(url, 'http://x').pathname))
  return { ok: true, json: async () => JSON.parse(file) }
}

test('without the city list every server is left at its country\'s centre without poisoning the cache', async () => {
  assert.equal(cityOfServer(1, '东京-01', 'JP'), null)
  // A transient fetch failure must allow a subsequent retry.
  assert.equal(await loadCities(), false)
  assert.equal(await loadCities(), true)
  // Re-querying the EXACT same id + name now resolves its city.
  assert.equal(cityOfServer(1, '东京-01', 'JP')?.key, 'JP:Tokyo')
})

test('matching by any of a city\'s CJK or English spellings', async () => {
  await setLang('zh-Hans')
  const cases = [
    [1, '洛杉矶-主力机', 'US', 'US:Los Angeles', '洛杉矶'],
    [2, 'Los Angeles-02', 'US', 'US:Los Angeles', '洛杉矶'],
    [3, '聖荷西-边缘', 'US', 'US:San Jose', '圣何塞'],
    [4, '圣何塞-边缘', 'US', 'US:San Jose', '圣何塞'],
    [6, '东京-01', 'JP', 'JP:Tokyo', '东京'],
    [7, '東京-02', 'JP', 'JP:Tokyo', '东京'],
    [9, '法兰克福-01', 'DE', 'DE:Frankfurt am Main', '法兰克福'],
    [10, '首尔-01', 'KR', 'KR:Seoul', '首尔'],
    [11, '纽约-01', 'US', 'US:New York City', '纽约'],
    [12, '深圳-01', 'CN', 'CN:Shenzhen', '深圳'],
  ]
  for (const [id, name, cc, key, label] of cases) {
    const spot = cityOfServer(id, name, cc)
    assert.equal(spot?.key, key, name)
    assert.equal(spot?.name, label, `${name} zh-Hans label`)
  }
})

test('English locale shows English city names rather than CJK', async () => {
  await setLang('en')
  assert.equal(cityOfServer(10, '首尔-01', 'KR')?.name, 'Seoul')
  assert.equal(cityOfServer(6, '东京-01', 'JP')?.name, 'Tokyo')
  await setLang('zh-Hans')
})

test('ASCII city names respect word boundaries so substrings never false-match', () => {
  // "total" contains "ota" (JP:Ota) but must not match as a city
  assert.equal(cityOfServer(20, 'jp-total-01', 'JP'), null)
  assert.equal(cityOfServer(21, 'jp-ota-01', 'JP')?.key, 'JP:Ota')
  assert.equal(cityOfServer(22, 'tokyo01', 'JP')?.key, 'JP:Tokyo')
})

test('cache respects country code updates for the same server id and name', () => {
  assert.equal(cityOfServer(30, '东京-01', ''), null)
  assert.equal(cityOfServer(30, '东京-01', 'JP')?.key, 'JP:Tokyo')
  assert.equal(cityOfServer(30, '东京-01', 'US'), null)
})

test('a name no city of that country contains places the server nowhere', () => {
  assert.equal(cityOfServer(5, 'sv-01', 'US'), null)
  // the same name under another country's cities finds nothing either
  assert.equal(cityOfServer(5, '洛杉矶-主力机', 'JP'), null)
})

test('a name with another city in it still matches its own', () => {
  assert.equal(cityOfServer(8, '东京-经洛杉矶中转', 'JP')?.key, 'JP:Tokyo')
})

test('the unplaced spread is deterministic', () => {
  assert.deepEqual(scatterAround(35.6, 139.7, 3), scatterAround(35.6, 139.7, 3))
})
