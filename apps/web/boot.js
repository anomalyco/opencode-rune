import {
  applyInitialAppearance,
  createOfflineController,
  createStatusController,
  installPanicRecovery,
} from './boot-ui.js';
import { createSwController, isWasmMismatchError } from './boot-sw.js';
import {
  authOf,
  decodeAuthToken,
  extractHashAuth,
  hostOf,
  isBlockedHttp,
  isRetryableReason,
  isSameOrigin,
  normalizeBase,
  normalizeServerBase,
} from './boot-pairing.js';
import {
  DECLINED_KEY,
  NOTICE_KEY,
  SERVER_KEY,
  authHinted,
  createAuthRuntime,
  forgetRememberedServer,
  keep,
  promoteVerifiedToken,
  readJson,
  readKeptSync,
  remembered,
  revokePendingCandidate,
  revokeRejectedCredential,
  signInKind,
  storePendingCandidate,
  writeJson,
} from './boot-auth.js';

// Every URL in the page is relative to the page, so it runs wherever it's mounted (`/rune/` behind
// a proxy that strips it). Redirect bare mount paths synchronously at top-of-module before kicking
// off any Wasm, module, locale, or API fetches on the doomed pre-redirect document.
const needsSlash = !/\/$|\.html$/.test(location.pathname);
if (needsSlash) location.replace(`${location.pathname}/${location.search}${location.hash}`);

const PAGE = JSON.parse(document.querySelector('#page')?.textContent ?? '{}');
const isPlayground = PAGE.playground === true;
let messages = PAGE.en ?? {};
const say = (key, vars = {}) => (messages[key] ?? PAGE.en?.[key] ?? key).replace(/\{\{(\w+)\}\}/g, (_, name) => vars[name] ?? '');
const statusEl = document.querySelector('#status');
const skeletonEl = document.querySelector('#shell-skeleton');
const params = new URLSearchParams(location.search);

if (!needsSlash) applyInitialAppearance(params, isPlayground);

// Check JSPI before fetching `app_bg.wasm` so unsupported browsers never waste bandwidth on a
// module they cannot run.
const hasJspi = typeof WebAssembly === 'object' && typeof WebAssembly.Suspending === 'function';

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
let localeReady = initialLocale === 'en';
let localeLoaded = initialLocale === 'en';

const { setStatus, refreshStatus } = createStatusController({
  status: statusEl,
  skeleton: skeletonEl,
  say,
  isLocaleReady: () => localeReady,
});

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
  refreshStatus();
})();
let localeLoadPromise = messagesReady;
function retryLocaleIfNeeded() {
  if (localeLoaded || initialLocale === 'en') return;
  localeLoadPromise = fetchLocaleCatalog(initialLocale).then(() => {
    for (const el of document.querySelectorAll('[data-say]')) el.textContent = say(el.dataset.say);
  });
}

const stages = window.runeStages = [];
const stage = (name, value = '') => {
  const entry = { name, value: String(value).slice(0, 200), at: Math.round(performance.now()) };
  stages.push(entry);
  document.dispatchEvent(new CustomEvent('runestage', { detail: entry }));
};
if (!needsSlash && params.has('check')) import('./check.js').then(check => check.start({ say, ready: messagesReady })).catch(error => console.error(error));

// Strip `#pair=<code>`, `#token=<tok>`, `?password=`, and `?auth_token=` immediately before
// anything loads or `app.start()` runs so `browser_history.rs` never preserves secrets in the URL.
const hashAuth = !needsSlash
  ? extractHashAuth(location.hash)
  : { pairCode: null, hashToken: null, cleanHash: location.hash, stripped: false };
let pendingPairCode = hashAuth.pairCode;
const rawPassword = params.get('password');
const rawAuthToken = params.get('auth_token');
const hasUrlCredential = hashAuth.hashToken !== null || rawPassword !== null || rawAuthToken !== null;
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
  } catch { return false; }
  if (noFrameTimer !== null) { clearTimeout(noFrameTimer); noFrameTimer = null; }
  location.reload();
  return true;
}
function clearOfflineReloadGuard() {
  try { sessionStorage.removeItem(OFFLINE_RELOAD_KEY); } catch {}
}

