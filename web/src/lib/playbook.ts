import { isMap, isScalar, parseDocument } from 'yaml';

// Skill front matter uses YAML key/value metadata. Keep the markdown body untouched.
const frontMatter = /^---[^\S\r\n]*\r?\n([\s\S]*?)\r?\n---[^\S\r\n]*(?:\r?\n|$)/;
export const playbookBytes = (text: string) => new TextEncoder().encode(text).length;

export function skillMetadata(content: string) {
  const match = frontMatter.exec(content);
  if (!match) throw new Error('Bad front matter: start the skill with --- and close it with ---.');
  const doc = parseDocument(match[1], { uniqueKeys: true, schema: 'failsafe' });
  if (doc.errors.length || !isMap(doc.contents)) {
    throw new Error('Bad front matter: use name, description and optional enabled once each.');
  }
  const fields: Record<string, string> = {};
  let enabledPlain = true;
  for (const pair of doc.contents.items) {
    if (!isScalar(pair.key) || !isScalar(pair.value)) {
      throw new Error('Bad front matter: use name, description and optional enabled once each.');
    }
    const key = String(pair.key.value ?? '');
    if (!['name', 'description', 'enabled'].includes(key) || Object.hasOwn(fields, key)) {
      throw new Error('Bad front matter: use name, description and optional enabled once each.');
    }
    if (key === 'enabled') enabledPlain = pair.value.type === 'PLAIN';
    fields[key] = String(pair.value.value ?? '');
  }
  const name = fields.name ?? '';
  if (!/^[a-z0-9][a-z0-9-]{0,39}$/.test(name))
    throw new Error(
      'Invalid name: use 1–40 lowercase letters, digits or hyphens; start with a letter or digit.',
    );
  const description = fields.description ?? '';
  if (!description.trim() || /[\r\n]/.test(description) || [...description].length > 300)
    throw new Error('Bad front matter: description must be one line, 1–300 characters.');
  if (
    fields.enabled !== undefined &&
    (!enabledPlain || (fields.enabled !== 'true' && fields.enabled !== 'false'))
  )
    throw new Error('Bad front matter: enabled must be true or false.');
  return {
    name,
    description,
    enabled: fields.enabled !== 'false',
    body: content.slice(match[0].length),
  };
}

export function setSkillEnabled(content: string, enabled: boolean) {
  skillMetadata(content);
  return content.replace(frontMatter, (header, fields: string) => {
    const newline = header.includes('\r\n') ? '\r\n' : '\n';
    const doc = parseDocument(fields, { uniqueKeys: true, schema: 'failsafe' });
    const map = doc.contents;
    const index = isMap(map)
      ? map.items.findIndex((pair) => isScalar(pair.key) && pair.key.value === 'enabled')
      : -1;
    if (!enabled) doc.set('enabled', 'false');
    else if (isMap(map) && index >= 0) {
      // Keep a comment written above `enabled:` by moving it to what follows.
      const [pair] = map.items.splice(index, 1);
      const comment = isScalar(pair.key) ? pair.key.commentBefore : undefined;
      const next = map.items[index]?.key;
      if (comment && isScalar(next))
        next.commentBefore = [comment, next.commentBefore].filter(Boolean).join('\n');
      else if (comment) map.comment = [comment, map.comment].filter(Boolean).join('\n');
    }
    // lineWidth 0 keeps long descriptions on one line, as written.
    const serialized = doc.toString({ lineWidth: 0 }).trimEnd().replace(/\r?\n/g, newline);
    return `---${newline}${serialized}${newline}---${header.endsWith('\n') ? newline : ''}`;
  });
}

// Match the core's effective-content limit, not the full Markdown file size.
export function effectiveSkillBytes(content: string) {
  const skill = skillMetadata(content);
  return skill.enabled
    ? playbookBytes(skill.name) + playbookBytes(skill.description) + playbookBytes(skill.body)
    : 0;
}

export function newSkillTemplate(name: string) {
  return `---\nname: ${name}\ndescription: Describe the defects this skill looks for.\n---\n\n## Applies to\n\nChanges that touch…\n\n## Check\n\n- Trace the changed behavior and its callers.\n\n## Evidence\n\nName the trigger, impact and source lines.\n\n## Not a defect\n\nDescribe cases that should not be reported.\n`;
}
