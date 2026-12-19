//! Default-branch management of the authoritative Git manifest.
//!
//! This is a Git control-plane operation, not a replaceable announcement: it
//! commits through the governed land, shared with receive-pack. A separate
//! strict NIP-98 request prevents reusable Smart HTTP credentials authorizing
//! metadata changes (URL, method, payload and replay are all checked).

// Response is the natural error type for axum handlers.
#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use buzz_core::{
    governance::{DocumentId, RepoCoordinate},
    TenantContext,
};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{
    binding::{resolve_repo_binding, RepoBinding},
    manifest::{is_safe_refname, next_published_at, pointer_key, Manifest},
    manifest_event::{build_ref_state_event, RefStateInputs},
    store::{CasOutcome, ETag, GitStore, Precond},
    transport::{authorize_git_read, deny_banned_git_principal, validate_repo_id},
};
use crate::{
    api::{api_error, bridge, relay_members},
    nip_fi_http::admit_nip_fi_http_on_state,
    state::AppState,
};

fn error(status: StatusCode, message: &str) -> Response {
    api_error(status, message).into_response()
}

fn backend(error: impl std::fmt::Display) -> Response {
    tracing::error!(%error, "git settings backend failure");
    self::error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "git settings backend unavailable; read the default branch before retrying",
    )
}

const STALE: &str = "repository changed concurrently; read the latest manifest and retry";

fn unpublished() -> Response {
    error(
        StatusCode::NOT_FOUND,
        "repository has no published Git state; push a branch first",
    )
}

