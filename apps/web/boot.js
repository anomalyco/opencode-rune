// Every URL in the page is relative to the page, so it runs wherever it's mounted (`/rune/` behind
// a proxy that strips it). Redirect bare mount paths synchronously at top-of-module before kicking
// off any Wasm, module, locale, or API fetches on the doomed pre-redirect document.
const needsSlash = !/\/$|\.html$/.test(location.pathname);
if (needsSlash) location.replace(`${location.pathname}/${location.search}${location.hash}`);

// The page's messages: English is in the page (`scripts/web-page.mjs` writes it from the
// catalog), the user's language comes from its catalog beside the page, which the module reads
// a moment later too. Until it's here the page shows nothing that has words.
/* bounded-response-reader */
// When `scripts/web-page.mjs` runs, it injects `crates/ureq-web/src/body.js` above (`boundedBody`).
// Keep an inline fallback with identical limits and
// `{ status, headers, body, type, redirected, exceeded, limit, length }` shape so
// `startFirstReads()` and `knock()` still work if this script is loaded directly without that build step.
const readBoundedBody = typeof boundedBody === 'function' ? boundedBody : async function (response, url, maxBytes) {
  if (response.type === 'opaqueredirect') {
    return { status: 302, headers: [], body: new Uint8Array(0), type: 'opaqueredirect', redirected: true, exceeded: false, limit: 0, length: null };
  }
  const path = new URL(url, location.href).pathname;
  const message = /\/api\/session\/[^/]+\/message(?:\/|$)/.test(path);
  const single = message && (/[?&]limit=1(?:&|$)/.test(url) || /\/api\/session\/[^/]+\/message\/[^/?]+$/.test(path));
  const explicit = typeof maxBytes === 'number' && Number.isFinite(maxBytes) && maxBytes >= 0 ? Math.floor(maxBytes) : null;
  const defaultLimit = single ? 64 << 20 : message ? 32 << 20 : 64 << 20;
  const limit = response.status >= 300 ? 65536 : explicit !== null ? explicit : defaultLimit;
  const rawLength = response.headers.get('content-length');
  const parsedLength = rawLength !== null && rawLength.trim() !== '' ? Number(rawLength) : NaN;
  const length = Number.isFinite(parsedLength) && parsedLength >= 0 ? parsedLength : null;
  const declaredOver = response.status < 300 && length !== null && length > limit;
  const budget = response.status >= 300 ? limit : declaredOver ? (message ? 8192 : 0) : limit + 1;
  const chunks = [];
  let size = 0;
  let truncated = declaredOver;
  if (response.body) {
    const reader = response.body.getReader();
    try {
      while (size < budget) {
        const { done, value } = await reader.read();
        if (done) break;
        const n = Math.min(budget - size, value.length);
        chunks.push(n === value.length ? value : value.slice(0, n));
        size += n;
      }
      if (size === budget) {
        if (response.status < 300 && !declaredOver && size > limit) {
          truncated = true;
        }
        await reader.cancel();
      }
    } finally { reader.releaseLock(); }
  }
  const exceeded = response.status < 300 && (declaredOver || truncated || size > limit);
  const body = new Uint8Array(size);
  let pos = 0;
  for (const chunk of chunks) { body.set(chunk, pos); pos += chunk.length; }
  return {
    status: response.status,
    headers: [...response.headers],
    body,
    type: response.type ?? 'default',
    redirected: !!response.redirected,
    exceeded,
    limit,
    length,
  };
};
const PAGE = JSON.parse(document.querySelector('#page')?.textContent ?? '{}');
const isPlayground = PAGE.playground === true;
let messages = PAGE.en ?? {};
const say = (key, vars = {}) => (messages[key] ?? PAGE.en?.[key] ?? key).replace(/\{\{(\w+)\}\}/g, (_, name) => vars[name] ?? '');
const status = document.querySelector('#status');
const skeleton = document.querySelector('#shell-skeleton');
const params = new URLSearchParams(location.search);

function readStoredObject(key) {
  try {
    const raw = localStorage.getItem(key);
    if (!raw) return null;
    const parsed = JSON.parse(raw);
    return parsed && typeof parsed === 'object' && !Array.isArray(parsed) ? parsed : null;
  } catch {
    return null;
  }
}

const THEME_COLORS = { light: '#fafafa', dark: '#080808' };
const THEME_STORAGE_KEYS = new Set([
  'opencode.global.dat:rune.settings',
  'opencode.global.dat:theme',
  'opencode.global.dat:settings.v3',
  'opencode-color-scheme',
]);

function normalizeScheme(value) {
  if (typeof value !== 'string') return null;
  const v = value.trim().toLowerCase();
  return v === 'light' || v === 'dark' || v === 'system' ? v : null;
}

function readStoredSchemeFromKey(key) {
  try {
    const raw = localStorage.getItem(key);
    if (raw === null) return null;
    const direct = normalizeScheme(raw);
    if (direct) return direct;
    const parsed = JSON.parse(raw);
    if (typeof parsed === 'string') return normalizeScheme(parsed);
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return null;
    // `features/settings/src/lib.rs` saves `scheme` under `rune.settings.appearance`
    // (`"light" | "dark" | "system"`); also check `theme`, `settings.v3`, and flat fallbacks.
    return normalizeScheme(parsed.appearance)
      ?? normalizeScheme(parsed.colorScheme)
      ?? normalizeScheme(parsed.scheme)
      ?? normalizeScheme(parsed.mode)
      ?? normalizeScheme(parsed.appearance?.colorScheme)
      ?? normalizeScheme(parsed.appearance?.scheme);
  } catch {
    return null;
  }
}

function readStoredScheme() {
  for (const key of THEME_STORAGE_KEYS) {
    const scheme = readStoredSchemeFromKey(key);
    if (scheme) return scheme;
  }
  return null;
}

function syncThemeColorMeta(mode, effective) {
  const metas = document.querySelectorAll('meta[name="theme-color"]');
  const fallbackColor = THEME_COLORS[effective] ?? THEME_COLORS.light;
  if (metas.length === 0) {
    const meta = document.createElement('meta');
    meta.name = 'theme-color';
    meta.content = fallbackColor;
    document.head?.append(meta);
    return;
  }
  for (const meta of metas) {
    let color = fallbackColor;
    if (mode === 'system') {
      const media = meta.getAttribute('media') ?? '';
      if (media.includes('dark')) color = THEME_COLORS.dark;
      else if (media.includes('light')) color = THEME_COLORS.light;
    }
    if (meta.getAttribute('content') !== color) {
      meta.setAttribute('content', color);
    }
  }
}

// Canonical scheme precedence (identical at boot and on live storage updates):
// `?theme=light|dark` URL parameter > stored keys in `THEME_STORAGE_KEYS` order > `'system'`.
const resolveThemeMode = (queryTheme, storedScheme) => queryTheme ?? storedScheme ?? 'system';
const resolveScheme = (mode, systemDark) => (mode === 'system' ? (systemDark ? 'dark' : 'light') : mode);

// Explicit runtime theme / status-bar sync state:
// `{ mode: 'system' | 'light' | 'dark', effective: 'light' | 'dark', lastStored: string | null }`.
let themeState = { mode: 'system', effective: 'light', lastStored: null };

function stepTheme(state, event) {
  if (event.type === 'init') {
    const mode = resolveThemeMode(event.query, event.stored);
    const effective = resolveScheme(mode, event.systemDark);
    return { state: { mode, effective, lastStored: event.stored }, writeAttr: true, writeMeta: true };
  }
  if (event.type === 'storage') {
    if (event.stored === state.lastStored) {
      return { state, writeAttr: false, writeMeta: false };
    }
    const mode = resolveThemeMode(event.query, event.stored);
    const effective = resolveScheme(mode, event.systemDark);
    const changed = mode !== state.mode || effective !== state.effective;
    return {
      state: { mode, effective, lastStored: event.stored },
      writeAttr: changed,
      writeMeta: changed,
    };
  }
  if (event.type === 'media') {
    if (state.mode !== 'system') return { state, writeAttr: false, writeMeta: false };
    const effective = event.systemDark ? 'dark' : 'light';
    return { state: { ...state, effective }, writeAttr: true, writeMeta: true };
  }
  if (event.type === 'attr') {
    const explicit = event.value === 'light' || event.value === 'dark' ? event.value : null;
    if (explicit) {
      if (explicit === state.effective && (state.mode === explicit || state.mode === 'system')) {
        return { state, writeAttr: false, writeMeta: true };
      }
      return { state: { ...state, mode: explicit, effective: explicit }, writeAttr: false, writeMeta: true };
    }
    const effective = event.systemDark ? 'dark' : 'light';
    return { state: { ...state, mode: 'system', effective }, writeAttr: true, writeMeta: true };
  }
  return { state, writeAttr: false, writeMeta: false };
}

// Stamp saved scheme, sidebar state, and mobile titlebar placement synchronously before first
// paint so saved dark mode never flashes `#fafafa` and `#shell-skeleton` matches Frame 0 geometry.
// Keep scheme listeners alive after Frame 1 so iOS/Android PWA status bars track live toggles.
function applyInitialAppearance() {
  const root = document.documentElement;
  const queryThemeArg = params.get('theme');
  const queryTheme = queryThemeArg === 'light' || queryThemeArg === 'dark' ? queryThemeArg : null;
  let sidebarOpen = false;
  let sidebarWidth = null;
  let mobileTitlebar = 'top';
  let storedScheme = null;

  const sidebarClosedArg = params.get('sidebar-closed');
  const sidebarForcedClosed = sidebarClosedArg !== null && sidebarClosedArg !== '0' && sidebarClosedArg !== 'false';
  const queryTabLayout = params.get('tab-layout');

  if (isPlayground) {
    // Default layout is Horizontal Top Tabs; only show the sidebar skeleton when explicitly asked.
    sidebarOpen = !sidebarForcedClosed && (queryTabLayout === 'vertical' || queryTabLayout === 'inbox');
  } else {
    const runeSettings = readStoredObject('opencode.global.dat:rune.settings');
    const settingsV3 = readStoredObject('opencode.global.dat:settings.v3');
    const layout = readStoredObject('opencode.global.dat:layout');
    storedScheme = readStoredScheme();

    // Match `Settings::effective_tab_layout` (`features/settings/src/lib.rs:496`), excluding
    // `Organize::Consolidated` which is disabled on `wasm32` (`features/settings/src/prefs.rs:227`).
    // Default `TabLayout` is `Horizontal` (top tabs, no sidebar), so only open the sidebar
    // skeleton when a sidebar layout is explicitly active and not closed by flag or saved state.
    const navObj = settingsV3?.navigation ?? runeSettings?.newNavigation;
    const newNavOn = navObj?.enabled === true;
    const tabLayout = queryTabLayout ?? settingsV3?.appearance?.tabLayout ?? runeSettings?.tabLayout;
    const hasSidebarLayout = newNavOn
      ? !(navObj?.mode === 'tabs' && navObj?.tabPosition === 'top')
      : (tabLayout === 'vertical' || tabLayout === 'inbox');
    const storedOpen = typeof layout?.sidebar?.opened === 'boolean'
      ? layout.sidebar.opened
      : typeof settingsV3?.appearance?.sidebarOpen === 'boolean'
        ? settingsV3.appearance.sidebarOpen
        : typeof runeSettings?.sidebar_open === 'boolean'
          ? runeSettings.sidebar_open
          : true;
    sidebarOpen = hasSidebarLayout && !sidebarForcedClosed && storedOpen;

    const savedWidth = layout?.tabsSidebarWidth;
    if (typeof savedWidth === 'number' && Number.isFinite(savedWidth) && savedWidth >= 136 && savedWidth <= 640) {
      sidebarWidth = Math.round(savedWidth);
    }

    // `features/settings/src/stored.rs` stores `mobileTitlebarPosition` under
    // `settings.v3.general.mobileTitlebarPosition` (pre-split: `rune.settings.mobileTitlebarPosition`).
    const savedMobilePos = settingsV3?.general?.mobileTitlebarPosition ?? runeSettings?.mobileTitlebarPosition;
    if (savedMobilePos === 'bottom') {
      mobileTitlebar = 'bottom';
    }
  }

  const darkMedia = typeof matchMedia === 'function' ? matchMedia('(prefers-color-scheme: dark)') : null;
  const dispatchTheme = (event) => {
    const { state, writeAttr, writeMeta } = stepTheme(themeState, event);
    themeState = state;
    if (writeAttr && root.dataset.scheme !== state.effective) {
      root.dataset.scheme = state.effective;
    }
    if (writeMeta) {
      syncThemeColorMeta(state.mode, state.effective);
    }
  };

  dispatchTheme({
    type: 'init',
    query: queryTheme,
    stored: storedScheme,
    systemDark: !!darkMedia?.matches,
  });

  if (darkMedia?.addEventListener) {
    darkMedia.addEventListener('change', e => dispatchTheme({ type: 'media', systemDark: e.matches }));
  }

  if (typeof MutationObserver === 'function') {
    new MutationObserver(() => {
      dispatchTheme({ type: 'attr', value: root.dataset.scheme, systemDark: !!darkMedia?.matches });
    }).observe(root, { attributes: true, attributeFilter: ['data-scheme'] });
  }

  if (!isPlayground) {
    let ls = null;
    try { ls = window.localStorage; } catch {}
    const onThemeStorage = () => {
      dispatchTheme({
        type: 'storage',
        stored: readStoredScheme(),
        query: queryTheme,
        systemDark: !!darkMedia?.matches,
      });
    };
    window.addEventListener('storage', event => {
      if (ls && event.storageArea && event.storageArea !== ls) return;
      if (event.key !== null && !THEME_STORAGE_KEYS.has(event.key)) return;
      onThemeStorage();
    });
    if (ls) {
      try {
        const proto = Storage.prototype;
        const origSetItem = proto.setItem;
        const origRemoveItem = proto.removeItem;
        const origClear = proto.clear;
        if (typeof origSetItem === 'function') {
          proto.setItem = function setItem() {
            const result = origSetItem.apply(this, arguments);
            if (this === ls && typeof arguments[0] === 'string' && THEME_STORAGE_KEYS.has(arguments[0])) {
              try { onThemeStorage(); } catch {}
            }
            return result;
          };
        }
        if (typeof origRemoveItem === 'function') {
          proto.removeItem = function removeItem() {
            const result = origRemoveItem.apply(this, arguments);
            if (this === ls && typeof arguments[0] === 'string' && THEME_STORAGE_KEYS.has(arguments[0])) {
              try { onThemeStorage(); } catch {}
            }
            return result;
          };
        }
        if (typeof origClear === 'function') {
          proto.clear = function clear() {
            const result = origClear.apply(this, arguments);
            if (this === ls) {
              try { onThemeStorage(); } catch {}
            }
            return result;
          };
        }
      } catch {}
    }
  }

  root.dataset.sidebar = sidebarOpen ? 'open' : 'closed';
  if (sidebarOpen && sidebarWidth !== null) root.style.setProperty('--sk-side-w', `${sidebarWidth}px`);
  root.dataset.mobileTitlebar = mobileTitlebar;
}
if (!needsSlash) applyInitialAppearance();

