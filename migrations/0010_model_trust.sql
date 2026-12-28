-- relationships:
--   implements: ../docs/design/model-trust.md
-- What xolotl keeps of each source of scores: its last good copy, the last
-- attempt to fetch another, and the request limit of the last response.
CREATE TABLE score_sources (
    source        TEXT PRIMARY KEY,
    body          TEXT,
    fetched_at    INTEGER,
    attempted_at  INTEGER,
    error         TEXT,
    -- 1 when the source refused the key. Nothing is sent until it is replaced.
    refused       INTEGER NOT NULL DEFAULT 0,
    requests_left INTEGER,
    resets_at     INTEGER,
    -- The new model that the last attempt was for.
    reason        TEXT
);
-- Which of a source's models a model of the catalog is, by the source's own
-- identity, as found by name. An owner's choice is in OpenBao.
CREATE TABLE score_matches (
    source   TEXT NOT NULL,
    provider TEXT NOT NULL,
    model    TEXT NOT NULL,
    identity TEXT NOT NULL,
    PRIMARY KEY (source, provider, model)
);
-- The models that each account chosen for fetching has listed, and since when.
-- 0 for the ones of its first list, which are not new.
CREATE TABLE account_models (
    account      TEXT NOT NULL,
    model        TEXT NOT NULL,
    first_listed INTEGER NOT NULL,
    PRIMARY KEY (account, model)
);