fn conflict() -> Response {
    error(StatusCode::CONFLICT, STALE)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetDefaultBranch {
    branch: String,
    expected_manifest: String,
}

/// The committed state a request read. It cannot be rebound to another
/// repository or refreshed before the land, which commits only if the
/// repository is still at `digest`.
struct DefaultBranchSnapshot {
    tenant: TenantContext,
    repo: RepoCoordinate,
    /// The cache's ETag, which the land's cache write is conditioned on.
    etag: Option<ETag>,
    digest: String,
    manifest: Manifest,
}

impl DefaultBranchSnapshot {
    async fn load(
        state: &AppState,
        tenant: &TenantContext,
        repo: RepoCoordinate,
    ) -> Result<Self, Response> {
        let (etag, digest, manifest) = super::land::committed_for_write(state, tenant, &repo)
            .await?
            .ok_or_else(unpublished)?;
        Ok(Self {
            tenant: tenant.clone(),
            repo,
            etag,
            digest,
            manifest,
        })
    }

    /// Load the snapshot `reader` is shown, and decide that they are
    /// ([`super::transport::read_picked`]).
    async fn read(
        state: &AppState,
        tenant: &TenantContext,
        repo: RepoCoordinate,
        reader: &nostr::PublicKey,
    ) -> Result<Self, Response> {
        let picked = super::transport::read_picked(
            &state.db,
            tenant.community(),
            &repo,
            reader,
            super::transport::community_open(state, tenant).await?,
            super::reads::Door::State,
            state.config.git_governance_enabled,
            || async {
                let snapshot = Self::load(state, tenant, repo.clone()).await?;
                Ok(Some((snapshot.digest.clone(), snapshot)))
            },
        )
        .await?;
        picked.map(|(_, snapshot)| snapshot).ok_or_else(unpublished)
    }

    fn response(&self) -> Value {
        shown(&self.digest, &self.manifest)
    }

    /// The manifest naming `request.branch` as the default, stored but not
    /// committed; unchanged when it already is the default, or when the
    /// request is stale, which the land refuses.
    async fn compose(
        &self,
        store: &GitStore,
        request: &SetDefaultBranch,
        governed: bool,
    ) -> Result<(String, Manifest), Response> {
        let head = format!("refs/heads/{}", request.branch);
        if request.branch.is_empty()
            || request.branch.len() > 1024
            || request.branch.starts_with('-')
            || !is_safe_refname(&head)
            || request.branch.ends_with('.')
            || request
                .branch
                .split('/')
                .any(|part| part.starts_with('.') || part.ends_with(".lock"))
        {
            return Err(error(
                StatusCode::BAD_REQUEST,
                "invalid branch name; use a short branch name such as main or release/v1",
            ));
        }
        if !self.manifest.refs.contains_key(&head) {
            return Err(error(
                StatusCode::BAD_REQUEST,
                "default branch must name an existing published branch",
            ));
        }
        if self.manifest.head == head || self.digest != request.expected_manifest {
            return Ok((self.digest.clone(), self.manifest.clone()));
        }
        let mut manifest = self.manifest.clone();
        if governed {
            manifest.published_at = Some(next_published_at(
                &self.manifest,
                nostr::Timestamp::now().as_secs(),
            ));
        }
        manifest.head = head;
        manifest.parent = Some(self.digest.clone());
        manifest.validate().map_err(backend)?;
        let bytes = manifest.canonical_bytes().map_err(backend)?;
        let key = store.put_manifest(&bytes).await.map_err(backend)?;
        let digest = key
            .strip_prefix("manifests/")
            .ok_or_else(|| backend("invalid manifest key"))?
            .to_string();
        Ok((digest, manifest))
    }

    /// Make `request.branch` the default through the land, as `caller`.
    async fn set_legacy(
        mut self,
        store: &GitStore,
        request: SetDefaultBranch,
    ) -> Result<(Self, bool), Response> {
        if self.digest != request.expected_manifest {
            return Err(conflict());
        }
        let (digest, manifest) = self.compose(store, &request, false).await?;
        let changed = digest != self.digest;
        let etag = self.etag.clone().ok_or_else(unpublished)?;
        let key = pointer_key(self.tenant.community(), &self.repo.owner, &self.repo.name);
        match store
            .put_pointer(&key, digest.as_bytes(), Precond::IfMatch(etag))
            .await
            .map_err(backend)?
        {
            CasOutcome::Won(etag) => {
                self.etag = Some(etag);
                self.digest = digest;
                self.manifest = manifest;
                Ok((self, changed))
            }
            CasOutcome::LostRace => Err(conflict()),
        }
    }

    /// Even a no-op lands: a concurrent push or deletion, or a lost admin
    /// role, must not be reported as a successful setting.
    async fn set(
        self,
        state: &AppState,
        serving_write: &buzz_deletion::ServingWriteGuard,
        caller: &[u8],
        issuer_until: Option<chrono::DateTime<chrono::Utc>>,
        virtual_grant: Option<buzz_db::nip_fi_virtual::VirtualGrant>,
        request: SetDefaultBranch,
    ) -> Result<(Self, bool), Response> {
        let (digest, manifest) = serving_write
            .protect(self.compose(&state.git_store, &request, true))
            .await
            .map_err(backend)??;
        // A stale request is refused in the land, after the role, so the
        // refusal is receipted and a non-admin learns only that it may not.
        let stale = self.digest != request.expected_manifest;
        let changed = digest != self.digest;
        let verdict = super::land::land(
            state,
            serving_write.lease(),
            super::land::Change {
                kind: "default_branch",
                repo: &self.repo,
                actor: caller,
                seen: Some(&self.digest),
                new: &digest,
                updates: &[],
                brought: Some(&[]),
                issuer_until,
                virtual_grant,
                // A no-op leaves HEAD as it is, so it has nothing to announce.
                notice: changed.then_some(super::land::Notice {
                    tenant: &self.tenant,
                    manifest: &manifest,
                }),
            },
            async |tx, authority| {
                // The floor's grant cap can decide whether a grant counts.
                let floor = buzz_db::governance::head(tx, &DocumentId::Floor)
                    .await
                    .map_err(backend)?;
                Ok(super::gate::Decision {
                    verdict: match authority.role {
                        Some(role) if role.has_at_least(buzz_core::channel::MemberRole::Admin) => {
                            match stale {
                                false => Ok(()),
                                true => Err(refusal(STALE)),
                            }
                        }
                        _ => Err(refusal(MANAGE_DENIED)),
                    },
                    counted: Default::default(),
                    heads: Some(super::gate::Heads {
                        floor: floor.map(|e| e.id),
                        trusted: None,
                        labels: None,
                        rules: None,
                    }),
                })
            },
        )
        .await?;
        match verdict {
            super::land::Verdict::Landed => {}
            super::land::Verdict::Superseded => return Err(conflict()),
            super::land::Verdict::Expired => return Err(super::land::expired()),
            super::land::Verdict::Refused(denials)
                if denials.first().is_some_and(|d| d.reason == STALE) =>
            {
                return Err(conflict())
            }
            super::land::Verdict::Refused(denials) => {
                let reason = denials.first().map_or(MANAGE_DENIED, |d| d.reason.as_str());
                return Err(error(StatusCode::FORBIDDEN, reason));
            }
        }
        if changed {
            super::land::write_cache(
                serving_write,
                &state.git_store,
                &self.tenant,
                &self.repo,
                self.etag.as_ref(),
                &digest,
            )
            .await;
        }
        Ok((
            Self {
                digest,
                manifest,
                ..self
            },
            changed,
        ))
    }
}

struct SettingsAuth {
    tenant: TenantContext,
    caller: nostr::PublicKey,
    delegated_owner: Option<nostr::PublicKey>,
    /// When the verified NIP-FI assertion lapses; `Some` only in Enforce.
    issuer_until: Option<chrono::DateTime<chrono::Utc>>,
    virtual_grant: Option<buzz_db::nip_fi_virtual::VirtualGrant>,
}

async fn authenticate(
    state: &Arc<AppState>,
    slot: &crate::access::AccessSlot,
    headers: &HeaderMap,
    path: &str,
    body: Option<&[u8]>,
) -> Result<SettingsAuth, Response> {
    let tenant = crate::nip_fi_shadow::bind_tenant(state, headers)
        .await
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "repository not found"))?;
    let url = bridge::nip98_expected_url(&state.config.relay_url, &tenant, path);
    let method = if body.is_some() { "POST" } else { "GET" };
    let require_payload = body.is_some();

    // NIP-FI admission: runs NIP-98 extraction, assertion verification, and
    // key pairing in fixed order.  The control-plane route has strict binding:
    //   - `require_auth_token = true`  (NIP-98 always required; no X-Pubkey fallback)
    //   - `require_payload = body.is_some()` (POST bodies must be hash-bound)
    //
    // The router assertion guard already verified the assertion cryptographically;
    // this call pairs the proven NIP-98 pubkey with the assertion's claimed key
    // and checks the deny map.  [FI-TRACE-AUTHORITY-UNIFORM]
    let admission = admit_nip_fi_http_on_state(
        state,
        headers,
        slot,
        bridge::make_nip98_closure_for_admission(
            slot.clone(),
            headers.clone(),
            method,
            url,
            body.map(|b| b.to_vec()),
            true, // require_auth_token: always required for control-plane
            require_payload,
        ),
    )
    .await?;
    let virtual_grant = admission
        .assertion()
        .and_then(crate::nip_fi_core::captured_grant);
    if virtual_grant.is_some() && !state.config.git_governance_enabled {
        slot.finish(crate::access::AuthResult::Denied(
            crate::access::AuthReason::Restricted,
        ));
        return Err(crate::nip_fi_core::http_denial(
            buzz_auth::DenialClass::AuthorizationDenied,
        ));
    }
    let issuer_until = admission
        .assertion()
        .map(buzz_auth::VerifiedAssertion::upstream_authority_deadline);
    let mut caller = bridge::ProvenCaller::new(admission, slot, &tenant);
    let (pubkey, signed_created_at, token_owner) =
        (caller.pubkey, caller.signed_at, caller.token_owner);

    caller
        .rate_limit_and_replay(state, &tenant)
        .await
        .map_err(IntoResponse::into_response)?;
    let tag = relay_members::extract_auth_tag_header(headers);
    let membership = relay_members::enforce_relay_membership(
        state,
        &tenant,
        pubkey.as_bytes(),
        tag,
        signed_created_at,
        token_owner,
    )
    .await;
    let owner = caller
        .check(membership, relay_members::MembershipRefusal::auth_result)
        .map_err(IntoResponse::into_response)?;
    let owner = owner
        .or_else(|| relay_members::extract_nip_oa_owner(pubkey.as_bytes(), tag, signed_created_at));
    #[cfg(test)]
    crate::nip_fi_test_hooks::before_http_ban_recheck(tenant.community()).await;
    let ban = deny_banned_git_principal(
        &state.db,
        tenant.community(),
        &pubkey,
        owner,
        token_owner.map(|proof| proof.key),
    )
    .await;
    caller
        .admit(ban, |refused| {
            crate::access::AuthResult::Denied(match refused.status() {
                StatusCode::FORBIDDEN => crate::access::AuthReason::Banned,
                _ => crate::access::AuthReason::BanCheckUnavailable,
            })
        })
        .map_err(|legacy| match token_owner {
            // A verified agent token gets only NIP-FI's fixed denial, as smart
            // Git transport does, so the response never shows which step refused.
            Some(_) => crate::nip_fi_core::http_denial(if legacy.status().is_server_error() {
                buzz_auth::DenialClass::AuthorizationUnavailable
            } else {
                buzz_auth::DenialClass::AuthorizationDenied
            }),
            None => legacy,
        })?;
    let delegated_owner = tag
        .filter(|tag| {
            serde_json::from_str::<Vec<String>>(tag)
                .ok()
                .and_then(|parts| parts.get(2).cloned())
                .is_some_and(|conditions| {
                    !conditions
                        .split('&')
                        .any(|clause| clause.starts_with("kind="))
                })
        })
        .and_then(|tag| {
            relay_members::extract_nip_oa_owner(pubkey.as_bytes(), Some(tag), signed_created_at)
        });
    Ok(SettingsAuth {
        tenant,
        caller: pubkey,
        delegated_owner,
        issuer_until,
        virtual_grant,
    })
}

