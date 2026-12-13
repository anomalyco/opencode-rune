// Pure URL/hash/pairing parsers, shared bounded response reader, `GET /auth/connect/:code`
// (`Accept: application/json`) redemption, and the unified explicit connect/pairing state machine (`stepConnect`).

/* bounded-response-reader */
// When `scripts/web-page.mjs` runs, it injects `crates/ureq-web/src/body.js` above (`boundedBody`).
// Keep an inline fallback with identical limits and `{ status, headers, body, type, redirected,
// exceeded, limit, length }` shape so direct unbuilt loads work identically.
export const readBoundedBody = typeof boundedBody === 'function' ? boundedBody : async function (response, url, maxBytes) {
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
        if (response.status < 300 && !declaredOver && size > limit) truncated = true;
        await reader.cancel();
      }
    } finally { reader.releaseLock(); }
  }
  const exceeded = response.status < 300 && (declaredOver || truncated || size > limit);
  const body = new Uint8Array(size);
  let pos = 0;
  for (const chunk of chunks) { body.set(chunk, pos); pos += chunk.length; }
  return { status: response.status, headers: [...response.headers], body, type: response.type ?? 'default', redirected: !!response.redirected, exceeded, limit, length };
};

const REDEEM_TIMEOUT_MS = 10000;
const REDEEM_MAX_BYTES = 65536;
const VALID_PAIR_CODE = /^[A-Za-z0-9_-]+$/;

export const isRetryableHttpStatus = status => status === 408 || status === 429 || (status >= 500 && status < 600);
export const isRetryableReason = reason => reason === 'unreachable' || reason === 'retryable';

