import assert from 'node:assert/strict';

export interface CatalogEntry {
  anchor: string;
  item?: { href: string }[];
  'service-doc'?: { href: string }[];
  'service-meta'?: { href: string }[];
  index?: { href: string; type?: string }[];
}

// Check the anonymous HTTP surface of the deployed Worker as well as wrangler dev.
export async function checkPublicDiscovery(base: string) {
  const catalogPath = '/.well-known/api-catalog';
  const skillIndex = '/.well-known/agent-skills/index.json';
  const skill = '/.well-known/agent-skills/agent-mail-inbox/SKILL.md';
  for (const accept of ['text/html', 'text/markdown']) {
    for (const method of ['GET', 'HEAD']) {
      const res = await fetch(base, { method, headers: { accept } });
      assert.equal(res.status, 200);
      assert.equal(res.headers.get('content-type')?.split(';')[0], accept);
      assert.match(res.headers.get('vary') ?? '', /\baccept\b/i);
      const links = res.headers.get('link') ?? '';
      assert.match(links, /<\/\.well-known\/api-catalog>;\s*rel="api-catalog"/);
      assert.match(links, /<\/llms\.txt>;\s*rel="describedby"/);
      if (method === 'HEAD') assert.equal(await res.text(), '');
    }
  }

  const catalog = await fetch(base + catalogPath);
  const head = await fetch(base + catalogPath, { method: 'HEAD' });
  for (const res of [catalog, head]) {
    assert.equal(res.status, 200);
    const type = res.headers.get('content-type') ?? '';
    assert.equal(type.split(';')[0], 'application/linkset+json');
    assert.match(type, /profile="https:\/\/www\.rfc-editor\.org\/info\/rfc9727"/);
    assert.match(res.headers.get('link') ?? '', /<\/\.well-known\/api-catalog>;\s*rel="api-catalog"/);
    assert.equal(res.headers.get('access-control-allow-origin'), '*');
    assert.match(res.headers.get('cache-control') ?? '', /max-age=[1-9]\d*/);
  }
  assert.equal(await head.text(), '');
  const { linkset } = await catalog.json() as { linkset: CatalogEntry[] };
  const member = linkset.find(entry => entry.anchor === base + catalogPath);
  assert.ok(member?.item?.some(link => link.href === base + '/mcp'), 'catalog lists MCP');
  const api = linkset.find(entry => entry.anchor === base + '/mcp');
  assert.ok(api, 'MCP has a catalog entry');
  assert.equal(api['service-doc']?.[0].href, base + '/llms.txt');
  assert.equal(api['service-meta']?.[0].href, base + '/.well-known/oauth-protected-resource');
  assert.equal(api.index?.[0].href, base + skillIndex);
  assert.equal(api.index?.[0].type, 'application/json');

  const robots = await (await fetch(base + '/robots.txt')).text();
  const groups = robots.trim().split(/\r?\n\s*\r?\n/);
  const publicPaths = ['/', '/llms.txt', catalogPath, skillIndex, skill,
    '/.well-known/oauth-protected-resource', '/.well-known/oauth-protected-resource/mcp',
    '/.well-known/oauth-authorization-server', '/.well-known/oauth-authorization-server/mcp'];
  for (const bot of ['*', 'OAI-SearchBot', 'Claude-SearchBot', 'PerplexityBot', 'GPTBot', 'ClaudeBot']) {
    const group = groups.find(group => group.split(/\r?\n/).includes(`User-agent: ${bot}`));
    assert.ok(group, `robots group for ${bot}`);
    assert.match(group, /^Disallow: \/$/m);
    const allows = Array.from(group.matchAll(/^Allow: (.+)$/gm), match => match[1]);
    if (bot === 'GPTBot' || bot === 'ClaudeBot') {
      assert.deepEqual(allows, [], `training crawler ${bot}`);
    } else {
      assert.deepEqual(allows.sort(), publicPaths.map(path => path + '$').sort(), `exact public paths for ${bot}`);
      assert.match(group, /^Content-Signal: search=yes, ai-input=yes, ai-train=no$/m);
    }
  }

  for (const path of [catalogPath + '/extra', skillIndex + '/extra', skill + '/extra']) {
    const missing = await fetch(base + path);
    assert.equal(missing.status, 404, path);
    assert.match(missing.headers.get('content-type') ?? '', /^application\/json/);
  }
  assert.equal((await fetch(base + '/api/me')).status, 401, 'mailbox access still requires authentication');
}
