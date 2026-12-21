//! Exercise the authenticated WebSocket and bridge over isolated PostgreSQL.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use buzz_core::{persona_release::Release, CommunityId};
use buzz_db::persona_release::ReleaseOutcome;
use futures_util::StreamExt;
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::{net::TcpListener, task::JoinHandle, time::timeout};
use tokio_tungstenite::tungstenite::Message;

use super::persona_cas_postgres_tests::{connect, publish, receive, send, Socket};
use crate::api::bridge::{nip42_expected_relay_url, postgres_tests::bridge_handler_test_state};
use crate::state::AppState;

struct Fixture {
    state: Arc<AppState>,
    host: String,
    community: CommunityId,
    addr: SocketAddr,
    nip42: String,
    pool: sqlx::PgPool,
    server: JoinHandle<()>,
    owner: Keys,
}

impl Fixture {
    async fn new(enabled: bool) -> Self {
        let mut state = bridge_handler_test_state()
            .await
            .expect("Postgres and Redis");
        Arc::make_mut(&mut Arc::make_mut(&mut state).config).persona_release_enabled = enabled;
        let host = format!("release-{}.local", uuid::Uuid::new_v4().simple());
        let community = state
            .db
            .ensure_configured_community(&host)
            .await
            .unwrap()
            .id;
        state
            .db
            .maintain_partitions(
                1,
                buzz_db::partition::PartitionMaintenancePolicy {
                    create_enabled: true,
                    advance_enabled: false,
                },
            )
            .await
            .unwrap();
        let tenant = crate::tenant::bind_community(&state.db, &host)
            .await
            .unwrap();
        let nip42 = nip42_expected_relay_url(&state.config.relay_url, &tenant);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = crate::router::build_router(Arc::clone(&state));
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
            .await
            .unwrap();
        Self {
            state,
            host,
            community,
            addr,
            nip42,
            pool,
            server,
            owner: Keys::generate(),
        }
    }

    async fn connect(&self, reader: &Keys) -> Socket {
        connect(
            &format!("ws://{}/", self.addr),
            &self.host,
            &self.nip42,
            reader,
        )
        .await
    }

    fn sign(&self, kind: u16, created_at: u64, content: &str, tags: &[&[&str]]) -> Event {
        EventBuilder::new(Kind::Custom(kind), content)
            .custom_created_at(Timestamp::from(created_at))
            .tags(
                tags.iter()
                    .map(|parts| Tag::parse(parts.iter().copied()).unwrap()),
            )
            .sign_with_keys(&self.owner)
            .unwrap()
    }

    fn assignment(&self, slug: &str, created_at: u64) -> Event {
        self.sign(30175, created_at,
            r#"{"display_name":"Test","origin_device_id":"device","share_across_devices":false,"origin_released":false}"#,
            &[&["d", slug], &["shared", "true"]])
    }

    fn release(&self, slug: &str, created_at: u64, assignment: &Event, mode: &str) -> Event {
        self.sign(30175, created_at,
            r#"{"display_name":"Test","origin_device_id":"device","share_across_devices":false,"origin_released":true}"#,
            &[&["d", slug], &["shared", "true"], &["expected-revision", &assignment.id.to_hex()], &["release", mode]])
    }

    fn instance(&self, slug: &str, created_at: u64, assignment: Option<&Event>) -> Event {
        let key = Keys::generate().public_key().to_hex();
        let addr = format!("30175:{}:{slug}", self.owner.public_key().to_hex());
        let content = json!({"persona_id": slug, "name":"Instance"}).to_string();
        let d = ["d", key.as_str()];
        let mut tags: Vec<&[&str]> = vec![d.as_slice()];
        let digest;
        let coordinate;
        let binding;
        if let Some(assignment) = assignment {
            digest = hex::encode(Sha256::digest(assignment.id.as_bytes()));
            coordinate = ["a", addr.as_str()];
            binding = ["definition-revision-sha256", digest.as_str()];
            tags.extend([coordinate.as_slice(), binding.as_slice()]);
        }
        self.sign(30177, created_at, &content, &tags)
    }

    fn deletion(&self, created_at: u64, release: &Event, instance: &Event) -> Event {
        let key = buzz_db::event::extract_d_tag(instance).unwrap();
        let address = format!("30177:{}:{key}", self.owner.public_key().to_hex());
        self.sign(
            5,
            created_at,
            "",
            &[
                &["a", &address],
                &["expected-revision", &instance.id.to_hex()],
                &["release-revision", &release.id.to_hex()],
            ],
        )
    }