function startWasmLoad() {
  const load = { compiled: null, ready: null, failed: false, error: null, offlineFailure: false, moduleFailed: false };
  const fetched = download(wasmUrl);
  const appModule = loadedAppModule
    ? Promise.resolve(loadedAppModule)
    : import('./app.js').then(mod => { loadedAppModule = mod; return mod; }, err => {
        load.moduleFailed = true;
        if (!navigator.onLine) { load.offlineFailure = true; modulePoisoned = true; }
        throw err;
      });
  appModule.catch(() => {});
  const compiled = typeof WebAssembly.compileStreaming === 'function'
    ? WebAssembly.compileStreaming(fetched).catch(err => {
        if (!navigator.onLine) { load.offlineFailure = true; throw err; }
        return download(wasmUrl);
      })
    : fetched;
  compiled.catch(() => { if (!navigator.onLine) load.offlineFailure = true; });
  const ready = Promise.all([appModule, compiled]).then(async ([app, mod]) => {
    const wasm = await app.default({ module_or_path: mod });
    globalThis.__runeWasm = wasm;
    return { app, wasm };
  });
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

const cores = navigator.hardwareConcurrency ?? 2;
const warming = !needsSlash && hasJspi && !!navigator.userAgentData && !(navigator.deviceMemory < 4) && cores >= 4;
const warmWorkerCount = warming ? Math.min(3, Math.max(1, (cores >> 1) - 1)) : 0;
const warmer = warming ? new URL('warm.js', import.meta.url) : null;
const spawnWarmer = () => { if (!warmer) return null; try { return new Worker(warmer, { name: 'warm' }); } catch { return null; } };
const initialLanes = warmWorkerCount > 0 ? Array.from({ length: warmWorkerCount }, spawnWarmer).filter(Boolean) : [];
let warmState = initialLanes.length > 0 ? { kind: 'active', workers: new Set(initialLanes), timers: new Set() } : { kind: 'idle' };

function stopWarming() {
  if (warmState.kind !== 'active') { warmState = { kind: 'stopped' }; return; }
  const { workers, timers } = warmState;
  warmState = { kind: 'stopped' };
  for (const timer of timers) clearInterval(timer);
  timers.clear();
  for (const worker of workers) { worker.onmessage = null; worker.onerror = null; worker.terminate(); }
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
      if (warmState.kind !== 'active') { worker.terminate(); return; }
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
        if (warmState === state && state.workers.size === 0) warmState = { kind: 'stopped' };
      };
      const watch = setInterval(() => {
        if (warmState !== state) { clearInterval(watch); return; }
        if (performance.now() - heard < 1000) return;
        clearInterval(watch);
        state.timers.delete(watch);
        worker.onmessage = null;
        worker.onerror = null;
        worker.terminate();
        state.workers.delete(worker);
        const next = spawnWarmer();
        if (next && warmState === state) { state.workers.add(next); run(next, lane, at + 32); }
        else if (next) next.terminate();
        else if (warmState === state && state.workers.size === 0) warmState = { kind: 'stopped' };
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

let hostedByServer = false;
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
    if (response.status === 404 || response.status === 405) { diagSupported = false; return false; }
    return response.ok;
  }).catch(() => false);
}
const unstarted = (stageName, words) => postDiag({ stage: stageName, source: String(words ?? '').slice(0, 300), ua: navigator.userAgent, standalone: matchMedia('(display-mode: standalone)').matches || navigator.standalone === true });

