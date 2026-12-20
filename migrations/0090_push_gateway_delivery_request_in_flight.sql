-- Mirror of push gateway migration 0007 (docs/database.md Rule 4). The relay
-- never reads or writes the push_gateway_* tables: the gateway runs against its
-- own dedicated database. Adding this column to the relay's copy changes no
-- relay behavior. A constant default adds it without a table rewrite.
SELECT set_config('lock_timeout',
    LEAST(COALESCE(NULLIF(EXTRACT(EPOCH FROM current_setting('lock_timeout')::interval) * 1000, 0), 5000), 5000)::bigint::text || 'ms', true);
SELECT set_config('statement_timeout',
    LEAST(COALESCE(NULLIF(EXTRACT(EPOCH FROM current_setting('statement_timeout')::interval) * 1000, 0), 30000), 30000)::bigint::text || 'ms', true);
ALTER TABLE push_gateway_delivery_request_replays
    ADD COLUMN finished BOOLEAN NOT NULL DEFAULT true;
