import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import vm from 'node:vm';

const here = dirname(fileURLToPath(import.meta.url));
const BOOT_SOURCE = readFileSync(join(here, 'boot.js'), 'utf8');

class FakeEventTarget {
  constructor() {
    this._listeners = new Map();
  }
  addEventListener(type, fn, opts) {
    if (typeof fn !== 'function') return;
    let list = this._listeners.get(type);
    if (!list) {
      list = [];
      this._listeners.set(type, list);
    }
    list.push({ fn, once: !!(opts && opts.once) });
  }
  removeEventListener(type, fn) {
    const list = this._listeners.get(type);
    if (!list) return;
    this._listeners.set(type, list.filter(entry => entry.fn !== fn));
  }
  dispatchEvent(event) {
    const list = [...(this._listeners.get(event.type) ?? [])];
    for (const entry of list) {
      if (entry.once) this.removeEventListener(event.type, entry.fn);
      entry.fn(event);
    }
    return true;
  }
}

class FakeElement extends FakeEventTarget {
  constructor(id = '') {
    super();
    this.id = id;
    this.hidden = id === 'update' || id === 'offline';
    this.disabled = false;
    this.textContent = '';
    this.dataset = {};
    this.style = { setProperty() {} };
    this.onclick = null;
    this.removed = false;
  }
  remove() { this.removed = true; }
  querySelector() { return new FakeElement(); }
  setAttribute(name, value) { this[name] = value; }
  getAttribute(name) { return this[name] ?? null; }
  append() {}
}

class FakeWorker extends FakeEventTarget {
  constructor(state = 'activated') {
    super();
    this.state = state;
    this.messages = [];
    this.onPostMessage = null;
  }
  postMessage(msg) {
    const cloned = structuredClone(msg);
    this.messages.push(cloned);
    this.onPostMessage?.(cloned, this);
  }
  setState(next) {
    this.state = next;
    this.dispatchEvent({ type: 'statechange' });
  }
}

class FakeRegistration extends FakeEventTarget {
  constructor(scope) {
    super();
    this.scope = scope;
    this.active = null;
    this.waiting = null;
    this.installing = null;
    this.updateCalls = 0;
    this.onUpdate = null;
  }
  async update() {
    this.updateCalls++;
    if (this.onUpdate) await this.onUpdate(this);
    return this;
  }
}

function makeStorage(initial = {}, { throwOnRead = false, throwOnWrite = false } = {}) {
  const map = new Map(Object.entries(initial));
  return {
    getItem(k) {
      if (throwOnRead) throw new Error('storage disabled');
      return map.has(k) ? map.get(k) : null;
    },
    setItem(k, v) {
      if (throwOnWrite) throw new Error('quota exceeded');
      map.set(k, String(v));
    },
    removeItem(k) {
      if (throwOnWrite) throw new Error('storage disabled');
      map.delete(k);
    },
    clear() { map.clear(); },
    _map: map,
  };
}

async function flush(ms = 30) {
  await new Promise(resolve => setTimeout(resolve, ms));
}

