CREATE TABLE IF NOT EXISTS mailbox_scope (
    swarm TEXT PRIMARY KEY
);
CREATE TABLE IF NOT EXISTS mailbox_messages (
    sequence INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    author TEXT NOT NULL,
    recipient TEXT NOT NULL,
    content TEXT NOT NULL,
    reply_to TEXT,
    send_key TEXT,
    receipt TEXT,
    attempt TEXT,
    delivery_generation INTEGER,
    lease_until INTEGER,
    complete_key TEXT,
    completion_reply TEXT,
    reply_id TEXT,
    settled INTEGER NOT NULL DEFAULT 0,
    UNIQUE(author, send_key)
);
CREATE INDEX IF NOT EXISTS mailbox_inbox ON mailbox_messages(recipient, settled, sequence);
CREATE TABLE IF NOT EXISTS mailbox_events (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL,
    message_id TEXT NOT NULL,
    agent_id TEXT NOT NULL,
    attempt_id TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS mailbox_agents (
    id TEXT PRIMARY KEY,
    attempt_id TEXT NOT NULL,
    generation INTEGER NOT NULL
);
-- A reviewer has no worker identity. Keep retired digests so a later generation
-- cannot accidentally give an old bearer token access to another identity.
CREATE TABLE IF NOT EXISTS mailbox_credentials (
    token_digest BLOB NOT NULL PRIMARY KEY,
    agent_id TEXT REFERENCES mailbox_agents(id),
    attempt_id TEXT,
    generation INTEGER,
    CHECK ((agent_id IS NULL AND attempt_id IS NULL AND generation IS NULL)
        OR (agent_id IS NOT NULL AND attempt_id IS NOT NULL AND generation IS NOT NULL)),
    UNIQUE(agent_id, generation),
    UNIQUE(agent_id, attempt_id)
);
CREATE INDEX IF NOT EXISTS mailbox_pending ON mailbox_messages(sequence) WHERE settled = 0;
CREATE TABLE IF NOT EXISTS mailbox_broadcasts (
    id TEXT PRIMARY KEY,
    author TEXT NOT NULL,
    send_key TEXT NOT NULL,
    content TEXT NOT NULL,
    UNIQUE(author, send_key)
);
CREATE TABLE IF NOT EXISTS mailbox_broadcast_recipients (
    broadcast_id TEXT NOT NULL REFERENCES mailbox_broadcasts(id),
    recipient TEXT NOT NULL REFERENCES mailbox_agents(id),
    message_id TEXT NOT NULL UNIQUE REFERENCES mailbox_messages(id),
    PRIMARY KEY(broadcast_id, recipient)
);
