-- An agent may prepare independently on each retry. Submission binds the operation
-- to the first accepted Note, in the same transaction as the send or approval.
ALTER TABLE drafts ADD COLUMN reply_token_id INTEGER;
ALTER TABLE drafts ADD COLUMN reply_key TEXT;

CREATE TABLE reply_receipts (
  user_id INTEGER NOT NULL,
  token_id INTEGER NOT NULL REFERENCES api_tokens(id) ON DELETE CASCADE,
  parent_note TEXT NOT NULL,
  reply_key TEXT NOT NULL,
  note_id TEXT NOT NULL,
  thread TEXT NOT NULL,
  approval_id INTEGER UNIQUE,
  reason TEXT,
  status TEXT NOT NULL CHECK (status IN ('sent', 'pending_approval', 'denied', 'cancelled', 'expired', 'failed')),
  result TEXT,
  PRIMARY KEY (user_id, token_id, parent_note, reply_key),
  UNIQUE (user_id, note_id)
);
CREATE INDEX reply_receipts_token ON reply_receipts(token_id);

-- Keep terminal decisions after the approval and its ciphertext have aged out.
CREATE TRIGGER reply_approval_closed AFTER UPDATE OF status ON approvals
WHEN NEW.kind = 'send' AND NEW.status IN ('denied', 'cancelled', 'expired', 'failed')
BEGIN
  UPDATE reply_receipts SET status = NEW.status,
    result = CASE WHEN NEW.status = 'failed' AND json_valid(NEW.result)
      THEN json_object('error', json_extract(NEW.result, '$.error')) END
    WHERE approval_id = NEW.id AND status = 'pending_approval';
END;

-- Close an approval with the delivery transaction, even if its worker stops
-- before it can return the result to the owner.
CREATE TRIGGER reply_approval_sent AFTER UPDATE OF status ON reply_receipts
WHEN NEW.status = 'sent' AND OLD.status = 'pending_approval'
BEGIN
  UPDATE approvals SET status = 'approved', result = NEW.result,
    decided_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = NEW.approval_id;
END;
