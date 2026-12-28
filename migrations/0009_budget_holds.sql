-- relationships:
--   implements: ../docs/design/holds.md
-- The hold a request was refused for. NULL for every request that was not.
ALTER TABLE request_log ADD COLUMN hold_id TEXT;
-- When a Claude Code or Codex conversation's own request finished, or was
-- refused, in Unix milliseconds. NULL for a subagent's and every other request.
ALTER TABLE request_log ADD COLUMN own_finished_ms INTEGER;
CREATE INDEX request_log_refused ON request_log(id) WHERE hold_id IS NOT NULL;
