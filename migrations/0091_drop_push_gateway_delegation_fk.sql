-- Mirror of push gateway migration 0008 (docs/database.md Rule 4). The relay
-- never reads or writes the push_gateway_* tables: the gateway runs against its
-- own dedicated database. Dropping this copy of the foreign key changes no
-- relay behavior.
SELECT set_config('lock_timeout',
    LEAST(COALESCE(NULLIF(EXTRACT(EPOCH FROM current_setting('lock_timeout')::interval) * 1000, 0), 5000), 5000)::bigint::text || 'ms', true);
SELECT set_config('statement_timeout',
    LEAST(COALESCE(NULLIF(EXTRACT(EPOCH FROM current_setting('statement_timeout')::interval) * 1000, 0), 30000), 30000)::bigint::text || 'ms', true);
ALTER TABLE push_gateway_delegations
    DROP CONSTRAINT IF EXISTS push_gateway_delegations_installation_id_fkey;
