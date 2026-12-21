-- Both runners hold their migration lock. Re-key only the exact historical
-- extension before reading the ledger. Never waive a release checksum.
DO $history$
DECLARE
    previous schema_migrations%ROWTYPE;
BEGIN
    SELECT * INTO STRICT previous FROM schema_migrations
    WHERE name IN ('042_proxies_retired_for.sql', '043_proxies_retired_for.sql',
                   '049_proxies_retired_for.sql', '056_proxies_retired_for.sql')
    FOR UPDATE;

    IF previous.version <> left(previous.name, 3)
       OR previous.checksum IS NULL
       OR previous.checksum NOT IN (
          '71301f0e46c354519ee835a721a91d550daa1a0c87011e60f5002493f3727959',
          '76c6e836950bd00a5a3b83accb50629d4e875838e21baf9ed1fd65ec267840fb')
       OR NOT EXISTS (
           SELECT 1 FROM pg_catalog.pg_attribute
           WHERE attrelid = to_regclass(format('%I.proxies', current_schema()))
             AND attname = 'retired_for' AND atttypid = 'text'::regtype
             AND NOT attisdropped AND NOT attnotnull
       )
    THEN
        RAISE EXCEPTION 'inconsistent proxies.retired_for migration history';
    END IF;
    -- A conflicting 058 or multiple historical rows abort the entire statement.
    UPDATE schema_migrations
       SET version = '058', name = '058_proxies_retired_for.sql'
     WHERE version = previous.version;
EXCEPTION WHEN no_data_found THEN
    RETURN;
END
$history$;