const sw = createSwController({ needsSlash, isPlayground, build: PAGE.build, stage });
const offlineBox = document.querySelector('#offline');
const offline = createOfflineController({
  offlineBox,
  offlineRetryBtn: document.querySelector('#offline-retry'),
  setStatus,
  onRetry: () => {
    wasmLoad = null;
    if (reloadOnceForPoisonedModule()) return;
    retryLocaleIfNeeded();
    boot();
  },
});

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
  } catch { return false; }
}
function markOptimisticSkip(rejection = null) {
  try {
    sessionStorage.setItem(OPTIMISTIC_SKIP_KEY, '1');
    if (rejection) sessionStorage.setItem(OPTIMISTIC_REJECT_KEY, JSON.stringify(rejection));
    else sessionStorage.removeItem(OPTIMISTIC_REJECT_KEY);
    return sessionStorage.getItem(OPTIMISTIC_SKIP_KEY) === '1';
  } catch { return false; }
}
function clearOptimisticSkip() {
  try { sessionStorage.removeItem(OPTIMISTIC_SKIP_KEY); sessionStorage.removeItem(OPTIMISTIC_REJECT_KEY); } catch {}
}
function takeOptimisticRejection() {
  try {
    const raw = sessionStorage.getItem(OPTIMISTIC_REJECT_KEY);
    if (!raw) return null;
    sessionStorage.removeItem(OPTIMISTIC_REJECT_KEY);
    const parsed = JSON.parse(raw);
    return parsed && typeof parsed === 'object' && typeof parsed.at === 'string' && typeof parsed.kind === 'string' ? parsed : null;
  } catch { return null; }
}
const hasCachedProfileState = () => {
  try {
    return localStorage.getItem('opencode.global.dat:rune.settings') !== null
      || localStorage.getItem('opencode.global.dat:settings.v3') !== null
      || localStorage.getItem('opencode.global.dat:layout') !== null;
  } catch { return false; }
};

