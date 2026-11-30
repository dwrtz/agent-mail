-- Keep the roster already in use when updating a database. Only creator
-- membership events establish a roster revision; Notes also use am:seq.
ALTER TABLE threads ADD COLUMN membership_seq INTEGER NOT NULL DEFAULT 0;
ALTER TABLE threads ADD COLUMN member_since TEXT NOT NULL DEFAULT '{}';
CREATE TABLE thread_leaves (
  user_id INTEGER NOT NULL, thread TEXT NOT NULL, actor TEXT NOT NULL, member_since INTEGER NOT NULL,
  PRIMARY KEY (user_id, thread, actor, member_since)
);

-- Insert a zero on a failed optimistic precondition to roll the entire batch back.
CREATE TABLE membership_preconditions (
  matched INTEGER NOT NULL CONSTRAINT membership_changed CHECK (matched = 1)
);

-- Look up old creator changes once. Some instances no longer have all
-- historical events, so an original or unknown admission uses generation 0.
CREATE TABLE old_creator_changes AS
  SELECT m.user_id, m.thread, m.id, m.type, json_extract(m.activity, '$.object') AS subject,
         json_extract(m.activity, '$."am:seq"') AS seq
  FROM messages m JOIN threads t ON t.user_id = m.user_id AND t.uri = m.thread
  WHERE m.type IN ('Add', 'Remove') AND m.actor = t.creator;
CREATE INDEX old_creator_thread ON old_creator_changes(user_id, thread, type, subject, seq);

UPDATE threads AS t SET
  membership_seq = COALESCE((SELECT max(c.seq) FROM old_creator_changes c
    WHERE c.user_id = t.user_id AND c.thread = t.uri), 0),
  member_since = (SELECT json_group_object(member.value, COALESCE((
    SELECT max(c.seq) FROM old_creator_changes c WHERE c.user_id = t.user_id AND c.thread = t.uri
      AND c.type = 'Add' AND c.subject = member.value
  ), 0)) FROM json_each(t.members) AS member);

-- Legacy self-leaves have no join generation. Infer it from creator Adds
-- observed by that point. Never infer a tombstone for a currently active
-- admission from ambiguous old delivery order.
WITH old_leaves AS (
  SELECT m.user_id, m.thread, m.actor, COALESCE((
    SELECT max(c.seq) FROM old_creator_changes c WHERE c.user_id = m.user_id AND c.thread = m.thread
      AND c.type = 'Add' AND c.subject = m.actor AND c.id < m.id
  ), 0) AS generation
  FROM messages m JOIN threads t ON t.user_id = m.user_id AND t.uri = m.thread
  WHERE m.type = 'Remove' AND m.actor <> t.creator AND m.actor = json_extract(m.activity, '$.object')
)
INSERT OR IGNORE INTO thread_leaves(user_id, thread, actor, member_since)
SELECT l.user_id, l.thread, l.actor, l.generation FROM old_leaves l
JOIN threads t ON t.user_id = l.user_id AND t.uri = l.thread
WHERE NOT EXISTS (SELECT 1 FROM json_each(t.member_since) j WHERE j.key = l.actor AND j.value = l.generation);

DROP TABLE old_creator_changes;