function runBoot({
  href = 'https://app.example/rune/?server=https://app.example',
  onLine = true,
  controller = null,
  registration = null,
  cacheNames = [],
  sessionInitial = {},
  sessionOpts = {},
  importApp,
  diagCapture = [],
  now = null,
  timeouts = {},
} = {}) {
  const url = new URL(href);
  const elements = new Map([
    ['#page', Object.assign(new FakeElement('page'), { textContent: JSON.stringify({ en: { 'rune.web.loading': 'Loading…', 'rune.web.needsJspi': 'Needs JSPI' }, locales: [] }) })],
    ['#status', new FakeElement('status')],
    ['#shell-skeleton', new FakeElement('shell-skeleton')],
    ['#update', new FakeElement('update')],
    ['#update-reload', new FakeElement('update-reload')],
    ['#update-dismiss', new FakeElement('update-dismiss')],
    ['#offline', new FakeElement('offline')],
    ['#offline-retry', new FakeElement('offline-retry')],
    ['#notice', new FakeElement('notice')],
    ['#stay', new FakeElement('stay')],
    ['#connect', new FakeElement('connect')],
  ]);

  const doc = new FakeEventTarget();
  doc.documentElement = new FakeElement('html');
  doc.head = new FakeElement('head');
  doc.cookie = '';
  doc.visibilityState = 'visible';
  doc.querySelector = sel => elements.get(sel) ?? null;
  doc.querySelectorAll = () => [];
  doc.createElement = () => new FakeElement();

  const sw = new FakeEventTarget();
  sw.controller = controller;
  sw.getRegistration = async () => registration;
  sw.register = async () => registration;

  let reloads = 0;
  const locationObj = {
    href: url.href,
    origin: url.origin,
    protocol: url.protocol,
    hostname: url.hostname,
    pathname: url.pathname,
    search: url.search,
    hash: url.hash,
    reload() { reloads++; },
    replace() {},
  };

  const cacheSet = new Set(cacheNames);
  const deletedCaches = [];
  const cachesObj = {
    async keys() { return [...cacheSet]; },
    async delete(name) {
      deletedCaches.push(name);
      return cacheSet.delete(name);
    },
  };

  const sessionStorage = makeStorage(sessionInitial, sessionOpts);
  const localStorage = makeStorage({});
  const win = new FakeEventTarget();
  win.localStorage = localStorage;
  win.sessionStorage = sessionStorage;
  win.scrollTo = () => {};

  const timers = new Set();
  const realSetTimeout = (fn, ms) => {
    const id = setTimeout(() => {
      timers.delete(id);
      fn();
    }, ms);
    timers.add(id);
    return id;
  };
  const realClearTimeout = (id) => {
    timers.delete(id);
    clearTimeout(id);
  };

  const fetchImpl = async (input, init = {}) => {
    const target = String(input);
    if (target === 'diag' || target.endsWith('/diag')) {
      diagCapture.push(JSON.parse(init.body));
      return { ok: true, status: 200, headers: new Headers(), text: async () => '' };
    }
    if (target.endsWith('/api/info')) {
      return {
        ok: true,
        status: 200,
        headers: new Headers({ 'content-type': 'application/json' }),
        json: async () => ({ version: '1.0.0' }),
      };
    }
    return {
      ok: true,
      status: 200,
      headers: new Headers(),
      body: null,
      text: async () => '{}',
      json: async () => ({}),
    };
  };

  class FakeLinkError extends Error {
    constructor(message) {
      super(message);
      this.name = 'LinkError';
    }
  }

  const fakeWebAssembly = {
    Suspending: function Suspending() {},
    LinkError: FakeLinkError,
    compileStreaming: async () => ({ fakeModule: true }),
    Module: { customSections: () => [] },
  };

  let transformed = BOOT_SOURCE
    .replaceAll('import.meta.url', 'globalThis.__testBootUrl')
    .replace("import('./app.js')", 'globalThis.__testImportApp()')
    .replace("import('./check.js')", 'Promise.resolve({ start() {} })');

  if (typeof timeouts.updateMs === 'number') {
    transformed = transformed.replace(
      'const WASM_MISMATCH_UPDATE_TIMEOUT_MS = 3000;',
      `const WASM_MISMATCH_UPDATE_TIMEOUT_MS = ${timeouts.updateMs};`,
    );
  }
  if (typeof timeouts.activateMs === 'number') {
    transformed = transformed.replace(
      'const WASM_MISMATCH_ACTIVATE_TIMEOUT_MS = 2000;',
      `const WASM_MISMATCH_ACTIVATE_TIMEOUT_MS = ${timeouts.activateMs};`,
    );
  }

  const fakeDate = now === null ? Date : Object.assign(function (...args) { return new Date(...args); }, Date, { now: () => now });

  const sandbox = {
    window: win,
    document: doc,
    location: locationObj,
    navigator: {
      onLine,
      language: 'en',
      languages: ['en'],
      userAgent: 'TestPWA/1.0',
      hardwareConcurrency: 2,
      serviceWorker: sw,
    },
    localStorage,
    sessionStorage,
    Storage: { prototype: {} },
    history: { replaceState() {} },
    matchMedia: () => ({ matches: false, addEventListener() {} }),
    caches: cachesObj,
    fetch: fetchImpl,
    WebAssembly: fakeWebAssembly,
    URL,
    URLSearchParams,
    Headers,
    TextEncoder,
    TextDecoder,
    Uint8Array,
    CustomEvent: class CustomEvent { constructor(type, init) { this.type = type; this.detail = init?.detail; } },
    performance: { now: () => 0 },
    console: { error() {}, log() {}, warn() {} },
    Date: fakeDate,
    setTimeout: realSetTimeout,
    clearTimeout: realClearTimeout,
    setInterval,
    clearInterval,
    btoa,
    atob,
    __testBootUrl: url.href,
    __testImportApp: importApp ?? (async () => ({
      default: async () => {
        throw new FakeLinkError('import function ./app_bg.js:__wbg_fetchIconPack_1234 must be callable');
      },
      start() {},
    })),
  };
  sandbox.globalThis = sandbox;
  sandbox.self = sandbox;

  vm.runInNewContext(`(async () => {\n${transformed}\n})();`, sandbox, { filename: 'apps/web/boot.js' });

  return {
    sandbox,
    win,
    doc,
    sw,
    elements,
    sessionStorage,
    cacheSet,
    deletedCaches,
    diagCapture,
    FakeLinkError,
    get reloads() { return reloads; },
    cleanup() {
      for (const id of timers) clearTimeout(id);
      timers.clear();
    },
  };
}

