use std::time::Duration;

use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use tokio::time::{sleep, timeout};

use super::*;

#[tokio::test]
#[ignore = "requires Postgres"]
async fn persona_release_holds_the_owner_set_lock_against_a_new_instance_key() {
    let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
        .await
        .unwrap();
    let db = Db::from_pool(pool.clone());
    let community = db
        .ensure_configured_community("release-writer.example")
        .await
        .unwrap()
        .id;
    let owner = Keys::generate();
    let now = Timestamp::now().as_secs();
    let sign = |kind, seconds, content, tags: &[&[&str]]| -> Event {
        EventBuilder::new(Kind::Custom(kind), content)
            .custom_created_at(Timestamp::from(seconds))
            .tags(
                tags.iter()
                    .map(|parts| Tag::parse(parts.iter().copied()).unwrap()),
            )
            .sign_with_keys(&owner)
            .unwrap()
    };
    let a = sign(
        30175,
        now,
        r#"{"origin_device_id":"local","origin_released":false}"#,
        &[&["d", "agent"]],
    );
    assert!(
        db.replace_parameterized_event(community, &a, "agent", None)
            .await
            .unwrap()
            .1
    );
    let r = sign(
        30175,
        now + 1,
        r#"{"origin_device_id":"local","origin_released":true}"#,
        &[
            &["d", "agent"],
            &["expected-revision", &a.id.to_hex()],
            &["release", "empty"],
        ],
    );
    let request = Release::parse(&r, None).unwrap();

    let mut releasing = db.begin_event_write_transaction(community).await.unwrap();
    let release_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(releasing.conn())
        .await
        .unwrap();
    assert!(matches!(
        release_inside(&db, &mut releasing, "agent", &request, true)
            .await
            .unwrap(),
        ReleaseOutcome::Inserted { .. },
    ));

    let key = Keys::generate().public_key().to_hex();
    let instance = sign(30177, now + 2, r#"{"persona_id":"agent"}"#, &[&["d", &key]]);
    let mut publishing = db.begin_event_write_transaction(community).await.unwrap();
    let publish_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(publishing.conn())
        .await
        .unwrap();
    assert_ne!(release_pid, publish_pid);
    let writer = async {
        let result = db
            .replace_parameterized_event_in_transaction(
                &mut publishing,
                &instance,
                &key,
                None,
                ParameterizedReplacePrecondition::Unconditional,
            )
            .await
            .unwrap();
        publishing.commit().await.unwrap();
        result
    };
    let release_when_waiting = async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT $1 = ANY(pg_blocking_pids($2))")
                .bind(release_pid)
                .bind(publish_pid)
                .fetch_one(&pool)
                .await
                .unwrap();
            if waiting {
                releasing.commit().await.unwrap();
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
    };
    let result = timeout(Duration::from_secs(10), async {
        tokio::pin!(writer, release_when_waiting);
        tokio::select! {
            _ = &mut writer => panic!("new instance bypassed the owner set lock"),
            () = &mut release_when_waiting => writer.await,
        }
    })
    .await
    .expect("instance writer waits behind release then commits");
    assert_eq!(result.status, ParameterizedReplaceStatus::Inserted);
    assert!(matches!(
        db.release_persona(community, "agent", &request, false)
            .await
            .unwrap(),
        ReleaseOutcome::Refused("conflict: instance-set"),
    ));
}