// Check JSPI before fetching `app_bg.wasm` so unsupported browsers never waste bandwidth on a
// module they cannot run.
const hasJspi = typeof WebAssembly === 'object' && typeof WebAssembly.Suspending === 'function';
// The browser's languages in order, as the app picks one when none is chosen: the full tag,
// then its language alone. `?language=<id>` or a saved choice in localStorage wins, so the
// catalog fetched here is the one the module's first frame needs (`opencodeInitialLocale`).
function localeId() {
  const tags = PAGE.locales ?? [];
  const known = id => typeof id === 'string' && (id === 'en' || tags.some(([k]) => k === id));
  const arg = params.get('language');
  if (known(arg)) return arg;
  if (!isPlayground) {
    try {
      const saved = JSON.parse(localStorage.getItem('opencode.global.dat:language') ?? 'null')?.locale;
      if (known(saved)) return saved;
    } catch {}
  }
  for (const wanted of navigator.languages ?? [navigator.language]) {
    const w = wanted.toLowerCase();
    const exact = tags.find(([, tag]) => tag.toLowerCase() === w);
    if (exact) return exact[0];
    if (w.startsWith('zh')) return /hant|-tw|-hk|-mo/.test(w) ? 'zht' : 'zh';
    const base = tags.find(([id, tag]) => tag.toLowerCase() === w.split('-')[0] || id === w.split('-')[0]);
    if (base) return base[0];
  }
  return 'en';
}
const initialLocale = needsSlash ? 'en' : localeId();
// Gate localized `#status` text until the chosen locale is ready so English users see "Loading…"
// immediately from `#page` while non-English users never get an English flash before `i18n` lands.
let localeReady = initialLocale === 'en';
let localeLoaded = initialLocale === 'en';
// Explicit `#status` + `#shell-skeleton` display state:
// `{ kind: 'idle' } | { kind: 'loading' } | { kind: 'offline' } | { kind: 'error', key?: string, text: string } | { kind: 'done' }`.
let statusView = { kind: 'idle' };
function setStatus(next) {
  statusView = next;
  if (next.kind === 'done') {
    skeleton?.remove();
    status?.remove();
    return;
  }
  if (skeleton) skeleton.hidden = next.kind !== 'loading';
  if (!status) return;
  status.dataset.kind = next.kind;
  if (next.kind === 'idle' || next.kind === 'offline') { status.textContent = ''; return; }
  if (next.kind === 'loading') { status.textContent = localeReady ? say('rune.web.loading') : ''; return; }
  if (next.key) { status.textContent = localeReady ? say(next.key) : ''; return; }
  status.textContent = next.text;
}
if (!needsSlash) {
  setStatus(hasJspi ? { kind: 'loading' } : { kind: 'error', key: 'rune.web.needsJspi', text: say('rune.web.needsJspi') });
}
async function fetchLocaleCatalog(id) {
  try {
    const response = await fetch(`i18n/${id}.json`, { credentials: 'omit' });
    if (response.ok) {
      const raw = await response.text();
      window.opencodeInitialLocale = [id, raw];
      messages = JSON.parse(raw);
      localeLoaded = true;
    }
  } catch {}
}
const messagesReady = (async () => {
  if (needsSlash) return;
  const id = initialLocale;
  const meta = (PAGE.locales ?? []).find(([k]) => k === id);
  document.documentElement.lang = meta?.[1] ?? id;
  document.documentElement.dir = meta?.[2] ? 'rtl' : 'ltr';
  if (id !== 'en') await fetchLocaleCatalog(id);
  localeReady = true;
  for (const el of document.querySelectorAll('[data-say]')) el.textContent = say(el.dataset.say);
  if (statusView.kind === 'loading' || (statusView.kind === 'error' && statusView.key)) setStatus(statusView);
})();
let localeLoadPromise = messagesReady;
function retryLocaleIfNeeded() {
  if (localeLoaded || initialLocale === 'en') return;
  localeLoadPromise = fetchLocaleCatalog(initialLocale).then(() => {
    for (const el of document.querySelectorAll('[data-say]')) el.textContent = say(el.dataset.say);
  });
}
// How far the page got, for the phone check (`check.js`), which may load after the first ones:
// the sign-in form shown (and why), signed in (and how), the module compiled, an error. Kinds and
// counts only, never an address or a password.
const stages = window.runeStages = [];
const stage = (name, value = '') => {
  const entry = { name, value: String(value).slice(0, 200), at: Math.round(performance.now()) };
  stages.push(entry);
  document.dispatchEvent(new CustomEvent('runestage', { detail: entry }));
};
// `?check=1`: the phone check over the app (`check.js`), started before the app so it reports
// one that never draws too.
if (!needsSlash && params.has('check')) import('./check.js').then(check => check.start({ say, ready: messagesReady })).catch(error => console.error(error));
// Credentials and pairing codes never stay in the address: parsed out of `location.hash`
// (`#pair=<code>`, `#token=<tok>`) and `location.search` (`?password=`, `?auth_token=`) and
// stripped via `history.replaceState` before anything loads or `app.start()` runs so
// `browser_history.rs` never preserves secrets in the URL bar.
// Matches `packages/app/src/runtime/server/api.ts:9-20` and
// `packages/server/src/middleware/authorization.ts:22-38`: `?auth_token=` is
// `base64("opencode:<password>")`, while `#token=` and `?password=` are raw plaintext tokens.
// Unlike official `authFromToken`, fall back to `raw` when not valid UTF-8 `user:password`
// so legacy plaintext tokens still work without decoding alphanumeric strings into garbage.
function decodeAuthToken(raw) {
  if (raw === null) return null;
  try {
    const normalized = raw.trim().replace(/ /g, '+').replace(/-/g, '+').replace(/_/g, '/');
    const padded = normalized.padEnd(normalized.length + (4 - normalized.length % 4) % 4, '=');
    const bytes = Uint8Array.from(atob(padded), c => c.charCodeAt(0));
    const decoded = new TextDecoder('utf-8', { fatal: true }).decode(bytes);
    const colon = decoded.indexOf(':');
    return colon >= 0 ? decoded.slice(colon + 1) : raw;
  } catch {
    return raw;
  }
}
function extractHashAuth(rawHash) {
  const body = rawHash.startsWith('#') ? rawHash.slice(1) : '';
  if (!body) return { pairCode: null, hashToken: null, cleanHash: rawHash, stripped: false };
  const hashParams = new URLSearchParams(body);
  if (!hashParams.has('pair') && !hashParams.has('token')) {
    return { pairCode: null, hashToken: null, cleanHash: rawHash, stripped: false };
  }
  const pairCode = hashParams.get('pair')?.trim() || null;
  const rawHashToken = hashParams.get('token');
  const hashToken = rawHashToken !== null ? (rawHashToken.trim() || null) : null;
  const keptParts = body.split('&').filter(part => {
    if (!part) return false;
    const eq = part.indexOf('=');
    const rawKey = eq >= 0 ? part.slice(0, eq) : part;
    let key = rawKey;
    try { key = decodeURIComponent(rawKey.replace(/\+/g, ' ')); } catch {}
    return key !== 'pair' && key !== 'token';
  });
  return {
    pairCode,
    hashToken,
    cleanHash: keptParts.length ? `#${keptParts.join('&')}` : '',
    stripped: true,
  };
}
const hashAuth = !needsSlash
  ? extractHashAuth(location.hash)
  : { pairCode: null, hashToken: null, cleanHash: location.hash, stripped: false };
let pendingPairCode = hashAuth.pairCode;
const rawPassword = params.get('password');
const rawAuthToken = params.get('auth_token');
const rawCredential = hashAuth.hashToken !== null
  ? hashAuth.hashToken
  : rawPassword !== null
    ? rawPassword
    : decodeAuthToken(rawAuthToken);
let password = rawCredential?.trim() || null;
if (!needsSlash && (rawPassword !== null || rawAuthToken !== null || hashAuth.stripped)) {
  params.delete('password');
  params.delete('auth_token');
  const q = params.toString();
  history.replaceState(null, '', location.pathname + (q ? `?${q}` : '') + hashAuth.cleanHash);
}
// The module, fetched and stream-compiled as the page starts so every supported browser
// (including Safari/WebKit) compiles Wasm in the background during `/api/info`, sign-in, i18n,
// and `app.js` loading, while keeping compiled code beside its HTTP cache copy. Nothing else
// reads or clones the fetch response (a clone kept ~58 MB alive until the next GC).
const wasmUrl = new URL(PAGE.build ? `app_bg.wasm?v=${PAGE.build}` : 'app_bg.wasm', import.meta.url);
const download = url => fetch(url);
const OFFLINE_RELOAD_KEY = 'opencode-rune.offline-module-reload';
let loadedAppModule = null;
let modulePoisoned = false;
let autoRetriedOffline = false;
let noFrameTimer = null;

function reloadOnceForPoisonedModule() {
  if (!modulePoisoned || !navigator.onLine) return false;
  try {
    if (sessionStorage.getItem(OFFLINE_RELOAD_KEY)) return false;
    sessionStorage.setItem(OFFLINE_RELOAD_KEY, '1');
  } catch {
    return false;
  }
  if (noFrameTimer !== null) {
    clearTimeout(noFrameTimer);
    noFrameTimer = null;
  }
  location.reload();
  return true;
}

function clearOfflineReloadGuard() {
  try { sessionStorage.removeItem(OFFLINE_RELOAD_KEY); } catch {}
}

