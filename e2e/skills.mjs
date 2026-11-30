import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
/** Exercise skill distribution as an anonymous client following the catalog link. */
export async function verifyInboxSkill(indexUrl) {
    const indexResponse = await fetch(indexUrl);
    assert.equal(indexResponse.status, 200);
    const index = await indexResponse.json();
    assert.equal(index.$schema, 'https://schemas.agentskills.io/discovery/0.2.0/schema.json');
    assert.equal(index.skills.length, 1);
    const [skill] = index.skills;
    assert.equal(skill.name, 'agent-mail-inbox');
    assert.equal(skill.type, 'skill-md');
    assert.ok(typeof skill.description === 'string' && skill.description.length > 0);
    const artifactUrl = new URL(skill.url, indexUrl);
    assert.equal(artifactUrl.href, new URL('agent-mail-inbox/SKILL.md', indexUrl).href);
    const artifact = await fetch(artifactUrl);
    assert.equal(artifact.status, 200);
    const bytes = Buffer.from(await artifact.arrayBuffer());
    assert.equal(skill.digest, 'sha256:' + createHash('sha256').update(bytes).digest('hex'));
    const lines = bytes.toString('utf8').split(/\r?\n/);
    assert.equal(lines[0], '---');
    const end = lines.indexOf('---', 1);
    assert.ok(end > 1);
    const frontmatter = lines.slice(1, end);
    assert.ok(frontmatter.includes('name: ' + skill.name));
    assert.ok(frontmatter.includes('description: ' + skill.description));
    for (const [url, get, mediaType] of [
        [indexUrl, indexResponse, 'application/json'],
        [artifactUrl, artifact, 'text/markdown'],
    ]) {
        const head = await fetch(url, { method: 'HEAD' });
        assert.equal(head.status, 200);
        assert.equal(await head.text(), '');
        for (const response of [get, head]) {
            assert.equal(response.headers.get('content-type')?.split(';')[0], mediaType);
            assert.equal(response.headers.get('access-control-allow-origin'), '*');
            assert.match(response.headers.get('cache-control') ?? '', /\bpublic\b/);
        }
    }
    const missing = await fetch(new URL('missing-skill/SKILL.md', indexUrl));
    assert.equal(missing.status, 404);
}
