import { test } from 'node:test'
import assert from 'node:assert/strict'
import { createScrollGuard } from '../src/themes/stranding/scrollguard.ts'

function fakeTarget() {
  const listeners = new Map()
  return {
    addEventListener(type, fn) {
      let set = listeners.get(type)
      if (!set) listeners.set(type, (set = new Set()))
      set.add(fn)
    },
    removeEventListener(type, fn) {
      listeners.get(type)?.delete(fn)
    },
    emit(type) {
      for (const fn of [...(listeners.get(type) || [])]) fn({ type })
    },
    count(type) {
      return listeners.get(type)?.size || 0
    },
  }
}

test('scrollGuard suppresses outside-close during smooth scroll and clears on scrollend', () => {
  const target = fakeTarget()
  const guard = createScrollGuard(target, 500, 60)
  assert.equal(guard.active(), false)

  guard.begin()
  assert.equal(guard.active(), true)
  // Off-screen scroll frames during smooth travel must not drop the guard.
  guard.onScroll(false)
  guard.onScroll(false)
  assert.equal(guard.active(), true)

  target.emit('scrollend')
  assert.equal(guard.active(), false)
  assert.equal(target.count('scrollend'), 0)
  assert.equal(target.count('wheel'), 0)
  assert.equal(target.count('touchstart'), 0)
})

test('scrollGuard yields immediately when user takes over scroll with wheel or touchstart', () => {
  const target = fakeTarget()
  const guard = createScrollGuard(target, 500, 60)

  guard.begin()
  assert.equal(guard.active(), true)
  target.emit('wheel')
  assert.equal(guard.active(), false)

  guard.begin()
  assert.equal(guard.active(), true)
  target.emit('touchstart')
  assert.equal(guard.active(), false)
})

test('scrollGuard settles after target enters view when browser lacks scrollend', async () => {
  const target = fakeTarget()
  const guard = createScrollGuard(target, 1000, 35)
  guard.begin()
  guard.onScroll(false)
  assert.equal(guard.active(), true)

  guard.onScroll(true)
  assert.equal(guard.active(), true)
  await new Promise((r) => setTimeout(r, 60))
  assert.equal(guard.active(), false)
})

test('scrollGuard clears on safety cap timeout if scroll never settles', async () => {
  const target = fakeTarget()
  const guard = createScrollGuard(target, 40, 200)
  guard.begin()
  assert.equal(guard.active(), true)
  await new Promise((r) => setTimeout(r, 70))
  assert.equal(guard.active(), false)
})