test('auto-recovers on LinkError when waiting SW arrives after reg.update()', async () => {
  const scope = 'https://app.example/rune/';
  const oldSw = new FakeWorker('activated');
  const reg = new FakeRegistration(scope);
  reg.active = oldSw;
  const newSw = new FakeWorker('installing');
  reg.onUpdate = () => {
    reg.installing = newSw;
    reg.dispatchEvent({ type: 'updatefound' });
    setTimeout(() => {
      reg.installing = null;
      reg.waiting = newSw;
      newSw.setState('installed');
    }, 15);
  };
  newSw.onPostMessage = (msg) => {
    if (msg?.type === 'SKIP_WAITING') {
      setTimeout(() => {
        ctx.sw.controller = newSw;
        newSw.setState('activated');
        ctx.sw.dispatchEvent({ type: 'controllerchange' });
      }, 10);
    }
  };

  const ctx = runBoot({
    href: 'https://app.example/rune/?server=https://app.example',
    controller: oldSw,
    registration: reg,
    cacheNames: ['rune-v2:%2Frune%2F:old123456789'],
    now: 1_700_000_000_000,
  });
  try {
    await flush(120);
    assert.equal(reg.updateCalls, 1);
    assert.deepEqual(newSw.messages, [{ type: 'SKIP_WAITING' }]);
    assert.equal(ctx.reloads, 1);
    assert.deepEqual(ctx.deletedCaches, []);
    assert.equal(ctx.diagCapture.length, 0);
    assert.equal(ctx.sessionStorage.getItem('opencode-rune.wasm-mismatch-reload'), '1700000000000');
    assert.equal(ctx.elements.get('#status').dataset.kind, 'loading');
  } finally {
    ctx.cleanup();
  }
});

test('clears only scoped and legacy rune-v2 caches and reloads when no waiting SW takes over', async () => {
  const scope = 'https://app.example/rune/';
  const oldSw = new FakeWorker('activated');
  const reg = new FakeRegistration(scope);
  reg.active = oldSw;

  const ctx = runBoot({
    href: 'https://app.example/rune/?server=https://app.example',
    controller: oldSw,
    registration: reg,
    cacheNames: [
      'rune-v2:%2Frune%2F:oldbuild1234',
      'rune-v2-abcdef012345',
      'rune-v2:%2F%3Apreview%2F:keepme123456',
      'unrelated-app-cache',
    ],
    now: 1_700_000_000_000,
  });
  try {
    await flush(80);
    assert.equal(reg.updateCalls, 1);
    assert.equal(ctx.reloads, 1);
    assert.deepEqual(ctx.deletedCaches.sort(), [
      'rune-v2-abcdef012345',
      'rune-v2:%2Frune%2F:oldbuild1234',
    ]);
    assert.deepEqual([...ctx.cacheSet].sort(), [
      'rune-v2:%2F%3Apreview%2F:keepme123456',
      'unrelated-app-cache',
    ]);
  } finally {
    ctx.cleanup();
  }
});