// Enable `WebAssembly.compileStreaming` on all browsers (not only Chromium's warming path);
// if streaming compilation fails online (e.g. an old server's MIME type), fall back to a fresh
// `Response` for `wasm-bindgen`'s own loader. Overlap `WebAssembly.instantiate` (`app.default`)
// with `/api/info` (`knockAny`) and `i18n` loading; track failure metadata so `boot()` replaces
// rejected loads (reusing a fulfilled `app.js` or reloading once if HTML's moduleMap cached a failure).
function startWasmLoad() {
  const load = {
    compiled: null,
    ready: null,
    failed: false,
    error: null,
    offlineFailure: false,
    moduleFailed: false,
  };
  const fetched = download(wasmUrl);
  const appModule = loadedAppModule
    ? Promise.resolve(loadedAppModule)
    : import('./app.js').then(mod => {
        loadedAppModule = mod;
        return mod;
      }, err => {
        load.moduleFailed = true;
        if (!navigator.onLine) {
          load.offlineFailure = true;
          modulePoisoned = true;
        }
        throw err;
      });
  appModule.catch(() => {});
  const compiled = typeof WebAssembly.compileStreaming === 'function'
    ? WebAssembly.compileStreaming(fetched).catch(err => {
        if (!navigator.onLine) {
          load.offlineFailure = true;
          throw err;
        }
        return download(wasmUrl);
      })
    : fetched;
  compiled.catch(() => {
    if (!navigator.onLine) load.offlineFailure = true;
  });
  const ready = Promise.all([appModule, compiled]).then(async ([app, mod]) => {
    const wasm = await app.default({ module_or_path: mod });
    globalThis.__runeWasm = wasm;
    return { app, wasm };
  });
  // Attach a rejection handler now so early failures (e.g. while `#connect` is open) never raise
  // `unhandledrejection`; record failure metadata so `boot()` starts a fresh load when back online.
  ready.catch(err => {
    load.failed = true;
    load.error = err;
    if (!navigator.onLine) load.offlineFailure = true;
    if (load.moduleFailed && load.offlineFailure) modulePoisoned = true;
  });
  load.compiled = compiled;
  load.ready = ready;
  return load;
}
let wasmLoad = !needsSlash && hasJspi ? startWasmLoad() : null;
// Chromium compiles each function of the module the first time it runs, on the thread that runs
// it: about 7,000 before the first frame (180 ms of this page's thread) and 700 more under the
// first click and key. Workers given the same compiled module share its code with the page, so
// each calls a lane of those functions, in the order the page first runs them, while the page
// reads its storage and server: each compiles, then traps at once on a stack pointer near 0
// (`scripts/web-warm.mjs`, `warm.js`). Nothing they run reaches the page: their instances have
// memories of their own (8 MB each, gone when they finish) and imports that throw. A lane that
// stops answering is ended and goes on after the function it stopped in. Safari and Firefox
// compile ahead of a function's first run, and a module without the lanes (`rune.warm`) has none.
// Gate warming on `hardwareConcurrency >= 4` and scale workers down on low-core devices to avoid
// mobile CPU contention, and terminate every active worker when `app.start()` begins.
const cores = navigator.hardwareConcurrency ?? 2;
const warming = !needsSlash && hasJspi && !!navigator.userAgentData && !(navigator.deviceMemory < 4) && cores >= 4;
const warmWorkerCount = warming ? Math.min(3, Math.max(1, (cores >> 1) - 1)) : 0;
const warmer = warming ? new URL('warm.js', import.meta.url) : null;
const spawnWarmer = () => {
  if (!warmer) return null;
  try { return new Worker(warmer, { name: 'warm' }); } catch { return null; }
};
// Explicit warming lifecycle state:
// `{ kind: 'idle' } | { kind: 'active', workers: Set<Worker>, timers: Set<number> } | { kind: 'stopped' }`.
const initialLanes = warmWorkerCount > 0
  ? Array.from({ length: warmWorkerCount }, spawnWarmer).filter(Boolean)
  : [];
let warmState = initialLanes.length > 0
  ? { kind: 'active', workers: new Set(initialLanes), timers: new Set() }
  : { kind: 'idle' };
function stopWarming() {
  if (warmState.kind !== 'active') {
    warmState = { kind: 'stopped' };
    return;
  }
  const { workers, timers } = warmState;
  warmState = { kind: 'stopped' };
  for (const timer of timers) clearInterval(timer);
  timers.clear();
  for (const worker of workers) {
    worker.onmessage = null;
    worker.onerror = null;
    worker.terminate();
  }
  workers.clear();
}
if (warmState.kind === 'active' && wasmLoad) {
  const laneCount = initialLanes.length;
  wasmLoad.compiled.then((compiled) => {
    if (warmState.kind !== 'active') return;
    if (!(compiled instanceof WebAssembly.Module) || !WebAssembly.Module.customSections(compiled, 'rune.warm').length) {
      stopWarming();
      return;
    }
    const run = (worker, lane, after = -1) => {
      if (warmState.kind !== 'active') {
        worker.terminate();
        return;
      }
      const state = warmState;
      let at = after;
      let heard = performance.now();
      const finish = () => {
        clearInterval(watch);
        state.timers.delete(watch);
        worker.onmessage = null;
        worker.onerror = null;
        worker.terminate();
        state.workers.delete(worker);
        if (warmState === state && state.workers.size === 0) {
          warmState = { kind: 'stopped' };
        }
      };
      const watch = setInterval(() => {
        if (warmState !== state) {
          clearInterval(watch);
          return;
        }
        if (performance.now() - heard < 1000) return;
        clearInterval(watch);
        state.timers.delete(watch);
        worker.onmessage = null;
        worker.onerror = null;
        worker.terminate();
        state.workers.delete(worker);
        const next = spawnWarmer();
        if (next && warmState === state) {
          state.workers.add(next);
          run(next, lane, at + 32);
        } else if (next) {
          next.terminate();
        } else if (warmState === state && state.workers.size === 0) {
          warmState = { kind: 'stopped' };
        }
      }, 250);
      state.timers.add(watch);
      worker.onmessage = ({ data }) => {
        if (warmState !== state) { finish(); return; }
        heard = performance.now();
        if (data >= 0) { at = data; return; }
        finish();
      };
      worker.onerror = () => finish();
      worker.postMessage({ module: compiled, lane, count: laneCount, after });
    };
    initialLanes.forEach((worker, lane) => run(worker, lane));
  }, () => stopWarming());
}
// `URL.parse` landed in Safari 18 / Chrome 126 / Firefox 126; guard with `new URL` so
// pre-17.4 iOS Safari reaches the localized `needsJspi` error instead of throwing a `TypeError`.
const parseUrl = (input, base) => {
  try {
    return base === undefined ? new URL(input) : new URL(input, base);
  } catch {
    return null;
  }
};
const originOf = url => parseUrl(url)?.origin ?? '';
const isSameOrigin = url => !!location.origin && location.origin !== 'null' && originOf(url) === location.origin;
const loopback = host => ['localhost', '127.0.0.1', '[::1]'].includes(host);
const basic = pw => `Basic ${btoa(String.fromCharCode(...new TextEncoder().encode(`opencode:${pw.trim()}`)))}`;
const authOf = pw => pw?.trim() ? basic(pw) : '';
const isBlockedHttp = base => location.protocol === 'https:' && /^http:\/\//i.test(base) && !loopback(parseUrl(base)?.hostname ?? '');
// Explicit state for pre-started API reads handed off via `window.opencodeStarted`:
// `{ kind: 'idle' } | { kind: 'active', base, auth, controllers, map }`.
let firstReads = { kind: 'idle' };
let lastKnockInfo = null;
function stashKnockInfo(map, base, auth) {
  if (!lastKnockInfo || lastKnockInfo.base !== base || lastKnockInfo.auth !== auth) return;
  const done = lastKnockInfo.done;
  map.set(`${base}/api/info`, {
    auth,
    controller: new AbortController(),
    promise: Promise.resolve(done),
    done,
  });
}
function clearFirstReads() {
  if (firstReads.kind === 'active') {
    for (const controller of firstReads.controllers) controller.abort();
    firstReads = { kind: 'idle' };
  }
  delete window.opencodeStarted;
}
// Drop our module reference once Wasm adopts `window.opencodeStarted` so prefetched response
// buffers (up to 32 MiB) can be garbage-collected instead of pinned for the tab's lifetime.
function releaseFirstReads() {
  firstReads = { kind: 'idle' };
  lastKnockInfo = null;
}
// Tier-0 lightweight first reads only (3-4 requests, leaving room under HTTP/1.1's 6-socket
// per-origin limit so `/api/info` and the active session never queue behind `/api/{model,agent,
// provider,config}`). Keep the session list path in sync with `opencode_kit::client::SESSION_INDEX_PATH`
// and the `?session=` page size in sync with `session_pages::LATEST` (`crates/opencode-runtime/src/
// machines/pages.rs`). Fired alongside `knockAny()` (after `knock` claims socket #1) and reused in
// `boot()` if auth matches, or aborted and discarded cleanly on 401/error.
function startFirstReads(targetServer = server ?? params.get('server'), targetPassword = password) {
  const base = (targetServer ?? '').trim().replace(/\/+$/, '');
  if (!base || isBlockedHttp(base)) return;
  const auth = authOf(targetPassword);
  if (firstReads.kind === 'active' && firstReads.base === base && firstReads.auth === auth && window.opencodeStarted === firstReads.map) {
    stashKnockInfo(firstReads.map, base, auth);
    return;
  }
  clearFirstReads();
  const paths = ['/api/project', '/api/session?parentID=null&archived=false&order=desc&limit=500', '/api/session/active'];
  const rawSid = (params.get('session')?.trim() ?? '').replace(/^@session:/, '');
  const sessionPath = /^ses_[A-Za-z0-9_-]+$/.test(rawSid) ? `/api/session/${encodeURIComponent(rawSid)}/message?limit=12&order=desc` : null;
  if (sessionPath) paths.push(sessionPath);
  const controllers = [];
  const map = new Map();
  stashKnockInfo(map, base, auth);
  for (const path of paths) {
    const url = base + path;
    const headers = auth ? { Authorization: auth } : {};
    // Match `Server::read_message_page(..., explicit_open = true)` (`crates/opencode-kit/src/client/http.rs`).
    if (path === sessionPath) headers['X-OpenCode-Capabilities'] = 'experimental-media-uri';
    // Per-entry AbortController so timing out one slow endpoint in `ureq_web` never aborts
    // healthy prefetches. `done` holds the answer once it's in, so Wasm takes it in 0 ms.
    const controller = new AbortController();
    controllers.push(controller);
    const entry = { auth, controller, promise: null, done: undefined };
    entry.promise = fetch(url, { headers, credentials: 'omit', cache: 'no-store', redirect: 'manual', signal: controller.signal }).then(async (r) => {
      // Only discard 401/403 and opaque/explicit 3xx redirects while `map` is still speculative
      // (`window.opencodeStarted === map`). Once Wasm has adopted `map`, preserve
      // `{ status, headers, body, type, redirected }` so `ureq_web` surfaces HTTP 3xx / 401 / 403
      // directly instead of turning them into `CONN_FAILED`.
      const isRedirect = r.type === 'opaqueredirect' || (r.status >= 300 && r.status < 400);
      if ((isRedirect || r.status === 401 || r.status === 403) && window.opencodeStarted === map) {
        map.delete(url);
        throw new Error(isRedirect ? `redirected: ${r.status || 302}` : `http status: ${r.status}`);
      }
      entry.done = await readBoundedBody(r, url);
      return entry.done;
    });
    // Seen here so one nobody takes up isn't an unhandled rejection; drop failed speculative
    // entries only while `map` is still un-adopted so Wasm re-fetches cleanly.
    entry.promise.catch(() => {
      if (window.opencodeStarted === map) map.delete(url);
    });
    map.set(url, entry);
  }
  firstReads = { kind: 'active', base, auth, controllers, map };
  window.opencodeStarted = map;
}
// True once we know this page is hosted directly by an OpenCode server (same-origin `/api/info`
// answered as OpenCode, or auth-challenged), rather than the dev static harness (`web-serve.ts`).
let hostedByServer = false;
// A page that doesn't start says so to its server's log (`POST diag`, `web-serve.ts`): an error
// on the way, or no first frame 45 s after it began, with the words it shows. No address or
// password, as `report`'s. Suppressed quietly when hosted by an OpenCode server or once `diag`
// answers 404/405.
let diagSupported = true;
function postDiag(payload) {
  if (!diagSupported || hostedByServer) return Promise.resolve(false);
  return fetch('diag', {
    method: 'POST',
    credentials: 'omit',
    headers: { 'content-type': 'application/json' },
    keepalive: true,
    body: JSON.stringify(payload),
  }).then(response => {
    if (response.status === 404 || response.status === 405) {
      diagSupported = false;
      return false;
    }
    return response.ok;
  }).catch(() => false);
}
const unstarted = (stage, words) => postDiag({ stage, source: String(words ?? '').slice(0, 300), ua: navigator.userAgent, standalone: matchMedia('(display-mode: standalone)').matches || navigator.standalone === true });
// Explicit service-worker update prompt state:
// `{ kind: 'idle' } | { kind: 'ready', worker: ServiceWorker } | { kind: 'dismissed', worker: ServiceWorker } | { kind: 'applying', worker: ServiceWorker } | { kind: 'superseded' } | { kind: 'supersededDismissed' } | { kind: 'reloading' }`.
let swUpdate = { kind: 'idle' };
let swControlWired = false;
// Track the exact controller identity observed when this page booted so first-install activation
// (initial controller === null) and duplicate events for the same controller never prompt reload.
let activeSwController = navigator.serviceWorker?.controller ?? null;
let activeSwScriptUrl = activeSwController?.scriptURL ?? null;
const expectedSwScope = new URL('./', location.href).href;
const watchedRegistrations = new WeakSet();
const trackedWorkers = new WeakSet();
const updateBar = document.querySelector('#update');
const updateReloadBtn = document.querySelector('#update-reload');
const updateDismissBtn = document.querySelector('#update-dismiss');

function reportClientBuildToSw(controller) {
  if (!controller || !PAGE.build) return;
  try {
    controller.postMessage({ type: 'CLIENT_BUILD', build: PAGE.build });
  } catch {}
}

