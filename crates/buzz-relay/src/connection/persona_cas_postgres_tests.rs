use std::{sync::Arc, time::Duration};

use futures_util::{SinkExt, StreamExt};
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use serde_json::{json, Value};
use tokio::{net::TcpListener, time::timeout};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Message},
    MaybeTlsStream, WebSocketStream,
};

use crate::api::bridge::{nip42_expected_relay_url, postgres_tests::bridge_handler_test_state};

pub(super) type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;
const DEADLINE: Duration = Duration::from_secs(5);

pub(super) async fn send(socket: &mut Socket, frame: Value) {
    socket
        .send(Message::Text(frame.to_string().into()))
        .await
        .unwrap();
}

pub(super) async fn receive(socket: &mut Socket, command: &str) -> Value {
    timeout(DEADLINE, async {
        loop {
            let frame = socket.next().await.expect("open socket").unwrap();
            if let Message::Text(text) = frame {
                let json: Value = serde_json::from_str(&text).unwrap();
                if json[0] == command {
                    return json;
                }
                assert_ne!(json[0], "NOTICE", "{json}");
                assert_ne!(json[0], "CLOSED", "{json}");
            }
        }
    })
    .await
    .expect("relay response")
}

pub(super) async fn connect(url: &str, host: &str, nip42_url: &str, owner: &Keys) -> Socket {
    let mut request = url.into_client_request().unwrap();
    request.headers_mut().insert("host", host.parse().unwrap());
    let (mut socket, _) = connect_async(request).await.unwrap();
    let challenge = receive(&mut socket, "AUTH").await;
    let auth = EventBuilder::new(Kind::Authentication, "")
        .tags([
            Tag::parse(["relay", nip42_url]).unwrap(),
            Tag::parse(["challenge", challenge[1].as_str().unwrap()]).unwrap(),
        ])
        .sign_with_keys(owner)
        .unwrap();
    send(&mut socket, json!(["AUTH", auth])).await;
    assert_eq!(receive(&mut socket, "OK").await[2], true);
    socket
}

