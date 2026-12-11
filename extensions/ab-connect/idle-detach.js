// On-demand debugger rules (issue #201), kept free of `chrome.*` globals so the
// service worker's attach/release/replay decisions are unit-testable.
//
// The debugger is never resident: a tab is announced without attaching, state-
// setting commands sent while it is released are recorded instead of attaching,
// and the first command that needs a live CDP session attaches and replays them.
// A tab is released again after a short quiet period.

export const IDLE_DETACH_DEFAULT_SECS = 5

/** Parse the options-page setting (seconds) into milliseconds. There is no
 *  "never": an unset, zero or garbage value falls back to the default. */
export function idleDetachMsFrom(secs) {
  const n = Number(secs)
  if (!Number.isFinite(n) || n <= 0) return IDLE_DETACH_DEFAULT_SECS * 1000
  return Math.round(n * 1000)
}

// CDP methods whose effect must survive an idle detach/re-attach. Everything
// else is a one-shot action (navigate, click, evaluate) or a read.
export const REPLAYABLE_METHOD =
  /^(?:[A-Za-z]+\.enable|Emulation\.set\w+|Network\.set\w+|Page\.setLifecycleEventsEnabled|Page\.setBypassCSP|Page\.setInterceptFileChooserDialog|Page\.addScriptToEvaluateOnNewDocument|Runtime\.addBinding|Security\.setIgnoreCertificateErrors|Target\.setAutoAttach)$/

/**
 * Record a state-setting command on a tab entry's replay map (insertion
 * order = replay order; a repeat of the same method moves to the end with its
 * latest params). `X.disable` forgets `X.enable`.
 */
export function rememberReplayable(replay, method, params) {
  if (!replay) return
  const m = /^([A-Za-z]+)\.disable$/.exec(method)
  if (m) {
    replay.delete(`${m[1]}.enable`)
    return
  }
  if (!REPLAYABLE_METHOD.test(method)) return
  const multi = method === 'Page.addScriptToEvaluateOnNewDocument' || method === 'Runtime.addBinding'
  const key = multi ? `${method} ${JSON.stringify(params ?? null)}` : method
  replay.delete(key)
  replay.set(key, { method, params })
}

// Commands that only configure a session. While a tab is released they are
// answered `{}` and recorded for replay, so binding a session (Page.enable,
// Network.enable, Target.setAutoAttach, ...) never attaches the debugger.
// Excluded: methods whose result the caller reads (Debugger.enable returns a
// debuggerId, addScriptToEvaluateOnNewDocument an identifier).
const DEFERRED_EXCLUDED = new Set(['Debugger.enable', 'Page.addScriptToEvaluateOnNewDocument'])

export function isDeferrableWhileDetached(method) {
  if (DEFERRED_EXCLUDED.has(method)) return false
  return (
    REPLAYABLE_METHOD.test(method) ||
    /^[A-Za-z]+\.disable$/.test(method) ||
    method === 'Runtime.runIfWaitingForDebugger'
  )
}

/** Milliseconds until the next attached tab becomes idle, or null if none is attached. */
export function nextIdleSweepDelay(entries, now, idleMs) {
  if (!(idleMs > 0)) return null
  let next = null
  for (const [, entry] of entries) {
    // A busy or loading tab reschedules when it settles; counting it here would spin.
    if (!entry || entry.attached === false || entry.reattaching || entry.inflight > 0 || entry.loading) continue
    const wait = Math.max(0, entry.lastActivity + idleMs - now)
    if (next == null || wait < next) next = wait
  }
  return next
}

/** Tab ids whose attachment should be released now. */
export function selectIdleTabs(entries, now, idleMs) {
  if (!(idleMs > 0)) return []
  const out = []
  for (const [tabId, entry] of entries) {
    // A loading tab keeps its session: the caller is waiting for lifecycle
    // events that only arrive while the debugger is attached.
    if (!entry || entry.attached === false || entry.inflight > 0 || entry.reattaching || entry.loading) continue
    if (now - entry.lastActivity >= idleMs) out.push(tabId)
  }
  return out
}
