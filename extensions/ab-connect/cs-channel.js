// `ABExt.csRead`: the read channel. Runs `pageRead` through
// chrome.scripting.executeScript, so a read never attaches chrome.debugger
// (no banner, no CDP session). Kept free of `chrome.*` so the no-debugger
// guarantee is unit-testable: the worker passes the real APIs in.

import { CS_READ_OPS, pageRead } from './content-read.js';

/**
 * Run one read op on the top frame of `tabId`.
 * `deps`: { executeScript, log? }. Resolves to `{ channel: 'cs', op, result }`.
 */
export async function csRead(tabId, request, deps) {
  const op = typeof request?.op === 'string' ? request.op : '';
  if (!CS_READ_OPS.includes(op)) {
    throw new Error(`cs_read: unsupported op '${op}'. Supported: ${CS_READ_OPS.join(', ')}`);
  }
  if (!Number.isInteger(tabId)) throw new Error('cs_read: no tab for this session');
  const args = request?.args && typeof request.args === 'object' ? request.args : {};
  const injection = {
    target: { tabId, frameIds: [0] },
    world: 'ISOLATED',
    func: deps.pageRead || pageRead,
    args: [op, args],
  };
  deps.log?.('cs_read.request', { tabId, op, args });
  let injected;
  try {
    injected = await deps.executeScript(injection);
  } catch (e) {
    const message = String(e?.message || e);
    deps.log?.('cs_read.error', { tabId, op, error: message });
    throw new Error(`cs_read: executeScript failed: ${message}`);
  }
  const out = Array.isArray(injected) ? injected[0]?.result : undefined;
  deps.log?.('cs_read.response', { tabId, op, result: out });
  if (!out || typeof out !== 'object') {
    throw new Error('cs_read: the page returned no result (restricted page or a navigation in progress)');
  }
  if (out.error) throw new Error(`cs_read: ${out.error.code}: ${out.error.message}`);
  return { channel: 'cs', op, result: out };
}