pub(super) async fn publish(socket: &mut Socket, command: &str, event: &Event) -> Value {
    send(socket, json!([command, event])).await;
    let response = receive(socket, "OK").await;
    assert_eq!(response[1], event.id.to_hex());
    response
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn persona_cas_through_websocket_and_http() {
    let mut state = bridge_handler_test_state()
        .await
        .expect("Postgres and Redis");
    Arc::make_mut(&mut Arc::make_mut(&mut state).config).media_read_mode =
        crate::api::media_access::MediaReadMode::Shadow;
    let host = format!("persona-cas-{}.local", uuid::Uuid::new_v4());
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
    let nip42_url = nip42_expected_relay_url(&state.config.relay_url, &tenant);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = crate::router::build_router(Arc::clone(&state));
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });

    let owner = Keys::generate();
    let url = format!("ws://{addr}/");
    let mut first = connect(&url, &host, &nip42_url, &owner).await;
    let mut second = connect(&url, &host, &nip42_url, &owner).await;
    let mut observer = connect(&url, &host, &nip42_url, &owner).await;
    send(&mut observer, json!(["REQ", "personas", {"kinds": [30175, 30177], "authors": [owner.public_key().to_hex()]}])).await;
    receive(&mut observer, "EOSE").await;

    let time = Timestamp::now().as_secs() - 10;
    let event = |kind, slot, offset, content, mut tags: Vec<Tag>| {
        tags.push(Tag::parse(["d", slot]).unwrap());
        EventBuilder::new(Kind::Custom(kind), content)
            .custom_created_at(Timestamp::from(time + offset))
            .tags(tags)
            .sign_with_keys(&owner)
            .unwrap()
    };
    let persona = |slot, offset, content, tags| event(30175, slot, offset, content, tags);
    let ref_tag = |head: &Event| Tag::parse(["expected-revision", &head.id.to_hex()]).unwrap();
    let released = persona("agent", 0, "released", vec![]);
    let a = persona("agent", 1, "claimed A", vec![ref_tag(&released)]);
    let b = persona("agent", 1, "claimed B", vec![ref_tag(&released)]);

    assert_eq!(
        publish(&mut first, "EVENT-CAS", &a).await[3],
        "conflict: revision-missing",
    );
    assert_eq!(publish(&mut first, "EVENT", &released).await[2], true);
    assert_eq!(
        receive(&mut observer, "EVENT").await[2]["id"],
        released.id.to_hex()
    );
    assert_eq!(
        publish(&mut first, "EVENT", &a).await[3],
        "invalid: expected-revision"
    );

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/events"))
        .header("host", &host)
        .header("x-pubkey", owner.public_key().to_hex())
        .json(&a)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    assert!(response
        .text()
        .await
        .unwrap()
        .contains("invalid: expected-revision"));

    for invalid in [
        vec![],
        vec![Tag::parse(["expected-revision"]).unwrap()],
        vec![Tag::parse(["expected-revision", &"A".repeat(64)]).unwrap()],
        vec![Tag::parse(["expected-revision", &"z".repeat(64)]).unwrap()],
        vec![Tag::parse(["expected-revision", &"1".repeat(63)]).unwrap()],
        vec![Tag::parse(["expected-revision", &released.id.to_hex(), "extra"]).unwrap()],
        vec![ref_tag(&released), ref_tag(&released)],
    ] {
        let malformed = persona("agent", 1, "bad revision", invalid);
        assert_eq!(
            publish(&mut first, "EVENT-CAS", &malformed).await[3],
            "invalid: expected-revision"
        );
    }

    let (result_a, result_b) = tokio::join!(
        publish(&mut first, "EVENT-CAS", &a),
        publish(&mut second, "EVENT-CAS", &b),
    );
    let (winner, loser) = if result_a[2] == true {
        assert_eq!(result_a[3], "");
        assert_eq!(result_b[2], false);
        assert_eq!(result_b[3], "conflict: revision-mismatch");
        (&a, &b)
    } else {
        assert_eq!(result_b[2], true);
        assert_eq!(result_b[3], "");
        assert_eq!(result_a[3], "conflict: revision-mismatch");
        (&b, &a)
    };
    assert_eq!(
        receive(&mut observer, "EVENT").await[2]["id"],
        winner.id.to_hex()
    );

    // Reconnect as after losing the first acknowledgement.
    first.close(None).await.unwrap();
    let mut first = connect(&url, &host, &nip42_url, &owner).await;
    let replay = publish(&mut first, "EVENT-CAS", winner).await;
    assert_eq!(replay[2], true);
    assert_eq!(replay[3], "duplicate: already current");

    let stale_avatar = "b".repeat(64);
    let stale_content = json!({ "avatar_url": format!("/media/{stale_avatar}.jpg") }).to_string();
    let stale = persona("agent", 0, &stale_content, vec![ref_tag(winner)]);
    assert_eq!(
        publish(&mut first, "EVENT-CAS", &stale).await[3],
        "conflict: superseded"
    );

    // Create a deleted ID capable of beating the live head by timestamp.
    // Seed it through the ordinary append primitive to isolate the zero-row
    // insert case; publishing it normally would supersede the fixture head.
    let deleted = persona("agent", 2, "deleted", vec![ref_tag(winner)]);
    assert!(
        state
            .db
            .insert_event(community, &deleted, None)
            .await
            .unwrap()
            .1
    );
    let db = sqlx::PgPool::connect(&crate::test_support::database_url())
        .await
        .unwrap();
    sqlx::query("UPDATE events SET deleted_at = NOW() WHERE community_id = $1 AND id = $2")
        .bind(community.as_uuid())
        .bind(deleted.id.as_bytes().as_slice())
        .execute(&db)
        .await
        .unwrap();
    let rejected = publish(&mut second, "EVENT-CAS", &deleted).await;
    assert_eq!(rejected[2], false);
    assert_eq!(rejected[3], "conflict: superseded");

    let ids: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT id FROM events WHERE community_id = $1 AND kind = 30175 AND deleted_at IS NULL",
    )
    .bind(community.as_uuid())
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(ids, vec![winner.id.as_bytes().to_vec()]);
    let loser_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM events WHERE community_id = $1 AND id = $2")
            .bind(community.as_uuid())
            .bind(loser.id.as_bytes().as_slice())
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(loser_rows, 0);
    let stale_media_publication: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM media_publications WHERE community_id = $1 AND sha256 = $2)",
    )
    .bind(community.as_uuid())
    .bind(stale_avatar)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(!stale_media_publication);

    let legacy = persona("agent", 3, "unconditional replacement", vec![]);
    assert_eq!(publish(&mut second, "EVENT", &legacy).await[2], true);
    // If a failed or idempotent write fanned out, it arrives ahead of the
    // next accepted publication on this subscription.
    assert_eq!(
        receive(&mut observer, "EVENT").await[2]["id"],
        legacy.id.to_hex()
    );
    let late_instance = event(30177, "late-instance", 4, "late instance", vec![]);
    assert_eq!(
        publish(&mut first, "EVENT-CAS", &late_instance).await[3],
        "invalid: EVENT-CAS requires kind 30175 or 30617"
    );
    assert_eq!(publish(&mut first, "EVENT", &late_instance).await[2], true);
    assert_eq!(
        receive(&mut observer, "EVENT").await[2]["id"],
        late_instance.id.to_hex()
    );
    let retry = publish(&mut first, "EVENT-CAS", winner).await;
    assert_eq!(retry[2], false);
    assert_eq!(retry[3], "conflict: revision-mismatch");

    send(
        &mut observer,
        json!(["REQ", "current", {"kinds": [30175], "authors": [owner.public_key().to_hex()]}]),
    )
    .await;
    let current = receive(&mut observer, "EVENT").await;
    assert_eq!(current[1], "current");
    assert_eq!(current[2]["id"], legacy.id.to_hex());
    server.abort();
}
