import { test } from 'node:test'
import assert from 'node:assert/strict'
import { adaptSnapshot, countryPosition, createStreamDecoder, nodeLatency, readJSON } from '../src/monitor.ts'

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

test('createStreamDecoder applies v2 full + delta frames, advances idle nodes, and handles v1', () => {
  const dec = createStreamDecoder()
  const baseNode = {
    id: 1,
    name: 'jp-01',
    country: 'JP',
    public: true,
    online: true,
    last_seen: 1000,
    last_seen_ago: 0,
    mem_total: 4096,
    swap_total: 1024,
    disk_total: 8192,
    traffic_mode: 'both',
    total_rx: 100,
    total_tx: 200,
    month_rx: 50,
    month_tx: 60,
    day_rx: 10,
    day_tx: 20,
    metrics: {
      cpu: 10, mem_total: 4096, mem_used: 1000, swap_total: 1024, swap_used: 128,
      disk_total: 8192, disk_used: 2048, net_rx: 50, net_tx: 60, uptime: 500,
      load: [0.1, 0.2, 0.3], tcp: 3, udp: 1, procs: 40,
      total_rx: 100, total_tx: 200, month_rx: 50, month_tx: 60,
    },
  }
  const idleNode = { ...baseNode, id: 2, name: 'us-02', metrics: { ...baseNode.metrics, uptime: 900 } }

  const full = dec.apply({ type: 'full', v: 2, rev: 1, seq: 5, ts: 1000, admin: false, nodes: [baseNode, idleNode] })
  assert.ok(full && full !== 'resync')
  assert.equal(full.nodes.length, 2)

  const delta = dec.apply({
    type: 'delta', v: 2, rev: 1, base: 5, seq: 6, ts: 1004,
    u: [[1, 1, 1004, 30, 40, 245, 1200, null, null, 80, 90, 504, 15, 25, 35, 5, 2, 42]],
  })
  assert.ok(delta && delta !== 'resync')
  const adapted = adaptSnapshot(delta, 1004)
  assert.equal(adapted.servers[0].sys?.cpu, 24.5)
  assert.equal(adapted.servers[0].speed?.down, 80)
  assert.equal(adapted.servers[0].speed?.up, 90)
  assert.equal(adapted.servers[1].sys?.uptime, 904)
  assert.equal(adapted.totals.today, 10 + 20 + 30 + 40 + 10 + 20)

  assert.equal(dec.apply({ type: 'delta', v: 2, rev: 1, base: 99, seq: 100, ts: 1008, u: [] }), 'resync')
  const v1 = dec.apply({ admin: true, nodes: [baseNode] })
  assert.ok(v1 && v1 !== 'resync')
  assert.equal(v1.admin, true)
})

test('readJSON consumes window.__boot prefetch once then falls back to fetch', async () => {
  let fetchCalls = 0
  const origFetch = globalThis.fetch
  globalThis.fetch = async () => {
    fetchCalls++
    return { ok: true, status: 200, json: async () => ({ from: 'network' }) }
  }
  globalThis.__boot = {
    '/api/me': Promise.resolve({ ok: true, status: 200, json: async () => ({ from: 'prefetch' }) }),
  }
  try {
    assert.deepEqual(await readJSON('/api/me'), { from: 'prefetch' })
    assert.equal(fetchCalls, 0)
    assert.deepEqual(await readJSON('/api/me'), { from: 'network' })
    assert.equal(fetchCalls, 1)
  } finally {
    delete globalThis.__boot
    globalThis.fetch = origFetch
  }
})
