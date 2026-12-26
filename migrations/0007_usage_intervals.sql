ALTER TABLE request_log ADD COLUMN cache_write_tokens INTEGER;

-- The oldest interval that can still be served in full. Advancing this alongside
-- request-log pruning prevents a partly pruned interval from changing on re-read.
CREATE TABLE usage_interval_retention (
    id         INTEGER PRIMARY KEY CHECK (id = 1),
    starts_at  INTEGER NOT NULL
);
INSERT INTO usage_interval_retention
SELECT 1, COALESCE(MIN(ts), unixepoch()) / 300 * 300 FROM request_log;

-- Keep account lifetimes separately from live credentials and current snapshots.
-- A removed and re-added account ID starts a new lifetime with no readings.
CREATE TABLE usage_interval_accounts (
    id          INTEGER PRIMARY KEY,
    account_id  TEXT NOT NULL,
    provider    TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    removed_at  INTEGER
);
CREATE UNIQUE INDEX usage_interval_accounts_active ON usage_interval_accounts(account_id) WHERE removed_at IS NULL;
INSERT INTO usage_interval_accounts (account_id, provider, created_at)
SELECT id, provider, created_at FROM accounts;

CREATE TRIGGER usage_interval_account_added AFTER INSERT ON accounts
BEGIN
    INSERT INTO usage_interval_accounts (account_id, provider, created_at) VALUES (NEW.id, NEW.provider, unixepoch());
END;

CREATE TRIGGER usage_interval_account_removed AFTER DELETE ON accounts
BEGIN
    UPDATE usage_interval_accounts SET removed_at = unixepoch() WHERE account_id = OLD.id AND removed_at IS NULL;
END;

CREATE TABLE usage_interval_windows (
    id           INTEGER PRIMARY KEY,
    account      INTEGER NOT NULL REFERENCES usage_interval_accounts(id) ON DELETE CASCADE,
    name         TEXT NOT NULL,
    fetched_at   INTEGER NOT NULL,
    starts_at    INTEGER NOT NULL,
    window       TEXT NOT NULL,
    UNIQUE (account, name, starts_at)
);

-- Enumerate windows without scanning their observation history on each report.
CREATE TABLE usage_interval_window_names (
    account     INTEGER NOT NULL REFERENCES usage_interval_accounts(id) ON DELETE CASCADE,
    name        TEXT NOT NULL,
    first_seen  INTEGER NOT NULL,
    PRIMARY KEY (account, name)
);
CREATE TRIGGER usage_interval_window_added AFTER INSERT ON usage_interval_windows
BEGIN
    INSERT OR IGNORE INTO usage_interval_window_names (account, name, first_seen)
    VALUES (NEW.account, NEW.name, NEW.starts_at);
END;

-- The last legacy snapshot is the only reading available before the upgrade.
INSERT INTO usage_interval_windows (account, name, fetched_at, starts_at, window)
SELECT a.id, json_extract(w.value, '$.name'), u.fetched_at, u.fetched_at / 300 * 300, w.value
FROM account_usage u JOIN usage_interval_accounts a ON a.account_id = u.account_id
JOIN json_each(u.windows) w WHERE json_extract(w.value, '$.name') <> 'iguana_necktie'
ON CONFLICT (account, name, starts_at) DO UPDATE SET window = excluded.window;