async fn authorize_management(
    state: &AppState,
    auth: &SettingsAuth,
    repo: &nostr::Event,
) -> Result<(), Response> {
    let RepoBinding::Bound(channel) = resolve_repo_binding(repo) else {
        return Err(error(StatusCode::NOT_FOUND, "repository not found"));
    };
    let community = auth.tenant.community();
    let bound = state
        .db
        .get_channel(community, channel)
        .await
        .map_err(backend)?;
    if bound.archived_at.is_some() {
        return Err(error(
            StatusCode::FORBIDDEN,
            "channel is archived (read-only)",
        ));
    }
    let named_manager = |key: &nostr::PublicKey| {
        *key == repo.pubkey
            || repo.tags.iter().any(|tag| {
                let values = tag.as_slice();
                values.first().is_some_and(|name| name == "maintainers")
                    && values
                        .iter()
                        .skip(1)
                        .any(|value| nostr::PublicKey::parse(value).ok().as_ref() == Some(key))
            })
    };
    // Direct authority is independent of an optional owner credential.
    if named_manager(&auth.caller)
        || state
            .db
            .is_agent_owner(community, repo.pubkey.as_bytes(), auth.caller.as_bytes())
            .await
            .map_err(backend)?
    {
        return Ok(());
    }
    if let Some(principal) = &auth.delegated_owner {
        let role = state
            .db
            .get_member_role(community, channel, principal.as_bytes())
            .await
            .map_err(backend)?;
        if role.is_some_and(|r| r.parse::<buzz_core::channel::MemberRole>().is_ok())
            && (named_manager(principal)
                || state
                    .db
                    .is_agent_owner(community, repo.pubkey.as_bytes(), principal.as_bytes())
                    .await
                    .map_err(backend)?)
        {
            return Ok(());
        }
    }
    Err(error(
        StatusCode::FORBIDDEN,
        "only the repository owner or a named maintainer may change its default branch",
    ))
}

