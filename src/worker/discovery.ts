import { Env, origin } from './env';
import { resourceMetadataUrl } from './oauth';
import { INBOX_SKILL_PATH, SKILLS_INDEX_PATH } from './skills';

export const CATALOG_PATH = '/.well-known/api-catalog';
export const GUIDE_PATH = '/llms.txt';
const catalogType = 'application/linkset+json';
const catalogLink = `<${CATALOG_PATH}>; rel="api-catalog"; type="${catalogType}"`;
export const guideLink = `<${GUIDE_PATH}>; rel="describedby"; type="text/plain"`;
export const homepageLinks = [guideLink, catalogLink, `<${SKILLS_INDEX_PATH}>; rel="index"; type="application/json"`].join(', ');

export function catalogResponse(env: Env, method: string): Response {
  const base = origin(env);
  const endpoint = `${base}/mcp`;
  const catalog = {
    linkset: [
      { anchor: base + CATALOG_PATH, item: [{ href: endpoint }] },
      {
        anchor: endpoint,
        'service-doc': [{ href: base + GUIDE_PATH, type: 'text/plain' }],
        'service-meta': [{ href: resourceMetadataUrl(env), type: 'application/json' }],
        index: [{ href: base + SKILLS_INDEX_PATH, type: 'application/json' }],
      },
    ],
  };
  return new Response(method === 'HEAD' ? null : JSON.stringify(catalog), {
    headers: {
      'content-type': `${catalogType}; profile="https://www.rfc-editor.org/info/rfc9727"`,
      'cache-control': 'public, max-age=300',
      'access-control-allow-origin': '*',
      'access-control-expose-headers': 'Link',
      link: catalogLink,
    },
  });
}

// The terminal $ makes each exception to the default disallow an exact path.
const crawlable = [
  '/', GUIDE_PATH, CATALOG_PATH, SKILLS_INDEX_PATH, INBOX_SKILL_PATH,
  '/.well-known/oauth-protected-resource', '/.well-known/oauth-protected-resource/mcp',
  '/.well-known/oauth-authorization-server', '/.well-known/oauth-authorization-server/mcp',
];
export const robotsTxt = [
  'User-agent: *', 'User-agent: OAI-SearchBot', 'User-agent: Claude-SearchBot', 'User-agent: PerplexityBot',
  'Disallow: /',
  ...crawlable.map(path => `Allow: ${path}$`),
  'Content-Signal: search=yes, ai-input=yes, ai-train=no',
  '',
  'User-agent: GPTBot', 'User-agent: ClaudeBot', 'User-agent: Google-Extended', 'User-agent: Applebot-Extended',
  'User-agent: CCBot', 'User-agent: Bytespider', 'User-agent: Amazonbot',
  'Disallow: /',
  '',
].join('\n');