function stepSwUpdate(state, event) {
  switch (event.type) {
    case 'waiting':
      if (!event.worker || state.kind === 'reloading' || state.kind === 'applying' || state.kind === 'superseded') {
        return { state, effect: 'none' };
      }
      if ((state.kind === 'ready' || state.kind === 'dismissed') && state.worker === event.worker) {
        return { state, effect: 'none' };
      }
      return { state: { kind: 'ready', worker: event.worker }, effect: 'show' };
    case 'dismiss':
      if (state.kind === 'ready') {
        return { state: { kind: 'dismissed', worker: state.worker }, effect: 'hide' };
      }
      if (state.kind === 'superseded') {
        return { state: { kind: 'supersededDismissed' }, effect: 'hide' };
      }
      return { state, effect: 'none' };
    case 'reload':
      if (state.kind === 'superseded') {
        return { state: { kind: 'reloading' }, effect: 'reload' };
      }
      if (state.kind !== 'ready') return { state, effect: 'none' };
      if (state.worker.state === 'activated' || event.controller === state.worker) {
        return { state: { kind: 'reloading' }, effect: 'reload' };
      }
      return { state: { kind: 'applying', worker: state.worker }, effect: 'skipWaiting', worker: state.worker };
    case 'controllerchange':
      if (state.kind === 'reloading') return { state, effect: 'none' };
      if (state.kind === 'applying') {
        return { state: { kind: 'reloading' }, effect: 'reload' };
      }
      // Only treat `controllerchange` as a sibling-tab upgrade when an existing active controller
      // was replaced by a genuinely different ServiceWorker instance.
      if (event.replaced) {
        return { state: { kind: 'superseded' }, effect: 'show' };
      }
      return { state, effect: 'none' };
    case 'redundant':
      if ((state.kind === 'ready' || state.kind === 'dismissed' || state.kind === 'applying') && state.worker === event.worker) {
        return { state: { kind: 'idle' }, effect: 'hide' };
      }
      return { state, effect: 'none' };
    default:
      return { state, effect: 'none' };
  }
}

function dispatchSwUpdate(event) {
  const { state, effect, worker } = stepSwUpdate(swUpdate, event);
  swUpdate = state;
  if (effect === 'show') {
    if (updateReloadBtn) updateReloadBtn.disabled = false;
    if (updateBar) updateBar.hidden = false;
  } else if (effect === 'hide') {
    if (updateBar) updateBar.hidden = true;
    if (updateReloadBtn) updateReloadBtn.disabled = false;
  } else if (effect === 'skipWaiting') {
    if (updateReloadBtn) updateReloadBtn.disabled = true;
    try {
      worker.postMessage({ type: 'SKIP_WAITING' });
    } catch {
      swUpdate = { kind: 'reloading' };
      location.reload();
    }
  } else if (effect === 'reload') {
    location.reload();
  }
}

function observeControllerChange(sw) {
  const next = sw.controller ?? null;
  if (!next) return;
  const prev = activeSwController;
  const prevUrl = activeSwScriptUrl;
  activeSwController = next;
  activeSwScriptUrl = next.scriptURL ?? null;
  reportClientBuildToSw(next);
  // First-install activation (`prev === null`) or duplicate signal for the identical controller.
  if (!prev || next === prev) return;
  const replaced = next !== prev || (prevUrl !== null && activeSwScriptUrl !== prevUrl);
  dispatchSwUpdate({ type: 'controllerchange', replaced });
}

function watchServiceWorkerRegistration(reg) {
  const sw = navigator.serviceWorker;
  if (!reg || !sw || reg.scope !== expectedSwScope) return;
  if (sw.controller) {
    if (!activeSwController) {
      activeSwController = sw.controller;
      activeSwScriptUrl = sw.controller.scriptURL ?? null;
    }
    reportClientBuildToSw(sw.controller);
  }
  if (!swControlWired) {
    swControlWired = true;
    sw.addEventListener('controllerchange', () => observeControllerChange(sw));
    if (updateReloadBtn) updateReloadBtn.onclick = () => dispatchSwUpdate({ type: 'reload', controller: sw.controller ?? null });
    if (updateDismissBtn) updateDismissBtn.onclick = () => dispatchSwUpdate({ type: 'dismiss' });
  }
  const trackWorker = (worker) => {
    if (!worker || trackedWorkers.has(worker)) return;
    trackedWorkers.add(worker);
    const check = () => {
      if (worker.state === 'installed' && sw.controller) {
        dispatchSwUpdate({ type: 'waiting', worker });
      } else if (worker.state === 'activated' && sw.controller === worker) {
        observeControllerChange(sw);
      } else if (worker.state === 'redundant') {
        dispatchSwUpdate({ type: 'redundant', worker });
      }
    };
    worker.addEventListener('statechange', check);
    check();
  };
  if (reg.waiting && sw.controller) {
    trackWorker(reg.waiting);
    dispatchSwUpdate({ type: 'waiting', worker: reg.waiting });
  }
  if (reg.installing) trackWorker(reg.installing);
  if (!watchedRegistrations.has(reg)) {
    watchedRegistrations.add(reg);
    reg.addEventListener('updatefound', () => trackWorker(reg.installing));
    let lastCheck = Date.now();
    document.addEventListener('visibilitychange', () => {
      if (document.visibilityState !== 'visible' || !navigator.onLine) return;
      const now = Date.now();
      if (now - lastCheck < 60000) return;
      lastCheck = now;
      reg.update().catch(() => {});
    });
  }
}
const WASM_MISMATCH_RELOAD_KEY = 'opencode-rune.wasm-mismatch-reload';
const WASM_MISMATCH_UPDATE_TIMEOUT_MS = 3000;
const WASM_MISMATCH_ACTIVATE_TIMEOUT_MS = 2000;
const LEGACY_SW_CACHE_RE = /^rune-v2-[0-9a-f]{12}$/;
let wasmMismatchRecovering = false;

function isWasmMismatchError(error) {
  if (typeof WebAssembly === 'object' && typeof WebAssembly.LinkError === 'function' && error instanceof WebAssembly.LinkError) {
    return true;
  }
  if (error && typeof error === 'object' && error.name === 'LinkError') {
    return true;
  }
  const text = error instanceof Error ? error.message : String(error ?? '');
  return /import function .* must be callable|function import requires a callable|WebAssembly\.instantiate(?:Streaming)?\(\): Import #|incompatible import type|import object field .* is not a function/i.test(text);
}

function isScopedOrLegacySwCache(name, scopeUrl = expectedSwScope) {
  if (typeof name !== 'string') return false;
  const scopePath = new URL(scopeUrl).pathname;
  const prefix = `rune-v2:${encodeURIComponent(scopePath)}:`;
  return name.startsWith(prefix) || LEGACY_SW_CACHE_RE.test(name);
}

function canAttemptWasmMismatchReload() {
  try {
    return sessionStorage.getItem(WASM_MISMATCH_RELOAD_KEY) === null;
  } catch {
    return false;
  }
}

function recordWasmMismatchReload() {
  try {
    sessionStorage.setItem(WASM_MISMATCH_RELOAD_KEY, '1');
    return true;
  } catch {
    return false;
  }
}

function clearWasmMismatchReloadGuard() {
  try { sessionStorage.removeItem(WASM_MISMATCH_RELOAD_KEY); } catch {}
}

async function getScopedSwRegistration() {
  const sw = navigator.serviceWorker;
  if (!sw || typeof sw.getRegistration !== 'function') return null;
  try {
    const reg = await sw.getRegistration('./');
    if (reg && reg.scope === expectedSwScope) return reg;
  } catch {}
  return null;
}

async function ensureServiceWorkerWatched({ update = false } = {}) {
  if (needsSlash || isPlayground) return null;
  const reg = await getScopedSwRegistration();
  if (!reg) return null;
  watchServiceWorkerRegistration(reg);
  if (update && navigator.onLine && typeof reg.update === 'function') {
    reg.update().catch(() => {});
  }
  return reg;
}

async function clearScopedSwCaches(scopeUrl = expectedSwScope) {
  if (typeof caches === 'undefined' || typeof caches?.keys !== 'function') return 0;
  let removed = 0;
  try {
    const names = await caches.keys();
    for (const name of names) {
      if (isScopedOrLegacySwCache(name, scopeUrl)) {
        if (await caches.delete(name).catch(() => false)) removed++;
      }
    }
  } catch {}
  return removed;
}

function waitForWaitingWorker(reg, sw, timeoutMs = WASM_MISMATCH_UPDATE_TIMEOUT_MS) {
  const initialController = sw.controller ?? null;
  return new Promise(resolve => {
    let settled = false;
    let updateDone = false;
    const tracked = new Set();
    const cleanups = [];
    const finish = (result) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      for (const fn of cleanups) {
        try { fn(); } catch {}
      }
      resolve(result);
    };
    const addListener = (target, type, fn) => {
      if (!target || typeof target.addEventListener !== 'function') return;
      target.addEventListener(type, fn);
      cleanups.push(() => target.removeEventListener?.(type, fn));
    };
    const maybeDone = () => {
      if (!updateDone || reg.installing) return;
      if (reg.waiting) finish({ kind: 'waiting', worker: reg.waiting });
      else finish({ kind: 'none' });
    };
    const watchWorker = (worker) => {
      if (!worker || tracked.has(worker)) return;
      tracked.add(worker);
      const onState = () => {
        if (worker.state === 'installed') {
          finish({ kind: 'waiting', worker });
        } else if (worker.state === 'activated' && sw.controller === worker) {
          finish({ kind: 'controllerchange' });
        } else if (worker.state === 'redundant') {
          maybeDone();
        }
      };
      addListener(worker, 'statechange', onState);
      onState();
    };
    const timer = setTimeout(() => {
      finish(reg.waiting ? { kind: 'waiting', worker: reg.waiting } : { kind: 'timeout', worker: null });
    }, timeoutMs);
    addListener(sw, 'controllerchange', () => {
      const controller = sw.controller ?? null;
      if (controller && controller !== initialController && (controller === reg.active || tracked.has(controller))) {
        finish({ kind: 'controllerchange' });
      }
    });
    addListener(reg, 'updatefound', () => watchWorker(reg.installing));
    if (reg.installing) watchWorker(reg.installing);
    Promise.resolve()
      .then(() => (typeof reg.update === 'function' ? reg.update() : undefined))
      .catch(() => {})
      .finally(() => {
        updateDone = true;
        if (reg.installing) watchWorker(reg.installing);
        else maybeDone();
      });
  });
}

function activateWaitingWorker(worker, sw, timeoutMs = WASM_MISMATCH_ACTIVATE_TIMEOUT_MS) {
  if (!worker) return Promise.resolve(false);
  if (worker.state === 'activated' && sw.controller === worker) return Promise.resolve(true);
  return new Promise(resolve => {
    let settled = false;
    const finish = (activated) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      sw.removeEventListener?.('controllerchange', onControllerChange);
      worker.removeEventListener?.('statechange', onStateChange);
      resolve(activated);
    };
    const onControllerChange = () => {
      if (sw.controller === worker) finish(true);
    };
    const onStateChange = () => {
      if (worker.state === 'activated' && sw.controller === worker) finish(true);
      else if (worker.state === 'redundant') finish(false);
    };
    const timer = setTimeout(() => finish(false), timeoutMs);
    sw.addEventListener?.('controllerchange', onControllerChange);
    worker.addEventListener?.('statechange', onStateChange);
    try {
      worker.postMessage({ type: 'SKIP_WAITING' });
    } catch {
      finish(false);
    }
  });
}

// One-shot self-healing recovery when an active Service Worker serves a stale `app.js` paired
// with a newer `app_bg.wasm` (throwing `WebAssembly.LinkError`). Guarded by a session-scoped
// `sessionStorage` sentinel cleared only on `runepresent` so a genuinely broken server build
// never reload-loops.
async function recoverFromWasmMismatch(error) {
  if (needsSlash || isPlayground || wasmMismatchRecovering) return false;
  if (!navigator.onLine || !isWasmMismatchError(error)) return false;
  const sw = navigator.serviceWorker;
  if (!sw?.controller) return false;
  const reg = await getScopedSwRegistration();
  if (!reg) return false;
  watchServiceWorkerRegistration(reg);
  if (!canAttemptWasmMismatchReload()) return false;
  if (!recordWasmMismatchReload()) return false;
  wasmMismatchRecovering = true;
  stage('recover', 'wasm-mismatch');
  try {
    const update = await waitForWaitingWorker(reg, sw, WASM_MISMATCH_UPDATE_TIMEOUT_MS);
    let tookOver = update.kind === 'controllerchange';
    if (!tookOver && update.kind === 'waiting' && update.worker) {
      tookOver = await activateWaitingWorker(update.worker, sw, WASM_MISMATCH_ACTIVATE_TIMEOUT_MS);
    }
    if (!tookOver) {
      await clearScopedSwCaches(expectedSwScope);
    }
    if (swUpdate.kind !== 'reloading') {
      swUpdate = { kind: 'reloading' };
      location.reload();
    }
    return true;
  } catch {
    wasmMismatchRecovering = false;
    return false;
  }
}

if (!needsSlash && !isPlayground) {
  // Check any already-parked waiting worker for this exact mount scope on load without
  // triggering an extra network fetch or touching a parent `/` service worker.
  ensureServiceWorkerWatched();
}

// Explicit cold-offline recovery state:
// `{ kind: 'idle' } | { kind: 'waiting', onOnline: () => void } | { kind: 'retrying' }`.
let offlineState = { kind: 'idle' };
const offlineBox = document.querySelector('#offline');
const offlineRetryBtn = document.querySelector('#offline-retry');

