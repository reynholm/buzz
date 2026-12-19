SELECT set_config('lock_timeout',
    LEAST(COALESCE(NULLIF(EXTRACT(EPOCH FROM current_setting('lock_timeout')::interval) * 1000, 0), 5000), 5000)::bigint::text || 'ms', true);
SELECT set_config('statement_timeout',
    LEAST(COALESCE(NULLIF(EXTRACT(EPOCH FROM current_setting('statement_timeout')::interval) * 1000, 0), 30000), 30000)::bigint::text || 'ms', true);

-- What caused each run. NULL on rows written before these columns existed;
-- such runs are never eligible to direct agents, and neither is a stored
-- source without the pubkey it requires, or with one it forbids. The checks are added NOT VALID
-- so this write-blocking DDL does not scan existing rows; 0089 validates them.
ALTER TABLE workflow_runs
    ADD COLUMN cause_source TEXT,
    ADD COLUMN cause_pubkey BYTEA,
    ADD CONSTRAINT workflow_runs_cause_source_check
        CHECK (cause_source IN ('event', 'schedule', 'webhook', 'manual')) NOT VALID,
    ADD CONSTRAINT workflow_runs_cause_pubkey_check
        CHECK (length(cause_pubkey) = 32) NOT VALID;
