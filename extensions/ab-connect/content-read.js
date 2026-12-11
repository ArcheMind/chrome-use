// Read-only page access that never touches chrome.debugger.
//
// `pageRead` is injected with chrome.scripting.executeScript into the
// extension's ISOLATED world of the top frame. Chrome serialises the function
// source, so it must stay self-contained: every helper lives inside it and it
// reads globals only through `env` (globalThis in the page, a fake in tests).
//
// Refs minted by `snapshot` (`c1`, `c2`, ...) are WeakRefs kept in the isolated
// world, which persists across executeScript calls until the document goes
// away. They are a separate namespace from the daemon's CDP refs (`e1`, ...)
// because they are resolved by different machinery.

export const CS_READ_OPS = Object.freeze([
  'snapshot',
  'describe',
  'text',
  'html',
  'value',
  'attr',
  'count',
  'box',
  'page',
]);

export function pageRead(op, args, env) {
  const g = env || globalThis;
  const doc = g.document;
  const a = args && typeof args === 'object' ? args : {};
  const STORE = '__chromeUseCsRefs';
  const MAX_NODES = 2000;
  const MAX_NAME = 120;
  const MAX_TEXT = 200;

  const fail = (code, message) => ({ error: { code, message } });

  const collapse = (s, max) => {
    const t = String(s == null ? '' : s).replace(/\s+/g, ' ').trim();
    return t.length > max ? t.slice(0, max - 1) + '…' : t;
  };

  const tagOf = (el) => String(el.tagName || '').toLowerCase();

  const attr = (el, name) => (typeof el.getAttribute === 'function' ? el.getAttribute(name) : null);

  const INTERACTIVE = new Set([
    'link', 'button', 'textbox', 'searchbox', 'checkbox', 'radio', 'combobox',
    'listbox', 'slider', 'spinbutton', 'switch', 'tab', 'menuitem',
    'menuitemcheckbox', 'menuitemradio', 'option', 'treeitem',
  ]);

  const roleOf = (el) => {
    const explicit = collapse(attr(el, 'role'), 64).split(' ')[0];
    if (explicit) return explicit;
    const tag = tagOf(el);
    if (tag === 'a' || tag === 'area') return attr(el, 'href') != null ? 'link' : null;
    if (tag === 'button' || tag === 'summary') return 'button';
    if (tag === 'select') {
      return el.multiple || Number(attr(el, 'size')) > 1 ? 'listbox' : 'combobox';
    }
    if (tag === 'textarea') return 'textbox';
    if (tag === 'option') return 'option';
    if (tag === 'img') return attr(el, 'alt') ? 'img' : null;
    if (/^h[1-6]$/.test(tag)) return 'heading';
    if (tag === 'input') {
      const type = String(attr(el, 'type') || 'text').toLowerCase();
      if (type === 'hidden') return null;
      if (['button', 'submit', 'reset', 'image'].includes(type)) return 'button';
      if (type === 'checkbox') return 'checkbox';
      if (type === 'radio') return 'radio';
      if (type === 'range') return 'slider';
      if (type === 'number') return 'spinbutton';
      if (type === 'search') return 'searchbox';
      return 'textbox';
    }
    if (attr(el, 'contenteditable') === 'true' || attr(el, 'contenteditable') === '') return 'textbox';
    return null;
  };

  const textById = (id) => {
    const target = doc.getElementById(id);
    return target ? target.textContent || '' : '';
  };

  const nameOf = (el, role) => {
    const labelledBy = attr(el, 'aria-labelledby');
    if (labelledBy) {
      const t = collapse(labelledBy.split(/\s+/).map(textById).join(' '), MAX_NAME);
      if (t) return t;
    }
    const aria = collapse(attr(el, 'aria-label'), MAX_NAME);
    if (aria) return aria;
    const tag = tagOf(el);
    if (tag === 'input' || tag === 'textarea' || tag === 'select') {
      const type = String(attr(el, 'type') || '').toLowerCase();
      if (['button', 'submit', 'reset'].includes(type)) {
        const v = collapse(el.value || attr(el, 'value'), MAX_NAME);
        if (v) return v;
      }
      if (type === 'image') {
        const alt = collapse(attr(el, 'alt'), MAX_NAME);
        if (alt) return alt;
      }
      const labels = el.labels ? Array.from(el.labels) : [];
      const fromLabels = collapse(labels.map((l) => l.textContent || '').join(' '), MAX_NAME);
      if (fromLabels) return fromLabels;
      const ph = collapse(attr(el, 'placeholder'), MAX_NAME);
      if (ph) return ph;
      return collapse(attr(el, 'title'), MAX_NAME);
    }
    if (tag === 'img') return collapse(attr(el, 'alt'), MAX_NAME);
    if (role === 'textbox') return collapse(attr(el, 'title'), MAX_NAME);
    const text = collapse(el.innerText != null ? el.innerText : el.textContent, MAX_NAME);
    if (text) return text;
    return collapse(attr(el, 'title'), MAX_NAME);
  };

  const rectOf = (el) => {
    const r = typeof el.getBoundingClientRect === 'function' ? el.getBoundingClientRect() : null;
    if (!r) return null;
    return { x: r.x ?? r.left, y: r.y ?? r.top, w: r.width, h: r.height };
  };

  const isVisible = (el) => {
    const style = typeof g.getComputedStyle === 'function' ? g.getComputedStyle(el) : null;
    if (style && (style.display === 'none' || style.visibility === 'hidden' || style.visibility === 'collapse')) {
      return false;
    }
    if (el.hidden) return false;
    const r = rectOf(el);
    return !!r && r.w > 0 && r.h > 0;
  };

  const viewport = () => ({ w: g.innerWidth, h: g.innerHeight });

  const inViewport = (r) => {
    if (!r) return false;
    const v = viewport();
    const cx = r.x + r.w / 2;
    const cy = r.y + r.h / 2;
    return cx >= 0 && cy >= 0 && cx < v.w && cy < v.h;
  };

  const pageInfo = () => ({
    url: String(g.location && g.location.href || ''),
    title: String(doc.title || ''),
    visibilityState: String(doc.visibilityState || ''),
    hasFocus: typeof doc.hasFocus === 'function' ? !!doc.hasFocus() : null,
    viewport: viewport(),
    scroll: { x: g.scrollX || 0, y: g.scrollY || 0 },
    devicePixelRatio: g.devicePixelRatio || 1,
    window: {
      screenX: g.screenX,
      screenY: g.screenY,
      outerWidth: g.outerWidth,
      outerHeight: g.outerHeight,
      innerWidth: g.innerWidth,
      innerHeight: g.innerHeight,
    },
  });

  // Viewport CSS px -> screen points, assuming 100% page zoom and browser
  // chrome on top only (macOS Chrome). Reported as an estimate, never as fact.
  const screenPointOf = (r) => {
    if (!r) return null;
    const w = pageInfo().window;
    const left = (w.outerWidth - w.innerWidth) / 2;
    const top = w.outerHeight - w.innerHeight;
    return {
      x: Math.round(w.screenX + left + r.x + r.w / 2),
      y: Math.round(w.screenY + top + r.y + r.h / 2),
      estimate: true,
    };
  };

  const cssIdent = (s) => (/^[A-Za-z_][\w-]*$/.test(s) ? s : null);
  const quoteAttr = (s) => '"' + String(s).replace(/\\/g, '\\\\').replace(/"/g, '\\"') + '"';

  const uniqueById = (id) => {
    try {
      const ident = cssIdent(id);
      const sel = ident ? '#' + ident : '[id=' + quoteAttr(id) + ']';
      return doc.querySelectorAll(sel).length === 1 ? sel : null;
    } catch {
      return null;
    }
  };

  // A CSS path the CDP write channel can resolve. Null inside shadow roots,
  // where no document-level selector reaches.
  const selectorOf = (el) => {
    const parts = [];
    let node = el;
    while (node && node.nodeType === 1) {
      const id = attr(node, 'id');
      if (id) {
        const byId = uniqueById(id);
        if (byId) {
          parts.unshift(byId);
          return parts.join(' > ');
        }
      }
      const tag = tagOf(node);
      const parent = node.parentElement;
      if (!parent) {
        if (node !== doc.documentElement) return null;
        parts.unshift(tag);
        return parts.join(' > ');
      }
      const same = Array.from(parent.children).filter((c) => tagOf(c) === tag);
      parts.unshift(same.length > 1 ? `${tag}:nth-of-type(${same.indexOf(node) + 1})` : tag);
      node = parent;
    }
    return null;
  };

  const store = () => g[STORE];

  const resolveTarget = () => {
    if (a.ref) {
      const s = store();
      const weak = s && s.map.get(String(a.ref));
      const el = weak && weak.deref();
      if (!el || el.isConnected === false) {
        return { err: fail('stale_ref', `ref ${a.ref} is no longer on this page; take a new snapshot`) };
      }
      return { el };
    }
    if (a.selector) {
      let el;
      try {
        el = doc.querySelector(String(a.selector));
      } catch (e) {
        return { err: fail('bad_selector', `not a CSS selector: ${a.selector}`) };
      }
      if (!el) return { err: fail('not_found', `no element matches ${a.selector}`) };
      return { el };
    }
    return { el: null };
  };

  const valueOf = (el) => {
    const tag = tagOf(el);
    if (tag === 'input' || tag === 'textarea' || tag === 'select') return el.value == null ? '' : String(el.value);
    if (attr(el, 'contenteditable') != null) return el.textContent || '';
    return null;
  };

  const sameRoleNameCount = (role, name) => {
    let n = 0;
    for (const el of doc.querySelectorAll('*')) {
      if (roleOf(el) === role && nameOf(el, role) === name && isVisible(el)) n++;
    }
    return n;
  };

  const describe = (el) => {
    const role = roleOf(el);
    const name = role ? nameOf(el, role) : '';
    const r = rectOf(el);
    const visible = isVisible(el);
    return {
      tag: tagOf(el),
      role,
      name,
      selector: selectorOf(el),
      visible,
      inViewport: visible && inViewport(r),
      disabled: !!el.disabled || attr(el, 'aria-disabled') === 'true',
      editable: role === 'textbox' || role === 'searchbox' || role === 'spinbutton' || role === 'combobox',
      value: valueOf(el),
      checked: typeof el.checked === 'boolean' ? el.checked : null,
      rect: r,
      screen: visible ? screenPointOf(r) : null,
      sameRoleName: role && name ? sameRoleNameCount(role, name) : 0,
      page: pageInfo(),
    };
  };

  const snapshot = () => {
    let root = doc.body || doc.documentElement;
    if (a.selector) {
      try {
        root = doc.querySelector(String(a.selector));
      } catch {
        return fail('bad_selector', `not a CSS selector: ${a.selector}`);
      }
      if (!root) return fail('not_found', `no element matches ${a.selector}`);
    }
    const interactiveOnly = !!a.interactive;
    const maxDepth = Number.isInteger(a.maxDepth) && a.maxDepth >= 0 ? a.maxDepth : Infinity;
    const map = new Map();
    const nodes = [];
    let truncated = false;
    let frames = 0;

    const push = (node) => {
      if (nodes.length >= MAX_NODES) {
        truncated = true;
        return false;
      }
      nodes.push(node);
      return true;
    };

    const walk = (el, depth) => {
      if (truncated || !el || el.nodeType !== 1) return;
      const tag = tagOf(el);
      if (tag === 'script' || tag === 'style' || tag === 'noscript' || tag === 'template') return;
      if (tag === 'iframe' || tag === 'frame') {
        frames++;
        if (!interactiveOnly && depth <= maxDepth && isVisible(el)) {
          push({ role: 'iframe', name: collapse(attr(el, 'title') || attr(el, 'src'), MAX_NAME), depth });
        }
        return;
      }
      const style = typeof g.getComputedStyle === 'function' ? g.getComputedStyle(el) : null;
      if (style && style.display === 'none') return;
      const role = roleOf(el);
      let emitted = false;
      if (role && depth <= maxDepth && isVisible(el)) {
        const name = nameOf(el, role);
        if (INTERACTIVE.has(role)) {
          const ref = `c${map.size + 1}`;
          const node = { ref, role, name, depth };
          const v = valueOf(el);
          if (v != null && role !== 'button') node.value = collapse(v, MAX_TEXT);
          if (typeof el.checked === 'boolean' && (role === 'checkbox' || role === 'radio' || role === 'switch')) {
            node.checked = el.checked;
          }
          if (el.disabled || attr(el, 'aria-disabled') === 'true') node.disabled = true;
          if (a.urls && role === 'link') node.url = String(el.href || attr(el, 'href') || '');
          node.selector = selectorOf(el);
          if (!push(node)) return;
          map.set(ref, new WeakRef(el));
          // An interactive element's own label is its name; its subtree adds noise.
          return;
        }
        if (!interactiveOnly && (role === 'heading' || role === 'img')) {
          const node = { role, name, depth };
          if (role === 'heading') node.level = Number(tag.slice(1)) || Number(attr(el, 'aria-level')) || 2;
          if (!push(node)) return;
          if (role === 'heading') return;
          emitted = true;
        }
      }
      if (!interactiveOnly && depth <= maxDepth && el.childNodes) {
        let direct = '';
        for (const c of el.childNodes) if (c.nodeType === 3) direct += c.nodeValue || '';
        const text = collapse(direct, MAX_TEXT);
        if (text && isVisible(el)) {
          if (!push({ role: 'text', name: text, depth })) return;
          emitted = true;
        }
      }
      const kids = el.shadowRoot ? [...Array.from(el.shadowRoot.children || []), ...Array.from(el.children || [])] : Array.from(el.children || []);
      for (const child of kids) walk(child, emitted ? depth + 1 : depth);
    };

    walk(root, 0);
    g[STORE] = { map };
    return { ...pageInfo(), nodes, refCount: map.size, truncated, frames };
  };

  if (!doc) return fail('no_document', 'no document in this frame');

  switch (op) {
    case 'page':
      return pageInfo();
    case 'snapshot':
      return snapshot();
    case 'describe': {
      const t = resolveTarget();
      if (t.err) return t.err;
      if (!t.el) return fail('no_target', 'describe needs a ref or selector');
      return describe(t.el);
    }
    case 'text': {
      const t = resolveTarget();
      if (t.err) return t.err;
      const el = t.el || doc.body || doc.documentElement;
      return { text: String(el.innerText != null ? el.innerText : el.textContent || ''), url: pageInfo().url };
    }
    case 'html': {
      const t = resolveTarget();
      if (t.err) return t.err;
      const el = t.el || doc.documentElement;
      return { html: String(t.el ? el.innerHTML : el.outerHTML || ''), url: pageInfo().url };
    }
    case 'value': {
      const t = resolveTarget();
      if (t.err) return t.err;
      if (!t.el) return fail('no_target', 'value needs a ref or selector');
      return { value: valueOf(t.el), url: pageInfo().url };
    }
    case 'attr': {
      const t = resolveTarget();
      if (t.err) return t.err;
      if (!t.el) return fail('no_target', 'attr needs a ref or selector');
      return { value: attr(t.el, String(a.name || '')), url: pageInfo().url };
    }
    case 'count': {
      if (!a.selector) return fail('no_target', 'count needs a selector');
      try {
        return { count: doc.querySelectorAll(String(a.selector)).length, url: pageInfo().url };
      } catch {
        return fail('bad_selector', `not a CSS selector: ${a.selector}`);
      }
    }
    case 'box': {
      const t = resolveTarget();
      if (t.err) return t.err;
      if (!t.el) return fail('no_target', 'box needs a ref or selector');
      const r = rectOf(t.el);
      return { box: r, screen: screenPointOf(r), url: pageInfo().url };
    }
    default:
      return fail('unsupported_op', `unsupported op '${op}'`);
  }
}