test('falls back to cache clear + reload when waiting SW ignores SKIP_WAITING', async () => {
  const scope = 'https://app.example/rune/';
  const oldSw = new FakeWorker('activated');
  const staleWaiting = new FakeWorker('installed');
  const reg = new FakeRegistration(scope);
  reg.active = oldSw;
  reg.waiting = staleWaiting;

  const ctx = runBoot({
    href: 'https://app.example/rune/?server=https://app.example',
    controller: oldSw,
    registration: reg,
    cacheNames: ['rune-v2:%2Frune%2F:old123456789'],
    timeouts: { updateMs: 60, activateMs: 40 },
    now: 1_700_000_000_000,
  });
  try {
    await flush(140);
    assert.deepEqual(staleWaiting.messages, [{ type: 'SKIP_WAITING' }]);
    assert.deepEqual(ctx.deletedCaches, ['rune-v2:%2Frune%2F:old123456789']);
    assert.equal(ctx.reloads, 1);
  } finally {
    ctx.cleanup();
  }
});

test('never reload-loops within 60s cooldown and still shows waiting update banner on start-error', async () => {
  const scope = 'https://app.example/rune/';
  const oldSw = new FakeWorker('activated');
  const reg = new FakeRegistration(scope);
  reg.active = oldSw;
  const newSw = new FakeWorker('installing');
  reg.onUpdate = () => {
    reg.installing = newSw;
    reg.dispatchEvent({ type: 'updatefound' });
    setTimeout(() => {
      reg.installing = null;
      reg.waiting = newSw;
      newSw.setState('installed');
    }, 15);
  };
  newSw.onPostMessage = (msg) => {
    if (msg?.type === 'SKIP_WAITING') {
      ctx.sw.controller = newSw;
      newSw.setState('activated');
      ctx.sw.dispatchEvent({ type: 'controllerchange' });
    }
  };

  const ctx = runBoot({
    href: 'https://app.example/rune/?server=https://app.example',
    controller: oldSw,
    registration: reg,
    cacheNames: ['rune-v2:%2Frune%2F:old123456789'],
    sessionInitial: { 'opencode-rune.wasm-mismatch-reload': String(1_700_000_000_000 - 15_000) },
    now: 1_700_000_000_000,
  });
  try {
    await flush(100);
    assert.equal(ctx.reloads, 0);
    assert.deepEqual(ctx.deletedCaches, []);
    assert.equal(ctx.elements.get('#status').dataset.kind, 'error');
    assert.equal(ctx.elements.get('#update').hidden, false);
    assert.equal(reg.updateCalls, 1);

    // User clicks Reload on the update banner -> sends SKIP_WAITING and reloads cleanly.
    ctx.elements.get('#update-reload').onclick();
    assert.deepEqual(newSw.messages, [{ type: 'SKIP_WAITING' }]);
    assert.equal(ctx.reloads, 1);
  } finally {
    ctx.cleanup();
  }
});

test('allows one-shot recovery again after 60s cooldown expires', async () => {
  const scope = 'https://app.example/rune/';
  const oldSw = new FakeWorker('activated');
  const reg = new FakeRegistration(scope);
  reg.active = oldSw;

  const ctx = runBoot({
    href: 'https://app.example/rune/?server=https://app.example',
    controller: oldSw,
    registration: reg,
    cacheNames: ['rune-v2:%2Frune%2F:old123456789'],
    sessionInitial: { 'opencode-rune.wasm-mismatch-reload': String(1_700_000_000_000 - 65_000) },
    now: 1_700_000_000_000,
  });
  try {
    await flush(80);
    assert.equal(ctx.reloads, 1);
    assert.equal(ctx.sessionStorage.getItem('opencode-rune.wasm-mismatch-reload'), '1700000000000');
  } finally {
    ctx.cleanup();
  }
});

