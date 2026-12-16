const FORBIDDEN_PARAMS = new Set([
  'token', 'access_token', 'refresh_token', 'id_token', 'code', 'secret',
  'password', 'passwd', 'auth', 'authorization', 'session', 'key', 'api_key', 'apikey', 'credential', 'credentials',
]);

export type OriginCheck = { ok: true; origin: string } | { ok: false; reason: string };

export function validateHubOrigin(raw: string): OriginCheck {
  if (!raw || /[\s\u0000-\u001f\u007f]/.test(raw)) return { ok: false, reason: 'hub origin must be a clean URL' };
  let url: URL;
  try { url = new URL(raw); } catch { return { ok: false, reason: 'hub origin is not a valid URL' }; }
  if (url.username || url.password) return { ok: false, reason: 'credentials are not permitted in hub origin' };
  if (url.search || url.hash) return { ok: false, reason: 'query parameters and fragments are not permitted in hub origin' };
  if (url.pathname !== '/' && url.pathname !== '') return { ok: false, reason: 'hub parameter must be an origin without a path' };
  if (url.protocol === 'https:') return url.hostname ? { ok: true, origin: url.origin } : { ok: false, reason: 'hub host is empty' };
  if (url.protocol === 'http:') {
    const m = /^http:\/\/127\.0\.0\.1:(\d+)\/?$/i.exec(raw);
    const port = m ? Number(m[1]) : 0;
    if (!m || !Number.isInteger(port) || port < 1 || port > 65535) return { ok: false, reason: 'http:// hub origin is only allowed for 127.0.0.1:<port>' };
    return { ok: true, origin: `http://127.0.0.1:${port}` };
  }
  return { ok: false, reason: 'hub origin must use https:// or http://127.0.0.1:<port>' };
}

export function parseConnectUri(uri: { path: string; query: string; fragment?: string }): OriginCheck {
  if (uri.path !== '/connect') return { ok: false, reason: 'unsupported URI path' };
  if (uri.fragment) return { ok: false, reason: 'URI fragments are not permitted' };
  const params = new URLSearchParams(uri.query);
  for (const key of params.keys()) {
    if (FORBIDDEN_PARAMS.has(key.toLowerCase())) return { ok: false, reason: `credentials or tokens (${key}) are not permitted in connect URI` };
    if (key !== 'hub') return { ok: false, reason: `unexpected query parameter: ${key}` };
  }
  const hubs = params.getAll('hub');
  return hubs.length === 1 ? validateHubOrigin(hubs[0]!) : { ok: false, reason: 'connect URI must include a single hub origin' };
}

export function isTrustedHubOrigin(origin: string, knownHubs: Iterable<string> = []): boolean {
  const checked = validateHubOrigin(origin);
  if (!checked.ok) return false;
  const url = new URL(checked.origin);
  if (url.protocol === 'https:' && !url.port && (url.hostname === 'app.agentscm.ai' || url.hostname === 'agentscm.dev' || (url.hostname.endsWith('.agentscm.dev') && url.hostname.length > 13))) {
    return true;
  }
  for (const c of knownHubs) {
    const k = validateHubOrigin(c);
    if (k.ok && k.origin === checked.origin) return true;
  }
  return false;
}

export function createUriHandler(deps: {
  getKnownHubs: () => Promise<string[]>;
  confirmUnknownHub: (hubOrigin: string) => Promise<boolean>;
  connectToHub: (hubOrigin: string) => Promise<void>;
  showError: (message: string) => void;
}) {
  return {
    async handleUri(uri: { path: string; query: string; fragment?: string }): Promise<void> {
      const parsed = parseConnectUri(uri);
      if (!parsed.ok) { deps.showError(`AgentSCM rejected URI: ${parsed.reason}.`); return; }
      try {
        if (!isTrustedHubOrigin(parsed.origin, await deps.getKnownHubs()) && !(await deps.confirmUnknownHub(parsed.origin))) return;
        await deps.connectToHub(parsed.origin);
      } catch (err) {
        deps.showError(`AgentSCM Connect failed: ${err instanceof Error ? err.message : String(err)}`);
      }
    },
  };
}