// `URL.parse` landed in Safari 18 / Chrome 126 / Firefox 126; guard with `new URL` so
// pre-17.4 iOS Safari reaches the localized `needsJspi` error instead of throwing `TypeError`.
export const parseUrl = (input, base) => {
  try { return base === undefined ? new URL(input) : new URL(input, base); } catch { return null; }
};
export const originOf = url => parseUrl(url)?.origin ?? '';
export const isSameOrigin = url => !!location.origin && location.origin !== 'null' && originOf(url) === location.origin;
export const loopback = host => ['localhost', '127.0.0.1', '[::1]'].includes(host);
export const basic = pw => `Basic ${btoa(String.fromCharCode(...new TextEncoder().encode(`opencode:${pw.trim()}`)))}`;
export const authOf = pw => pw?.trim() ? basic(pw) : '';
export const isBlockedHttp = base => location.protocol === 'https:' && /^http:\/\//i.test(base) && !loopback(parseUrl(base)?.hostname ?? '');
export const hostOf = at => (at ?? '').trim().replace(/^https?:\/\//, '').replace(/\/.*$/, '');
export const normalizeBase = at => (at ?? '').trim().replace(/\/+$/, '');
export const authOriginKey = at => originOf(at) || normalizeBase(at);
export const tidy = pw => pw.replace(/\u2014/g, '--').replace(/[\u2010-\u2013\u2212]/g, '-').replace(/[\s\u00A0\u200B-\u200D\u2060\uFEFF]/g, '').replace(/^["'\u2018\u2019\u201C\u201D`]+|["'\u2018\u2019\u201C\u201D`]+$/g, '');

export function normalizeServerBase(raw) {
  if (typeof raw !== 'string') return null;
  const trimmed = raw.trim();
  if (!trimmed || /\s/.test(trimmed)) return null;
  const parsed = parseUrl(trimmed);
  if (!parsed || (parsed.protocol !== 'http:' && parsed.protocol !== 'https:')) return null;
  if (parsed.username || parsed.password || parsed.search || parsed.hash) return null;
  const path = parsed.pathname.replace(/\/+$/, '');
  return `${parsed.origin}${path}`;
}

// Matches `packages/app/src/runtime/server/api.ts:9-20` and
// `packages/server/src/middleware/authorization.ts:22-38`: `?auth_token=` is
// `base64("opencode:<password>")`, while `#token=` and `?password=` are raw plaintext tokens.
export function decodeAuthToken(raw) {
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

export function extractHashAuth(rawHash) {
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
  return { pairCode, hashToken, cleanHash: keptParts.length ? `#${keptParts.join('&')}` : '', stripped: true };
}

// Matches `crates/opencode-runtime/src/pairing.rs::pairing_link`: accepts `<server>/auth/connect/<code>`,
// `<server>/#pair=<code>`, and QR JSON `{"code":"...","urls":["..."]}`.
export function parsePairingInput(raw) {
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

const isBusyState = state => (
  state.kind === 'redeeming'
  || state.kind === 'verifyingPair'
  || state.kind === 'verifyingPassword'
  || state.kind === 'connected'
);

// Unified explicit connect/pairing state machine shared by `#pair=<code>` boot links and `#connect`
// form submissions (both pairing links/QR JSON and manual server URL + password entry).
// States: `idle | redeeming | verifyingPair | verifyingPassword | retryablePair | connected`.
// Guarantees at most one active attempt at a time and zero side effects inside the transition.
export function stepConnect(state, event) {
  switch (event.type) {
    case 'submitLink': {
      if (isBusyState(state)) return { state, effects: [] };
      if (state.kind === 'retryablePair' && event.link.code === state.code) {
        return {
          state: { kind: 'verifyingPair', reqId: event.reqId, source: event.source, server: state.server, token: state.token, code: state.code },
          effects: [{ type: 'verifyPair', reqId: event.reqId, server: state.server, token: state.token }],
        };
      }
      if (event.cachedCandidate?.server && event.cachedCandidate?.token) {
        return {
          state: { kind: 'verifyingPair', reqId: event.reqId, source: event.source, server: event.cachedCandidate.server, token: event.cachedCandidate.token, code: event.link.code },
          effects: [{ type: 'verifyPair', reqId: event.reqId, server: event.cachedCandidate.server, token: event.cachedCandidate.token }],
        };
      }
      const targetBase = event.link.urls[0] ?? '';
      return {
        state: { kind: 'redeeming', reqId: event.reqId, source: event.source, link: event.link, targetBase },
        effects: [{ type: 'redeem', reqId: event.reqId, link: event.link }],
      };
    }
    case 'retryVerify': {
      if (state.kind === 'retryablePair') {
        return {
          state: { kind: 'verifyingPair', reqId: event.reqId, source: event.source, server: state.server, token: state.token, code: state.code },
          effects: [{ type: 'verifyPair', reqId: event.reqId, server: state.server, token: state.token }],
        };
      }
      if (state.kind === 'idle' && event.server && event.token) {
        return {
          state: { kind: 'verifyingPair', reqId: event.reqId, source: event.source, server: event.server, token: event.token, code: event.code ?? null },
          effects: [{ type: 'verifyPair', reqId: event.reqId, server: event.server, token: event.token }],
        };
      }
      return { state, effects: [] };
    }
    case 'submitPassword': {
      if (isBusyState(state)) return { state, effects: [] };
      return {
        state: { kind: 'verifyingPassword', reqId: event.reqId, source: 'form', server: event.server, typed: event.typed },
        effects: [{ type: 'verifyPassword', reqId: event.reqId, server: event.server, typed: event.typed }],
      };
    }
    case 'redeemSucceeded': {
      if (state.kind !== 'redeeming' || state.reqId !== event.reqId) return { state, effects: [] };
      // Keep the unverified candidate separate from the verified session slot until /api/info succeeds.
      return {
        state: { kind: 'verifyingPair', reqId: event.reqId, source: state.source, server: event.server, token: event.token, code: state.link.code },
        effects: [
          { type: 'storeCandidate', server: event.server, token: event.token, code: state.link.code },
          { type: 'verifyPair', reqId: event.reqId, server: event.server, token: event.token },
        ],
      };
    }
    case 'redeemFailed': {
      if (state.kind !== 'redeeming' || state.reqId !== event.reqId) return { state, effects: [] };
      // Redemption sent no existing stored token, so leave any stored sessions untouched.
      return {
        state: { kind: 'idle' },
        effects: [{ type: 'showError', source: state.source, server: state.targetBase, reason: event.reason, isPairing: true }],
      };
    }
    case 'pairVerifySucceeded': {
      if (state.kind !== 'verifyingPair' || state.reqId !== event.reqId) return { state, effects: [] };
      return {
        state: { kind: 'connected', server: state.server, token: state.token },
        effects: [
          { type: 'promoteToken', server: state.server, token: state.token },
          { type: 'connect', server: state.server, token: state.token },
        ],
      };
    }
    case 'pairVerifyFailed': {
      if (state.kind !== 'verifyingPair' || state.reqId !== event.reqId) return { state, effects: [] };
      // Revoke a redeemed candidate ONLY on definitive credential refusal (401/403). For non-auth
      // failures (transient 408/429/5xx, network timeout, temporary redirect, HTML maintenance
      // page, malformed 200), keep the redeemed candidate bound to its server for retry.
      if (event.reason === 'password') {
        return {
          state: { kind: 'idle' },
          effects: [
            { type: 'clearFirstReads' },
            { type: 'revokeCandidate', server: state.server, rejectedAuth: authOf(state.token) },
            { type: 'showError', source: state.source, server: state.server, reason: event.reason, token: state.token, isPairing: true },
          ],
        };
      }
      return {
        state: { kind: 'retryablePair', source: state.source, server: state.server, token: state.token, code: state.code, reason: event.reason },
        effects: [
          { type: 'clearFirstReads' },
          { type: 'showError', source: state.source, server: state.server, reason: event.reason, keepToken: true, isPairing: true },
        ],
      };
    }
    case 'passwordVerifySucceeded': {
      if (state.kind !== 'verifyingPassword' || state.reqId !== event.reqId) return { state, effects: [] };
      const effects = [];
      if (authOf(event.token) !== authOf(state.typed)) effects.push({ type: 'clearFirstReads' });
      if (event.token) effects.push({ type: 'promoteToken', server: state.server, token: event.token });
      else effects.push({ type: 'setAuthHint', server: state.server, required: false });
      effects.push({ type: 'connect', server: state.server, token: event.token });
      return { state: { kind: 'connected', server: state.server, token: event.token }, effects };
    }
    case 'passwordVerifyFailed': {
      if (state.kind !== 'verifyingPassword' || state.reqId !== event.reqId) return { state, effects: [] };
      const effects = [{ type: 'clearFirstReads' }];
      if (event.reason === 'password') {
        effects.push({ type: 'setAuthHint', server: state.server, required: true });
        effects.push({ type: 'revokeRejectedToken', server: state.server, rejectedAuth: authOf(state.typed) });
        if (state.typed) effects.push({ type: 'reportRefused', server: state.server, typed: state.typed });
      }
      effects.push({ type: 'showError', source: 'form', server: state.server, reason: event.reason, token: state.typed, isPairing: false });
      return { state: { kind: 'idle' }, effects };
    }
    case 'reset':
      return state.kind === 'connected' ? { state, effects: [] } : { state: { kind: 'idle' }, effects: [] };
    default:
      return { state, effects: [] };
  }
}

// Matches `packages/server/src/handlers/server.ts:46-61`: `GET /auth/connect/:code` with
// `Accept: application/json` redeems the code and returns `{ token }` with zero cookies.
export async function redeemPairingCode(base, code) {
  const cleanBase = normalizeBase(base);
  const cleanCode = (code ?? '').trim();
  if (!cleanBase || !VALID_PAIR_CODE.test(cleanCode)) return { kind: 'notServer' };
  if (isBlockedHttp(cleanBase)) return { kind: 'insecure' };
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), REDEEM_TIMEOUT_MS);
  try {
    const redeemUrl = `${cleanBase}/auth/connect/${encodeURIComponent(cleanCode)}`;
    const response = await fetch(redeemUrl, {
      method: 'GET',
      headers: { Accept: 'application/json' },
      credentials: 'omit',
      cache: 'no-store',
      redirect: 'manual',
      signal: controller.signal,
    });
    if (response.type === 'opaqueredirect' || (response.status >= 300 && response.status < 400)) return { kind: 'notServer' };
    if (response.status === 401 || response.status === 410) return { kind: 'expired' };
    if (response.status === 403) return { kind: 'forbidden' };
    if (isRetryableHttpStatus(response.status)) return { kind: 'retryable' };
    if (!response.ok) return { kind: 'notServer' };
    const contentType = response.headers.get('content-type') ?? '';
    if (contentType && !/\bjson\b/i.test(contentType)) return { kind: 'notServer' };
    const done = await readBoundedBody(response, redeemUrl, REDEEM_MAX_BYTES);
    if (done.exceeded) return { kind: 'notServer' };
    let body = null;
    try { body = JSON.parse(new TextDecoder().decode(done.body)); } catch {}
    const token = (typeof body?.token === 'string' ? body.token : typeof body?.data?.token === 'string' ? body.data.token : '').trim();
    if (!token) return { kind: 'notServer' };
    return { kind: 'ok', server: cleanBase, token };
  } catch {
    return { kind: 'unreachable' };
  } finally {
    clearTimeout(timer);
  }
}

export async function redeemPairingLink(link) {
  let sawExpired = false;
  let sawForbidden = false;
  let sawRetryable = false;
  let sawInsecure = false;
  let sawNotServer = false;
  for (const base of link.urls) {
    const res = await redeemPairingCode(base, link.code);
    if (res.kind === 'ok') return res;
    if (res.kind === 'expired') { sawExpired = true; break; }
    if (res.kind === 'forbidden') sawForbidden = true;
    else if (res.kind === 'retryable') sawRetryable = true;
    else if (res.kind === 'insecure') sawInsecure = true;
    else if (res.kind === 'notServer') sawNotServer = true;
  }
  if (sawExpired) return { kind: 'expired' };
  if (sawForbidden) return { kind: 'forbidden' };
  if (sawRetryable) return { kind: 'retryable' };
  if (sawInsecure && !sawNotServer) return { kind: 'insecure' };
  if (sawNotServer) return { kind: 'notServer' };
  return { kind: 'unreachable' };
}