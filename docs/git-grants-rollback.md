# Rolling back stored Git grants

Stored grants (kind:9062 and the `git_grants` table) take effect with governed
Git. Keep `BUZZ_GIT_GOVERNANCE_ENABLED` off during the mixed-version rollout.

## Roll out

1. Upgrade all community deletion executors, including pinned drain jobs,
   to the preparation release with the expanded deletion catalog. Suspend
   older executors and let in-flight work finish before applying the schema.
2. Apply the additive Git migrations, including
   `20261219082758_git_grants.sql` and
   `20261219082759_git_grants_revoke_event.sql`.
3. Upgrade every Git-serving relay. Check repository roles and agent grants,
   drain in-flight Git writes, and enable governance together.
4. In a disposable community, issue and revoke a grant, verify the audit
   record, and confirm that deletion removes the community's grant rows.

## Roll back

Before governance is enabled, an earlier relay can continue using the
object-store pointer with `BUZZ_AUTO_MIGRATE=false`. Keep the schema and the
preparation release on deletion executors.

After a governed write, keep governance enabled and select a rollback
release that can enforce stored authority and read the committed database
manifest. The object-store cache can lag that manifest. Legacy relay
binaries would also ignore stored grants and policies. Preserve the Git
migrations, deletion catalog, and Git audit actions in subsequent releases.

Before switching traffic, rehearse with a copy that holds a governed push
and an active grant. Compare the repository refs, verify the audit chain
with `buzz-admin audit-verify`, and confirm that the intended readers and
writers retain access on the rollback release.

See [the Git rollout](git-on-object-storage.md#upgrading-to-governed-git)
and the [database rules](database.md#5-every-schema-change-is-backward-compatible-with-the-running-app).
