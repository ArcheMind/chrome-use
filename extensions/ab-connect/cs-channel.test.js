import assert from 'node:assert/strict'
import test from 'node:test'

import { csRead } from './cs-channel.js'
import { pageRead } from './content-read.js'

// The read channel must never reach chrome.debugger. The deps object is the
// only door it has; a debugger on it would be a design error, so this fake
// exposes one that fails the test if touched.
function deps(result, calls = []) {
  return {
    executeScript: async (injection) => {
      calls.push(injection)
      return [{ frameId: 0, result }]
    },
    debugger: new Proxy({}, { get: () => assert.fail('cs_read touched chrome.debugger') }),
    log: () => {},
  }
}

test('injects pageRead into the top frame isolated world with op and args', async () => {
  const calls = []
  const out = await csRead(7, { op: 'snapshot', args: { interactive: true } }, deps({ nodes: [] }, calls))
  assert.deepEqual(out, { channel: 'cs', op: 'snapshot', result: { nodes: [] } })
  assert.equal(calls.length, 1)
  assert.deepEqual(calls[0].target, { tabId: 7, frameIds: [0] })
  assert.equal(calls[0].world, 'ISOLATED')
  assert.equal(calls[0].func, pageRead)
  assert.deepEqual(calls[0].args, ['snapshot', { interactive: true }])
})

test('refuses unknown ops before injecting anything', async () => {
  const calls = []
  await assert.rejects(csRead(7, { op: 'evaluate' }, deps({}, calls)), /unsupported op 'evaluate'/)
  assert.equal(calls.length, 0)
})

test('page-side errors surface with their code', async () => {
  await assert.rejects(
    csRead(7, { op: 'describe', args: { ref: 'c9' } }, deps({ error: { code: 'stale_ref', message: 'gone' } })),
    /cs_read: stale_ref: gone/,
  )
})

test('an empty injection result is an error, not an empty success', async () => {
  await assert.rejects(csRead(7, { op: 'page' }, deps(undefined)), /returned no result/)
})

test('executeScript failures name the channel', async () => {
  const d = deps({})
  d.executeScript = async () => {
    throw new Error('Cannot access contents of the page')
  }
  await assert.rejects(csRead(7, { op: 'page' }, d), /cs_read: executeScript failed: Cannot access contents/)
})

test('a missing tab is refused', async () => {
  await assert.rejects(csRead(undefined, { op: 'page' }, deps({})), /no tab/)
})

test('raw input and output are logged', async () => {
  const seen = []
  const d = deps({ title: 'T' })
  d.log = (event, data) => seen.push([event, data])
  await csRead(3, { op: 'page' }, d)
  assert.deepEqual(seen, [
    ['cs_read.request', { tabId: 3, op: 'page', args: {} }],
    ['cs_read.response', { tabId: 3, op: 'page', result: { title: 'T' } }],
  ])
})
