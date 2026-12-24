// layoutSrv against a real DOM (jsdom). The first case is the regression for
// issue #11: a fresh card in an empty box was skipped by the "already in
// place" shortcut and never inserted, and the second card then threw
// NotFoundError from insertBefore — silently, since poll() catches it.
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { JSDOM } from 'jsdom'

const dom = new JSDOM('<!doctype html><body><div id="box"></div></body>')
globalThis.document = dom.window.document

const { layoutSrv } = await import('../src/themes/stranding/srvlayout.ts')

const make = (item) => {
  const el = document.createElement('button')
  el.dataset.id = String(item.id)
  el.textContent = item.name
  return el
}
const fill = (el, item) => {
  el.textContent = item.name
}
const order = (box) => [...box.children].map((c) => c.textContent).join(',')

test('a fresh list into an empty box: every card lands, in order (issue #11)', () => {
  const box = document.querySelector('#box')
  box.replaceChildren()
  const keep = new Map()
  const list = [{ id: 1, name: 'a' }, { id: 2, name: 'b' }, { id: 3, name: 'c' }]
  layoutSrv(box, list, (x) => x.id, keep, make, fill)
  assert.equal(box.children.length, 3, 'all three cards must be in the box')
  assert.equal(order(box), 'a,b,c')
})

test('one card alone: the single fresh card still lands', () => {
  const box = document.querySelector('#box')
  box.replaceChildren()
  const keep = new Map()
  layoutSrv(box, [{ id: 9, name: 'only' }], (x) => x.id, keep, make, fill)
  assert.equal(box.children.length, 1)
  assert.equal(order(box), 'only')
})

test('a reshuffle moves existing cards without rebuilding them', () => {
  const box = document.querySelector('#box')
  box.replaceChildren()
  const keep = new Map()
  const first = [{ id: 1, name: 'a' }, { id: 2, name: 'b' }]
  layoutSrv(box, first, (x) => x.id, keep, make, fill)
  const a = keep.get(1)
  layoutSrv(box, [{ id: 2, name: 'b' }, { id: 1, name: 'a' }], (x) => x.id, keep, make, fill)
  assert.equal(order(box), 'b,a')
  assert.equal(keep.get(1), a, 'the same element is reused, not rebuilt')
})

test('a card dropped from the list leaves the box and the map', () => {
  const box = document.querySelector('#box')
  box.replaceChildren()
  const keep = new Map()
  layoutSrv(box, [{ id: 1, name: 'a' }, { id: 2, name: 'b' }], (x) => x.id, keep, make, fill)
  layoutSrv(box, [{ id: 2, name: 'b' }], (x) => x.id, keep, make, fill)
  assert.equal(order(box), 'b')
  assert.equal(keep.size, 1)
  assert.equal(keep.get(2).isConnected, true)
})

test('a card detached by a view switch comes back on its next layout', () => {
  const box = document.querySelector('#box')
  box.replaceChildren()
  const keep = new Map()
  layoutSrv(box, [{ id: 1, name: 'a' }, { id: 2, name: 'b' }], (x) => x.id, keep, make, fill)
  // the other view's pass removes every card from the DOM but keeps the map
  for (const el of keep.values()) el.remove()
  layoutSrv(box, [{ id: 1, name: 'a' }, { id: 2, name: 'b' }], (x) => x.id, keep, make, fill)
  assert.equal(box.children.length, 2, 'detached cards are re-inserted')
  assert.equal(order(box), 'a,b')
})

test('a stray child without an id goes, the head row stays', () => {
  const box = document.querySelector('#box')
  const keep = new Map()
  box.replaceChildren()
  const head = document.createElement('div')
  head.className = 'sd-srv-row sd-srv-head'
  const stray = document.createElement('p')
  box.append(head, stray)
  layoutSrv(box, [{ id: 1, name: 'a' }], (x) => x.id, keep, make, fill)
  assert.equal([...box.children].includes(head), true)
  assert.equal([...box.children].includes(stray), false)
  // head (empty text) first, then the one card
  assert.equal(order(box), ',a')
})
