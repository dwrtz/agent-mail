// The client knows only the origin. The catalog and OAuth metadata supply every service URL.
import { verifyInboxSkill } from './skills';
import type { CatalogEntry } from './public-discovery';

function catalogTarget(entry: CatalogEntry | undefined, relation: Exclude<keyof CatalogEntry, 'anchor'>): string {
  const target = entry?.[relation]?.[0]?.href;
  if (!target) throw new Error(`catalog is missing the ${relation} link`);
  return target;
}

async function readJson(url: string) {
  const response = await fetch(url);
  if (!response.ok) throw new Error(`discovery GET ${url}: ${response.status}`);
  return response.json() as Promise<any>;
}

export async function discoverInbox(origin: string) {
  const home = await fetch(origin, { headers: { accept: 'text/markdown' } });
  if (!home.ok) throw new Error(`homepage returned ${home.status}`);
  const links = (home.headers.get('link') ?? '').split(/,\s*(?=<)/);
  const catalogLink = links.find(link => {
    const rel = /;\s*rel\s*=\s*(?:"([^"]+)"|([^\s;]+))/i.exec(link);
    return (rel?.[1] ?? rel?.[2] ?? '').split(/\s+/).includes('api-catalog');
  });
  const href = catalogLink?.match(/<([^>]+)>/)?.[1];
  if (!href) throw new Error('homepage did not advertise an API catalog');
  const catalogUrl = new URL(href, home.url).href;
  const { linkset }: { linkset: CatalogEntry[] } = await readJson(catalogUrl);
  const mcpUrl = catalogTarget(linkset.find(entry => entry.anchor === catalogUrl), 'item');
  const service = linkset.find(entry => entry.anchor === mcpUrl);
  const guide = await fetch(catalogTarget(service, 'service-doc'));
  if (!guide.ok || !(await guide.text()).includes(mcpUrl)) throw new Error('linked agent guide does not identify the MCP service');
  await verifyInboxSkill(catalogTarget(service, 'index'));
  const resource = await readJson(catalogTarget(service, 'service-meta'));
  if (resource.resource !== mcpUrl) throw new Error('OAuth metadata describes a different resource');
  const issuer = new URL(resource.authorization_servers[0]);
  // RFC 8414 inserts the well-known component between the origin and the issuer path.
  const metadata = await readJson(`${issuer.origin}/.well-known/oauth-authorization-server${issuer.pathname.replace(/\/$/, '')}`);
  if (metadata.issuer !== issuer.href.replace(/\/$/, '') || !metadata.code_challenge_methods_supported?.includes('S256')) {
    throw new Error('authorization server metadata has an unexpected issuer or lacks PKCE S256');
  }
  return { mcpUrl, register: metadata.registration_endpoint as string, authorize: metadata.authorization_endpoint as string, token: metadata.token_endpoint as string };
}
