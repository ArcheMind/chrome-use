import assert from 'node:assert/strict'
import test from 'node:test'

import {
  idleDetachMsFrom,
  isDeferrableWhileDetached,
  nextIdleSweepDelay,
  rememberReplayable,
  selectIdleTabs,
} from './idle-detach.js'

test('idle setting parses seconds; there is no "never", anything else is the 5s default', () => {
  assert.equal(idleDetachMsFrom(45), 45000)
  assert.equal(idleDetachMsFrom('10'), 10000)
  assert.equal(idleDetachMsFrom(0), 5000)
  assert.equal(idleDetachMsFrom(-3), 5000)
  assert.equal(idleDetachMsFrom(undefined), 5000)
  assert.equal(idleDetachMsFrom('abc'), 5000)
})

test('session-configuring commands are deferred while released; actions and reads attach', () => {
  for (const m of [
    'Page.enable',
    'Network.enable',
    'Runtime.enable',
    'DOM.enable',
    'Network.disable',
    'Target.setAutoAttach',
    'Emulation.setFocusEmulationEnabled',
    'Emulation.setAutomationOverride',
    'Runtime.runIfWaitingForDebugger',
  ]) {
    assert.equal(isDeferrableWhileDetached(m), true, m)
  }
  for (const m of [
    'Page.navigate',
    'Runtime.evaluate',
    'Input.dispatchMouseEvent',
    'Input.insertText',
    'Accessibility.getFullAXTree',
    'Page.captureScreenshot',
    // Their results are read by the caller, so a fake {} would be a lie.
    'Debugger.enable',
    'Page.addScriptToEvaluateOnNewDocument',
  ]) {
    assert.equal(isDeferrableWhileDetached(m), false, m)
  }
})

test('next sweep fires when the first attached, idle-eligible tab goes quiet', () => {
  const now = 100000
  const entries = [
    [1, { attached: true, inflight: 0, lastActivity: now - 1000 }], // 4s left
    [2, { attached: true, inflight: 0, lastActivity: now - 3000 }], // 2s left
    [3, { attached: false, inflight: 0, lastActivity: now - 99999 }], // released
    [4, { attached: true, inflight: 2, lastActivity: now - 99999 }], // busy: reschedules itself
    [5, { attached: true, inflight: 0, lastActivity: now - 99999, loading: true }], // waits for complete
  ]
  assert.equal(nextIdleSweepDelay(entries, now, 5000), 2000)
  assert.equal(nextIdleSweepDelay([[1, { attached: true, inflight: 0, lastActivity: now - 9000 }]], now, 5000), 0)
  assert.equal(nextIdleSweepDelay([[3, entries[2][1]]], now, 5000), null, 'nothing attached, no timer')
  assert.equal(nextIdleSweepDelay(entries, now, 0), null)
})

test('only quiet, attached, non-busy tabs are released', () => {
  const now = 100000
  const entries = [
    [1, { attached: true, inflight: 0, lastActivity: now - 31000 }], // idle → release
    [2, { attached: true, inflight: 0, lastActivity: now - 5000 }], // recent
    [3, { attached: true, inflight: 1, lastActivity: now - 60000 }], // command running
    [4, { attached: false, inflight: 0, lastActivity: now - 60000 }], // already released
    [5, { attached: true, inflight: 0, lastActivity: now - 60000, reattaching: Promise.resolve() }],
    [6, { attached: true, inflight: 0, lastActivity: now - 60000, loading: true }], // page still loading
  ]
  assert.deepEqual(selectIdleTabs(entries, now, 30000), [1])
  assert.deepEqual(selectIdleTabs(entries, now, 0), [], '0 = never detach')
})

test('replay map keeps enables and emulation state, drops disabled domains and one-shots', () => {
  const replay = new Map()
  rememberReplayable(replay, 'Page.enable')
  rememberReplayable(replay, 'Network.enable')
  rememberReplayable(replay, 'Emulation.setFocusEmulationEnabled', { enabled: true })
  rememberReplayable(replay, 'Emulation.setFocusEmulationEnabled', { enabled: false })
  rememberReplayable(replay, 'Page.navigate', { url: 'https://example.com' })
  rememberReplayable(replay, 'Runtime.evaluate', { expression: '1' })
  rememberReplayable(replay, 'Page.addScriptToEvaluateOnNewDocument', { source: 'a' })
  rememberReplayable(replay, 'Page.addScriptToEvaluateOnNewDocument', { source: 'b' })
  rememberReplayable(replay, 'Network.disable')
  const replayed = [...replay.values()].map((c) => [c.method, c.params])
  assert.deepEqual(replayed, [
    ['Page.enable', undefined],
    ['Emulation.setFocusEmulationEnabled', { enabled: false }],
    ['Page.addScriptToEvaluateOnNewDocument', { source: 'a' }],
    ['Page.addScriptToEvaluateOnNewDocument', { source: 'b' }],
  ])
})
