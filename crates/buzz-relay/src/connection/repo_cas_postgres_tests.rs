use std::{net::SocketAddr, sync::Arc, time::Duration};

use buzz_db::git_repo::AnnouncementOptions;
use futures_util::StreamExt;
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use serde_json::json;
use tokio::{net::TcpListener, time::timeout};

use super::persona_cas_postgres_tests::{connect, publish, receive, send, Socket};
use crate::api::bridge::{nip42_expected_relay_url, postgres_tests::bridge_handler_test_state};

const REPO: &str = "example-repo";

fn sign(owner: &Keys, kind: u16, at: u64, content: &str, tags: &[&[&str]]) -> Event {
    EventBuilder::new(Kind::Custom(kind), content)
        .custom_created_at(Timestamp::from(at))
        .tags(
            tags.iter()
                .map(|tag| Tag::parse(tag.iter().copied()).unwrap()),
        )
        .sign_with_keys(owner)
        .unwrap()
}

fn announcement(
    owner: &Keys,
    at: u64,
    channel: &str,
    expected: Option<&Event>,
    name: &str,
) -> Event {
    let identifier = ["d", REPO];
    let binding = ["buzz-channel", channel];
    let mut tags: Vec<&[&str]> = vec![&identifier, &binding];
    let revision;
    let expected_id;
    if let Some(event) = expected {
        expected_id = event.id.to_hex();
        revision = ["expected-revision", &expected_id];
        tags.push(&revision);
    }
    sign(owner, 30617, at, name, &tags)
}