function stepOffline(state, event) {
  switch (event.type) {
    case 'fail':
      return {
        state: { kind: 'waiting', onOnline: event.onOnline },
        removeListener: state.kind === 'waiting' ? state.onOnline : null,
        addListener: event.onOnline,
        show: true,
        runBoot: false,
      };
    case 'retry':
      if (state.kind !== 'waiting') {
        return { state, removeListener: null, addListener: null, show: null, runBoot: false };
      }
      return {
        state: { kind: 'retrying' },
        removeListener: state.onOnline,
        addListener: null,
        show: false,
        runBoot: true,
      };
    case 'clear':
      return {
        state: { kind: 'idle' },
        removeListener: state.kind === 'waiting' ? state.onOnline : null,
        addListener: null,
        show: false,
        runBoot: false,
      };
    default:
      return { state, removeListener: null, addListener: null, show: null, runBoot: false };
  }
}

function dispatchOffline(event) {
  const { state, removeListener, addListener, show, runBoot } = stepOffline(offlineState, event);
  offlineState = state;
  if (removeListener) window.removeEventListener('online', removeListener);
  if (addListener) window.addEventListener('online', addListener, { once: true });
  if (show === true) {
    if (offlineBox) offlineBox.hidden = false;
    setStatus({ kind: 'offline' });
  } else if (show === false) {
    if (offlineBox) offlineBox.hidden = true;
  }
  if (runBoot) {
    wasmLoad = null;
    if (reloadOnceForPoisonedModule()) return;
    retryLocaleIfNeeded();
    boot();
  }
}
if (offlineRetryBtn) {
  offlineRetryBtn.onclick = () => dispatchOffline({ type: 'retry' });
}

const OPTIMISTIC_SKIP_KEY = 'opencode-rune.optimistic-skip';
const OPTIMISTIC_REJECT_KEY = 'opencode-rune.optimistic-reject';
function canWriteOptimisticSkip() {
  try {
    if (sessionStorage.getItem(OPTIMISTIC_SKIP_KEY) === '1') return false;
    const probeKey = `${OPTIMISTIC_SKIP_KEY}.probe`;
    sessionStorage.setItem(probeKey, '1');
    const ok = sessionStorage.getItem(probeKey) === '1';
    sessionStorage.removeItem(probeKey);
    return ok;
  } catch {
    return false;
  }
}
function markOptimisticSkip(rejection = null) {
  try {
    sessionStorage.setItem(OPTIMISTIC_SKIP_KEY, '1');
    if (rejection) sessionStorage.setItem(OPTIMISTIC_REJECT_KEY, JSON.stringify(rejection));
    else sessionStorage.removeItem(OPTIMISTIC_REJECT_KEY);
    return sessionStorage.getItem(OPTIMISTIC_SKIP_KEY) === '1';
  } catch {
    return false;
  }
}
function clearOptimisticSkip() {
  try {
    sessionStorage.removeItem(OPTIMISTIC_SKIP_KEY);
    sessionStorage.removeItem(OPTIMISTIC_REJECT_KEY);
  } catch {}
}
function takeOptimisticRejection() {
  try {
    const raw = sessionStorage.getItem(OPTIMISTIC_REJECT_KEY);
    if (!raw) return null;
    sessionStorage.removeItem(OPTIMISTIC_REJECT_KEY);
    const parsed = JSON.parse(raw);
    return parsed && typeof parsed === 'object' && typeof parsed.at === 'string' && typeof parsed.kind === 'string'
      ? parsed
      : null;
  } catch {
    return null;
  }
}
function forgetRememberedServer(at) {
  try {
    if (localStorage.getItem(SERVER_KEY) === at) localStorage.removeItem(SERVER_KEY);
  } catch {}
  clearLegacyCookies();
}
const hasCachedProfileState = () => {
  try {
    return localStorage.getItem('opencode.global.dat:rune.settings') !== null
      || localStorage.getItem('opencode.global.dat:settings.v3') !== null
      || localStorage.getItem('opencode.global.dat:layout') !== null;
  } catch {
    return false;
  }
};
// Explicit optimistic-boot verification state machine:
// `{ kind: 'idle' } | { kind: 'pending', at, given, restoreUrl } | { kind: 'startedOptimistic', at, given, restoreUrl } | { kind: 'verified' } | { kind: 'rejected' }`.
let bootGate = { kind: 'idle' };
let bootSeq = 0;

function stepBootGate(state, event) {
  switch (event.type) {
    case 'beginOptimistic':
      return { state: { kind: 'pending', at: event.at, given: event.given, restoreUrl: event.restoreUrl }, action: 'none' };
    case 'startApp':
      if (state.kind === 'rejected') return { state, action: 'abortBoot' };
      if (state.kind === 'pending') {
        return {
          state: { kind: 'startedOptimistic', at: state.at, given: state.given, restoreUrl: state.restoreUrl },
          action: 'startOptimisticApp',
        };
      }
      return { state: { kind: 'verified' }, action: 'startApp' };
    case 'verifyOk':
      return { state: { kind: 'verified' }, action: 'clearSkip' };
    case 'reject':
      if (state.kind === 'startedOptimistic') {
        return { state: { kind: 'rejected' }, action: 'reloadForAuth' };
      }
      return { state: { kind: 'rejected' }, action: 'abortBoot' };
    case 'reset':
      return { state: { kind: 'idle' }, action: 'none' };
    default:
      return { state, action: 'none' };
  }
}

function dispatchBootGate(event) {
  const { state, action } = stepBootGate(bootGate, event);
  bootGate = state;
  if (action === 'clearSkip') clearOptimisticSkip();
  return action;
}

