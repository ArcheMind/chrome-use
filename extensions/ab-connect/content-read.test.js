import assert from 'node:assert/strict'
import test from 'node:test'

import { CS_READ_OPS, pageRead } from './content-read.js'

// A minimal DOM: enough element/text nodes, computed style, geometry and a
// selector engine for the grammar `selectorOf` emits (#id, [id="x"], tag,
// tag:nth-of-type(n), `>` chains, `*`). Anything else throws like the real one.
class FakeText {
  constructor(text) {
    this.nodeType = 3
    this.nodeValue = text
  }
}

class FakeEl {
  constructor(tag, attrs = {}, kids = [], extra = {}) {
    this.nodeType = 1
    this.tagName = tag.toUpperCase()
    this.attrs = { ...attrs }
    this.childNodes = kids.map((k) => (typeof k === 'string' ? new FakeText(k) : k))
    this.children = this.childNodes.filter((k) => k.nodeType === 1)
    this.parentElement = null
    for (const c of this.children) c.parentElement = this
    this.rect = extra.rect ?? { x: 10, y: 20, width: 100, height: 30 }
    this.style = extra.style ?? { display: 'block', visibility: 'visible' }
    this.isConnected = true
    Object.assign(this, extra.props ?? {})
  }
  getAttribute(name) {
    return Object.prototype.hasOwnProperty.call(this.attrs, name) ? this.attrs[name] : null
  }
  getBoundingClientRect() {
    return { ...this.rect }
  }
  get textContent() {
    return this.childNodes.map((c) => (c.nodeType === 3 ? c.nodeValue : c.textContent)).join('')
  }
  get innerText() {
    return this.textContent
  }
  get innerHTML() {
    return `<inner of ${this.tagName.toLowerCase()}>`
  }
  get outerHTML() {
    return `<${this.tagName.toLowerCase()}>`
  }
}

function descendants(root) {
  const out = []
  const walk = (el) => {
    for (const c of el.children) {
      out.push(c)
      walk(c)
    }
  }
  walk(root)
  return out
}