/// The default branch of the committed `manifest` at `digest`.
fn shown(digest: &str, manifest: &Manifest) -> Value {
    json!({"branch": manifest.head.strip_prefix("refs/heads/"), "head": manifest.head, "manifest": digest})
}

fn refusal(reason: &str) -> Vec<buzz_core::git_perms::Denial> {
    vec![buzz_core::git_perms::Denial {
        ref_name: "HEAD".into(),
        reason: reason.into(),
    }]
}

const MANAGE_DENIED: &str =
    "only an admin of the repository's channel may change its default branch";

async fn get_default_branch(
    State(state): State<Arc<AppState>>,
    slot: crate::access::AccessSlot,
    Path((owner, repo)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<Value>, Response> {
    let path = format!("/git/{owner}/{repo}/default-branch");
    let repo_name = validate_repo_id(&owner, &repo)?;
    let auth = authenticate(&state, &slot, &headers, &path, None).await?;
    let open = if state.config.git_governance_enabled {
        super::transport::community_open(&state, &auth.tenant).await?
    } else {
        false
    };
    authorize_git_read(
        &state.db,
        auth.tenant.community(),
        &auth.caller,
        &owner,
        repo_name,
        open,
        state.config.git_governance_enabled,
    )
    .await?;
    // A read serves the committed row, as fetch does, even where writes
    // refuse until an operator reconciles the cache.
    let repo = super::land::coordinate(&owner, repo_name);
    let (digest, manifest) = super::transport::read_picked(
        &state.db,
        auth.tenant.community(),
        &repo,
        &auth.caller,
        open,
        super::reads::Door::State,
        state.config.git_governance_enabled,
        || super::land::committed_for_read(&state, &auth.tenant, &repo),
    )
    .await?
    .ok_or_else(unpublished)?;
    Ok(Json(shown(&digest, &manifest)))
}

async fn set_default_branch(
    State(state): State<Arc<AppState>>,
    slot: crate::access::AccessSlot,
    Path((owner, repo)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, Response> {
    let path = format!("/git/{owner}/{repo}/default-branch");
    let repo_name = validate_repo_id(&owner, &repo)?;
    let auth = authenticate(&state, &slot, &headers, &path, Some(&body)).await?;
    // Readers may ask; only the land decides, so every refusal is receipted.
    let open = if state.config.git_governance_enabled {
        super::transport::community_open(&state, &auth.tenant).await?
    } else {
        false
    };
    let announcement = authorize_git_read(
        &state.db,
        auth.tenant.community(),
        &auth.caller,
        &owner,
        repo_name,
        open,
        state.config.git_governance_enabled,
    )
    .await?;
    if !state.config.git_governance_enabled {
        authorize_management(&state, &auth, &announcement).await?;
    }
    let request: SetDefaultBranch = serde_json::from_slice(&body).map_err(|_| {
        error(
            StatusCode::BAD_REQUEST,
            "expected branch and expected_manifest strings",
        )
    })?;
    let repo = super::land::coordinate(&owner, repo_name);
    let snapshot = DefaultBranchSnapshot::read(&state, &auth.tenant, repo, &auth.caller).await?;
    let serving_write = buzz_deletion::acquire_serving_write(
        &state.db,
        auth.tenant.community(),
        "git_default_branch",
    )
    .await
    .map_err(|_| {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "community writes are fenced",
        )
    })?;
    let (snapshot, changed) = if state.config.git_governance_enabled {
        let (snapshot, changed) = snapshot
            .set(
                &state,
                &serving_write,
                &auth.caller.to_bytes(),
                auth.issuer_until,
                auth.virtual_grant,
                request,
            )
            .await?;
        // The land committed the change with its kind:30618.
        if let Err(error) = serving_write.finish().await {
            tracing::warn!(%error, "failed to release community serving lease after default-branch change");
        }
        (snapshot, changed)
    } else {
        serving_write.verify().await.map_err(backend)?;
        let (snapshot, changed) = serving_write
            .protect(snapshot.set_legacy(&state.git_store, request))
            .await
            .map_err(backend)??;
        let publication = async {
            if changed {
                let actor = auth.caller.to_hex();
                let event = build_ref_state_event(
                    &RefStateInputs {
                        repo_id: repo_name,
                        head: &snapshot.manifest.head,
                        refs: &snapshot.manifest.refs,
                        actor_pubkey_hex: &actor,
                    },
                    &state.relay_keypair,
                )
                .map_err(backend)?;
                let (stored, inserted) = state
                    .db
                    .insert_event_with_serving_write_guard(serving_write.lease(), &event, None)
                    .await
                    .map_err(backend)?;
                if inserted {
                    crate::handlers::event::fan_out_event_to_local_subscribers(
                        &state,
                        auth.tenant.community(),
                        &stored,
                    )
                    .await;
                }
            }
            Ok::<(), Response>(())
        }
        .await;
        serving_write.finish().await.map_err(backend)?;
        // Publication failure is not mistaken for a rolled-back manifest.
        if publication.is_err() {
            return Err(error(StatusCode::INTERNAL_SERVER_ERROR, "default branch committed but notification failed; read the current default branch before retrying"));
        }
        (snapshot, changed)
    };
    let mut response = snapshot.response();
    response["changed"] = json!(changed);
    Ok(Json(response))
}

pub(super) fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/git/{owner}/{repo}/default-branch",
            get(get_default_branch).post(set_default_branch),
        )
        .layer(DefaultBodyLimit::max(4096))
}

#[cfg(test)]
#[path = "settings_tests.rs"]
mod tests;