let bootGate = { kind: 'idle' };
let bootSeq = 0;
let verifySeq = 0;
let activeVerifyController = null;
function invalidateActiveVerification() {
  verifySeq += 1;
  if (activeVerifyController) {
    activeVerifyController.abort();
    activeVerifyController = null;
  }
}
function stepBootGate(state, event) {
  switch (event.type) {
    case 'beginOptimistic': {
      const normalized = normalizeBase(event.at);
      return {
        state: { kind: 'pending', verifyId: event.verifyId, at: event.at, server: normalized, given: event.given, authHeader: authOf(event.given), restoreUrl: event.restoreUrl },
        action: 'none',
      };
    }
    case 'startApp':
      if (state.kind === 'rejected') return { state, action: 'abortBoot' };
      if (state.kind === 'pending') {
        return {
          state: { kind: 'startedOptimistic', verifyId: state.verifyId, at: state.at, server: state.server, given: state.given, authHeader: state.authHeader, restoreUrl: state.restoreUrl },
          action: 'startOptimisticApp',
        };
      }
      return {
        state: { kind: 'verified', server: normalizeBase(event.server), authHeader: event.authHeader ?? '' },
        action: 'startApp',
      };
    case 'verifyOk':
      if ((state.kind !== 'pending' && state.kind !== 'startedOptimistic') || state.verifyId !== event.verifyId) {
        return { state, action: 'ignore' };
      }
      return {
        state: { kind: 'verified', server: event.server ?? state.server, authHeader: event.authHeader ?? state.authHeader },
        action: 'clearSkip',
      };
    case 'verifyUnreachable':
      if ((state.kind !== 'pending' && state.kind !== 'startedOptimistic') || state.verifyId !== event.verifyId) {
        return { state, action: 'ignore' };
      }
      if (state.kind === 'pending') {
        return {
          state: { ...state, given: event.given, authHeader: authOf(event.given) },
          action: 'none',
        };
      }
      return { state, action: 'none' };
    case 'reject':
      if (state.kind === 'rejected') return { state, action: 'ignore' };
      if ((state.kind === 'pending' || state.kind === 'startedOptimistic') && event.verifyId !== undefined && state.verifyId !== event.verifyId) {
        return { state, action: 'ignore' };
      }
      return state.kind === 'startedOptimistic'
        ? { state: { kind: 'rejected', server: state.server, authHeader: state.authHeader, source: 'probe' }, action: 'reloadForAuth' }
        : { state: { kind: 'rejected', server: state.server ?? '', authHeader: state.authHeader ?? '', source: 'probe' }, action: 'abortBoot' };
    case 'runtimeAuthRejected': {
      const matches = (state.kind === 'pending' || state.kind === 'startedOptimistic' || state.kind === 'verified')
        && state.server === event.server
        && state.authHeader === event.authHeader;
      if (!matches) return { state, action: 'none' };
      return {
        state: { kind: 'rejected', server: state.server, authHeader: state.authHeader, source: 'runtime' },
        action: state.kind === 'startedOptimistic' ? 'markSkip' : 'none',
      };
    }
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
  else if (action === 'markSkip') markOptimisticSkip();
  return action;
}

let signIn = 'none';
let serverVerified = false;
const queryServer = params.get('server');
const rememberedServer = isPlayground ? null : remembered();
let server = isPlayground ? null : (queryServer ?? rememberedServer);

const auth = createAuthRuntime({
  params,
  say,
  messagesReady,
  setStatus,
  stage,
  postDiag,
  getServer: () => server,
  getPassword: () => password,
  setHostedByServer: v => { hostedByServer = v; },
  isHostedByServer: () => hostedByServer,
  onConnect: (next, tok, nextSignIn, answered) => {
    password = tok;
    signIn = nextSignIn;
    connect(next, answered);
  },
  onAuthRejected: (rejectedServer, rejectedAuthHeader) => {
    invalidateActiveVerification();
    dispatchBootGate({ type: 'runtimeAuthRejected', server: rejectedServer, authHeader: rejectedAuthHeader });
  },
});

installPanicRecovery({
  isPlayground,
  stopWarming,
  clearFirstReads: auth.clearFirstReads,
  clearOffline: () => offline.dispatch({ type: 'clear' }),
  stage,
  unstarted,
});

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
    if (noFrameTimer !== null) { clearTimeout(noFrameTimer); noFrameTimer = null; }
  };
  document.addEventListener('runepresent', onDrawn, { once: true });
  if (noFrameTimer !== null) { clearTimeout(noFrameTimer); noFrameTimer = null; }
  if (!isPlayground) {
    noFrameTimer = setTimeout(() => { if (!drawn) unstarted('no-frame-45s', statusEl?.textContent ?? ''); }, 45000);
    if (bootGate.kind === 'pending') { try { auth.startFirstReads(bootGate.at, bootGate.given); } catch {} }
    else if (serverVerified) { try { auth.startFirstReads(); } catch {} }
    else auth.clearFirstReads();
  }
  try {
    if (!hasJspi) { await messagesReady; throw new Error(say('rune.web.needsJspi')); }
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
    if (seq !== bootSeq || bootGate.kind === 'rejected') { abortPendingBoot(); return; }
    compiled = true;
    autoRetriedOffline = false;
    modulePoisoned = false;
    clearOfflineReloadGuard();
    stage('compiled');
    await localeLoadPromise;
    if (seq !== bootSeq || bootGate.kind === 'rejected') { abortPendingBoot(); return; }
    const startAction = dispatchBootGate({ type: 'startApp', server, authHeader: authOf(password) });
    if (startAction === 'abortBoot') { abortPendingBoot(); return; }
    const optimisticAt = startAction === 'startOptimisticApp' ? bootGate.at : null;
    const startPassword = startAction === 'startOptimisticApp' ? bootGate.given : password;
    if (startAction === 'startOptimisticApp') {
      server = bootGate.at;
      params.set('server', bootGate.at);
      history.replaceState(null, '', `${location.pathname}?${params}${location.hash}`);
    }
    stopWarming();
    const offer = !isPlayground && startAction !== 'startOptimisticApp' && serverVerified && signIn === 'offer' && !readJson(DECLINED_KEY, []).includes(server) ? { server, password } : null;
    document.addEventListener('runepresent', () => {
      if (noFrameTimer !== null) { clearTimeout(noFrameTimer); noFrameTimer = null; }
      stopWarming();
      sw.clearWasmMismatchReloadGuard();
      if (bootGate.kind === 'verified' || bootGate.kind === 'idle') clearOptimisticSkip();
      offline.dispatch({ type: 'clear' });
      offlineBox?.remove();
      setStatus({ kind: 'done' });
      if (isPlayground) {
        document.querySelector('#connect')?.remove();
        document.querySelector('#stay')?.remove();
        document.querySelector('#notice')?.remove();
        sw.updateBar?.remove();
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
      navigator.serviceWorker?.register('sw.js', { scope: './' })
        .then(sw.watchServiceWorkerRegistration)
        .catch(() => {});
      if (!offer || bootGate.kind === 'rejected') { notice(); return; }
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
    if (!isPlayground) auth.setActiveSession(server, startPassword);
    app.start(isPlayground ? undefined : (startPassword ?? undefined));
    auth.releaseFirstReads();
    password = null;
  } catch (error) {
    abortPendingBoot();
    if (seq !== bootSeq || bootGate.kind === 'rejected') return;
    stopWarming();
    auth.clearFirstReads();
    const failedLoad = currentLoad;
    if (!compiled && wasmLoad === failedLoad) wasmLoad = null;
    if (failedLoad?.moduleFailed && (failedLoad.offlineFailure || !navigator.onLine)) modulePoisoned = true;
    const text = error instanceof Error ? error.message : String(error);
    const offlineFailed = !navigator.onLine || !!failedLoad?.offlineFailure;
    if (!compiled && hasJspi && offlineFailed) {
      if (navigator.onLine) {
        if (reloadOnceForPoisonedModule()) return;
        if (!autoRetriedOffline) { autoRetriedOffline = true; retryLocaleIfNeeded(); boot(); return; }
      } else {
        autoRetriedOffline = false;
        offline.dispatch({ type: 'fail', onOnline: () => offline.dispatch({ type: 'retry' }) });
        stage('offline', text);
        return;
      }
    }
    if (!compiled && hasJspi && !isPlayground && navigator.onLine && isWasmMismatchError(error)) {
      if (await sw.recoverFromWasmMismatch(error)) return;
    }
    offline.dispatch({ type: 'clear' });
    setStatus({ kind: 'error', text });
    if (!isPlayground) { sw.ensureServiceWorkerWatched({ update: true }); unstarted('start-error', text); }
    stage('error', text);
    console.error(error);
  }
}

function connect(next, answered) {
  invalidateActiveVerification();
  dispatchBootGate({ type: 'reset' });
  server = next;
  serverVerified = !!answered;
  if (isSameOrigin(next)) hostedByServer = true;
  params.set('server', next);
  history.replaceState(null, '', `${location.pathname}?${params}${location.hash}`);
  if (answered) { try { localStorage.setItem(SERVER_KEY, next); } catch {} }
  else auth.clearFirstReads();
  boot();
}

async function probeSameOrigin({ fallback = true } = {}) {
  const origin = location.origin;
  if (!origin || origin === 'null') { if (fallback) auth.ask(null, null, 'no server'); return false; }
  const { result, given, kept, fromSilent, fromCandidate, nextPassword } = await auth.knockWithStoredAuth(origin);
  if (result.answer === 'ok') {
    hostedByServer = true;
    password = nextPassword;
    if (password) promoteVerifiedToken(origin, password);
    signIn = signInKind(origin, password, { fromSilent });
    connect(origin, true);
    return true;
  }
  if (result.answer === 'password') {
    hostedByServer = true;
    if (given) auth.report('open', origin, given, kept ? 'kept' : 'address');
    if (fromCandidate && !kept) await revokePendingCandidate(origin, authOf(given));
    else await revokeRejectedCredential(origin, authOf(given));
    auth.ask(origin, given ? () => auth.refused(origin, given) : () => say('rune.web.connect.needsPassword'), given ? (kept ? 'kept password refused' : 'password in the address refused') : 'needs a password');
    return true;
  }
  if (fallback) auth.ask(null, null, 'no server');
  return false;
}

function canOptimisticBoot(at, { fromUrl, keptSync }) {
  return !isPlayground && !fromUrl && !!at && !isBlockedHttp(at) && at === remembered()
    && hasCachedProfileState() && (keptSync !== null || !authHinted(at)) && canWriteOptimisticSkip();
}
function reloadWithOptimisticFallback(restoreUrl, rejection = null) {
  if (!markOptimisticSkip(rejection)) return false;
  if (restoreUrl) history.replaceState(null, '', restoreUrl);
  location.reload();
  return true;
}

async function open(at, { fromRemembered = false } = {}) {
  invalidateActiveVerification();
  const verifyId = verifySeq;
  const verifyController = new AbortController();
  activeVerifyController = verifyController;
  const fromUrl = password?.trim() || null;
  const keptSync = fromUrl ? null : readKeptSync(at);
  const optimistic = canOptimisticBoot(at, { fromUrl, keptSync });
  const optimisticGiven = keptSync;
  const restoreUrl = `${location.pathname}${location.search}${location.hash}`;
  const knockPromise = auth.knockWithStoredAuth(at, { recoverOnUnreachable: true, signal: verifyController.signal });
  if (optimistic) {
    serverVerified = false;
    dispatchBootGate({ type: 'beginOptimistic', verifyId, at, given: optimisticGiven, restoreUrl });
    boot();
  }
  const { result, given, kept, fromSilent, fromCandidate, candidateCode, nextPassword } = await knockPromise;
  if (activeVerifyController === verifyController) activeVerifyController = null;
  if (verifyId !== verifySeq || bootGate.kind === 'rejected') return;
  if (isSameOrigin(at) && (result.answer === 'ok' || result.answer === 'password')) hostedByServer = true;
  if (result.answer === 'password') {
    const action = optimistic ? dispatchBootGate({ type: 'reject', verifyId }) : 'abortBoot';
    if (action === 'ignore') return;
    if (given) auth.report('open', at, given, kept ? 'kept' : 'address');
    if (fromCandidate && !fromUrl) await revokePendingCandidate(at, authOf(given));
    else await revokeRejectedCredential(at, authOf(given));
    const why = given ? (kept ? 'kept password refused' : 'password in the address refused') : 'needs a password';
    if (action === 'reloadForAuth') {
      const rejection = { kind: 'password', at, why, refusedCount: given ? [...given.trim()].length : null };
      if (reloadWithOptimisticFallback(restoreUrl, rejection)) return;
    }
    auth.ask(at, given ? () => auth.refused(at, given) : () => say('rune.web.connect.needsPassword'), why);
    return;
  }
  if (result.answer === 'notServer' || result.answer === 'insecure') {
    const action = optimistic ? dispatchBootGate({ type: 'reject', verifyId }) : 'abortBoot';
    if (action === 'ignore') return;
    forgetRememberedServer(at);
    if (action === 'reloadForAuth') {
      const rejection = { kind: result.answer, at, why: result.answer };
      if (reloadWithOptimisticFallback(restoreUrl, rejection)) return;
    }
    auth.ask(at, () => auth.problem(result.answer), result.answer);
    return;
  }
  if (fromRemembered && isRetryableReason(result.answer) && !isSameOrigin(at)) {
    if (optimistic && bootGate.kind === 'startedOptimistic') {
      const origin = location.origin;
      if (origin && origin !== 'null') {
        const probe = await auth.knockWithStoredAuth(origin, { signal: verifyController.signal });
        if (verifyId !== verifySeq || bootGate.kind === 'rejected') return;
        if (probe.result.answer === 'ok') {
          try { localStorage.setItem(SERVER_KEY, origin); } catch {}
          if (probe.nextPassword) promoteVerifiedToken(origin, probe.nextPassword);
          const nextParams = new URLSearchParams(params);
          nextParams.set('server', origin);
          if (reloadWithOptimisticFallback(`${location.pathname}?${nextParams}${location.hash}`)) return;
        }
        if (probe.result.answer === 'password') {
          if (probe.given) auth.report('open', origin, probe.given, probe.kept ? 'kept' : 'address');
          if (probe.fromCandidate && !probe.kept) await revokePendingCandidate(origin, authOf(probe.given));
          else await revokeRejectedCredential(origin, authOf(probe.given));
          forgetRememberedServer(at);
          const why = probe.given ? (probe.kept ? 'kept password refused' : 'password in the address refused') : 'needs a password';
          const rejection = { kind: 'password', at: origin, why, refusedCount: probe.given ? [...probe.given.trim()].length : null };
          if (reloadWithOptimisticFallback(restoreUrl, rejection)) return;
        }
      }
    } else {
      if (optimistic) dispatchBootGate({ type: 'reject', verifyId });
      if (await probeSameOrigin({ fallback: false })) return;
      if (verifyId !== verifySeq || (bootGate.kind === 'rejected' && bootGate.source === 'runtime')) return;
      if (optimistic) {
        password = nextPassword;
        if (password && fromCandidate) storePendingCandidate(at, password, candidateCode);
        signIn = 'none';
        connect(at, false);
        return;
      }
    }
  }
  const verified = result.answer === 'ok';
  if (optimistic) {
    if (verifyId !== verifySeq || bootGate.kind === 'rejected') return;
    const authChanged = authOf(nextPassword) !== authOf(optimisticGiven);
    if (authChanged && bootGate.kind === 'startedOptimistic') {
      if (kept && !nextPassword) await revokeRejectedCredential(at, authOf(kept));
      if (nextPassword) {
        if (verified) promoteVerifiedToken(at, nextPassword);
        else if (fromCandidate) storePendingCandidate(at, nextPassword, candidateCode);
      }
      if (reloadWithOptimisticFallback(restoreUrl)) return;
    }
    password = nextPassword;
    if (password) {
      if (verified) promoteVerifiedToken(at, password);
      else if (fromCandidate) storePendingCandidate(at, password, candidateCode);
    }
    signIn = verified ? signInKind(at, password, { fromSilent }) : 'none';
    if (verified) {
      serverVerified = true;
      try { localStorage.setItem(SERVER_KEY, at); } catch {}
      if (authChanged) { try { auth.startFirstReads(at, nextPassword); } catch {} }
    }
    if (bootGate.kind === 'pending') {
      server = at;
      params.set('server', at);
      history.replaceState(null, '', `${location.pathname}?${params}${location.hash}`);
    }
    if (verified) {
      dispatchBootGate({ type: 'verifyOk', verifyId, server: normalizeBase(at), authHeader: authOf(nextPassword) });
    } else {
      dispatchBootGate({ type: 'verifyUnreachable', verifyId, given: nextPassword });
    }
    return;
  }
  password = nextPassword;
  if (password) {
    if (verified) promoteVerifiedToken(at, password);
    else if (fromCandidate) storePendingCandidate(at, password, candidateCode);
  }
  signIn = verified ? signInKind(at, password, { fromSilent }) : 'none';
  connect(at, verified);
}

function showOptimisticRejection(rejection) {
  if (rejection.kind === 'password') {
    const err = typeof rejection.refusedCount === 'number'
      ? () => say('rune.web.connect.refused', { host: hostOf(rejection.at), count: String(rejection.refusedCount) })
      : () => say('rune.web.connect.needsPassword');
    auth.ask(rejection.at, err, rejection.why || 'needs a password');
    return;
  }
  auth.ask(rejection.at, () => auth.problem(rejection.kind), rejection.why || rejection.kind);
}

// Explicit target resolution for URL/fragment credentials: binds strictly to a validated `?server=`
// or, when absent, `location.origin` — never `remembered()` or a cross-origin fallback.
const resolveExplicitTarget = () => (
  queryServer
    ? normalizeServerBase(queryServer)
    : (location.origin && location.origin !== 'null' ? location.origin : null)
);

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
    auth.redeemHashPair(resolveExplicitTarget(), pairCode);
  } else if (hasUrlCredential) {
    const tokenTarget = resolveExplicitTarget();
    if (!tokenTarget) {
      password = null;
      auth.ask(null, queryServer ? () => auth.problem('notServer') : null, 'credential link missing server');
    } else {
      open(tokenTarget, { fromRemembered: false });
    }
  } else if (optimisticRejection) {
    showOptimisticRejection(optimisticRejection);
  } else if (queryServer) {
    open(queryServer, { fromRemembered: false });
  } else if (rememberedServer) {
    open(rememberedServer, { fromRemembered: true });
  } else {
    probeSameOrigin();
  }
}