test('does not auto-reload when no Service Worker is controlling the page', async () => {
  const ctx = runBoot({
    href: 'https://app.example/rune/?server=https://app.example',
    controller: null,
    registration: null,
    cacheNames: ['rune-v2:%2Frune%2F:old123456789'],
    now: 1_700_000_000_000,
  });
  try {
    await flush(80);
    assert.equal(ctx.reloads, 0);
    assert.deepEqual(ctx.deletedCaches, []);
    assert.equal(ctx.sessionStorage.getItem('opencode-rune.wasm-mismatch-reload'), null);
    assert.equal(ctx.elements.get('#status').dataset.kind, 'error');
  } finally {
    ctx.cleanup();
  }
});

test('refuses auto-reload safely when sessionStorage throws', async () => {
  const scope = 'https://app.example/rune/';
  const oldSw = new FakeWorker('activated');
  const reg = new FakeRegistration(scope);
  reg.active = oldSw;

  const ctx = runBoot({
    href: 'https://app.example/rune/?server=https://app.example',
    controller: oldSw,
    registration: reg,
    cacheNames: ['rune-v2:%2Frune%2F:old123456789'],
    sessionOpts: { throwOnRead: true, throwOnWrite: true },
    now: 1_700_000_000_000,
  });
  try {
    await flush(80);
    assert.equal(ctx.reloads, 0);
    assert.deepEqual(ctx.deletedCaches, []);
    assert.equal(ctx.elements.get('#status').dataset.kind, 'error');
  } finally {
    ctx.cleanup();
  }
});

test('matches plain WebAssembly.instantiate message and never leaks password to diag', async () => {
  const scope = 'https://app.example/rune/';
  const oldSw = new FakeWorker('activated');
  const reg = new FakeRegistration(scope);
  reg.active = oldSw;
  const diagCapture = [];

  const ctx = runBoot({
    href: 'https://app.example/rune/?server=https://other.example&password=super-secret-value',
    controller: oldSw,
    registration: reg,
    diagCapture,
    importApp: async () => ({
      default: async () => {
        throw new Error('WebAssembly.instantiate(): Import #12 function import requires a callable');
      },
      start() {},
    }),
    now: 1_700_000_000_000,
  });
  try {
    await flush(80);
    assert.equal(ctx.reloads, 1);
    assert.equal(diagCapture.length, 0);
    assert.equal(JSON.stringify(ctx.win.runeStages).includes('super-secret-value'), false);
  } finally {
    ctx.cleanup();
  }
});

test('does not wipe caches or reload on offline LinkError', async () => {
  const scope = 'https://app.example/rune/';
  const oldSw = new FakeWorker('activated');
  const reg = new FakeRegistration(scope);
  reg.active = oldSw;

  const ctx = runBoot({
    href: 'https://app.example/rune/?server=https://app.example',
    onLine: false,
    controller: oldSw,
    registration: reg,
    cacheNames: ['rune-v2:%2Frune%2F:old123456789'],
    now: 1_700_000_000_000,
  });
  try {
    await flush(80);
    assert.equal(ctx.reloads, 0);
    assert.deepEqual(ctx.deletedCaches, []);
    assert.equal(ctx.elements.get('#offline').hidden, false);
  } finally {
    ctx.cleanup();
  }
});

