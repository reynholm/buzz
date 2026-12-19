SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

-- Legacy writers can continue inserting reactions without channel metadata.
ALTER TABLE reactions ADD COLUMN channel_id UUID;