async fn check(socket: &mut Socket, command: &str, event: &Event, accepted: bool, message: &str) {
    assert_eq!(
        publish(socket, command, event).await,
        json!(["OK", event.id.to_hex(), accepted, message])
    );
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn repo_cas_through_websocket_in_both_governance_modes() {
    for governance in [false, true] {
        exercise(governance).await;
    }
}

async fn exercise(governance: bool) {
    let mut state = bridge_handler_test_state()
        .await
        .expect("Postgres and Redis");
    Arc::make_mut(&mut Arc::make_mut(&mut state).config).git_governance_enabled = governance;
    let tenant = crate::handlers::group_state_postgres_tests::community(&state, "repo-cas").await;
    let community = tenant.community();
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
    let owner = Keys::generate();
    let create_channel = crate::handlers::group_state_postgres_tests::create_channel;
    let channel = create_channel(&state, &tenant, &owner, &[]).await;
    let other = create_channel(&state, &tenant, &owner, &[]).await;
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
    let nip42 = nip42_expected_relay_url(&state.config.relay_url, &tenant);
    let url = format!("ws://{addr}/");
    let mut first = connect(&url, tenant.host(), &nip42, &owner).await;
    let mut second = connect(&url, tenant.host(), &nip42, &owner).await;
    let mut observer = connect(&url, tenant.host(), &nip42, &owner).await;
    let now = Timestamp::now().as_secs() - 10;
    let a = if governance {
        sign(&owner, 30617, now - 920, "Old", &[&["d", REPO]])
    } else {
        announcement(&owner, now - 920, &channel.to_string(), None, "Old")
    };
    let final_channel = if governance { channel } else { other }.to_string();
    let b = announcement(&owner, now, &final_channel, Some(&a), "Updated");
    let live = |event: &Event| {
        let id = event.id;
        let db = state.db.clone();
        async move {
            db.get_event_by_id(community, id.as_bytes())
                .await
                .unwrap()
                .is_some()
        }
    };
    let repo = buzz_core::governance::RepoCoordinate {
        owner: owner.public_key().to_hex(),
        name: REPO.into(),
    };
    let pin = || async {
        state
            .db
            .git_repo_channel(community, &repo, None)
            .await
            .unwrap()
    };

    check(
        &mut first,
        "EVENT-CAS",
        &b,
        false,
        "conflict: revision-missing",
    )
    .await;
    assert!(state
        .db
        .repo_name_owner(community, REPO)
        .await
        .unwrap()
        .is_none());
    if governance {
        // Create the governed registration and ref state before the first bind.
        // No object store is needed to test an announcement replacement.
        let registered = state
            .db
            .store_git_repo_announcement(
                community,
                &a,
                REPO,
                AnnouncementOptions::unconditional(None, 10),
                crate::handlers::side_effects::initial_ref_state(
                    &state,
                    &tenant,
                    &owner.public_key(),
                    REPO,
                ),
            )
            .await
            .unwrap();
        assert!(registered.inserted() && registered.reserved);
    } else {
        assert!(
            state
                .db
                .replace_parameterized_event(community, &a, REPO, None)
                .await
                .unwrap()
                .1
        );
    }
    assert!(live(&a).await);

    let too_old = announcement(
        &owner,
        a.created_at.as_secs() + 1,
        &final_channel,
        Some(&a),
        "Stale timestamp",
    );
    let refused = publish(&mut first, "EVENT-CAS", &too_old).await;
    assert_eq!(refused[2], false, "{refused}");
    assert!(
        refused[3].as_str().unwrap().contains("timestamp"),
        "{refused}"
    );
    check(&mut first, "EVENT", &b, false, "invalid: expected-revision").await;
    let http = reqwest::Client::new()
        .post(format!("http://{addr}/events"))
        .header("host", tenant.host())
        .header("x-pubkey", owner.public_key().to_hex())
        .json(&b)
        .send()
        .await
        .unwrap();
    assert_eq!(http.status(), reqwest::StatusCode::BAD_REQUEST);
    assert!(http.text().await.unwrap().contains("expected-revision"));

    let expected_id = a.id.to_hex();
    let d = ["d", REPO];
    let revision = ["expected-revision", expected_id.as_str()];
    let malformed = ["expected-revision", expected_id.as_str(), "extra"];
    let uppercase_id = "A".repeat(64);
    let uppercase = ["expected-revision", uppercase_id.as_str()];
    let duplicate_d = ["d", "other"];
    for tags in [
        &[&d[..]][..],
        &[&d[..], &malformed][..],
        &[&d[..], &uppercase][..],
        &[&d[..], &revision, &revision][..],
    ] {
        let event = sign(&owner, 30617, now, "", tags);
        check(
            &mut first,
            "EVENT-CAS",
            &event,
            false,
            "invalid: expected-revision",
        )
        .await;
    }
    let duplicate = sign(&owner, 30617, now, "", &[&d, &duplicate_d, &revision]);
    let refused = publish(&mut first, "EVENT-CAS", &duplicate).await;
    assert_eq!(refused[2], false, "{refused}");
    assert!(refused[3].as_str().unwrap().contains("exactly one `d` tag"));

    if governance {
        let stale = announcement(&owner, now + 1, &other.to_string(), Some(&b), "Stale bind");
        check(
            &mut first,
            "EVENT-CAS",
            &stale,
            false,
            "conflict: revision-mismatch",
        )
        .await;
        assert!(live(&a).await && !live(&stale).await);
        assert_eq!(pin().await, None);
    }
    let outsider = Keys::generate();
    let mut unauthorized = connect(&url, tenant.host(), &nip42, &outsider).await;
    assert_eq!(publish(&mut unauthorized, "EVENT-CAS", &b).await[2], false);

    // Drop the writer before consuming its ACK, then verify from a fresh
    // connection that replaying the exact stored ID emits no second event.
    send(
        &mut observer,
        json!(["REQ", "updates", {"ids":[b.id.to_hex()]}]),
    )
    .await;
    receive(&mut observer, "EOSE").await;
    send(&mut first, json!(["EVENT-CAS", b])).await;
    assert_eq!(
        receive(&mut observer, "EVENT").await[2]["id"],
        b.id.to_hex()
    );
    drop(first);
    let mut first = connect(&url, tenant.host(), &nip42, &owner).await;
    check(
        &mut first,
        "EVENT-CAS",
        &b,
        true,
        "duplicate: already current",
    )
    .await;
    assert!(timeout(Duration::from_millis(150), observer.next())
        .await
        .is_err());
    assert!(live(&b).await && !live(&a).await);
    if governance {
        assert_eq!(pin().await, Some(channel));
        let move_pin = announcement(&owner, now + 1, &other.to_string(), Some(&b), "Wrong pin");
        let refused = publish(&mut first, "EVENT-CAS", &move_pin).await;
        assert_eq!(refused[2], false, "{refused}");
        assert!(refused[3]
            .as_str()
            .unwrap()
            .contains("repository is bound to channel"));
        assert!(live(&b).await && !live(&move_pin).await);
        assert_eq!(pin().await, Some(channel));
    }
    let superseded = announcement(&owner, now - 1, &final_channel, Some(&b), "Loses ordering");
    check(
        &mut first,
        "EVENT-CAS",
        &superseded,
        false,
        "conflict: superseded",
    )
    .await;
    assert!(live(&b).await && !live(&superseded).await);

    let left = announcement(&owner, now + 1, &final_channel, Some(&b), "Left");
    let right = announcement(&owner, now + 1, &final_channel, Some(&b), "Right");
    send(
        &mut observer,
        json!(["REQ", "race", {"ids":[left.id.to_hex(), right.id.to_hex()]}]),
    )
    .await;
    receive(&mut observer, "EOSE").await;
    let (l, r) = tokio::join!(
        publish(&mut first, "EVENT-CAS", &left),
        publish(&mut second, "EVENT-CAS", &right),
    );
    let winner = if l[2] == true { &left } else { &right };
    let loser = if l[2] == true {
        (&right, r)
    } else {
        (&left, l)
    };
    assert_eq!(loser.1[3], "conflict: revision-mismatch", "{}", loser.1);
    assert!(live(winner).await && !live(loser.0).await && !live(&b).await);
    assert_eq!(
        receive(&mut observer, "EVENT").await[2]["id"],
        winner.id.to_hex()
    );
    assert!(timeout(Duration::from_millis(150), observer.next())
        .await
        .is_err());

    let conditional = announcement(&owner, now + 2, &final_channel, Some(winner), "Conditional");
    let ordinary = announcement(&owner, now + 3, &final_channel, None, "Ordinary");
    let (cas, update) = tokio::join!(
        publish(&mut first, "EVENT-CAS", &conditional),
        publish(&mut second, "EVENT", &ordinary),
    );
    assert_eq!(update[2], true, "{update}");
    assert!(
        cas[2] == true || cas[3] == "conflict: revision-mismatch",
        "{cas}"
    );
    assert!(live(&ordinary).await && !live(&conditional).await && !live(winner).await);
    check(
        &mut first,
        "EVENT-CAS",
        &b,
        false,
        "conflict: revision-mismatch",
    )
    .await;

    let deletion = sign(
        &owner,
        5,
        now + 4,
        "",
        &[&["e", &ordinary.id.to_hex()], &["k", "30617"]],
    );
    assert_eq!(publish(&mut second, "EVENT", &deletion).await[2], true);
    let next = announcement(
        &owner,
        now + 5,
        &final_channel,
        Some(&ordinary),
        "After deletion",
    );
    check(
        &mut first,
        "EVENT-CAS",
        &next,
        false,
        "conflict: revision-missing",
    )
    .await;
    assert!(!live(&ordinary).await && !live(&next).await);
    server.abort();
}