function matchesCompound(el, part) {
  const tag = el.tagName.toLowerCase()
  let m
  if (part === '*') return true
  if ((m = /^#([A-Za-z_][\w-]*)$/.exec(part))) return el.getAttribute('id') === m[1]
  if ((m = /^\[id="((?:[^"\\]|\\.)*)"\]$/.exec(part))) return el.getAttribute('id') === m[1].replace(/\\(.)/g, '$1')
  if ((m = /^([a-z][a-z0-9]*):nth-of-type\((\d+)\)$/.exec(part))) {
    if (tag !== m[1] || !el.parentElement) return false
    const same = el.parentElement.children.filter((c) => c.tagName.toLowerCase() === m[1])
    return same.indexOf(el) + 1 === Number(m[2])
  }
  if (/^[a-z][a-z0-9]*$/.test(part)) return tag === part
  throw new SyntaxError(`unsupported selector part ${part}`)
}

function matches(el, selector) {
  const parts = selector.split(/\s*>\s*/)
  let node = el
  for (let i = parts.length - 1; i >= 0; i--) {
    if (!node || !matchesCompound(node, parts[i])) return false
    node = node.parentElement
  }
  return true
}

function makeDoc(body, { title = 'Fixture', visibilityState = 'visible' } = {}) {
  const html = new FakeEl('html', {}, [body])
  const all = () => [html, ...descendants(html)]
  const doc = {
    documentElement: html,
    body,
    title,
    visibilityState,
    hasFocus: () => false,
    getElementById: (id) => all().find((e) => e.getAttribute('id') === id) ?? null,
    querySelectorAll: (sel) => all().filter((e) => matches(e, sel)),
    querySelector: (sel) => all().find((e) => matches(e, sel)) ?? null,
  }
  return {
    document: doc,
    location: { href: 'https://example.test/page' },
    innerWidth: 1200,
    innerHeight: 800,
    outerWidth: 1200,
    outerHeight: 887,
    screenX: 100,
    screenY: 50,
    scrollX: 0,
    scrollY: 0,
    devicePixelRatio: 2,
    getComputedStyle: (el) => el.style,
  }
}

function fixture() {
  const email = new FakeEl('input', { id: 'email', type: 'email', placeholder: 'Email' }, [], {
    props: { value: 'a@b.c' },
  })
  const submit = new FakeEl('button', { type: 'submit' }, ['Sign in'])
  const hidden = new FakeEl('button', {}, ['Ghost'], { style: { display: 'none', visibility: 'visible' } })
  const offscreen = new FakeEl('a', { href: '/far' }, ['Far link'], {
    rect: { x: 10, y: 5000, width: 80, height: 20 },
    props: { href: 'https://example.test/far' },
  })
  const agree = new FakeEl('input', { type: 'checkbox', 'aria-label': 'Agree' }, [], { props: { checked: true } })
  const twinA = new FakeEl('button', {}, ['Save'])
  const twinB = new FakeEl('button', {}, ['Save'])
  const form = new FakeEl('form', {}, [email, submit, hidden, agree])
  const main = new FakeEl('main', {}, [
    new FakeEl('h1', {}, ['Welcome']),
    new FakeEl('p', {}, ['Some intro text']),
    form,
    new FakeEl('div', {}, [twinA]),
    new FakeEl('div', {}, [twinB]),
    offscreen,
    new FakeEl('iframe', { title: 'Payment' }),
    new FakeEl('script', {}, ['var x = 1']),
  ])
  const body = new FakeEl('body', {}, [main])
  return { env: makeDoc(body), email, submit, hidden, offscreen, agree, twinA, twinB }
}

test('the op list is what the worker advertises', () => {
  assert.deepEqual([...CS_READ_OPS], ['snapshot', 'describe', 'text', 'html', 'value', 'attr', 'count', 'box', 'page'])
})

test('snapshot mints c-refs for visible interactive elements only', () => {
  const { env } = fixture()
  const snap = pageRead('snapshot', {}, env)
  assert.equal(snap.url, 'https://example.test/page')
  assert.equal(snap.title, 'Fixture')
  assert.equal(snap.frames, 1)
  const interactive = snap.nodes.filter((n) => n.ref)
  assert.deepEqual(
    interactive.map((n) => [n.ref, n.role, n.name]),
    [
      ['c1', 'textbox', 'Email'],
      ['c2', 'button', 'Sign in'],
      ['c3', 'checkbox', 'Agree'],
      ['c4', 'button', 'Save'],
      ['c5', 'button', 'Save'],
      ['c6', 'link', 'Far link'],
    ],
  )
  assert.equal(interactive[0].value, 'a@b.c')
  assert.equal(interactive[2].checked, true)
  assert.equal(snap.refCount, 6)
  // Structure and text are present in the full tree, script text is not.
  assert.ok(snap.nodes.some((n) => n.role === 'heading' && n.name === 'Welcome' && n.level === 1))
  assert.ok(snap.nodes.some((n) => n.role === 'text' && n.name === 'Some intro text'))
  assert.ok(snap.nodes.some((n) => n.role === 'iframe' && n.name === 'Payment'))
  assert.ok(!snap.nodes.some((n) => n.name.includes('var x')))
  assert.ok(!snap.nodes.some((n) => n.name === 'Ghost'), 'display:none is not on the page')
})

test('interactive snapshot drops structure; urls adds link targets', () => {
  const { env } = fixture()
  const snap = pageRead('snapshot', { interactive: true, urls: true }, env)
  assert.ok(snap.nodes.every((n) => n.ref))
  assert.equal(snap.nodes.find((n) => n.role === 'link').url, 'https://example.test/far')
})

test('every minted selector resolves back to its own element', () => {
  const { env } = fixture()
  const snap = pageRead('snapshot', { interactive: true }, env)
  for (const n of snap.nodes) {
    const viaRef = pageRead('describe', { ref: n.ref }, env)
    const viaSelector = pageRead('describe', { selector: n.selector }, env)
    assert.equal(viaSelector.selector, viaRef.selector, n.ref)
    assert.equal(viaSelector.name, n.name, n.ref)
  }
  assert.equal(snap.nodes[0].selector, '#email')
})

test('describe reports what the write router needs', () => {
  const { env } = fixture()
  pageRead('snapshot', {}, env)
  const email = pageRead('describe', { ref: 'c1' }, env)
  assert.equal(email.role, 'textbox')
  assert.equal(email.editable, true)
  assert.equal(email.visible, true)
  assert.equal(email.inViewport, true)
  assert.equal(email.sameRoleName, 1)
  assert.equal(email.page.visibilityState, 'visible')
  // screen = window origin + side border + toolbar height + element centre
  assert.deepEqual(email.screen, { x: 100 + 0 + 10 + 50, y: 50 + 87 + 20 + 15, estimate: true })

  const twin = pageRead('describe', { ref: 'c4' }, env)
  assert.equal(twin.sameRoleName, 2, 'two visible "Save" buttons are ambiguous by role+name')

  const far = pageRead('describe', { ref: 'c6' }, env)
  assert.equal(far.visible, true)
  assert.equal(far.inViewport, false)
})

test('refs go stale with the element or a newer snapshot', () => {
  const { env, submit } = fixture()
  pageRead('snapshot', {}, env)
  submit.isConnected = false
  assert.equal(pageRead('describe', { ref: 'c2' }, env).error.code, 'stale_ref')
  assert.equal(pageRead('describe', { ref: 'c99' }, env).error.code, 'stale_ref')
})

test('reads by ref and by selector', () => {
  const { env } = fixture()
  pageRead('snapshot', {}, env)
  assert.equal(pageRead('value', { ref: 'c1' }, env).value, 'a@b.c')
  assert.equal(pageRead('text', { ref: 'c2' }, env).text, 'Sign in')
  assert.equal(pageRead('attr', { selector: '#email', name: 'placeholder' }, env).value, 'Email')
  assert.equal(pageRead('count', { selector: 'button' }, env).count, 4)
  assert.deepEqual(pageRead('box', { ref: 'c1' }, env).box, { x: 10, y: 20, w: 100, h: 30 })
  assert.match(pageRead('text', {}, env).text, /Welcome/)
  assert.equal(pageRead('html', { selector: '#email' }, env).html, '<inner of input>')
})

test('errors are values with a code, never throws', () => {
  const { env } = fixture()
  assert.equal(pageRead('text', { selector: 'text=Sign in' }, env).error.code, 'bad_selector')
  assert.equal(pageRead('text', { selector: '#nope' }, env).error.code, 'not_found')
  assert.equal(pageRead('value', {}, env).error.code, 'no_target')
  assert.equal(pageRead('evaluate', {}, env).error.code, 'unsupported_op')
  assert.equal(pageRead('snapshot', { selector: '#nope' }, env).error.code, 'not_found')
})

test('page reports viewport, window and visibility for coordinate mapping', () => {
  const { env } = fixture()
  const p = pageRead('page', {}, env)
  assert.deepEqual(p.viewport, { w: 1200, h: 800 })
  assert.equal(p.devicePixelRatio, 2)
  assert.equal(p.window.outerHeight, 887)
  assert.equal(p.visibilityState, 'visible')
})

test('pageRead is self-contained so executeScript can serialise it', () => {
  // Rebuild the function from its source text, as Chrome does, and run it.
  const rebuilt = new Function(`return (${pageRead.toString()})`)()
  const { env } = fixture()
  assert.equal(rebuilt('snapshot', { interactive: true }, env).refCount, 6)
})
