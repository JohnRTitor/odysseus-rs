-- T0047 follow-up: convert the datetime columns the earlier Rust build wrote as
-- epoch seconds (SQLite REAL/INTEGER) into the naive-UTC TEXT the Python's
-- SQLAlchemy dialect writes. A database written by Rust was not readable by the
-- Python: its DATETIME result processor calls str.strip() on the value and
-- raises AttributeError on a number.
--
-- Do NOT touch memories.timestamp (INTEGER epoch seconds in the Python) or
-- email_accounts.oauth_token_expiry (a Unix-seconds STRING). They are different
-- types with their own readers.

-- typeof() must match BOTH 'real' and 'integer': SQLite stores a whole-number
-- float as an INTEGER, and the earlier build wrote f64 epoch seconds.
-- SQLite's %f is MILLISECONDS (SS.SSS), so the || '000' pads to the six
-- fractional digits the Python writes.
UPDATE sessions SET
    created_at      = CASE WHEN typeof(created_at)      IN ('real','integer') THEN strftime('%Y-%m-%d %H:%M:%f', created_at,      'unixepoch') || '000' ELSE created_at END,
    updated_at      = CASE WHEN typeof(updated_at)      IN ('real','integer') THEN strftime('%Y-%m-%d %H:%M:%f', updated_at,      'unixepoch') || '000' ELSE updated_at END,
    last_accessed   = CASE WHEN typeof(last_accessed)   IN ('real','integer') THEN strftime('%Y-%m-%d %H:%M:%f', last_accessed,   'unixepoch') || '000' ELSE last_accessed END,
    last_message_at = CASE WHEN typeof(last_message_at) IN ('real','integer') THEN strftime('%Y-%m-%d %H:%M:%f', last_message_at, 'unixepoch') || '000' ELSE last_message_at END
 WHERE typeof(created_at) IN ('real','integer')
    OR typeof(updated_at) IN ('real','integer')
    OR typeof(last_accessed) IN ('real','integer')
    OR typeof(last_message_at) IN ('real','integer');

UPDATE chat_messages SET
    timestamp = CASE WHEN typeof(timestamp) IN ('real','integer') THEN strftime('%Y-%m-%d %H:%M:%f', timestamp, 'unixepoch') || '000' ELSE timestamp END
 WHERE typeof(timestamp) IN ('real','integer');

-- chat_messages_fts stores (content, message_id, session_id, role) and no
-- timestamp, so the full-text index does not need rebuilding.
