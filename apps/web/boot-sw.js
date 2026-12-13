// Service-worker update prompt state machine and one-shot Wasm mismatch self-healing recovery.

const WASM_MISMATCH_RELOAD_KEY = 'opencode-rune.wasm-mismatch-reload';
const WASM_MISMATCH_UPDATE_TIMEOUT_MS = 3000;
const WASM_MISMATCH_ACTIVATE_TIMEOUT_MS = 2000;
const LEGACY_SW_CACHE_RE = /^rune-v2-[0-9a-f]{12}$/;

export function isWasmMismatchError(error) {
  if (typeof WebAssembly === 'object' && typeof WebAssembly.LinkError === 'function' && error instanceof WebAssembly.LinkError) {
    return true;
  }
  if (error && typeof error === 'object' && error.name === 'LinkError') {
    return true;
  }
  const text = error instanceof Error ? error.message : String(error ?? '');
  return /import function .* must be callable|function import requires a callable|WebAssembly\.instantiate(?:Streaming)?\(\): Import #|incompatible import type|import object field .* is not a function/i.test(text);
}

// Explicit service-worker update prompt state:
// `{ kind: 'idle' } | { kind: 'ready', worker: ServiceWorker } | { kind: 'dismissed', worker: ServiceWorker } | { kind: 'applying', worker: ServiceWorker } | { kind: 'superseded' } | { kind: 'supersededDismissed' } | { kind: 'reloading' }`.
export function stepSwUpdate(state, event) {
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

export function createSwController({ needsSlash, isPlayground, build, stage }) {
  let swUpdate = { kind: 'idle' };
  let swControlWired = false;
  let activeSwController = navigator.serviceWorker?.controller ?? null;
  let activeSwScriptUrl = activeSwController?.scriptURL ?? null;
  const expectedSwScope = new URL('./', location.href).href;
  const watchedRegistrations = new WeakSet();
  const trackedWorkers = new WeakSet();
  const updateBar = document.querySelector('#update');
  const updateReloadBtn = document.querySelector('#update-reload');
  const updateDismissBtn = document.querySelector('#update-dismiss');
  let wasmMismatchRecovering = false;

  function reportClientBuildToSw(controller) {
    if (!controller || !build) return;
    try {
      controller.postMessage({ type: 'CLIENT_BUILD', build });
    } catch {}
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

  function isScopedOrLegacySwCache(name, scopeUrl = expectedSwScope) {
    if (typeof name !== 'string') return false;
    const scopePath = new URL(scopeUrl).pathname;
    const prefix = `rune-v2:${encodeURIComponent(scopePath)}:`;
    return name.startsWith(prefix) || LEGACY_SW_CACHE_RE.test(name);
  }

  function canAttemptWasmMismatchReload() {
    try { return sessionStorage.getItem(WASM_MISMATCH_RELOAD_KEY) === null; } catch { return false; }
  }

  function recordWasmMismatchReload() {
    try { sessionStorage.setItem(WASM_MISMATCH_RELOAD_KEY, '1'); return true; } catch { return false; }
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
        for (const fn of cleanups) { try { fn(); } catch {} }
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
          if (worker.state === 'installed') finish({ kind: 'waiting', worker });
          else if (worker.state === 'activated' && sw.controller === worker) finish({ kind: 'controllerchange' });
          else if (worker.state === 'redundant') maybeDone();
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
      const onControllerChange = () => { if (sw.controller === worker) finish(true); };
      const onStateChange = () => {
        if (worker.state === 'activated' && sw.controller === worker) finish(true);
        else if (worker.state === 'redundant') finish(false);
      };
      const timer = setTimeout(() => finish(false), timeoutMs);
      sw.addEventListener?.('controllerchange', onControllerChange);
      worker.addEventListener?.('statechange', onStateChange);
      try { worker.postMessage({ type: 'SKIP_WAITING' }); } catch { finish(false); }
    });
  }

  // One-shot self-healing recovery when an active Service Worker serves a stale `app.js` paired
  // with a newer `app_bg.wasm` (throwing `WebAssembly.LinkError`).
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
      if (!tookOver) await clearScopedSwCaches(expectedSwScope);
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
    ensureServiceWorkerWatched();
  }

  return {
    updateBar,
    watchServiceWorkerRegistration,
    ensureServiceWorkerWatched,
    recoverFromWasmMismatch,
    clearWasmMismatchReloadGuard,
  };
}