async function boot() {
  const seq = ++bootSeq;
  stage(isPlayground ? 'playground' : 'signedin', isPlayground ? 'preview' : signIn);
  setStatus({ kind: 'loading' });
  let drawn = false;
  let compiled = false;
  let currentLoad = null;
  const onDrawn = () => { drawn = true; };
  const abortPendingBoot = () => {
    document.removeEventListener('runepresent', onDrawn);
    if (noFrameTimer !== null) {
      clearTimeout(noFrameTimer);
      noFrameTimer = null;
    }
  };
  document.addEventListener('runepresent', onDrawn, { once: true });
  if (noFrameTimer !== null) {
    clearTimeout(noFrameTimer);
    noFrameTimer = null;
  }
  if (!isPlayground) {
    noFrameTimer = setTimeout(() => { if (!drawn) unstarted('no-frame-45s', status?.textContent ?? ''); }, 45000);
    // Keep pre-started Tier-0 reads when `knock()` validated 200 OK or is in flight for an
    // optimistic returning-user boot; discard speculative reads on an unreachable server.
    if (bootGate.kind === 'pending') {
      try { startFirstReads(bootGate.at, bootGate.given); } catch {}
    } else if (serverVerified) {
      try { startFirstReads(); } catch {}
    } else {
      clearFirstReads();
    }
  }
  try {
    // The app's work waits on the network on fibers (JS Promise Integration).
    if (!hasJspi) {
      await messagesReady;
      throw new Error(say('rune.web.needsJspi'));
    }
    // Await the already-running `app.js` + `WebAssembly.instantiate` promise (started at top of
    // module in parallel with `/api/info`), replacing any previously rejected load when back online,
    // then await `localeLoadPromise` right before `app.start()` reads `window.opencodeInitialLocale`.
    if (wasmLoad?.failed) {
      if (wasmLoad.moduleFailed && wasmLoad.offlineFailure) modulePoisoned = true;
      if (navigator.onLine && !isWasmMismatchError(wasmLoad.error)) {
        if (reloadOnceForPoisonedModule()) return;
        wasmLoad = startWasmLoad();
      }
    } else if (!wasmLoad) {
      if (reloadOnceForPoisonedModule()) return;
      wasmLoad = startWasmLoad();
    }
    currentLoad = wasmLoad;
    const { app } = await currentLoad.ready;
    if (seq !== bootSeq || bootGate.kind === 'rejected') {
      abortPendingBoot();
      return;
    }
    compiled = true;
    autoRetriedOffline = false;
    modulePoisoned = false;
    clearOfflineReloadGuard();
    stage('compiled');
    await localeLoadPromise;
    if (seq !== bootSeq || bootGate.kind === 'rejected') {
      abortPendingBoot();
      return;
    }
    const startAction = dispatchBootGate({ type: 'startApp' });
    if (startAction === 'abortBoot') {
      abortPendingBoot();
      return;
    }
    const optimisticAt = startAction === 'startOptimisticApp' ? bootGate.at : null;
    const startPassword = startAction === 'startOptimisticApp' ? bootGate.given : password;
    if (startAction === 'startOptimisticApp') {
      // Keep URL & `server` untouched until `app.start()` actually launches so pre-start
      // rejections leave zero optimistic connection state behind.
      server = bootGate.at;
      params.set('server', bootGate.at);
      history.replaceState(null, '', `${location.pathname}?${params}${location.hash}`);
    }
    // Terminate any remaining warming workers before Frame 0 begins so background V8 workers
    // never compete with `app.start()` for CPU or linear memory.
    stopWarming();
    // `#shell-skeleton` + "Loading…" stay until the first frame is on screen, then vanish
    // atomically. Then the page offers to stay signed in, once, if this open came with a password;
    // then the preview notice, until its OK is pressed once (suppressed when hosted directly by
    // an OpenCode server).
    const offer = !isPlayground && startAction !== 'startOptimisticApp' && signIn === 'offer' && !readJson(DECLINED_KEY, []).includes(server) ? { server, password } : null;
    document.addEventListener('runepresent', () => {
      if (noFrameTimer !== null) {
        clearTimeout(noFrameTimer);
        noFrameTimer = null;
      }
      stopWarming();
      clearWasmMismatchReloadGuard();
      if (bootGate.kind === 'verified' || bootGate.kind === 'idle') clearOptimisticSkip();
      dispatchOffline({ type: 'clear' });
      offlineBox?.remove();
      setStatus({ kind: 'done' });
      if (isPlayground) {
        document.querySelector('#connect')?.remove();
        document.querySelector('#stay')?.remove();
        document.querySelector('#notice')?.remove();
        updateBar?.remove();
        return;
      }
      const notice = () => {
        const box = document.querySelector('#notice');
        if (!box) return;
        if (hostedByServer || (optimisticAt && isSameOrigin(optimisticAt))) { box.remove(); return; }
        try { if (localStorage.getItem(NOTICE_KEY)) { box.remove(); return; } } catch {}
        box.style.display = 'block';
        box.querySelector('button').onclick = () => {
          box.remove();
          try { localStorage.setItem(NOTICE_KEY, '1'); } catch {}
        };
      };
      // The page's files on the device, once the first frame is up (`sw.js`).
      navigator.serviceWorker?.register('sw.js', { scope: './' })
        .then(watchServiceWorkerRegistration)
        .catch(() => {});
      if (!offer) { notice(); return; }
      const box = document.querySelector('#stay');
      document.querySelector('#stay-body').textContent = say('rune.web.stay.body', { server: offer.server });
      box.style.display = 'block';
      document.querySelector('#stay-yes').onclick = async () => {
        box.remove();
        await keep(offer.server, offer.password);
        notice();
      };
      document.querySelector('#stay-no').onclick = () => {
        box.remove();
        writeJson(DECLINED_KEY, [...readJson(DECLINED_KEY, []), offer.server]);
        notice();
      };
    }, { once: true });
    app.start(isPlayground ? undefined : (startPassword ?? undefined));
    releaseFirstReads();
    password = null;
  } catch (error) {
    abortPendingBoot();
    if (seq !== bootSeq || bootGate.kind === 'rejected') return;
    stopWarming();
    clearFirstReads();
    const failedLoad = currentLoad;
    if (!compiled && wasmLoad === failedLoad) wasmLoad = null;
    if (failedLoad?.moduleFailed && (failedLoad.offlineFailure || !navigator.onLine)) {
      modulePoisoned = true;
    }
    const text = error instanceof Error ? error.message : String(error);
    const offlineFailed = !navigator.onLine || !!failedLoad?.offlineFailure;
    if (!compiled && hasJspi && offlineFailed) {
      if (navigator.onLine) {
        if (reloadOnceForPoisonedModule()) return;
        if (!autoRetriedOffline) {
          autoRetriedOffline = true;
          retryLocaleIfNeeded();
          boot();
          return;
        }
      } else {
        autoRetriedOffline = false;
        const onOnline = () => dispatchOffline({ type: 'retry' });
        dispatchOffline({ type: 'fail', onOnline });
        stage('offline', text);
        return;
      }
    }
    if (!compiled && hasJspi && !isPlayground && navigator.onLine && isWasmMismatchError(error)) {
      if (await recoverFromWasmMismatch(error)) return;
    }
    dispatchOffline({ type: 'clear' });
    setStatus({ kind: 'error', text });
    if (!isPlayground) {
      ensureServiceWorkerWatched({ update: true });
      unstarted('start-error', text);
    }
    stage('error', text);
    console.error(error);
  }
}
// The last server this page connected to: its URL only, never the token/password.
const SERVER_KEY = 'opencode-rune.server';
const NOTICE_KEY = 'opencode-rune.notice-seen';
// Explicit token auth with zero cookies:
// - Redeemed pairing tokens and verified session tokens live in `sessionStorage` keyed by server
//   origin (`SESSION_TOKEN_KEY`) so tab reloads keep working without writing cookies.
// - Persistent sign-in lives in `localStorage` (`SIGNIN_KEY`) ONLY when the user opts into
//   "Stay signed in" (`keep()`). Sign out (Settings › Server) and any 401/403 clear both stores
//   and expire any legacy cookies from earlier builds.
// - Where the browser exposes `PasswordCredential` (Chrome, Edge, Android), `keep()` offers it
//   for autofill without relying on it or on browser cookies.
const SIGNIN_KEY = 'opencode-rune.signin';
const SESSION_TOKEN_KEY = 'opencode-rune.session-token';
const DECLINED_KEY = 'opencode-rune.signin-declined';
const AUTH_HINT_KEY = 'opencode-rune.auth-origins';
const MAX_AUTH_HINTS = 32;
const folder = location.pathname.replace(/[^/]*$/, '');
const credentials = 'PasswordCredential' in window && !!navigator.credentials;
const readJson = (key, fallback) => { try { return JSON.parse(localStorage.getItem(key) ?? 'null') ?? fallback; } catch { return fallback; } };
const writeJson = (key, value) => { try { localStorage.setItem(key, JSON.stringify(value)); } catch {} };
const authOriginKey = at => originOf(at) || (at ?? '').trim().replace(/\/+$/, '');
function readSessionTokens() {
  try {
    const parsed = JSON.parse(sessionStorage.getItem(SESSION_TOKEN_KEY) ?? 'null');
    return parsed && typeof parsed === 'object' && !Array.isArray(parsed) ? parsed : {};
  } catch {
    return {};
  }
}
function writeSessionTokens(map) {
  try {
    if (Object.keys(map).length) sessionStorage.setItem(SESSION_TOKEN_KEY, JSON.stringify(map));
    else sessionStorage.removeItem(SESSION_TOKEN_KEY);
  } catch {}
}
function readSessionToken(at) {
  const key = authOriginKey(at);
  if (!key) return null;
  const tok = readSessionTokens()[key];
  return typeof tok === 'string' && tok.trim() ? tok.trim() : null;
}
function storeSessionToken(at, tok) {
  const key = authOriginKey(at);
  if (!key) return;
  const value = tok?.trim() || '';
  const map = readSessionTokens();
  if (value) map[key] = value;
  else delete map[key];
  writeSessionTokens(map);
}
function clearSessionToken(at) {
  storeSessionToken(at, null);
}
function clearLegacyCookies() {
  const secure = location.protocol === 'https:' ? '; Secure' : '';
  const paths = new Set([folder, '/']);
  for (const name of ['opencode-rune-signin', 'opencode-rune-server']) {
    for (const path of paths) {
      document.cookie = `${name}=; Path=${path}; Max-Age=0; SameSite=Strict${secure}`;
    }
  }
}
function readHintList(getStore) {
  try {
    const list = JSON.parse(getStore().getItem(AUTH_HINT_KEY) ?? 'null');
    return Array.isArray(list) ? list.filter(v => typeof v === 'string' && v.length > 0) : [];
  } catch {
    return [];
  }
}
function writeHintList(getStore, list) {
  try {
    const store = getStore();
    if (list.length) store.setItem(AUTH_HINT_KEY, JSON.stringify(list.slice(-MAX_AUTH_HINTS)));
    else store.removeItem(AUTH_HINT_KEY);
  } catch {}
}
function authHinted(at) {
  const key = authOriginKey(at);
  if (!key) return false;
  return readHintList(() => sessionStorage).includes(key) || readHintList(() => localStorage).includes(key);
}
function setAuthHint(at, required) {
  const key = authOriginKey(at);
  if (!key) return;
  for (const getStore of [() => sessionStorage, () => localStorage]) {
    const list = readHintList(getStore).filter(v => v !== key);
    if (required) list.push(key);
    writeHintList(getStore, list);
  }
}
function readLocalKept(at) {
  const page = readJson(SIGNIN_KEY, {});
  const trimmed = (at ?? '').trim().replace(/\/+$/, '');
  const origin = authOriginKey(at);
  return (page[at] ?? (trimmed ? page[trimmed] : null) ?? (origin ? page[origin] : null) ?? null)?.trim() || null;
}
function readKeptSync(at) {
  return readSessionToken(at) ?? readLocalKept(at);
}
const signInKind = (at, tok, { fromSilent = false } = {}) => (!tok ? 'none' : (fromSilent || readLocalKept(at) === tok) ? 'kept' : 'offer');
async function keptPassword(at, { allowSilent = false } = {}) {
  const kept = readKeptSync(at);
  if (kept) return { pw: kept, fromSilent: false };
  // Skip `navigator.credentials.get()` IPC (`15-80 ms` on Chromium/Android) on the initial
  // unauthenticated probe unless storage indicates this origin previously required auth, or the
  // caller is immediately handling a `401`/`403` challenge (`allowSilent`).
  if (!credentials || (!allowSilent && !authHinted(at))) return { pw: null, fromSilent: false };
  const found = await navigator.credentials.get({ password: true, mediation: 'silent' }).catch(() => null);
  const pw = found?.id === 'opencode' && found.name === at ? (found.password?.trim() || null) : null;
  return { pw, fromSilent: !!pw };
}
async function keep(at, pw) {
  writeJson(SIGNIN_KEY, { ...readJson(SIGNIN_KEY, {}), [at]: pw });
  storeSessionToken(at, pw);
  setAuthHint(at, true);
  if (credentials) await navigator.credentials.store(new PasswordCredential({ id: 'opencode', password: pw, name: at })).catch(() => {});
}
async function forget(at) {
  const page = readJson(SIGNIN_KEY, {});
  const trimmed = (at ?? '').trim().replace(/\/+$/, '');
  const origin = authOriginKey(at);
  delete page[at];
  if (trimmed) delete page[trimmed];
  if (origin) delete page[origin];
  writeJson(SIGNIN_KEY, page);
  clearSessionToken(at);
  clearLegacyCookies();
  setAuthHint(at, false);
  if (credentials) await navigator.credentials.preventSilentAccess().catch(() => {});
}
const remembered = () => { try { return localStorage.getItem(SERVER_KEY); } catch { return null; } };
const hostOf = at => at.trim().replace(/^https?:\/\//, '').replace(/\/.*$/, '');
const VALID_PAIR_CODE = /^[A-Za-z0-9_-]+$/;
const REDEEM_TIMEOUT_MS = 10000;
const REDEEM_MAX_BYTES = 65536;
function normalizeServerBase(raw) {
  if (typeof raw !== 'string') return null;
  const trimmed = raw.trim();
  if (!trimmed || /\s/.test(trimmed)) return null;
  const parsed = parseUrl(trimmed);
  if (!parsed || (parsed.protocol !== 'http:' && parsed.protocol !== 'https:')) return null;
  if (parsed.username || parsed.password || parsed.search || parsed.hash) return null;
  const path = parsed.pathname.replace(/\/+$/, '');
  return `${parsed.origin}${path}`;
}
// Matches `crates/opencode-runtime/src/pairing.rs::pairing_link`: accepts `<server>/auth/connect/<code>`,
// `<server>/#pair=<code>`, and QR JSON `{"code":"...","urls":["..."]}`.
function parsePairingInput(raw) {
  if (typeof raw !== 'string') return null;
  const trimmed = raw.trim();
  if (!trimmed) return null;
  if (trimmed.startsWith('{')) {
    let parsed = null;
    try { parsed = JSON.parse(trimmed); } catch { return null; }
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return null;
    const code = typeof parsed.code === 'string' ? parsed.code.trim() : '';
    if (!VALID_PAIR_CODE.test(code) || !Array.isArray(parsed.urls)) return null;
    const urls = [];
    for (const item of parsed.urls) {
      const normalized = normalizeServerBase(item);
      if (!normalized) return null;
      if (!urls.includes(normalized)) urls.push(normalized);
    }
    return urls.length ? { urls, code } : null;
  }
  const u = parseUrl(trimmed);
  if (!u || (u.protocol !== 'http:' && u.protocol !== 'https:') || u.username || u.password) return null;
  const match = u.pathname.match(/^(.*)\/auth\/connect\/([^/]+)\/?$/);
  if (match) {
    const code = match[2];
    if (!VALID_PAIR_CODE.test(code)) return null;
    const prefix = match[1].replace(/\/+$/, '');
    return { urls: [`${u.origin}${prefix}`], code };
  }
  if (u.hash) {
    const embedded = extractHashAuth(u.hash);
    if (embedded.pairCode && VALID_PAIR_CODE.test(embedded.pairCode)) {
      const target = normalizeServerBase(u.searchParams.get('server') ?? u.origin);
      if (target) return { urls: [target], code: embedded.pairCode };
    }
  }
  return null;
}
function pairExpiredMessage() {
  const msg = say('server.connect.link.expired');
  return msg === 'server.connect.link.expired'
    ? 'This pairing link expired or was already used. Run opencode pair to get a new one.'
    : msg;
}
// Redeems a single-use pairing code via `POST /auth/connect/:code` with `credentials: 'omit'`
// so link previews / GET unfurlers never burn codes and browser cookies are never used.
async function redeemPairingCode(base, code) {
  const cleanBase = (base ?? '').trim().replace(/\/+$/, '');
  const cleanCode = (code ?? '').trim();
  if (!cleanBase || !VALID_PAIR_CODE.test(cleanCode)) return { kind: 'notServer' };
  if (isBlockedHttp(cleanBase)) return { kind: 'insecure' };
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), REDEEM_TIMEOUT_MS);
  try {
    const redeemUrl = `${cleanBase}/auth/connect/${encodeURIComponent(cleanCode)}`;
    const response = await fetch(redeemUrl, {
      method: 'POST',
      headers: { Accept: 'application/json' },
      credentials: 'omit',
      cache: 'no-store',
      redirect: 'manual',
      signal: controller.signal,
    });
    if (response.type === 'opaqueredirect' || (response.status >= 300 && response.status < 400)) {
      return { kind: 'notServer' };
    }
    if (response.status === 401 || response.status === 403 || response.status === 410) {
      return { kind: 'expired' };
    }
    if (response.status === 502 || response.status === 503 || response.status === 504) {
      return { kind: 'unreachable' };
    }
    if (!response.ok) return { kind: 'notServer' };
    const contentType = response.headers.get('content-type') ?? '';
    if (contentType && !/\bjson\b/i.test(contentType)) return { kind: 'notServer' };
    const done = await readBoundedBody(response, redeemUrl, REDEEM_MAX_BYTES);
    if (done.exceeded) return { kind: 'notServer' };
    let body = null;
    try { body = JSON.parse(new TextDecoder().decode(done.body)); } catch {}
    const token = (
      typeof body?.token === 'string'
        ? body.token
        : typeof body?.data?.token === 'string'
          ? body.data.token
          : ''
    ).trim();
    if (!token) return { kind: 'notServer' };
    return { kind: 'ok', server: cleanBase, token };
  } catch {
    return { kind: 'unreachable' };
  } finally {
    clearTimeout(timer);
  }
}
async function redeemPairingLink(link) {
  let sawExpired = false;
  let sawInsecure = false;
  let sawNotServer = false;
  for (const base of link.urls) {
    const res = await redeemPairingCode(base, link.code);
    if (res.kind === 'ok') return res;
    if (res.kind === 'expired') {
      sawExpired = true;
      break;
    }
    if (res.kind === 'insecure') sawInsecure = true;
    else if (res.kind === 'notServer') sawNotServer = true;
  }
  if (sawExpired) return { kind: 'expired' };
  if (sawInsecure && !sawNotServer) return { kind: 'insecure' };
  if (sawNotServer) return { kind: 'notServer' };
  return { kind: 'unreachable' };
}
// What the server says to this credential: 'ok' (an OpenCode server's `/api/info`: 200 JSON with
// its version), 'password' (401/403: it wants one, or another), 'notServer' (the address answers,
// but not as an OpenCode server), 'insecure' (this page is on https and the server's address is
// http, which the browser won't let a page call) or 'unreachable'. What the last answer looked
// like stays for `report`.
const KNOCK_TIMEOUT_MS = 4000;
let lastKnock = null;
async function knock(server, pw) {
  const base = server.trim().replace(/\/+$/, '');
  lastKnock = { status: 0, challenge: false, bodyTag: '' };
  lastKnockInfo = null;
  if (isBlockedHttp(base)) return 'insecure';
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), KNOCK_TIMEOUT_MS);
  try {
    const infoUrl = `${base}/api/info`;
    const auth = authOf(pw);
    const response = await fetch(infoUrl, {
      headers: auth ? { Authorization: auth } : {},
      credentials: 'omit',
      cache: 'no-store',
      redirect: 'manual',
      signal: controller.signal,
    });
    if (response.type === 'opaqueredirect' || (response.status >= 300 && response.status < 400)) {
      lastKnock = { status: response.status || 302, challenge: false, bodyTag: 'redirect' };
      clearFirstReads();
      return 'notServer';
    }
    lastKnock = { status: response.status, challenge: response.headers.has('www-authenticate'), bodyTag: '' };
    if (response.status === 401 || response.status === 403) {
      try {
        const body = await response.json();
        lastKnock.bodyTag = String(body?._tag ?? '');
      } catch (err) {
        if (controller.signal.aborted || err?.name === 'AbortError') throw err;
        lastKnock.bodyTag = 'not-json';
      }
      return 'password';
    }
    // Official `packages/server/src/process.ts:223-226, 244-258` returns 503 while starting or
    // stopping (and proxies return 502/504 during restarts): treat as unreachable so `open()`
    // proceeds into the app's retry loop instead of rejecting as `'notServer'`.
    if (response.status === 502 || response.status === 503 || response.status === 504) { clearFirstReads(); return 'unreachable'; }
    if (!response.ok) return 'notServer';
    const contentType = response.headers.get('content-type') ?? '';
    if (contentType && !/\bjson\b/i.test(contentType)) return 'notServer';
    const done = await readBoundedBody(response, infoUrl);
    if (done.exceeded) return 'notServer';
    let info = null;
    try { info = JSON.parse(new TextDecoder().decode(done.body)); } catch {}
    if (!(info && typeof info === 'object' && !Array.isArray(info) && typeof info.version === 'string' && info.version.length > 0)) {
      return 'notServer';
    }
    lastKnockInfo = { base, auth, done };
    if (firstReads.kind === 'active' && firstReads.base === base && firstReads.auth === auth && window.opencodeStarted === firstReads.map) {
      stashKnockInfo(firstReads.map, base, auth);
    }
    return 'ok';
  } catch {
    clearFirstReads();
    return 'unreachable';
  } finally {
    clearTimeout(timer);
  }
}
// Why the form asks again, for an answer that isn't 'ok' or 'password'.
const problem = answer => say({ unreachable: 'rune.web.connect.unreachable', notServer: 'rune.web.connect.notServer', insecure: 'rune.web.connect.insecure' }[answer]);
// A pasted password/token often comes with quotes, spaces, a line break or invisible characters
// around or inside it, or with its hyphens turned into dashes by the app it was copied from: the
// credential as given is tried first, then without them. Never fall back to an unauthenticated
// probe when an explicit credential was rejected with 401/403.
const tidy = pw => pw.replace(/\u2014/g, '--').replace(/[\u2010-\u2013\u2212]/g, '-').replace(/[\s\u00A0\u200B-\u200D\u2060\uFEFF]/g, '').replace(/^["'\u2018\u2019\u201C\u201D`]+|["'\u2018\u2019\u201C\u201D`]+$/g, '');
async function knockAny(server, pw) {
  const first = await knock(server, pw);
  if (first !== 'password' || !pw) return { answer: first, pw };
  const cleaned = tidy(pw);
  if (cleaned && cleaned !== pw.trim()) {
    const seen = lastKnock;
    if (await knock(server, cleaned) === 'ok') return { answer: 'ok', pw: cleaned };
    lastKnock = seen;
  }
  return { answer: first, pw };
}
async function knockWithStoredAuth(at, { recoverOnUnreachable = false } = {}) {
  const fromUrl = password?.trim() || null;
  const triedSilent = !fromUrl && credentials && authHinted(at);
  const stored = fromUrl ? { pw: null, fromSilent: false } : await keptPassword(at);
  let kept = stored.pw;
  let fromSilent = stored.fromSilent;
  let given = fromUrl ?? kept;
  // Fire `knock(/api/info)` ahead of Tier-0 prefetches so it claims socket #1 and never queues
  // behind slower endpoints under HTTP/1.1's 6-socket per-origin cap.
  const knockPromise = knockAny(at, given);
  try { startFirstReads(at, given); } catch {}
  let result = await knockPromise;
  // If we fast-pathed past `credentials.get()` IPC and the server challenged (`401`/`403`),
  // record the auth hint and try silent browser credentials once before showing `#connect`.
  if (result.answer === 'password' && !given) {
    setAuthHint(at, true);
    if (credentials && !triedSilent) {
      clearFirstReads();
      const silent = await keptPassword(at, { allowSilent: true });
      if (silent.pw) {
        kept = silent.pw;
        fromSilent = silent.fromSilent;
        given = silent.pw;
        const retryKnock = knockAny(at, given);
        try { startFirstReads(at, given); } catch {}
        result = await retryKnock;
      }
    }
  } else if (result.answer === 'password') {
    setAuthHint(at, true);
  } else if (result.answer === 'ok' && !result.pw?.trim()) {
    setAuthHint(at, false);
  } else if (recoverOnUnreachable && result.answer === 'unreachable' && !given && credentials && !triedSilent) {
    // Transient `503`/`502`/`504` (server restarting) or brief disconnect before Wasm starts:
    // check the browser password store once so Wasm's reconnect loop keeps any saved credential.
    const silent = await keptPassword(at, { allowSilent: true });
    if (silent.pw) {
      kept = silent.pw;
      fromSilent = silent.fromSilent;
      result = { answer: result.answer, pw: silent.pw };
    }
  }
  const nextPassword = result.pw?.trim() || null;
  if (result.answer !== 'ok' || authOf(nextPassword) !== authOf(given)) clearFirstReads();
  return { result, given, kept, fromSilent, nextPassword };
}
// Which server turned the password down, and how long the password it was sent was, so a wrong
// server or a partial paste shows.
const refused = (server, pw) => say('rune.web.connect.refused', { host: hostOf(server), count: String([...pw.trim()].length) });
// What a refused sign-in looked like, for the page's server log (`POST diag`, `web-serve.ts`):
// never the password, nor anything made from it but its length.
async function report(stage, server, pw, source) {
  if (!diagSupported || hostedByServer) return;
  const seen = lastKnock ?? {};
  const body = { stage, source, host: hostOf(server), status: seen.status ?? 0, bodyTag: seen.bodyTag ?? '', challenge: !!seen.challenge, length: [...(pw ?? '').trim()].length, tidied: !!pw && tidy(pw) !== pw.trim(), bare: '', ua: navigator.userAgent, standalone: matchMedia('(display-mode: standalone)').matches || navigator.standalone === true };
  postDiag(body);
}
// How this open signed in: 'offer' (with a password typed or in the address: the page offers to
// keep it), 'kept' (with the one kept on the device) or 'none'.
let signIn = 'none';
let serverVerified = false;
const queryServer = params.get('server');
let server = isPlayground ? null : (queryServer ?? remembered());
const serverFromRemembered = !isPlayground && !queryServer && !!server;
// Explicit runtime panic recovery state (`runepanic`): `{ kind: 'idle' } | { kind: 'shown' }`.
let panicView = { kind: 'idle' };

function showPanicRecovery(detail) {
  if (panicView.kind === 'shown') return;
  panicView = { kind: 'shown' };
  stopWarming();
  clearFirstReads();
  dispatchOffline({ type: 'clear' });
  delete document.documentElement.dataset.connect;
  for (const el of document.querySelectorAll('canvas[data-rune-canvas]')) {
    el.remove();
  }
  for (const id of ['#shell-skeleton', '#status', '#update', '#offline', '#stay', '#notice', '#connect']) {
    const el = document.querySelector(id);
    if (el) el.hidden = true;
  }
  const message = typeof detail?.message === 'string' && detail.message.trim()
    ? detail.message.trim().slice(0, 300)
    : 'An unexpected error interrupted this tab.';
  stage('panic', message);
  if (!isPlayground) unstarted('panic', message);

  const overlay = document.createElement('div');
  overlay.id = 'panic-recovery';
  overlay.setAttribute('role', 'alertdialog');
  overlay.setAttribute('aria-modal', 'true');
  overlay.style.cssText = 'position:fixed;inset:0;z-index:20;box-sizing:border-box;display:grid;place-items:center;padding:24px;background:var(--bg-deep);touch-action:manipulation;';

  const card = document.createElement('div');
  card.className = 'box';
  card.style.cssText = 'box-sizing:border-box;width:100%;max-width:380px;padding:18px;border-radius:10px;color:var(--fg);box-shadow:var(--shadow);';

  const heading = document.createElement('h2');
  heading.textContent = 'OpenCode ran into a problem';
  heading.style.cssText = 'margin:0 0 8px;font-size:14px;font-weight:600;color:var(--fg);';

  const body = document.createElement('p');
  body.textContent = 'Reload this tab to continue. Unsaved changes from the last few seconds may need to be re-entered.';
  body.style.cssText = 'margin:0 0 10px;font-size:13px;line-height:19px;color:var(--fg-muted);';

  const errText = document.createElement('pre');
  errText.textContent = message;
  errText.style.cssText = 'margin:0 0 14px;padding:8px 10px;font:11px/16px ui-monospace,monospace;white-space:pre-wrap;word-break:break-word;border:1px solid var(--border);border-radius:6px;background:var(--bg-deep);color:var(--fg-muted);max-height:120px;overflow:auto;';

  const actions = document.createElement('div');
  actions.style.cssText = 'display:flex;justify-content:flex-end;gap:8px;';

  const reloadBtn = document.createElement('button');
  reloadBtn.type = 'button';
  reloadBtn.textContent = 'Reload';
  reloadBtn.style.cssText = 'border-radius:6px;font-weight:500;';
  reloadBtn.onclick = () => location.reload();

  actions.append(reloadBtn);
  card.append(heading, body, errText, actions);
  overlay.append(card);
  document.body.append(overlay);
  reloadBtn.focus();
}

window.addEventListener('runepanic', (event) => {
  event.preventDefault();
  showPanicRecovery(event.detail);
});

// Settings › Server › Sign out (the app calls it): clears stored tokens + legacy cookies, and
// asks again while preserving `?session=<id>` and other active URL query params.
window.opencodeSignOut = async () => {
  if (server) {
    await forget(server);
  } else {
    writeSessionTokens({});
    clearLegacyCookies();
  }
  const target = new URL(folder, window.location.origin);
  const next = new URLSearchParams(window.location.search);
  next.delete('password');
  next.delete('auth_token');
  next.delete('settings');
  if (server) next.set('server', server);
  else next.delete('server');
  target.search = next.toString();
  window.location.replace(target.href);
};
// Remembered only once it answered, so a mistyped address never becomes the next start.
function connect(next, answered) {
  dispatchBootGate({ type: 'reset' });
  server = next;
  serverVerified = !!answered;
  if (isSameOrigin(next)) hostedByServer = true;
  params.set('server', next);
  history.replaceState(null, '', `${location.pathname}?${params}${location.hash}`);
  if (answered) {
    try { localStorage.setItem(SERVER_KEY, next); } catch {}
  } else {
    clearFirstReads();
  }
  boot();
}
// When neither `?server=` nor a saved server is present, probe `location.origin` using explicit
// token auth (`credentials: 'omit'`, never cookies): succeeds with a stored/supplied token or on
// a genuinely passwordless same-origin server; otherwise prompts in `#connect`.
async function probeSameOrigin({ fallback = true } = {}) {
  const origin = location.origin;
  if (!origin || origin === 'null') {
    if (fallback) ask(null, null, 'no server');
    return false;
  }
  const { result, given, kept, fromSilent, nextPassword } = await knockWithStoredAuth(origin);
  if (result.answer === 'ok') {
    hostedByServer = true;
    password = nextPassword;
    if (password) storeSessionToken(origin, password);
    signIn = signInKind(origin, password, { fromSilent });
    connect(origin, true);
    return true;
  }
  if (result.answer === 'password') {
    hostedByServer = true;
    if (given) report('open', origin, given, kept ? 'kept' : 'address');
    if (kept) await forget(origin);
    else {
      clearSessionToken(origin);
      clearLegacyCookies();
    }
    ask(origin, given ? () => refused(origin, given) : () => say('rune.web.connect.needsPassword'), given ? (kept ? 'kept password refused' : 'password in the address refused') : 'needs a password');
    return true;
  }
  if (fallback) ask(null, null, 'no server');
  return false;
}
// Redeems a `#pair=<code>` hash code via `POST /auth/connect/:code` (`credentials: 'omit'`)
// before starting Tier-0 prefetches and `app.start(token)` so `ureq-web` adopts prefetches in 0 ms.
async function redeemAndOpen(targetBase, code) {
  if (!targetBase) {
    ask(null, queryServer ? () => problem('notServer') : null, 'pairing link missing server');
    return;
  }
  const redeemed = await redeemPairingCode(targetBase, code);
  if (redeemed.kind !== 'ok') {
    if (isSameOrigin(targetBase) && redeemed.kind === 'expired') hostedByServer = true;
    if (redeemed.kind === 'expired') {
      clearSessionToken(targetBase);
      clearLegacyCookies();
      ask(targetBase, () => pairExpiredMessage(), 'pairing link expired');
    } else {
      ask(targetBase, () => problem(redeemed.kind), `pairing ${redeemed.kind}`);
    }
    return;
  }
  const { server: base, token } = redeemed;
  storeSessionToken(base, token);
  setAuthHint(base, true);
  const knockPromise = knock(base, token);
  try { startFirstReads(base, token); } catch {}
  const answer = await knockPromise;
  if (isSameOrigin(base) && (answer === 'ok' || answer === 'password')) hostedByServer = true;
  if (answer === 'password') {
    clearFirstReads();
    await forget(base);
    ask(base, () => refused(base, token), 'redeemed token refused');
    return;
  }
  if (answer === 'notServer' || answer === 'insecure') {
    clearFirstReads();
    clearSessionToken(base);
    ask(base, () => problem(answer), answer);
    return;
  }
  if (answer !== 'ok') clearFirstReads();
  password = token;
  signIn = signInKind(base, token);
  connect(base, answer === 'ok');
}
// Asks for a server URL (or pairing link / QR JSON) and password (offering the page's origin
// when not on loopback), and starts without reloading so secrets never enter the URL bar.
// `error` says why it asks: a function of the page's messages, which may not be in yet.
async function ask(at, error, why) {
  await messagesReady;
  setStatus({ kind: 'idle' });
  document.documentElement.dataset.connect = '1';
  const form = document.querySelector('#connect');
  const url = document.querySelector('#server');
  const field = document.querySelector('#password');
  const message = document.querySelector('#connect-error');
  const local = ['localhost', '127.0.0.1', '[::1]'].includes(location.hostname);
  url.value = at ?? (local ? '' : location.origin);
  const useOrigin = document.querySelector('#use-origin');
  useOrigin.onclick = () => {
    url.value = location.origin;
    useOrigin.hidden = true;
    form.requestSubmit();
  };
  // An http address of this page's own host, which an https page can't call: its https
  // address is one tap away.
  const offerOrigin = address => {
    const same = location.protocol === 'https:' && /^http:\/\//i.test(address ?? '') && parseUrl(address)?.hostname === location.hostname;
    useOrigin.hidden = !same;
    if (same) useOrigin.textContent = say('rune.web.connect.useOrigin', { origin: location.origin });
  };
  offerOrigin(at);
  message.textContent = error ? error() : '';
  message.style.display = error ? 'block' : 'none';
  form.style.display = 'block';
  stage('form', why);
  (url.value ? field : url).focus();
  let submitSeq = 0;
  let connected = false;
  form.onsubmit = async event => {
    event.preventDefault();
    if (connected) return;
    const seq = ++submitSeq;
    const rawUrl = url.value.trim();
    const rawField = field.value.trim();
    const pairLink = parsePairingInput(rawUrl) ?? parsePairingInput(rawField);
    if (pairLink) {
      const redeemed = await redeemPairingLink(pairLink);
      if (connected || seq !== submitSeq) return;
      if (redeemed.kind !== 'ok') {
        const firstAddr = pairLink.urls[0] ?? '';
        if (isSameOrigin(firstAddr) && redeemed.kind === 'expired') hostedByServer = true;
        if (redeemed.kind === 'expired') {
          clearSessionToken(firstAddr);
          clearLegacyCookies();
        }
        stage('form', `pairing refused: ${redeemed.kind}`);
        message.textContent = redeemed.kind === 'expired' ? pairExpiredMessage() : problem(redeemed.kind);
        message.style.display = 'block';
        offerOrigin(firstAddr);
        url.focus();
        return;
      }
      const { server: next, token } = redeemed;
      storeSessionToken(next, token);
      const knockPromise = knock(next, token);
      try { startFirstReads(next, token); } catch {}
      const answer = await knockPromise;
      if (connected || seq !== submitSeq) return;
      if (answer !== 'ok') clearFirstReads();
      if (isSameOrigin(next) && (answer === 'ok' || answer === 'password')) hostedByServer = true;
      if (answer !== 'ok') {
        if (answer === 'password') {
          setAuthHint(next, true);
          clearSessionToken(next);
          clearLegacyCookies();
        }
        stage('form', `refused: ${answer}`);
        message.textContent = answer === 'password' ? refused(next, token) : problem(answer);
        message.style.display = 'block';
        offerOrigin(next);
        (answer === 'password' ? field : url).focus();
        return;
      }
      setAuthHint(next, true);
      connected = true;
      password = token;
      signIn = signInKind(next, token);
      form.remove();
      delete document.documentElement.dataset.connect;
      window.scrollTo(0, 0);
      connect(next, true);
      return;
    }
    const next = rawUrl.replace(/\/+$/, '');
    const parsedNext = parseUrl(next);
    if (!next || !parsedNext || (parsedNext.protocol !== 'http:' && parsedNext.protocol !== 'https:') || parsedNext.username || parsedNext.password) {
      message.textContent = problem('notServer');
      message.style.display = 'block';
      url.focus();
      return;
    }
    const typed = rawField || null;
    const knockPromise = knockAny(next, typed);
    try { startFirstReads(next, typed); } catch {}
    const result = await knockPromise;
    if (connected || seq !== submitSeq) return;
    const nextPassword = result.pw?.trim() || null;
    if (result.answer !== 'ok' || authOf(nextPassword) !== authOf(typed)) clearFirstReads();
    if (isSameOrigin(next) && (result.answer === 'ok' || result.answer === 'password')) hostedByServer = true;
    if (result.answer !== 'ok') {
      if (result.answer === 'password') {
        setAuthHint(next, true);
        clearSessionToken(next);
        clearLegacyCookies();
      }
      if (result.answer === 'password' && typed) report('form', next, typed, 'form');
      stage('form', `refused: ${result.answer}${typed ? `, ${typed.length} characters` : ''}`);
      message.textContent = result.answer !== 'password' ? problem(result.answer) : typed ? refused(next, typed) : say('rune.web.connect.needsPassword');
      message.style.display = 'block';
      offerOrigin(next);
      (result.answer === 'password' ? field : url).focus();
      return;
    }
    if (nextPassword) storeSessionToken(next, nextPassword);
    setAuthHint(next, !!nextPassword);
    connected = true;
    password = nextPassword;
    signIn = signInKind(next, password);
    form.remove();
    delete document.documentElement.dataset.connect;
    window.scrollTo(0, 0);
    connect(next, true);
  };
}
// An address that came with its password, a server with none, or one whose token is kept
// here starts at once; one that turns the credential down asks for its password first (and a
// kept one it turned down is forgotten). A server that doesn't answer starts too: the app says
// it can't reach it, and keeps trying.
function canOptimisticBoot(at, { fromUrl, keptSync }) {
  return !isPlayground
    && !fromUrl
    && !!at
    && !isBlockedHttp(at)
    && at === remembered()
    && hasCachedProfileState()
    && (keptSync !== null || !authHinted(at))
    && canWriteOptimisticSkip();
}
function reloadWithOptimisticFallback(restoreUrl, rejection = null) {
  if (!markOptimisticSkip(rejection)) return false;
  if (restoreUrl) history.replaceState(null, '', restoreUrl);
  location.reload();
  return true;
}
async function open(at, { fromRemembered = false } = {}) {
  const fromUrl = password?.trim() || null;
  const keptSync = fromUrl ? null : readKeptSync(at);
  const optimistic = canOptimisticBoot(at, { fromUrl, keptSync });
  const optimisticGiven = keptSync;
  const restoreUrl = `${location.pathname}${location.search}${location.hash}`;
  const knockPromise = knockWithStoredAuth(at, { recoverOnUnreachable: true });
  if (optimistic) {
    // Returning user with a previously verified server, cached profile state, writable
    // sessionStorage guard, and synchronous auth: overlap `boot()` with `/api/info` while
    // keeping `hostedByServer`, URL params, and persisted server records isolated until verified.
    serverVerified = false;
    dispatchBootGate({ type: 'beginOptimistic', at, given: optimisticGiven, restoreUrl });
    boot();
  }
  const { result, given, kept, fromSilent, nextPassword } = await knockPromise;
  if (isSameOrigin(at) && (result.answer === 'ok' || result.answer === 'password')) hostedByServer = true;
  if (result.answer === 'password') {
    const action = optimistic ? dispatchBootGate({ type: 'reject' }) : 'abortBoot';
    if (given) report('open', at, given, kept ? 'kept' : 'address');
    if (kept) await forget(at);
    else {
      clearSessionToken(at);
      clearLegacyCookies();
    }
    const why = given ? (kept ? 'kept password refused' : 'password in the address refused') : 'needs a password';
    if (action === 'reloadForAuth') {
      const rejection = {
        kind: 'password',
        at,
        why,
        refusedCount: given ? [...given.trim()].length : null,
      };
      if (reloadWithOptimisticFallback(restoreUrl, rejection)) return;
    }
    ask(at, given ? () => refused(at, given) : () => say('rune.web.connect.needsPassword'), why);
    return;
  }
  // An address that isn't an OpenCode server, or that this page may not call, never starts the app.
  if (result.answer === 'notServer' || result.answer === 'insecure') {
    const action = optimistic ? dispatchBootGate({ type: 'reject' }) : 'abortBoot';
    forgetRememberedServer(at);
    if (action === 'reloadForAuth') {
      const rejection = { kind: result.answer, at, why: result.answer };
      if (reloadWithOptimisticFallback(restoreUrl, rejection)) return;
    }
    ask(at, () => problem(result.answer), result.answer);
    return;
  }
  // When a stale cross-origin server came from `remembered()` (not an explicit `?server=`),
  // probe same-origin before falling into offline retry so a page hosted by a live server recovers.
  if (fromRemembered && result.answer === 'unreachable' && !isSameOrigin(at)) {
    if (optimistic && bootGate.kind === 'startedOptimistic') {
      const origin = location.origin;
      if (origin && origin !== 'null') {
        const probe = await knockWithStoredAuth(origin);
        if (probe.result.answer === 'ok') {
          try { localStorage.setItem(SERVER_KEY, origin); } catch {}
          if (probe.nextPassword) storeSessionToken(origin, probe.nextPassword);
          const nextParams = new URLSearchParams(params);
          nextParams.set('server', origin);
          const targetUrl = `${location.pathname}?${nextParams}${location.hash}`;
          if (reloadWithOptimisticFallback(targetUrl)) return;
        }
        if (probe.result.answer === 'password') {
          if (probe.given) report('open', origin, probe.given, probe.kept ? 'kept' : 'address');
          if (probe.kept) await forget(origin);
          else {
            clearSessionToken(origin);
            clearLegacyCookies();
          }
          forgetRememberedServer(at);
          const why = probe.given ? (probe.kept ? 'kept password refused' : 'password in the address refused') : 'needs a password';
          const rejection = {
            kind: 'password',
            at: origin,
            why,
            refusedCount: probe.given ? [...probe.given.trim()].length : null,
          };
          if (reloadWithOptimisticFallback(restoreUrl, rejection)) return;
        }
      }
    } else {
      if (optimistic) dispatchBootGate({ type: 'reject' });
      if (await probeSameOrigin({ fallback: false })) return;
      if (optimistic) {
        password = nextPassword;
        if (password) storeSessionToken(at, password);
        signIn = signInKind(at, password, { fromSilent });
        connect(at, false);
        return;
      }
    }
  }
  if (optimistic) {
    // Compare strictly against the immutable credential captured at `beginOptimistic` (never
    // `given`, which `knockWithStoredAuth` may mutate after late silent `credentials.get()` IPC).
    const authChanged = authOf(nextPassword) !== authOf(optimisticGiven);
    if (authChanged && bootGate.kind === 'startedOptimistic') {
      if (kept && !nextPassword) await forget(at);
      if (nextPassword) {
        storeSessionToken(at, nextPassword);
        setAuthHint(at, true);
      }
      if (reloadWithOptimisticFallback(restoreUrl)) return;
    }
    password = nextPassword;
    if (password) storeSessionToken(at, password);
    signIn = signInKind(at, password, { fromSilent });
    if (result.answer === 'ok') {
      serverVerified = true;
      try { localStorage.setItem(SERVER_KEY, at); } catch {}
      if (authChanged) {
        try { startFirstReads(at, nextPassword); } catch {}
      }
    }
    if (bootGate.kind === 'pending') {
      // `knock` verified before `app.start()`: commit verified server state and let `boot()` finish.
      server = at;
      params.set('server', at);
      history.replaceState(null, '', `${location.pathname}?${params}${location.hash}`);
    }
    dispatchBootGate({ type: 'verifyOk' });
    return;
  }
  password = nextPassword;
  if (password) storeSessionToken(at, password);
  signIn = signInKind(at, password, { fromSilent });
  connect(at, result.answer === 'ok');
}
function showOptimisticRejection(rejection) {
  if (rejection.kind === 'password') {
    const err = typeof rejection.refusedCount === 'number'
      ? () => say('rune.web.connect.refused', { host: hostOf(rejection.at), count: String(rejection.refusedCount) })
      : () => say('rune.web.connect.needsPassword');
    ask(rejection.at, err, rejection.why || 'needs a password');
    return;
  }
  ask(rejection.at, () => problem(rejection.kind), rejection.why || rejection.kind);
}
if (!needsSlash) {
  const optimisticRejection = !isPlayground ? takeOptimisticRejection() : null;
  if (!hasJspi) {
    messagesReady.then(() => {
      const text = say('rune.web.needsJspi');
      setStatus({ kind: 'error', key: 'rune.web.needsJspi', text });
      if (!isPlayground) unstarted('start-error', text);
      stage('error', text);
    });
  } else if (isPlayground) {
    boot();
  } else if (pendingPairCode) {
    const pairCode = pendingPairCode;
    pendingPairCode = null;
    const pairTarget = queryServer
      ? normalizeServerBase(queryServer)
      : (location.origin && location.origin !== 'null' ? location.origin : null);
    redeemAndOpen(pairTarget, pairCode);
  } else if (optimisticRejection) {
    showOptimisticRejection(optimisticRejection);
  } else if (server) {
    open(server, { fromRemembered: serverFromRemembered });
  } else {
    probeSameOrigin();
  }
}
