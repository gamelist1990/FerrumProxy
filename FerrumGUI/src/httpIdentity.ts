import { isIP } from 'node:net';
import type { FerrumProxyConfig } from './configManager.js';

type Listeners = NonNullable<FerrumProxyConfig['listeners']>;
type Listener = Listeners[number];
type Mapping = NonNullable<Listener['httpMappings']>[number];
type Mode = 'sendProxyV2' | 'overwriteXForwardedFor' | 'plain';

function origins(route: Listener | Mapping) {
  return Array.isArray(route.targets) && route.targets.length ? route.targets : route.target ? [route.target] : [];
}

// Canonicalize IPv6 spelling and IPv4-mapped IPv6 just as the core does.
function literal(host: string): string | undefined {
  if (isIP(host) === 4) return host;
  if (isIP(host) !== 6 || host.includes('%')) return;
  const canonical = new URL('http://[' + host + ']/').hostname.slice(1, -1);
  const mapped = /^::ffff:([0-9a-f]+):([0-9a-f]+)$/.exec(canonical);
  if (!mapped) return canonical;
  return mapped.slice(1).flatMap(part => {
    const n = parseInt(part, 16);
    return [n >> 8, n & 255];
  }).join('.');
}

function routeKey(mapping: Mapping): string {
  const name = typeof mapping.hostname === 'string' ? mapping.hostname.trim().toLowerCase().replace(/\.$/, '') : '';
  return name + '/' + String(mapping.path).trim().replace(/^\/+|\/+$/g, '');
}

// Catch unsafe raw JSON edits before saving/restarting the service. Core startup
// validation and its post-DNS address checks remain authoritative.
export function validateHttpIdentity(listeners: Listeners): string[] {
  const errors: string[] = [];
  const endpoints = new Map<string, Mode>();
  function register(route: Listener | Mapping, mode: Mode, at: string) {
    for (const target of origins(route)) {
      let host = typeof target.host === 'string' ? target.host : '';
      let port = target.tcp;
      if (mode === 'plain' && host.includes('://')) {
        try {
          const url = new URL(host);
          if (url.hostname) {
            host = url.hostname;
            port ??= Number(url.port) || (url.protocol === 'https:' ? 443 : 80);
          }
        } catch { /* A direct address or DNS name. */ }
      }
      if (mode === 'plain') host = host.replace(/^\[(.*)\]$/, '$1');
      const ip = literal(host);
      if (mode !== 'plain' && (!ip || ip === '::' || ip === '0.0.0.0' ||
          (ip.includes(':') ? /^ff[0-9a-f]{2}:/.test(ip) : (Number(ip.split('.')[0]) & 240) === 224) ||
          !port || !Number.isInteger(port))) {
        errors.push(at + ': ' + mode + ' requires a literal unicast IP and an explicit TCP port');
        continue;
      }
      if (!ip || !port) continue;
      const key = '[' + ip + ']:' + port;
      const previous = endpoints.get(key);
      if (previous && previous !== mode) {
        errors.push(at + ': a protected endpoint cannot mix ' + previous + ' and ' + mode + ' routes');
      }
      endpoints.set(key, mode);
    }
  }

  listeners.forEach((listener, index) => {
    const base = 'listeners[' + index + ']';
    register(listener, 'plain', base);
    if (!Array.isArray(listener.httpMappings)) return;
    const routes = listener.httpMappings;
    const seen = new Map<string, Mode>();
    routes.forEach((mapping, i) => {
      const at = base + '.httpMappings[' + i + ']';
      for (const flag of ['sendProxyV2', 'overwriteXForwardedFor'] as const) {
        if (mapping[flag] !== undefined && typeof mapping[flag] !== 'boolean') {
          errors.push(at + '.' + flag + ' must be a boolean');
        }
      }
      const mode = mapping.sendProxyV2 ? 'sendProxyV2' : mapping.overwriteXForwardedFor ? 'overwriteXForwardedFor' : 'plain';
      const key = routeKey(mapping);
      if (seen.has(key) && (mode !== 'plain' || seen.get(key) !== 'plain')) {
        errors.push(at + ': duplicate hostname and path for protected route');
      }
      seen.set(key, mode);
      if (mode !== 'plain') {
        if (mapping.sendProxyV2 && mapping.overwriteXForwardedFor) {
          errors.push(at + ': sendProxyV2 and overwriteXForwardedFor cannot be combined');
        }
        if (!listener.tcp || listener.haproxy || listener.bedrockTransport === 'nethernet' ||
            typeof mapping.hostname !== 'string' || !mapping.hostname.trim()) {
          errors.push(at + ': ' + mode + ' requires an exact hostname, TCP, haproxy: false and no NetherNet');
        }
      }
      register(mapping, mode, at);
    });
  });
  return errors;
}
