//! Atomic NIP-AP release of a definition and, when present, its only instance.

use buzz_core::kind::{KIND_DELETION, KIND_MANAGED_AGENT, KIND_PERSONA};
use buzz_core::persona_release::{instance_matches, Release};
use buzz_core::{CommunityId, StoredEvent};
use chrono::{DateTime, Utc};
use futures_util::TryStreamExt;
use sqlx::types::Json;

use crate::replaceable::{
    event_replacement_lock_key, ParameterizedReplacePrecondition, ParameterizedReplaceStatus,
};
use crate::{AdmittedTx, Db, DbError, Result};

/// Outcome of a checked release transaction.
pub enum ReleaseOutcome {
    /// Definition and optional owner-only deletion were committed together.
    Inserted {
        /// The new released definition.
        definition: Box<StoredEvent>,
        /// The deletion to deliver to the author, when requested.
        deletion: Option<Box<StoredEvent>>,
    },
    /// The same operation remains current and has no live associated instance.
    AlreadyCurrent,
    /// Fixed refusal safe to send to the authenticated submitter.
    Refused(&'static str),
}

/// Serialize all instance writes for an owner, including creation at a new key.
/// Acquire before taking any managed-instance coordinate lock.
pub(crate) async fn lock_instance_set(tx: &mut AdmittedTx, owner: &[u8]) -> Result<()> {
    crate::replaceable::take_replacement_lock(tx, KIND_MANAGED_AGENT as i32, owner, None).await
}

type Head = (Vec<u8>, String, Json<Vec<Vec<String>>>);
type Instance = (
    Vec<u8>,
    DateTime<Utc>,
    Option<String>,
    Json<Vec<Vec<String>>>,
    String,
);

impl Db {
    /// Validate and commit a release, or check an exact replay without writing.
    /// The caller validates the signed envelopes and authorizes both operations.
    pub async fn release_persona(
        &self,
        community: CommunityId,
        slug: &str,
        request: &Release<'_>,
        timestamps_valid: bool,
    ) -> Result<ReleaseOutcome> {
        let mut tx = self.begin_event_write_transaction(community).await?;
        let result = release_inside(self, &mut tx, slug, request, timestamps_valid).await?;
        if matches!(result, ReleaseOutcome::Inserted { .. }) {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        Ok(result)
    }
}

async fn release_inside(
    db: &Db,
    tx: &mut AdmittedTx,
    slug: &str,
    request: &Release<'_>,
    timestamps_valid: bool,
) -> Result<ReleaseOutcome> {
    use ReleaseOutcome::Refused;

    let community = tx.community();
    let owner = request.definition.pubkey.to_bytes();
    lock_instance_set(tx, &owner).await?;
    let lock = event_replacement_lock_key(
        community,
        KIND_PERSONA as i32,
        &owner,
        Some(slug.as_bytes()),
    );
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(lock)
        .execute(tx.conn())
        .await?;

    let head: Option<Head> = sqlx::query_as(
        "SELECT id, content, tags FROM events
         WHERE community_id = $1 AND pubkey = $2 AND kind = $3 AND d_tag = $4 AND deleted_at IS NULL
         ORDER BY created_at DESC, id ASC LIMIT 1 FOR UPDATE",
    )
    .bind(community.as_uuid())
    .bind(owner.as_slice())
    .bind(KIND_PERSONA as i32)
    .bind(slug)
    .fetch_optional(tx.conn())
    .await?;
    let Some((id, content, tags)) = head else {
        return Ok(Refused("conflict: revision-missing"));
    };
    let replay = id.as_slice() == request.definition.id.as_bytes();
    if !replay && id.as_slice() != request.expected.as_bytes() {
        return Ok(Refused("conflict: revision-mismatch"));
    }
    if !replay && !timestamps_valid {
        return Ok(Refused("invalid: event timestamp too far from server time"));
    }
    if !replay && !request.releases_assignment(&content, &tags.0) {
        return Ok(Refused("invalid: release changes definition or policy"));
    }

    let owner_hex = request.definition.pubkey.to_hex();
    let expected_digest = request.expected_instance_digest();
    let instance = {
        // A bounded-memory scan of the full owner set. A limit would make
        // absence unknowable. The writer's statement timeout bounds the scan.
        let mut rows = sqlx::query_as::<_, Instance>(
            "SELECT id, created_at, d_tag, tags, content FROM events
             WHERE community_id = $1 AND pubkey = $2 AND kind = $3 AND deleted_at IS NULL
             FOR UPDATE",
        )
        .bind(community.as_uuid())
        .bind(owner.as_slice())
        .bind(KIND_MANAGED_AGENT as i32)
        .fetch(tx.conn());
        let mut found = None;
        while let Some(row) = rows.try_next().await? {
            match instance_matches(&row.4, &row.3 .0, &owner_hex, slug, &expected_digest) {
                Some(false) => (),
                Some(true) if !replay && request.deletion.is_some() && found.is_none() => {
                    found = Some(row);
                }
                _ => return Ok(Refused("conflict: instance-set")),
            }
        }
        found
    };

    if replay {
        if let Some(deletion) = &request.deletion {
            let stored: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM events
                 WHERE community_id = $1 AND id = $2 AND pubkey = $3 AND kind = $4 AND deleted_at IS NULL)",
            )
            .bind(community.as_uuid()).bind(deletion.event.id.as_bytes().as_slice())
            .bind(owner.as_slice()).bind(KIND_DELETION as i32)
            .fetch_one(tx.conn()).await?;
            if !stored {
                return Ok(Refused("conflict: instance-mismatch"));
            }
        }
        return Ok(ReleaseOutcome::AlreadyCurrent);
    }

    if let Some(deletion) = &request.deletion {
        let Some((id, created_at, key, tags, _)) = &instance else {
            return Ok(Refused("conflict: instance-mismatch"));
        };
        let covers_instance = i64::try_from(deletion.event.created_at.as_secs())
            .is_ok_and(|seconds| seconds >= created_at.timestamp());
        if id.as_slice() != deletion.expected.as_bytes()
            || key.as_deref() != Some(deletion.key)
            || !covers_instance
            || !request.instance_is_bound(&tags.0, slug, deletion.key)
        {
            return Ok(Refused("conflict: instance-mismatch"));
        }
    }

    let replacement = db
        .replace_parameterized_event_in_transaction(
            tx,
            request.definition,
            slug,
            None,
            ParameterizedReplacePrecondition::ExpectedRevision(request.expected.as_bytes()),
        )
        .await?;
    if replacement.status != ParameterizedReplaceStatus::Inserted {
        return Ok(Refused("conflict: superseded"));
    }

    let deletion =
        if let (Some(deletion), Some((id, created_at, _, _, _))) = (&request.deletion, instance) {
            let (stored, inserted) =
                crate::event::insert_event_in_transaction(tx, deletion.event, None).await?;
            if !inserted {
                return Ok(Refused("conflict: instance-mismatch"));
            }
            let (deleted, _) = crate::event::soft_delete_event_and_update_thread_in_tx(
                tx,
                &id,
                Some(created_at),
                None,
                None,
            )
            .await?;
            if !deleted {
                return Err(DbError::InvalidData(
                    "locked persona instance disappeared".into(),
                ));
            }
            Some(Box::new(stored))
        } else {
            None
        };
    Ok(ReleaseOutcome::Inserted {
        definition: Box::new(replacement.event),
        deletion,
    })
}

#[cfg(test)]
mod postgres_tests;
