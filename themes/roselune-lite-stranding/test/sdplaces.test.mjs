// City placement tests. The cities file is fetched like the browser would, so
// these also cover its compact [en, zh?, lat, lon] rows. Order matters: the
// first case runs before the list has loaded, the rest share one load.
//
// Run through esbuild first (npm test does this): the sources are TypeScript,
// and the runner should not depend on the Node build knowing the dialect.
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import { cityOfServer, loadCities, scatterAround } from '../src/themes/stranding/sdplaces.ts'

globalThis.fetch = async (url) => {
  const file = readFileSync(join(process.cwd(), 'public', new URL(url, 'http://x').pathname))
  return { ok: true, json: async () => JSON.parse(file) }
}

test('without the city list every server is left at its country\'s centre', () => {
  assert.equal(cityOfServer(1, '东京-01', 'JP'), null)
})

test('matching by any of a city\'s CJK or English spellings', async () => {
  await loadCities()
  const cases = [
    [1, '洛杉矶-主力机', 'US', 'US:Los Angeles'],
    [2, 'Los Angeles-02', 'US', 'US:Los Angeles'],
    [3, '聖荷西-边缘', 'US', 'US:San Jose'],
    [4, '圣何塞-边缘', 'US', 'US:San Jose'],
    [6, '东京-01', 'JP', 'JP:Tokyo'],
    [7, '東京-02', 'JP', 'JP:Tokyo'],
    [9, '法兰克福-01', 'DE', 'DE:Frankfurt am Main'],
  ]
  for (const [id, name, cc, key] of cases) {
    assert.equal(cityOfServer(id, name, cc)?.key, key, name)
  }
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
