-- Steam achievements share the `key` column with local rules (their apiname,
-- e.g. `playtime_10h`), so uniqueness has to be evaluated per scope: otherwise
-- a Steam apiname that happens to match a local key would be rejected by the
-- UNIQUE constraint and the whole game's Steam achievements would fail to import.
-- The new index is strictly weaker than the old one, so existing rows always fit.
DROP INDEX IF EXISTS idx_achievements_key;

CREATE UNIQUE INDEX IF NOT EXISTS idx_achievements_key
ON achievements(COALESCE(game_id, 0), scope, key) WHERE key IS NOT NULL;
