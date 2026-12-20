# Incremental artifact reads deployment

Incremental artifact reads use a 120-second overlap and database modification
timestamps. The schema, indexes, and every serving writer must support
incremental reads.

## Schema and indexes

Migration `0078` adds columns with constant defaults, then changes the defaults
for future inserts. It does not rewrite existing rows or run a backfill.
Old rows remain at the epoch timestamp. An initial read includes them.
New relay writers stamp head changes, grants, rejoins, removals, redactions,
move sources, and channel access changes. Older relays do not record all
these changes.

Relay startup migration and `buzz-admin migrate` build the indexes below
themselves within the migrations' budgets. A deployment too large for those
budgets runs with auto-migration off; before applying the migrations out of
band, first build the revision lookup index outside a transaction, before
migration `0077`:

```sql
CREATE INDEX CONCURRENTLY idx_artifact_revisions_artifact
    ON public.artifact_revisions (community_id, artifact_id);
```

Apply `0077_artifact_revision_lookup.sql` in a transaction after that prebuild.
Then apply `0078_artifact_sync_timestamps.sql` in a
transaction with its lock and statement budgets. The migration is idempotent
for this prebuild step. Then build these indexes outside a transaction:

```sql
CREATE INDEX CONCURRENTLY artifact_heads_modified
    ON public.artifact_heads (community_id, modified_at, artifact_id);
CREATE INDEX CONCURRENTLY artifact_heads_channel
    ON public.artifact_heads (community_id, channel_id, artifact_id);
CREATE INDEX CONCURRENTLY channel_members_sync
    ON public.channel_members (community_id, pubkey, sync_modified_at, channel_id);
CREATE INDEX CONCURRENTLY artifact_revisions_moves
    ON public.artifact_revisions (community_id, modified_at, event_id)
    WHERE source_channel_id IS NOT NULL;
```

Migration `0079` verifies each index definition and its valid, ready, and live
flags. Applied directly as SQL, it refuses a populated table whose index is
missing. A fresh empty
database can build the indexes under the migration's short budgets.
Migration `0077` also verifies the exact definition and all three flags.
Remove an invalid index with `DROP INDEX CONCURRENTLY` before a new build.

Relay startup migration and `buzz-admin migrate` build any of these indexes
that are missing before applying `0077` and `0079`. They use at most the migrations'
one-second lock and five-second statement budgets, retaining a tighter configured
migration policy. This is enough for a small
database. Each index builds in its own transaction. A database too large for that
budget fails closed with an error that points here. The migration whose index
failed is not recorded, while earlier migrations and indexes stay committed.
Prebuild the rest concurrently as above, then retry.

After all index builds succeed, run `buzz-admin migrate` with the target
`DATABASE_URL`. It verifies and records `0077`, reapplies the idempotent `0078`,
then verifies and records `0079`. Direct SQL application does not record the
migration ledger.

### Channel access loss

Apply `20261218221312_channel_artifact_access_stamp.sql` and
`20261218221313_channel_artifact_access_loss.sql` before the new relay starts.
They add access timestamps without a data backfill. Migration
`20261218221315_index_channel_artifact_access_loss.sql` builds and verifies the
index. For an out-of-band deployment with a large channel table,
run the migration's `CREATE INDEX` statement with `CONCURRENTLY` after adding
the fields, then apply the index migration to verify it.

## Serving fleet

All instances must use the same configured relay signing key, because that key
authenticates the progress tokens. NIP-11 advertises `artifacts.incremental`.
Every serving writer must maintain the modification timestamps.

Deploy the additive channel access migrations and keep
`BUZZ_ARTIFACT_INCREMENTAL_CHANNEL_CHANGES=false` while earlier writers or
incremental readers may still serve requests. Channel updates continue to
advance the community policy stamp during rollout. Keep the same relay
signing key.

After all serving and rollback builds support channel-scoped changes,
operators can enable the setting. Before returning to an older reader after
the setting was enabled, disable it on the whole fleet and advance the policy
stamp of each affected community once. This starts a full recovery for those
readers. Follow the [NIP-AR cutover rules](nips/NIP-AR.md#access-recovery-and-bounds).
Use the verified community UUID as `community_id`:

```sql
UPDATE communities
SET artifact_policy_modified_at = clock_timestamp()
WHERE id = :'community_id'::uuid
  AND deletion_state = 'active'
  AND deleted_at IS NULL;
```

The 120-second stamp-to-visibility bound remains an operating assumption.
Runtime measurements are tracked separately.
