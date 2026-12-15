import { expect, test } from 'bun:test';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { ConfigManager, type FerrumProxyConfig } from '../src/configManager';

const manager = new ConfigManager();
const target = { host: '192.0.2.1', tcp: 8891 };
const apex = { hostname: 'example.org', path: '/', target, sendProxyV2: true };
const blog = { hostname: 'blog.example.org', path: '/', targets: [{ ...target, tcp: 8892 }], overwriteXForwardedFor: true };

test('protected mappings survive YAML save/load; legacy fields stay absent', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'ferrum-gui-identity-'));
  try {
    const config = { listeners: [{ tcp: 443, httpMappings: [apex, blog] }] };
    expect((await manager.validate(config)).errors).toEqual([]);
    const file = join(dir, 'config.yml');
    await manager.write(file, config);
    expect((await manager.read(file)).listeners![0].httpMappings).toEqual([apex, blog]);
    const legacy = { listeners: [{ tcp: 443, haproxy: true, httpMappings: [{ path: '/', target }] }] };
    expect((await manager.validate(legacy)).errors).toEqual([]);
    await manager.write(file, legacy);
    expect(await readFile(file, 'utf8')).not.toMatch(/sendProxyV2|overwriteXForwardedFor/);
  } finally { await rm(dir, {recursive: true, force: true}); }
});

test('reject invalid flag types and handler combinations in the raw editor', async () => {
  for (const flag of ['sendProxyV2', 'overwriteXForwardedFor']) {
    const mapping = { hostname: 'example.org', path: '/', target, [flag]: true };
    const listener = { tcp: 443, httpMappings: [mapping] };
    for (const invalid of [
      { ...listener, haproxy: true },
      { ...listener, bedrockTransport: 'nethernet' as const },
      { ...listener, tcp: undefined },
      ...[ { sendProxyV2: true, overwriteXForwardedFor: true }, { [flag]: 'false' }, { [flag]: null },
        { hostname: '' }, { target: {host: '192.0.2.1'} },
        ...['http://192.0.2.1', 'host.example.org', '0.0.0.0', '::', '::ffff:0.0.0.0', '224.0.0.1', 'ff02::1'].map(host => ({ target: { ...target, host } }))
      ].map(fields => ({ ...listener, httpMappings: [{...mapping, ...fields}] }))
    ]) expect((await manager.validate({ listeners: [invalid] } as FerrumProxyConfig)).valid).toBe(false);
  }
});

test('reject overlapping origin modes, normalized duplicate keys and fallback aliases across listeners', async () => {
  const first = { tcp: 443, httpMappings: [apex] };
  for (const host of ['192.0.2.1', '::ffff:c000:201', 'http://192.0.2.1:8891/']) {
    const alias = { ...target, host };
    for (const other of [
      { target: alias },
      { targets: [alias] },
      { httpMappings: [{ path: '/', target: alias }] },
      { httpMappings: [{ ...blog, targets: [alias] }] },
    ]) {
      for (const listeners of [[first, other], [other, first]]) {
        expect((await manager.validate({ listeners })).valid).toBe(false);
      }
    }
  }
  const same = {...apex, hostname:'two.example.org'};
  expect((await manager.validate({listeners:[{tcp:443,httpMappings:[apex,same]}]})).valid).toBe(true);
  const duplicate = {...apex, hostname:' EXAMPLE.ORG. ', path:'//'};
  expect((await manager.validate({listeners:[{tcp:443,httpMappings:[apex,duplicate]}]})).valid).toBe(false);
});
