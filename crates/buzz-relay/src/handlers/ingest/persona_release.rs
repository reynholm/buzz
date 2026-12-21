//! Authorization and post-commit delivery for NIP-AP release.

use std::sync::Arc;

use buzz_auth::Scope;
use buzz_core::kind::{KIND_DELETION, KIND_PERSONA};
use buzz_core::persona_release::Release;
use buzz_core::verification::verify_event;
use buzz_core::TenantContext;
use buzz_db::persona_release::ReleaseOutcome;
use nostr::{Event, Timestamp};

use super::{timestamp, IngestAuth, IngestError, IngestResult};
use crate::state::AppState;

pub(super) async fn submit(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    auth: &IngestAuth,
    definition: &Event,
    deletion: Option<&Event>,
) -> Result<IngestResult, IngestError> {
    if auth.is_http() || auth.channel_ids().is_some() {
        return Err(IngestError::AuthFailed(
            "restricted: EVENT-RELEASE requires an unscoped WebSocket credential".into(),
        ));
    }
    let request = Release::parse(definition, deletion)
        .ok_or_else(|| IngestError::Rejected("invalid: release envelope".into()))?;
    let now = Timestamp::now().as_secs();
    let mut timestamps_valid = timestamp::validate(definition, auth, now).is_ok();
    if let Some(deletion) = deletion {
        if !auth.scopes().contains(&Scope::MessagesWrite) {
            return Err(IngestError::AuthFailed(
                "restricted: insufficient scope for instance deletion".into(),
            ));
        }
        let signed = deletion.clone();
        tokio::task::spawn_blocking(move || verify_event(&signed))
            .await
            .map_err(|_| IngestError::Internal("release deletion verification failed".into()))?
            .map_err(|_| IngestError::Rejected("invalid: release deletion signature".into()))?;
        timestamps_valid &= timestamp::validate(deletion, auth, now).is_ok();
    }

    let slug = buzz_db::event::extract_d_tag(definition)
        .ok_or_else(|| IngestError::Rejected("invalid: missing release coordinate".into()))?;
    let outcome = state
        .db
        .release_persona(tenant.community(), &slug, &request, timestamps_valid)
        .await
        .map_err(|error| IngestError::Internal(format!("error: {}", error.kind())))?;
    let message = match outcome {
        ReleaseOutcome::Refused(message) => return Err(IngestError::Rejected(message.into())),
        ReleaseOutcome::AlreadyCurrent => "duplicate: already current",
        ReleaseOutcome::Inserted {
            definition,
            deletion,
        } => {
            let owner = auth.pubkey().to_hex();
            super::super::event::dispatch_persistent_event(
                tenant,
                state,
                &definition,
                KIND_PERSONA,
                &owner,
                None,
            )
            .await;
            if let Some(deletion) = deletion {
                super::super::event::dispatch_persistent_event(
                    tenant,
                    state,
                    &deletion,
                    KIND_DELETION,
                    &owner,
                    None,
                )
                .await;
            }
            ""
        }
    };
    Ok(IngestResult {
        event_id: definition.id.to_hex(),
        accepted: true,
        message: message.into(),
    })
}
