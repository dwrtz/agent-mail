import { inboxSkill } from './ui.gen';

export const SKILLS_INDEX_PATH = '/.well-known/agent-skills/index.json';
export const INBOX_SKILL_PATH = '/.well-known/agent-skills/agent-mail-inbox/SKILL.md';

const index = JSON.stringify({
  $schema: 'https://schemas.agentskills.io/discovery/0.2.0/schema.json',
  skills: [{
    name: inboxSkill.name,
    description: inboxSkill.description,
    type: 'skill-md',
    url: INBOX_SKILL_PATH,
    digest: inboxSkill.digest,
  }],
});

export function skillResponse(path: string, method: string): Response | null {
  if (method !== 'GET' && method !== 'HEAD') return null;
  if (path !== SKILLS_INDEX_PATH && path !== INBOX_SKILL_PATH) return null;
  const isIndex = path === SKILLS_INDEX_PATH;
  const body = isIndex ? index : inboxSkill.markdown;
  return new Response(method === 'HEAD' ? null : body, { headers: {
    'content-type': isIndex ? 'application/json; charset=utf-8' : 'text/markdown; charset=utf-8',
    'cache-control': 'public, max-age=300',
    'access-control-allow-origin': '*',
  } });
}