    async fn live(&self, event: &Event) -> bool {
        self.state
            .db
            .get_event_by_id(self.community, event.id.as_bytes())
            .await
            .unwrap()
            .is_some()
    }

    async fn http(&self, key: &Keys, path: &str, body: Value) -> reqwest::Response {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
            .post(format!("http://{}{path}", self.addr))
            .header("host", &self.host)
            .header("x-pubkey", key.public_key().to_hex())
            .json(&body)
            .send()
            .await
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn release(socket: &mut Socket, definition: &Event, deletion: Option<&Event>) -> Value {
    let frame = if let Some(deletion) = deletion {
        json!(["EVENT-RELEASE", definition, deletion])
    } else {
        json!(["EVENT-RELEASE", definition])
    };
    send(socket, frame).await;
    let response = receive(socket, "OK").await;
    assert_eq!(response[1], definition.id.to_hex());
    response
}

async fn close_sub(socket: &mut Socket, sub: &str) {
    send(socket, json!(["CLOSE", sub])).await;
    assert_eq!(receive(socket, "CLOSED").await, json!(["CLOSED", sub, ""]));
}

async fn check_history(socket: &mut Socket, sub: &str, filter: &Value, expected: &[String]) {
    send(socket, json!(["REQ", sub, filter])).await;
    let events = timeout(Duration::from_secs(5), async {
        let mut ids = Vec::new();
        loop {
            let message = socket.next().await.unwrap().unwrap();
            if let Message::Text(text) = message {
                let frame: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(frame[1], sub, "{frame}");
                match frame[0].as_str() {
                    Some("EVENT") => ids.push(frame[2]["id"].as_str().unwrap().to_owned()),
                    Some("EOSE") => return ids,
                    _ => panic!("unexpected frame {frame}"),
                }
            }
        }
    })
    .await
    .expect("history");
    assert_eq!(events, expected);
    close_sub(socket, sub).await;
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn persona_release_one_is_atomic_and_only_owner_reads_deletion() {
    let f = Fixture::new(true).await;
    let mut writer = f.connect(&f.owner).await;
    let mut owner = f.connect(&f.owner).await;
    let outsider = Keys::generate();
    let mut peer = f.connect(&outsider).await;
    let now = Timestamp::now().as_secs() - 5;
    let a = f.assignment("agent", now);
    let i = f.instance("agent", now + 1, Some(&a));
    let r = f.release("agent", now + 2, &a, "one");
    let d = f.deletion(now + 2, &r, &i);
    assert_eq!(publish(&mut writer, "EVENT", &a).await[2], true);
    assert_eq!(publish(&mut writer, "EVENT", &i).await[2], true);
    let filter = json!({"ids": [d.id.to_hex()], "kinds": [5]});
    for socket in [&mut owner, &mut peer] {
        send(socket, json!(["REQ", "live", filter])).await;
        receive(socket, "EOSE").await;
    }
    assert_eq!(
        release(&mut writer, &r, None).await[3],
        "invalid: release envelope"
    );
    send(&mut writer, json!(["EVENT-RELEASE", r, null])).await;
    assert_eq!(
        receive(&mut writer, "OK").await,
        json!([
            "OK",
            r.id.to_hex(),
            false,
            "invalid: release deletion event"
        ])
    );
    let too_early = f.deletion(now, &r, &i);
    assert_eq!(
        release(&mut writer, &r, Some(&too_early)).await[3],
        "conflict: instance-mismatch"
    );
    assert_eq!(
        release(&mut writer, &r, Some(&d)).await,
        json!(["OK", r.id.to_hex(), true, ""])
    );
    assert_eq!(receive(&mut owner, "EVENT").await[2]["id"], d.id.to_hex());
    assert!(timeout(Duration::from_millis(200), peer.next())
        .await
        .is_err());
    assert!(f.live(&r).await && f.live(&d).await);
    assert!(!f.live(&i).await && !f.live(&a).await);
    close_sub(&mut owner, "live").await;
    close_sub(&mut peer, "live").await;

    for filter in [
        filter,
        json!({"ids": [d.id.to_hex()]}),
        json!({"kinds": [5]}),
    ] {
        check_history(&mut owner, "history", &filter, &[d.id.to_hex()]).await;
        check_history(&mut peer, "history", &filter, &[]).await;
        for (socket, keys, total) in [(&mut owner, &f.owner, 1), (&mut peer, &outsider, 0)] {
            send(socket, json!(["COUNT", "count", filter])).await;
            assert_eq!(receive(socket, "COUNT").await[2]["count"], total);
            let query: Value = f
                .http(keys, "/query", json!([filter]))
                .await
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(
                query
                    .as_array()
                    .unwrap_or_else(|| query["events"].as_array().unwrap())
                    .len(),
                total
            );
            let count: Value = f
                .http(keys, "/count", json!([filter]))
                .await
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(count["count"], total);
        }
    }
    assert_eq!(
        release(&mut writer, &r, Some(&d)).await[3],
        "duplicate: already current"
    );

    // A later untagged 0.x publication makes the same release unsafe to confirm.
    let late = f.instance("agent", now + 3, None);
    assert_eq!(publish(&mut writer, "EVENT", &late).await[2], true);
    assert_eq!(
        release(&mut writer, &r, Some(&d)).await[3],
        "conflict: instance-set"
    );
    assert!(f.live(&late).await);
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn persona_release_default_off_reserves_components_on_both_transports() {
    let f = Fixture::new(false).await;
    let mut socket = f.connect(&f.owner).await;
    let now = Timestamp::now().as_secs() - 4;
    let a = f.assignment("agent", now);
    let i = f.instance("agent", now + 1, Some(&a));
    let r = f.release("agent", now + 2, &a, "one");
    let d = f.deletion(now + 2, &r, &i);
    assert_eq!(publish(&mut socket, "EVENT", &a).await[2], true);
    assert_eq!(publish(&mut socket, "EVENT", &i).await[2], true);
    assert_eq!(
        release(&mut socket, &r, Some(&d)).await[3],
        "restricted: EVENT-RELEASE is disabled"
    );
    for component in [&r, &d] {
        assert_eq!(publish(&mut socket, "EVENT", component).await[2], false);
        assert_eq!(publish(&mut socket, "EVENT-CAS", component).await[2], false);
        let response = f.http(&f.owner, "/events", json!(component)).await;
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        assert!(response
            .text()
            .await
            .unwrap()
            .contains("EVENT-RELEASE component"));
    }
    assert!(f.live(&a).await && f.live(&i).await);
    assert!(!f.live(&r).await && !f.live(&d).await);
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn persona_release_serializes_two_requests_and_late_legacy_instances() {
    let f = Fixture::new(true).await;
    let mut first = f.connect(&f.owner).await;
    let mut second = f.connect(&f.owner).await;
    let now = Timestamp::now().as_secs() - 5;
    let a = f.assignment("empty", now);
    let r1 = f.release("empty", now + 1, &a, "empty");
    let r2 = f.release("empty", now + 2, &a, "empty");
    assert_eq!(publish(&mut first, "EVENT", &a).await[2], true);
    let (left, right) = tokio::join!(
        release(&mut first, &r1, None),
        release(&mut second, &r2, None)
    );
    let (winner, loser, refusal) = if left[2] == true {
        (&r1, &r2, right)
    } else {
        assert_eq!(right[2], true, "{left} / {right}");
        (&r2, &r1, left)
    };
    assert_eq!(refusal[3], "conflict: revision-mismatch");
    assert!(f.live(winner).await && !f.live(loser).await);
    assert_eq!(
        release(&mut first, winner, None).await[3],
        "duplicate: already current"
    );

    let late = f.instance("empty", now + 3, None);
    assert_eq!(publish(&mut second, "EVENT", &late).await[2], true);
    assert_eq!(
        release(&mut first, winner, None).await[3],
        "conflict: instance-set"
    );
    let next = f.assignment("empty", now + 4);
    assert_eq!(publish(&mut second, "EVENT", &next).await[2], true);
    assert_eq!(
        release(&mut first, winner, None).await[3],
        "conflict: revision-mismatch"
    );
    assert!(f.live(&late).await && f.live(&next).await);
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn persona_release_preserves_records_with_unresolved_instance_links() {
    let f = Fixture::new(true).await;
    let mut writer = f.connect(&f.owner).await;
    let mut observer = f.connect(&f.owner).await;
    let now = Timestamp::now().as_secs() - 60;
    let key = Keys::generate().public_key().to_hex();
    let owner = f.owner.public_key().to_hex();
    let other_address = format!("30175:{owner}:other");
    let third_address = format!("30175:{owner}:third");
    let slots = [&["d", key.as_str()][..]];
    let other_instance = |time, digest: Option<&str>| {
        let address = ["a", &other_address];
        let mut tags = vec![slots[0], &address];
        let revision;
        if let Some(digest) = digest {
            revision = ["definition-revision-sha256", digest];
            tags.push(&revision);
        }
        f.sign(30177, time, r#"{"persona_id":"other"}"#, &tags)
    };
    let unclear = |time, digest: &str| {
        [
            f.sign(30177, time, r#"{"persona_id":"CodeReviewer"}"#, &slots),
            f.sign(
                30177,
                time + 1,
                r#"{"persona_id":"76fa1642-662e-4a60-8e2c-c03db3e09d3f"}"#,
                &slots,
            ),
            f.sign(
                30177,
                time + 2,
                r#"{"persona_id":"other"}"#,
                &[slots[0], &["a", &third_address]],
            ),
            other_instance(time + 3, Some(digest)),
        ]
    };

    let slug = "codereviewer";
    let other = f.assignment("other", now);
    assert_eq!(publish(&mut writer, "EVENT", &other).await[2], true);
    let other_digest = hex::encode(Sha256::digest(other.id.as_bytes()));
    for (offset, mode, control_digest) in [
        (0, "empty", None),
        (13, "empty", Some(other_digest.as_str())),
        (26, "one", None),
        (39, "one", Some(other_digest.as_str())),
    ] {
        let time = now + offset;
        let a = f.assignment(slug, time);
        let expected_digest = hex::encode(Sha256::digest(a.id.as_bytes()));
        let i = (mode == "one").then(|| f.instance(slug, time + 1, Some(&a)));
        let r = f.release(slug, time + 2, &a, mode);
        let d = i.as_ref().map(|i| f.deletion(time + 2, &r, i));
        assert_eq!(publish(&mut writer, "EVENT", &a).await[2], true);
        if let Some(i) = &i {
            assert_eq!(publish(&mut writer, "EVENT", i).await[2], true);
        }
        let mut ids = vec![r.id.to_hex()];
        if let Some(d) = &d {
            ids.push(d.id.to_hex());
        }
        send(&mut observer, json!(["REQ", "release", {"ids": ids}])).await;
        receive(&mut observer, "EOSE").await;

        for legacy in unclear(time + 2, &expected_digest) {
            assert_eq!(publish(&mut writer, "EVENT", &legacy).await[2], true);
            assert_eq!(
                release(&mut writer, &r, d.as_ref()).await,
                json!(["OK", r.id.to_hex(), false, "conflict: instance-set"])
            );
            assert!(f.live(&a).await && f.live(&legacy).await && !f.live(&r).await);
            if let (Some(i), Some(d)) = (&i, &d) {
                assert!(f.live(i).await && !f.live(d).await);
            }
        }
        assert!(timeout(Duration::from_millis(200), observer.next())
            .await
            .is_err());

        let control = other_instance(time + 6, control_digest);
        assert_eq!(publish(&mut writer, "EVENT", &control).await[2], true);
        assert_eq!(release(&mut writer, &r, d.as_ref()).await[2], true);
        let mut published = vec![receive(&mut observer, "EVENT").await[2]["id"].clone()];
        if d.is_some() {
            published.push(receive(&mut observer, "EVENT").await[2]["id"].clone());
        }
        assert!(ids.iter().all(|id| published.contains(&json!(id))));
        assert!(f.live(&control).await && f.live(&r).await && !f.live(&a).await);
        if let (Some(i), Some(d)) = (&i, &d) {
            assert!(!f.live(i).await && f.live(d).await);
        }
        assert_eq!(
            release(&mut writer, &r, d.as_ref()).await[3],
            "duplicate: already current"
        );

        for legacy in unclear(time + 7, &expected_digest) {
            assert_eq!(publish(&mut writer, "EVENT", &legacy).await[2], true);
            assert_eq!(
                release(&mut writer, &r, d.as_ref()).await,
                json!(["OK", r.id.to_hex(), false, "conflict: instance-set"])
            );
            assert!(f.live(&r).await && f.live(&legacy).await && !f.live(&a).await);
            if let (Some(i), Some(d)) = (&i, &d) {
                assert!(!f.live(i).await && f.live(d).await);
            }
        }
        assert!(timeout(Duration::from_millis(200), observer.next())
            .await
            .is_err());
        close_sub(&mut observer, "release").await;
        let cleared = other_instance(time + 11, None);
        assert_eq!(publish(&mut writer, "EVENT", &cleared).await[2], true);
    }
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn persona_release_refuses_changed_instance_and_rolls_back_on_instance_delete_failure() {
    let f = Fixture::new(true).await;
    let mut socket = f.connect(&f.owner).await;
    let now = Timestamp::now().as_secs() - 5;
    let a = f.assignment("agent", now);
    let i = f.instance("agent", now + 1, Some(&a));
    let r = f.release("agent", now + 3, &a, "one");
    let d = f.deletion(now + 3, &r, &i);
    assert_eq!(publish(&mut socket, "EVENT", &a).await[2], true);
    assert_eq!(publish(&mut socket, "EVENT", &i).await[2], true);
    let second_instance = f.instance("agent", now + 2, None);
    assert_eq!(
        publish(&mut socket, "EVENT", &second_instance).await[2],
        true
    );
    assert_eq!(
        release(&mut socket, &r, Some(&d)).await[3],
        "conflict: instance-set"
    );
    assert!(f.live(&a).await && f.live(&i).await && f.live(&second_instance).await);

    // Remove the extra fixture and inject a failure after R and D are
    // staged, at the exact instance deletion. The PostgreSQL lane isolates the database.
    sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(second_instance.id.as_bytes().as_slice())
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE events ADD CONSTRAINT persona_release_test_refusal CHECK (kind <> 30177 OR deleted_at IS NULL) NOT VALID")
        .execute(&f.pool).await.unwrap();
    let reply = release(&mut socket, &r, Some(&d)).await;
    assert_eq!(reply[2], false);
    assert_eq!(reply[3], "error: internal server error");
    assert!(f.live(&a).await && f.live(&i).await);
    assert!(!f.live(&d).await && !f.live(&r).await);
    sqlx::query("ALTER TABLE events DROP CONSTRAINT persona_release_test_refusal")
        .execute(&f.pool)
        .await
        .unwrap();

    let changed = EventBuilder::new(
        Kind::Custom(30177),
        r#"{"persona_id":"agent","name":"Edited"}"#,
    )
    .tags(i.tags.iter().cloned())
    .custom_created_at(Timestamp::from(now + 2))
    .sign_with_keys(&f.owner)
    .unwrap();
    assert_eq!(publish(&mut socket, "EVENT", &changed).await[2], true);
    assert_eq!(
        release(&mut socket, &r, Some(&d)).await[3],
        "conflict: instance-mismatch"
    );
    assert!(f.live(&a).await && f.live(&changed).await);
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn persona_release_replays_after_900_seconds_without_admitting_a_stale_write() {
    let f = Fixture::new(true).await;
    let mut writer = f.connect(&f.owner).await;
    let now = Timestamp::now().as_secs();
    let a = f.assignment("old", now - 919);
    let i = f.instance("old", now - 918, Some(&a));
    let r = f.release("old", now - 917, &a, "one");
    let d = f.deletion(now - 916, &r, &i);
    // Seed a release that passed admission in the past. The production writer
    // still enforces its 960-second storage floor; the live 900-second gate
    // below must refuse every stale attempt that would write.
    for event in [&a, &i] {
        let slug = buzz_db::event::extract_d_tag(event).unwrap();
        assert!(
            f.state
                .db
                .replace_parameterized_event(f.community, event, &slug, None)
                .await
                .unwrap()
                .1
        );
    }
    let reply = release(&mut writer, &r, Some(&d)).await;
    assert_eq!(reply[2], false);
    assert_eq!(
        reply[3],
        "invalid: event timestamp too far from server time"
    );
    let request = Release::parse(&r, Some(&d)).unwrap();
    assert!(matches!(
        f.state
            .db
            .release_persona(f.community, "old", &request, true)
            .await
            .unwrap(),
        ReleaseOutcome::Inserted { .. },
    ));
    assert_eq!(
        release(&mut writer, &r, Some(&d)).await[3],
        "duplicate: already current"
    );
    let next = f.assignment("old", now);
    assert_eq!(publish(&mut writer, "EVENT", &next).await[2], true);
    assert_eq!(
        release(&mut writer, &r, Some(&d)).await[3],
        "conflict: revision-mismatch"
    );
    assert!(f.live(&next).await);
}
