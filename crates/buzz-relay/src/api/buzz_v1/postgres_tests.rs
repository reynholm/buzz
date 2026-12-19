use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use base64::Engine;
use nostr::{EventBuilder, Keys, Kind, Tag};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tower::ServiceExt;

fn proof(key: &Keys, host: &str, path: &str, method: &str, body: Option<&[u8]>) -> String {
    let mut tags = vec![
        Tag::parse(["u", &format!("https://{host}{path}")]).unwrap(),
        Tag::parse(["method", method]).unwrap(),
        Tag::parse(["nonce", &uuid::Uuid::new_v4().to_string()]).unwrap(),
    ];
    if let Some(body) = body {
        tags.push(Tag::parse(["payload", &hex::encode(Sha256::digest(body))]).unwrap());
    }
    let event = EventBuilder::new(Kind::Custom(27235), "")
        .tags(tags)
        .sign_with_keys(key)
        .unwrap();
    format!(
        "Nostr {}",
        base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&event).unwrap())
    )
}

async fn request(
    state: Arc<crate::state::AppState>,
    host: &str,
    path: &str,
    method: &str,
    auth: Option<&str>,
    body: &[u8],
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("host", host);
    if let Some(auth) = auth {
        req = req.header("authorization", auth);
    }
    let response = crate::router::build_router(state)
        .oneshot(req.body(Body::from(body.to_vec())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    assert_eq!(
        response.headers().get("cache-control").unwrap(),
        "private, no-store"
    );
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

/// Start a reader's account before any fixture arrival. Nothing counts as
/// unread until an account starts.
async fn start_before_everything(
    state: &crate::state::AppState,
    community: buzz_core::CommunityId,
    key: &Keys,
) {
    sqlx::query(
        "INSERT INTO personal_read_accounts (community_id,actor,started_at)
         VALUES ($1,$2,'1900-01-01T00:00:00Z')",
    )
    .bind(community.as_uuid())
    .bind(key.public_key().to_bytes().as_slice())
    .execute(state.db.pool())
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessory_router_signed_url_body_replay_and_actor_boundary() {
    let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .unwrap();
    let mut state = (*fixture).clone();
    let config = Arc::make_mut(&mut state.config);
    config.require_auth_token = true;
    config.require_relay_membership = true;
    config.buzz_v1_enabled = true;
    state.nip98_replay = Arc::new(buzz_pubsub::RedisNip98ReplayGuard::new(
        state.redis_pool.clone(),
    ));
    let state = Arc::new(state);
    let host = format!("bff-{}.local", uuid::Uuid::new_v4());
    let community = state
        .db
        .ensure_configured_community(&host)
        .await
        .unwrap()
        .id;
    let actor = Keys::generate();
    let other = Keys::generate();
    let path = "/buzz/v1/me/sidebar?limit=1";
    let auth = proof(&actor, &host, path, "GET", None);
    assert_eq!(
        request(state.clone(), &host, path, "GET", Some(&auth), b"")
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    for key in [&actor, &other] {
        state
            .db
            .add_relay_member(
                community,
                &key.public_key().to_hex(),
                "member",
                None,
                &nostr::Keys::generate(),
            )
            .await
            .map(|write| write.outcome)
            .unwrap();
    }
    assert_eq!(
        request(state.clone(), &host, path, "GET", None, b"")
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let wrong_query = proof(&actor, &host, "/buzz/v1/me/sidebar?limit=2", "GET", None);
    assert_eq!(
        request(state.clone(), &host, path, "GET", Some(&wrong_query), b"")
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let wrong_host = proof(&actor, "other.invalid", path, "GET", None);
    assert_eq!(
        request(state.clone(), &host, path, "GET", Some(&wrong_host), b"")
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let auth = proof(&actor, &host, path, "GET", None);
    let accepted = request(state.clone(), &host, path, "GET", Some(&auth), b"").await;
    assert_eq!(accepted.0, StatusCode::OK, "{}", accepted.1);
    assert_eq!(
        request(state.clone(), &host, path, "GET", Some(&auth), b"")
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    // Targeted refresh is exclusive with paging and bounded to unique IDs.
    let id = uuid::Uuid::new_v4();
    let many = (0..21)
        .map(|_| uuid::Uuid::new_v4().to_string())
        .collect::<Vec<_>>()
        .join(",");
    for (query, status) in [
        (format!("channel_ids={id}"), StatusCode::OK),
        (format!("channel_ids={id},{id}"), StatusCode::BAD_REQUEST),
        (format!("channel_ids={id}&limit=1"), StatusCode::BAD_REQUEST),
        (
            format!("channel_ids={id}&cursor={id}"),
            StatusCode::BAD_REQUEST,
        ),
        ("channel_ids=".into(), StatusCode::BAD_REQUEST),
        ("channel_ids=not-a-uuid".into(), StatusCode::BAD_REQUEST),
        (format!("channel_ids={many}"), StatusCode::BAD_REQUEST),
    ] {
        let path = format!("/buzz/v1/me/sidebar?{query}");
        let auth = proof(&actor, &host, &path, "GET", None);
        let (got, body) = request(state.clone(), &host, &path, "GET", Some(&auth), b"").await;
        assert_eq!(got, status, "{query}: {body}");
        if status == StatusCode::OK {
            assert_eq!(body["channels"], json!([]), "unjoined ID is simply absent");
            assert!(body["next_cursor"].is_null());
        }
    }
    let channel = state
        .db
        .create_channel(
            community,
            "boundary",
            buzz_db::channel::ChannelType::Stream,
            buzz_db::channel::ChannelVisibility::Open,
            None,
            &actor.public_key().to_bytes(),
            None,
        )
        .await
        .unwrap()
        .id;
    let event = EventBuilder::new(Kind::Custom(9), "read by one signer only")
        .sign_with_keys(&Keys::generate())
        .unwrap();
    state
        .db
        .insert_event(community, &event, Some(channel))
        .await
        .unwrap();
    state
        .db
        .add_member(
            community,
            channel,
            &other.public_key().to_bytes(),
            buzz_db::channel::MemberRole::Member,
            None,
        )
        .await
        .unwrap();
    let write_path = "/buzz/v1/me/read-state";
    let body = serde_json::to_vec(&json!({"intents":[{"type":"mark_through",
        "target":{"channel_id":channel},"message_id":event.id.to_hex()}]}))
    .unwrap();
    let missing_hash = proof(&actor, &host, write_path, "POST", None);
    assert_eq!(
        request(
            state.clone(),
            &host,
            write_path,
            "POST",
            Some(&missing_hash),
            &body
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    let wrong_hash = proof(&actor, &host, write_path, "POST", Some(b"{}"));
    assert_eq!(
        request(
            state.clone(),
            &host,
            write_path,
            "POST",
            Some(&wrong_hash),
            &body
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    let auth = proof(&actor, &host, write_path, "POST", Some(&body));
    let applied = request(state.clone(), &host, write_path, "POST", Some(&auth), &body).await;
    assert_eq!(applied.0, StatusCode::OK, "{}", applied.1);
    assert_eq!(applied.1["outcomes"][0]["status"], "applied");
    // The frontier belongs to the signer alone.
    let path = format!("/buzz/v1/me/sidebar?channel_ids={channel}");
    start_before_everything(&state, community, &other).await;
    for (key, unread, read_through) in [
        (&actor, false, json!(event.id.to_hex())),
        (&other, true, Value::Null),
    ] {
        let auth = proof(key, &host, &path, "GET", None);
        let page = request(state.clone(), &host, &path, "GET", Some(&auth), b"").await;
        assert_eq!(page.0, StatusCode::OK, "{}", page.1);
        assert_eq!(page.1["channels"][0]["unread"], unread, "{}", page.1);
        assert_eq!(page.1["channels"][0]["read_through_id"], read_through);
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessory_batch_outcomes_are_independent_and_return_applied_rows() {
    let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .unwrap();
    let mut state = (*fixture).clone();
    Arc::make_mut(&mut state.config).buzz_v1_enabled = true;
    let state = Arc::new(state);
    let host = format!("bff-batch-{}.local", uuid::Uuid::new_v4());
    let community = state
        .db
        .ensure_configured_community(&host)
        .await
        .unwrap()
        .id;
    let actor = Keys::generate();
    let create = |name: &'static str, owner: &Keys| {
        let (state, owner) = (state.clone(), owner.public_key().to_bytes());
        async move {
            state
                .db
                .create_channel(
                    community,
                    name,
                    buzz_db::channel::ChannelType::Stream,
                    buzz_db::channel::ChannelVisibility::Open,
                    None,
                    &owner,
                    None,
                )
                .await
                .unwrap()
                .id
        }
    };
    let channel = create("joined", &actor).await;
    // Open, so marking it applies, but never joined.
    let unjoined = create("open, not joined", &Keys::generate()).await;
    let post = |channel| {
        let state = state.clone();
        async move {
            let event = EventBuilder::new(Kind::Custom(9), "read state")
                .sign_with_keys(&Keys::generate())
                .unwrap();
            state
                .db
                .insert_event(community, &event, Some(channel))
                .await
                .unwrap();
            event.id.to_hex()
        }
    };
    let (event, elsewhere) = (post(channel).await, post(unjoined).await);
    start_before_everything(&state, community, &actor).await;
    let path = format!("/buzz/v1/me/sidebar?channel_ids={channel}");
    let auth = proof(&actor, &host, &path, "GET", None);
    let result = request(state.clone(), &host, &path, "GET", Some(&auth), b"").await;
    assert_eq!(result.0, StatusCode::OK, "{}", result.1);
    let unread = json!({"channel_id":channel,"unread":true,"mentions":0,
        "read_through_id":null,"latest_id":event,"threads":[]});
    assert_eq!(result.1["channels"], json!([unread]));
    let write_path = "/buzz/v1/me/read-state";
    let body = serde_json::to_vec(&json!({"intents":[
        {"type":"unknown"},
        {"type":"mark_through","target":{"channel_id":uuid::Uuid::new_v4()},"message_id":event},
        {"type":"mark_through","target":{"channel_id":channel},"message_id":event},
        {"type":"mark_through","target":{"channel_id":channel},"message_id":"not an event id"},
        {"type":"mark_through","target":{"channel_id":channel},"message_id":event},
        {"type":"mark_through","target":{"channel_id":unjoined},"message_id":elsewhere}
    ]}))
    .unwrap();
    let auth = proof(&actor, &host, write_path, "POST", Some(&body));
    let result = request(state.clone(), &host, write_path, "POST", Some(&auth), &body).await;
    assert_eq!(result.0, StatusCode::OK, "{}", result.1);
    assert_eq!(
        result.1["outcomes"],
        json!([{"status":"invalid"},{"status":"blocked"},{"status":"applied"},
            {"status":"invalid"},{"status":"applied"},{"status":"applied"}])
    );
    // One updated row per applied channel; the blocked and the unjoined
    // channels have none.
    let read = json!({"channel_id":channel,"unread":false,"mentions":0,
        "read_through_id":event,"latest_id":event,"threads":[]});
    assert_eq!(result.1["channels"], json!([read]));

    // The removed context read is not served, however well signed.
    let targets = json!([{"target":{"channel_id":channel},"message_ids":[event]}]);
    let targets: String = targets
        .to_string()
        .bytes()
        .map(|b| format!("%{b:02X}"))
        .collect();
    let path = format!("/buzz/v1/me/read-state?targets={targets}");
    let response = crate::router::build_router(state.clone())
        .oneshot(
            Request::builder()
                .uri(&path)
                .header("host", &host)
                .header("authorization", proof(&actor, &host, &path, "GET", None))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_ne!(response.status(), StatusCode::OK);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessory_write_revocation_is_terminal_before_persistence() {
    let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .unwrap();
    let mut state = (*fixture).clone();
    let config = Arc::make_mut(&mut state.config);
    config.buzz_v1_enabled = true;
    config.require_relay_membership = true;
    let state = Arc::new(state);
    let host = format!("bff-revocation-{}.local", uuid::Uuid::new_v4());
    let community = state
        .db
        .ensure_configured_community(&host)
        .await
        .unwrap()
        .id;
    let actor = Keys::generate();
    state
        .db
        .add_relay_member(
            community,
            &actor.public_key().to_hex(),
            "member",
            None,
            &nostr::Keys::generate(),
        )
        .await
        .map(|write| write.outcome)
        .unwrap();
    let channel = state
        .db
        .create_channel(
            community,
            "revocation",
            buzz_db::channel::ChannelType::Stream,
            buzz_db::channel::ChannelVisibility::Open,
            None,
            &actor.public_key().to_bytes(),
            None,
        )
        .await
        .unwrap()
        .id;
    let event = EventBuilder::new(Kind::Custom(9), "markable before revoke")
        .sign_with_keys(&Keys::generate())
        .unwrap();
    state
        .db
        .insert_event(community, &event, Some(channel))
        .await
        .unwrap();
    let intent = buzz_db::personal_read::ReadIntent::MarkThrough {
        target: buzz_db::personal_read::ReadTarget {
            channel_id: channel,
            root_id: None,
        },
        message_id: event.id.to_hex(),
    };
    let path = "/buzz/v1/me/read-state";
    let body = &serde_json::to_vec(&json!({"intents":[intent]})).unwrap()[..];
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("host", host.parse().unwrap());
    headers.insert(
        "authorization",
        proof(&actor, &host, path, "POST", Some(body))
            .parse()
            .unwrap(),
    );
    let principal = super::auth::authorize(
        &state,
        &crate::access::AccessSlot::default(),
        &headers,
        &path.parse().unwrap(),
        "POST",
        Some(body),
    )
    .await
    .ok()
    .expect("admitted before revoke");
    state
        .db
        .remove_relay_member(
            community,
            &actor.public_key().to_hex(),
            &nostr::Keys::generate(),
        )
        .await
        .map(|write| write.outcome)
        .unwrap();
    // Exercise the same per-item function the batch handler uses after admission.
    let result = super::handlers::write_intent(&state, &headers, &principal, &intent).await;
    assert_eq!(result, json!({"status":"blocked"}));
    // The message's author gets a row of their own from the background
    // writer; only the denied actor's matters here.
    let persisted: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM personal_read_accounts WHERE community_id=$1 AND actor=$2",
    )
    .bind(community.as_uuid())
    .bind(actor.public_key().to_bytes().as_slice())
    .fetch_one(state.db.pool())
    .await
    .unwrap();
    assert_eq!(persisted, 0, "denied intent must not persist");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessory_discovery_is_host_bound_and_opt_in() {
    let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .unwrap();
    let host = format!("bff-discovery-{}.local", uuid::Uuid::new_v4());
    fixture.db.ensure_configured_community(&host).await.unwrap();
    for (enabled, write_enabled) in [(false, true), (true, false), (true, true)] {
        let mut state = (*fixture).clone();
        let config = Arc::make_mut(&mut state.config);
        config.buzz_v1_enabled = enabled;
        config.buzz_v1_activity_write_enabled = write_enabled;
        config.buzz_v1_retention_seconds = 1234;
        let state = Arc::new(state);
        for known_host in [true, false] {
            let request_host = if known_host {
                host.as_str()
            } else {
                "unknown.invalid"
            };
            for path in ["/", "/info"] {
                let response = crate::router::build_router(state.clone())
                    .oneshot(
                        Request::builder()
                            .uri(path)
                            .header("host", request_host)
                            .header("accept", "application/nostr+json")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                if !known_host {
                    assert_eq!(response.status(), StatusCode::NOT_FOUND);
                    assert_eq!(
                        response.headers()[axum::http::header::CACHE_CONTROL],
                        "no-store"
                    );
                    continue;
                }
                assert_eq!(response.status(), StatusCode::OK);
                let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
                let doc: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(
                    doc.get("buzz_v1").is_some(),
                    enabled && known_host,
                    "enabled={enabled} known_host={known_host} path={path}"
                );
                let activity_read = doc["supported_extensions"].as_array().is_some_and(|items| {
                    items
                        .iter()
                        .any(|name| name == super::ACTIVITY_READ_EXTENSION)
                });
                assert_eq!(activity_read, enabled && known_host);
                let activity_write = doc["supported_extensions"].as_array().is_some_and(|items| {
                    items
                        .iter()
                        .any(|name| name == super::ACTIVITY_WRITE_EXTENSION)
                });
                assert_eq!(activity_write, enabled && known_host && write_enabled);
                if enabled && known_host {
                    // Exactly these fields: context and thread-cap limits are gone.
                    assert_eq!(
                        doc["buzz_v1"],
                        json!({"version":1,"base_path":"/buzz/v1","retention_seconds":1234,
                            "max_channels":20,"max_intents":100,
                            "eligible_kinds":[9, 40002, 45001, 45003]})
                    );
                }
            }
        }
        // Disabled means unmounted: indistinguishable from a path that never existed.
        let mut statuses = Vec::new();
        for path in ["/buzz/v1/me/sidebar", "/buzz/v1-never-existed"] {
            let request = Request::builder().uri(path).header("host", host.as_str());
            let response = crate::router::build_router(state.clone())
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            statuses.push(response.status());
        }
        assert_eq!(statuses[0] == statuses[1], !enabled, "{statuses:?}");
    }
}

// Pins Off parity under NIP-FI Shadow. These error bodies carry a per-request
// id, so they cannot ride the router's byte-for-byte Shadow rows: Shadow keeps
// Off's status and code and leaves exactly one verdict.
// Mutation: binding the tenant without `bind_tenant` leaves the unseeded row
// with no record; answering a failed proof with the NIP-FI response whenever
// the mode is not Off changes the seeded row's code.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessory_shadow_matches_off() {
    use crate::nip_fi_core::tests::ScriptedVerifier;
    let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .unwrap();
    for (seeded, status, code) in [
        (false, StatusCode::NOT_FOUND, "not_found"),
        (true, StatusCode::UNAUTHORIZED, "unauthorized"),
    ] {
        let host = format!("bff-shadow-{}.local", uuid::Uuid::new_v4());
        if seeded {
            fixture.db.ensure_configured_community(&host).await.unwrap();
        }
        for (mode, records) in [
            (buzz_auth::NipFiMode::Off, 0),
            (buzz_auth::NipFiMode::Shadow, 1),
        ] {
            let mut state = (*fixture).clone();
            let config = Arc::make_mut(&mut state.config);
            config.buzz_v1_enabled = true;
            config.nip_fi.mode = mode;
            config.nip_fi.communities = crate::nip_fi_config::NipFiCommunities::for_test(
                &format!("https://{host}"),
                &["https://issuer.test"],
            );
            state.nip_fi_verifier = Some(Arc::new(ScriptedVerifier::new(Ok(Some(
                Keys::generate().public_key(),
            )))));
            let recorder = metrics_util::debugging::DebuggingRecorder::new();
            let snapshotter = recorder.snapshotter();
            let _guard = metrics::set_default_local_recorder(&recorder);
            // An assertion the guard accepts, and no NIP-98 proof.
            let req = Request::get("/buzz/v1/me/sidebar")
                .header("host", &host)
                .header(buzz_auth::CLIENT_ATTACHED_HEADER, "Bearer a.b.c")
                .body(Body::empty())
                .unwrap();
            let response = crate::router::build_router(Arc::new(state))
                .oneshot(req)
                .await
                .unwrap();
            let got = response.status();
            let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap_or_default();
            let recorded: u64 = snapshotter
                .snapshot()
                .into_vec()
                .iter()
                .filter(|(key, ..)| key.key().name() == "buzz_nip_fi_shadow_total")
                .map(|(.., value)| match value {
                    metrics_util::debugging::DebugValue::Counter(n) => *n,
                    _ => 0,
                })
                .sum();
            assert_eq!(
                (got, &body["error"]["code"], recorded),
                (status, &json!(code), records),
                "seeded={seeded} {mode:?}"
            );
        }
    }
}

// Exercise the real signed HTTP ingest path, including deletion side effects,
// rather than directly tombstoning an event in the database.
async fn signed_sidebar_deletion(deletion_kind: u16) {
    let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .unwrap();
    let mut state = (*fixture).clone();
    let config = Arc::make_mut(&mut state.config);
    config.require_auth_token = true;
    config.require_relay_membership = true;
    config.buzz_v1_enabled = true;
    let state = Arc::new(state);
    let host = format!("bff-deletion-{}.local", uuid::Uuid::new_v4());
    let community = state
        .db
        .ensure_configured_community(&host)
        .await
        .unwrap()
        .id;
    let admin = Keys::generate();
    let author = Keys::generate();
    let reader = Keys::generate();
    for key in [&admin, &author, &reader] {
        state
            .db
            .add_relay_member(
                community,
                &key.public_key().to_hex(),
                "member",
                None,
                &nostr::Keys::generate(),
            )
            .await
            .map(|write| write.outcome)
            .unwrap();
    }
    let channel = state
        .db
        .create_channel(
            community,
            "deletion",
            buzz_db::channel::ChannelType::Stream,
            buzz_db::channel::ChannelVisibility::Open,
            None,
            &admin.public_key().to_bytes(),
            None,
        )
        .await
        .unwrap()
        .id;
    for key in [&author, &reader] {
        state
            .db
            .add_member(
                community,
                channel,
                &key.public_key().to_bytes(),
                buzz_db::channel::MemberRole::Member,
                None,
            )
            .await
            .unwrap();
    }
    // Addressed to the reader, so its mention count pins the exact number.
    let message = EventBuilder::new(Kind::Custom(9), "unread message to delete")
        .tags([
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::public_key(reader.public_key()),
        ])
        .sign_with_keys(&author)
        .unwrap();
    let mut tags = vec![Tag::parse(["e", &message.id.to_hex()]).unwrap()];
    let signer = if deletion_kind == 5 {
        &author
    } else {
        tags.push(Tag::parse(["h", &channel.to_string()]).unwrap());
        &admin
    };
    let deletion = EventBuilder::new(Kind::Custom(deletion_kind), "")
        .tags(tags)
        .sign_with_keys(signer)
        .unwrap();
    let path = format!("/buzz/v1/me/sidebar?channel_ids={channel}");
    start_before_everything(&state, community, &reader).await;
    for (event, key, count) in [(&message, &author, 1), (&deletion, signer, 0)] {
        let body = serde_json::to_vec(event).unwrap();
        let auth = proof(key, &host, "/events", "POST", Some(&body));
        // /events has a different response contract from the accessory helper.
        let response = crate::router::build_router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/events")
                    .header("host", &host)
                    .header("authorization", auth)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let result: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status, StatusCode::OK, "{result}");
        assert_eq!(result["accepted"], true, "{result}");
        assert_eq!(result["event_id"], event.id.to_hex(), "{result}");

        // This distinct member never writes a frontier. Reads alone must not
        // erase unread state; only the accepted signed deletion changes it.
        let auth = proof(&reader, &host, &path, "GET", None);
        let (status, sidebar) = request(state.clone(), &host, &path, "GET", Some(&auth), b"").await;
        assert_eq!(status, StatusCode::OK, "{sidebar}");
        let channels = sidebar["channels"].as_array().unwrap();
        assert_eq!(channels.len(), 1, "{sidebar}");
        assert_eq!(channels[0]["channel_id"], channel.to_string());
        assert_eq!(
            (&channels[0]["unread"], &channels[0]["mentions"]),
            (&json!(count == 1), &json!(count)),
            "kind {deletion_kind}, after kind {}: {sidebar}",
            event.kind.as_u16()
        );
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessory_signed_kind5_deletion_clears_another_readers_sidebar_count() {
    signed_sidebar_deletion(5).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessory_signed_kind9005_deletion_clears_another_readers_sidebar_count() {
    signed_sidebar_deletion(9005).await;
}

/// A reply for agents only earns no attention, end to end: signed messages
/// go in through `POST /events` (ingest, thread metadata, mentions and the
/// background writer), and the person reads `/buzz/v1` over HTTP. The thread
/// row moves to the quiet reply, and the quiet tag is no mention.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessory_a_reply_for_agents_only_earns_no_attention() {
    let f = Accessory::new().await;
    start_before_everything(&f.state, f.community, &f.actor).await;
    f.join(&f.other).await;
    let h = Tag::parse(["h", &f.channel.to_string()]).unwrap();
    let root = EventBuilder::new(Kind::Custom(9), "a question")
        .tag(h.clone())
        .sign_with_keys(&f.actor)
        .unwrap();
    f.publish(&root, &f.actor).await;
    // Replies from another member that answer the root and tag the person.
    let reply = |text: &str, quiet: bool| {
        let mut builder = EventBuilder::new(Kind::Custom(9), text)
            .tag(h.clone())
            .tag(Tag::parse(["e", &root.id.to_hex(), "", "reply"]).unwrap())
            .tag(Tag::public_key(f.actor.public_key()));
        if quiet {
            builder = builder.tag(Tag::parse(["audience", "agents"]).unwrap());
        }
        builder.sign_with_keys(&f.other).unwrap()
    };
    let answer = reply("an answer", false);
    f.publish(&answer, &f.other).await;
    f.publish(&reply("agent status", true), &f.other).await;

    let thread = |page: &Value| {
        page["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == root.id.to_hex())
            .cloned()
            .unwrap_or_else(|| panic!("thread row: {page}"))
    };
    let page = f.get("/buzz/v1/me/activity?kinds=thread").await;
    assert_eq!(thread(&page)["preview"]["text"], "agent status", "{page}");
    // The answer tagged me; the quiet reply did too, and is no mention.
    assert_eq!(page["totals"]["mention"], 1, "{page}");
    assert_eq!(f.unread_mentions().await, [answer.id.to_hex()]);
}

/// Pages continue from `next`, a `since` read returns what changed after its
/// marker, and the mention feed pages and narrows to unread, all through the
/// signed HTTP routes.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessory_cursors_markers_and_the_mention_feed_round_trip() {
    let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .unwrap();
    let mut state = (*fixture).clone();
    Arc::make_mut(&mut state.config).buzz_v1_enabled = true;
    buzz_db::activity::set_writer_enabled(true);
    let state = Arc::new(state);
    let host = format!("bff-pages-{}.local", uuid::Uuid::new_v4());
    let community = state
        .db
        .ensure_configured_community(&host)
        .await
        .unwrap()
        .id;
    let actor = Keys::generate();
    let other = Keys::generate();
    let mut channels = Vec::new();
    for name in ["first", "second", "third"] {
        let channel = state
            .db
            .create_channel(
                community,
                name,
                buzz_db::channel::ChannelType::Stream,
                buzz_db::channel::ChannelVisibility::Open,
                None,
                &actor.public_key().to_bytes(),
                None,
            )
            .await
            .unwrap()
            .id;
        channels.push(channel);
    }
    start_before_everything(&state, community, &actor).await;
    let base = nostr::Timestamp::now().as_secs() - 600;
    let mut offset = 0;
    let mut post = |channel: uuid::Uuid, tagged: bool| {
        offset += 1;
        let state = state.clone();
        let mut tags = vec![Tag::parse(["h", &channel.to_string()]).unwrap()];
        if tagged {
            tags.push(Tag::public_key(actor.public_key()));
        }
        let event = EventBuilder::new(Kind::Custom(9), "page")
            .tags(tags)
            .custom_created_at(nostr::Timestamp::from(base + offset))
            .sign_with_keys(&other)
            .unwrap();
        async move {
            state
                .db
                .insert_event(community, &event, Some(channel))
                .await
                .unwrap();
            buzz_db::insert_mentions(state.db.pool(), community, &event, Some(channel))
                .await
                .unwrap();
            event.id.to_hex()
        }
    };
    // One message per channel, oldest first, the last two tagging the actor.
    let mut tagged = Vec::new();
    for (i, &channel) in channels.iter().enumerate() {
        let id = post(channel, i > 0).await;
        if i > 0 {
            tagged.push(id);
        }
    }
    let get = |path: String| {
        let (state, host, auth) = (
            state.clone(),
            host.clone(),
            proof(&actor, &host, &path, "GET", None),
        );
        async move {
            let (status, body) = request(state, &host, &path, "GET", Some(&auth), b"").await;
            assert_eq!(status, StatusCode::OK, "{path}: {body}");
            body
        }
    };
    let ids = |body: &Value| -> Vec<String> {
        body["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap().to_owned())
            .collect()
    };
    let channel_ids: Vec<String> = channels.iter().rev().map(|c| c.to_string()).collect();

    let path = "/buzz/v1/me/sidebar?limit=2";
    let sidebar = get(path.to_owned()).await;
    assert_eq!(sidebar["channels"].as_array().unwrap().len(), 2);
    assert!(sidebar["next_cursor"].is_string());
    let (status, _) = request(
        state.clone(),
        &host,
        "/buzz/v1/me/activity",
        "GET",
        None,
        b"",
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Two pages of the list, newest first, joined by the next cursor.
    let first = get("/buzz/v1/me/activity?kinds=channel&limit=2".into()).await;
    assert_eq!(ids(&first), channel_ids[..2]);
    assert!(first["rows"][0].get("read_through").is_some());
    assert_eq!(first["rows"][0]["unread_from"], Value::Null);
    let next = first["next"].as_str().unwrap();
    let second = get(format!(
        "/buzz/v1/me/activity?kinds=channel&limit=2&before={next}"
    ))
    .await;
    assert_eq!(ids(&second), channel_ids[2..]);
    assert!(second["next"].is_null(), "{second}");
    assert!(second["totals"].is_null(), "only a first page has totals");

    // A `since` read returns the conversation that changed, now first, with
    // its new preview and fresh totals. (Rows changed within 30 seconds of
    // the marker may come again.)
    let marker = first["marker"].as_str().unwrap();
    let newest = post(channels[0], false).await;
    let since = get(format!("/buzz/v1/me/activity?kinds=channel&since={marker}")).await;
    assert_eq!(since["rows"][0]["id"], channels[0].to_string(), "{since}");
    assert_eq!(since["rows"][0]["preview"]["id"], newest, "{since}");
    assert_eq!(since["totals"]["channel"], 3, "{since}");
    assert_eq!(since["reset"], false, "{since}");
    assert!(since["marker"].is_string() && since["marker"] != first["marker"]);

    // The mention feed, one row a page, then unread only.
    let newest_first: Vec<String> = tagged.iter().rev().cloned().collect();
    let feed = get("/buzz/v1/me/mentions?limit=1".into()).await;
    assert_eq!(ids(&feed), newest_first[..1]);
    let next = feed["next"].as_str().unwrap();
    let rest = get(format!("/buzz/v1/me/mentions?limit=1&before={next}")).await;
    assert_eq!(ids(&rest), newest_first[1..]);
    let unread = get("/buzz/v1/me/mentions?unread=true".into()).await;
    assert_eq!(ids(&unread), newest_first);
    // A cursor of the full feed does not continue the unread one.
    let path = format!("/buzz/v1/me/mentions?unread=true&before={next}");
    let auth = proof(&actor, &host, &path, "GET", None);
    let (status, _) = request(state.clone(), &host, &path, "GET", Some(&auth), b"").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Marking the newest tagged channel read takes its mention off the unread feed.
    let write_path = "/buzz/v1/me/read-state";
    let body = serde_json::to_vec(&json!({"intents":[{"type":"mark_through",
        "target":{"channel_id":channels[2]},"message_id":tagged[1]}]}))
    .unwrap();
    let auth = proof(&actor, &host, write_path, "POST", Some(&body));
    let (status, result) =
        request(state.clone(), &host, write_path, "POST", Some(&auth), &body).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["outcomes"], json!([{"status":"applied"}]));
    assert_eq!(result["channels"][0]["unread"], false, "{result}");
    let unread = get("/buzz/v1/me/mentions?unread=true".into()).await;
    assert_eq!(ids(&unread), newest_first[1..]);
}

/// One person's open channel behind the /buzz/v1 router, with the writer
/// on, for the message intent and carryover round trips.
struct Accessory {
    state: Arc<crate::state::AppState>,
    host: String,
    community: buzz_core::CommunityId,
    channel: uuid::Uuid,
    actor: Keys,
    other: Keys,
    base: u64,
}

impl Accessory {
    async fn new() -> Self {
        let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .unwrap();
        let mut state = (*fixture).clone();
        let config = Arc::make_mut(&mut state.config);
        config.buzz_v1_enabled = true;
        config.buzz_v1_activity_write_enabled = true;
        buzz_db::activity::set_writer_enabled(true);
        let state = Arc::new(state);
        let host = format!("bff-message-{}.local", uuid::Uuid::new_v4());
        let community = state
            .db
            .ensure_configured_community(&host)
            .await
            .unwrap()
            .id;
        let actor = Keys::generate();
        let channel = state
            .db
            .create_channel(
                community,
                "messages",
                buzz_db::channel::ChannelType::Stream,
                buzz_db::channel::ChannelVisibility::Open,
                None,
                &actor.public_key().to_bytes(),
                None,
            )
            .await
            .unwrap()
            .id;
        Self {
            state,
            host,
            community,
            channel,
            actor,
            other: Keys::generate(),
            base: nostr::Timestamp::now().as_secs() - 600,
        }
    }

    /// Another member's message, `offset` seconds after the base, tagging
    /// the person when `tagged`. Its id.
    async fn post(&self, text: &str, offset: u64, tagged: bool) -> String {
        let mut tags = vec![Tag::parse(["h", &self.channel.to_string()]).unwrap()];
        if tagged {
            tags.push(Tag::public_key(self.actor.public_key()));
        }
        let event = EventBuilder::new(Kind::Custom(9), text)
            .tags(tags)
            .custom_created_at(nostr::Timestamp::from(self.base + offset))
            .sign_with_keys(&self.other)
            .unwrap();
        let db = &self.state.db;
        db.insert_event(self.community, &event, Some(self.channel))
            .await
            .unwrap();
        buzz_db::insert_mentions(db.pool(), self.community, &event, Some(self.channel))
            .await
            .unwrap();
        event.id.to_hex()
    }

    /// Make `key` a member of the channel.
    async fn join(&self, key: &Keys) {
        self.state
            .db
            .add_member(
                self.community,
                self.channel,
                &key.public_key().to_bytes(),
                buzz_db::channel::MemberRole::Member,
                None,
            )
            .await
            .unwrap();
    }

    /// Send a signed event through `POST /events`, as `key`, and wait for
    /// the background activity writer.
    async fn publish(&self, event: &nostr::Event, key: &Keys) {
        let body = serde_json::to_vec(event).unwrap();
        let auth = proof(key, &self.host, "/events", "POST", Some(&body));
        // /events has a different response contract from the accessory helper.
        let response = crate::router::build_router(self.state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/events")
                    .header("host", &self.host)
                    .header("authorization", auth)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let result: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status, StatusCode::OK, "{result}");
        assert_eq!(result["accepted"], true, "{result}");
        // The writer is process-wide, shared with other tests: this waits for
        // everything submitted so far, this event included.
        assert!(buzz_db::activity::flush_pending(std::time::Duration::from_secs(5)).await);
    }

    async fn get(&self, path: &str) -> Value {
        let auth = proof(&self.actor, &self.host, path, "GET", None);
        let (status, body) = request(
            self.state.clone(),
            &self.host,
            path,
            "GET",
            Some(&auth),
            b"",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        body
    }

    async fn write(&self, intents: Value) -> Value {
        let path = "/buzz/v1/me/read-state";
        let body = serde_json::to_vec(&json!({ "intents": intents })).unwrap();
        let auth = proof(&self.actor, &self.host, path, "POST", Some(&body));
        let (status, result) = request(
            self.state.clone(),
            &self.host,
            path,
            "POST",
            Some(&auth),
            &body,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{result}");
        result
    }

    async fn unread_mentions(&self) -> Vec<String> {
        self.get("/buzz/v1/me/mentions?unread=true").await["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap().to_owned())
            .collect()
    }
}

/// The NIP-RS carryover over the wire: it flags a conversation the floor
/// made read, names no message, and after a mark in the same batch changes
/// nothing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessory_the_carryover_round_trip() {
    let f = Accessory::new().await;
    let old = f.post("before the account", 1, false).await;
    let target = json!({ "channel_id": f.channel });
    let carry = json!({"type":"carry_unread","target":target});

    // The account starts now: what came before is read by the floor.
    let list = f.get("/buzz/v1/me/activity?kinds=channel").await;
    assert_eq!(list["rows"][0]["unread"], false, "{list}");
    assert!(f.unread_mentions().await.is_empty());

    // The carryover flags it, and a retry is harmless. It names no message.
    let result = f
        .write(json!([
            carry,
            carry,
            {"type":"carry_unread","target":target,"message_id":old}
        ]))
        .await;
    assert_eq!(
        result["outcomes"],
        json!([{"status":"applied"},{"status":"applied"},{"status":"invalid"}])
    );
    assert_eq!(result["rows"].as_array().unwrap().len(), 1, "{result}");
    assert_eq!(result["rows"][0]["unread"], true, "{result}");
    // A mark later in the same batch closes the carryover: the carry after
    // it is applied and changes nothing, and the row returned is the one
    // after all three.
    let result = f
        .write(json!([
            carry,
            {"type":"mark_through","target":target,"message_id":old},
            carry
        ]))
        .await;
    assert_eq!(
        result["outcomes"],
        json!([{"status":"applied"},{"status":"applied"},{"status":"applied"}])
    );
    assert_eq!(result["rows"].as_array().unwrap().len(), 1, "{result}");
    assert_eq!(result["rows"][0]["unread"], false, "{result}");
}

/// The intents a message names over the wire: a mention read with the
/// conversation, unread from a message, and read on its own.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn accessory_message_intents_round_trip() {
    let f = Accessory::new().await;
    // The account starts before the messages, so they are unread.
    f.get("/buzz/v1/me/activity?kinds=channel").await;
    let target = json!({ "channel_id": f.channel });

    // A mention, read with the conversation.
    let ping = f.post("for you", 2, true).await;
    let later = f.post("later", 3, false).await;
    assert_eq!(f.unread_mentions().await, [ping.as_str()]);
    let result = f
        .write(json!([
            {"type":"mark_through","target":target,"message_id":later}
        ]))
        .await;
    assert_eq!(result["outcomes"], json!([{"status":"applied"}]));
    assert!(f.unread_mentions().await.is_empty());
    // Mark unread from the mention: the conversation and the mention are
    // unread again.
    let result = f
        .write(json!([
            {"type":"mark_unread","target":target,"message_id":ping}
        ]))
        .await;
    assert_eq!(result["outcomes"], json!([{"status":"applied"}]));
    assert_eq!(result["rows"][0]["unread"], true, "{result}");
    assert_eq!(result["channels"][0]["channel_id"], f.channel.to_string());
    assert_eq!(f.unread_mentions().await, [ping.as_str()]);
    // Reading the mention on its own leaves the conversation unread.
    let result = f
        .write(json!([
            {"type":"mark_read","target":target,"message_id":ping}
        ]))
        .await;
    assert_eq!(result["outcomes"], json!([{"status":"applied"}]));
    assert_eq!(result["rows"][0]["unread"], true, "{result}");
    assert!(f.unread_mentions().await.is_empty());
    // mark_read names a message.
    let result = f.write(json!([{"type":"mark_read","target":target}])).await;
    assert_eq!(result["outcomes"], json!([{"status":"invalid"}]));
}
