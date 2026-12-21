import { test } from 'node:test'
import assert from 'node:assert/strict'
import { adaptSnapshot, countryPosition, nodeLatency } from '../src/monitor.ts'

test('countryPosition places mainland centroids accurately', () => {
  const fr = countryPosition('FR')
  assert.ok(fr && fr[0] > 42 && fr[0] < 51 && fr[1] > -5 && fr[1] < 9, `FR centroid ${fr}`)
  const au = countryPosition('AU')
  assert.ok(au && au[0] < -20 && au[0] > -35 && au[1] > 125 && au[1] < 145, `AU centroid ${au}`)
  const br = countryPosition('BR')
  assert.ok(br && br[0] > -22 && br[0] < -5 && br[1] > -60 && br[1] < -40, `BR centroid ${br}`)
})

test('adaptSnapshot shows private nodes to signed-in admin and hides them for visitors', () => {
  const rawNodes = [
    { id: 1, name: 'pub', country: 'JP', public: true, online: true, price: 0, currency: 'USD', billing_cycle: 'monthly' },
    { id: 2, name: 'priv', country: 'SG', public: false, online: true, price: 15, currency: 'USD', billing_cycle: 'quarterly' },
  ]
  const visitor = adaptSnapshot({ admin: false, nodes: rawNodes }, 1000)
  assert.deepEqual(visitor.servers.map((s) => s.name), ['pub'])
  assert.equal(visitor.servers[0].price, undefined, 'default unpriced price=0 must not show as 0 USD')

  const admin = adaptSnapshot({ admin: true, nodes: rawNodes }, 1000)
  assert.deepEqual(admin.servers.map((s) => s.name), ['pub', 'priv'])
  assert.equal(admin.servers[1].price, 15)
  assert.equal(admin.servers[1].billing, 'quarterly')
})

test('adaptSnapshot respects billing_hidden', () => {
  const res = adaptSnapshot({
    admin: false,
    nodes: [{ id: 1, name: 'n1', country: 'US', public: true, online: true, billing_hidden: true, price: 20, currency: 'USD', billing_cycle: 'yearly' }],
  }, 1000)
  assert.equal(res.servers[0].price, undefined)
  assert.equal(res.servers[0].currency, undefined)
  assert.equal(res.servers[0].billing, undefined)
})

test('nodeLatency keeps 0ms readings and drops null/negative timeouts', async () => {
  const origFetch = globalThis.fetch
  globalThis.fetch = async () => ({
    ok: true,
    json: async () => ({
      probes: { '1': 'loopback', '2': 'cn2', '3': 'timeout-null', '4': 'timeout-neg' },
      ping: [
        { ts: 100, task_id: 1, latency: 0 },
        { ts: 100, task_id: 2, latency: 38 },
        { ts: 100, task_id: 3, latency: null },
        { ts: 100, task_id: 4, latency: -1 },
      ],
    }),
  })
  try {
    const probes = await nodeLatency(1)
    assert.deepEqual(probes, [
      { name: 'loopback', ms: 0 },
      { name: 'cn2', ms: 38 },
    ])
  } finally {
    globalThis.fetch = origFetch
  }
})