test('activates already-waiting SW on LinkError without deleting caches', async () => {
  const scope = 'https://app.example/';
  const oldSw = new FakeWorker('activated');
  const waitingSw = new FakeWorker('installed');
  const reg = new FakeRegistration(scope);
  reg.active = oldSw;
  reg.waiting = waitingSw;
  waitingSw.onPostMessage = (msg) => {
    if (msg?.type === 'SKIP_WAITING') {
      setTimeout(() => {
        ctx.sw.controller = waitingSw;
        waitingSw.setState('activated');
        ctx.sw.dispatchEvent({ type: 'controllerchange' });
      }, 10);
    }
  };

  const ctx = runBoot({
    href: 'https://app.example/?server=https://app.example',
    controller: oldSw,
    registration: reg,
    cacheNames: ['rune-v2:%2F:old123456789', 'rune-v2:%2Frune%2F:sibling12345'],
    now: 1_700_000_000_000,
  });
  try {
    await flush(100);
    assert.equal(reg.updateCalls, 1);
    assert.deepEqual(waitingSw.messages, [{ type: 'SKIP_WAITING' }]);
    assert.equal(ctx.reloads, 1);
    assert.deepEqual(ctx.deletedCaches, []);
  } finally {
    ctx.cleanup();
  }
});

test('root mount cache clear preserves sibling subpath mount caches', async () => {
  const scope = 'https://app.example/';
  const oldSw = new FakeWorker('activated');
  const reg = new FakeRegistration(scope);
  reg.active = oldSw;

  const ctx = runBoot({
    href: 'https://app.example/?server=https://app.example',
    controller: oldSw,
    registration: reg,
    cacheNames: ['rune-v2:%2F:old123456789', 'rune-v2:%2Frune%2F:sibling12345', 'rune-v2-0123456789ab'],
    now: 1_700_000_000_000,
  });
  try {
    await flush(80);
    assert.equal(ctx.reloads, 1);
    assert.deepEqual(ctx.deletedCaches.sort(), ['rune-v2-0123456789ab', 'rune-v2:%2F:old123456789']);
    assert.deepEqual([...ctx.cacheSet], ['rune-v2:%2Frune%2F:sibling12345']);
  } finally {
    ctx.cleanup();
  }
});

test('non-mismatch start-error does not auto-reload but still wires SW update banner', async () => {
  const scope = 'https://app.example/rune/';
  const oldSw = new FakeWorker('activated');
  const reg = new FakeRegistration(scope);
  reg.active = oldSw;
  const newSw = new FakeWorker('installing');
  reg.onUpdate = () => {
    reg.installing = newSw;
    reg.dispatchEvent({ type: 'updatefound' });
    setTimeout(() => {
      reg.installing = null;
      reg.waiting = newSw;
      newSw.setState('installed');
    }, 15);
  };

  const ctx = runBoot({
    href: 'https://app.example/rune/?server=https://app.example',
    controller: oldSw,
    registration: reg,
    importApp: async () => ({
      default: async () => {
        throw new Error('unexpected runtime startup error');
      },
      start() {},
    }),
    now: 1_700_000_000_000,
  });
  try {
    await flush(100);
    assert.equal(ctx.reloads, 0);
    assert.equal(ctx.elements.get('#status').dataset.kind, 'error');
    assert.equal(ctx.elements.get('#update').hidden, false);
    assert.equal(reg.updateCalls, 1);
  } finally {
    ctx.cleanup();
  }
});

test('clears wasm mismatch cooldown guard once first frame renders (runepresent)', async () => {
  const scope = 'https://app.example/rune/';
  const oldSw = new FakeWorker('activated');
  const reg = new FakeRegistration(scope);
  reg.active = oldSw;

  const ctx = runBoot({
    href: 'https://app.example/rune/?server=https://app.example',
    controller: oldSw,
    registration: reg,
    sessionInitial: { 'opencode-rune.wasm-mismatch-reload': String(1_700_000_000_000 - 5_000) },
    importApp: async () => ({
      default: async () => ({ ok: true }),
      start() {
        ctx.doc.dispatchEvent({ type: 'runepresent' });
      },
    }),
    now: 1_700_000_000_000,
  });
  try {
    await flush(80);
    assert.equal(ctx.reloads, 0);
    assert.equal(ctx.sessionStorage.getItem('opencode-rune.wasm-mismatch-reload'), null);
  } finally {
    ctx.cleanup();
  }
});