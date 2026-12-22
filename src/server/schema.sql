CREATE TABLE members(
  name TEXT PRIMARY KEY, discord_token TEXT, discord_user TEXT, tg_token TEXT,
  enabled INTEGER NOT NULL DEFAULT 1, created INTEGER NOT NULL DEFAULT(unixepoch())
) STRICT;
CREATE TABLE invites(
  hash TEXT PRIMARY KEY, member TEXT NOT NULL REFERENCES members, expires INTEGER NOT NULL
) STRICT;
CREATE TABLE devices(
  id INTEGER PRIMARY KEY, member TEXT NOT NULL REFERENCES members, label TEXT NOT NULL,
  key TEXT NOT NULL, version TEXT NOT NULL DEFAULT '', platform TEXT NOT NULL DEFAULT '',
  place TEXT NOT NULL DEFAULT '',   -- city, for the board; the address itself is not kept
  seen INTEGER NOT NULL DEFAULT 0, active INTEGER NOT NULL DEFAULT 1
) STRICT;
CREATE TABLE sessions(
  hash TEXT PRIMARY KEY, device INTEGER NOT NULL REFERENCES devices, expires INTEGER NOT NULL
) STRICT;
CREATE TABLE grants(
  id INTEGER PRIMARY KEY, requester TEXT NOT NULL REFERENCES members,
  device INTEGER NOT NULL REFERENCES devices, reason TEXT NOT NULL, minutes INTEGER NOT NULL,
  status TEXT NOT NULL DEFAULT 'pending'
    CHECK(status IN ('pending','approved','denied','revoked')),
  created INTEGER NOT NULL DEFAULT(unixepoch()), decided INTEGER,
  expires INTEGER NOT NULL          -- pending: when the request lapses; approved: when access ends
) STRICT;
CREATE TABLE remote_sessions(
  id TEXT PRIMARY KEY, who TEXT NOT NULL, device INTEGER NOT NULL, kind TEXT NOT NULL,
  summary TEXT NOT NULL DEFAULT '', started INTEGER NOT NULL DEFAULT(unixepoch()),
  ended INTEGER, outcome TEXT NOT NULL DEFAULT ''
) STRICT;
CREATE TABLE audit(
  id INTEGER PRIMARY KEY, at INTEGER NOT NULL DEFAULT(unixepoch()),
  actor TEXT NOT NULL, action TEXT NOT NULL, target TEXT NOT NULL
) STRICT;
CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT NOT NULL) STRICT;
PRAGMA user_version = 1;
