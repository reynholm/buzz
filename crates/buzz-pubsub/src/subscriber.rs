//! Redis pub/sub subscriber — fans out messages to local WS connections via broadcast.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use tokio::sync::{broadcast, mpsc, oneshot, watch, Mutex, Notify};

use crate::keepalive::Keepalive;
use crate::topic::EventTopicKey;
use crate::{ChannelEvent, LinkState};

/// Operational loss channel shared only within this Redis trust domain. It
/// carries no event or tenant identity and is never forwarded to clients.
pub(crate) const SYNC_LOSS_CHANNEL: &str = "buzz:control:artifact-sync-loss";

/// Initial reconnect backoff (1 second).
const BACKOFF_INITIAL_SECS: u64 = 1;
/// Maximum reconnect backoff (30 seconds).
const BACKOFF_MAX_SECS: u64 = 30;

/// Local desired topic refcounts, keyed by fully scoped Redis topic.
pub(crate) type DesiredTopics = Arc<Mutex<HashMap<EventTopicKey, usize>>>;

/// Commands sent from relay subscription registration/removal to the Redis
/// pub/sub task.
#[derive(Debug)]
pub(crate) enum SubscriptionCommand {
    /// Ensure the topic is subscribed on the current Redis pub/sub connection.
    Subscribe(EventTopicKey),
    /// Unsubscribe only if the desired refcount is still zero when processed.
    UnsubscribeIfIdle(EventTopicKey),
    /// For a retained topic, subscribe if needed and report its link epoch.
    /// A released topic is answered with `None` without subscribing.
    Confirm(EventTopicKey, oneshot::Sender<Option<u64>>),
}

/// Record a possible loss of messages: the epoch advances, so every reader
/// that started on the old epoch can tell.
pub(crate) fn mark_loss(link: &watch::Sender<LinkState>, up: bool) {
    link.send_modify(|state| {
        state.epoch += 1;
        state.up = up;
    });
}

/// Runs a dynamically scoped subscriber and forwards events to broadcast.
///
/// The desired refcount map is the source of truth. On every reconnect, this
/// task snapshots topics with count > 0 and subscribes to those exact Redis
/// channels before processing messages.
pub(crate) async fn run_subscriber(
    redis_url: String,
    broadcast_tx: broadcast::Sender<ChannelEvent>,
    desired_topics: DesiredTopics,
    mut subscription_rx: mpsc::Receiver<SubscriptionCommand>,
    subscription_changed: Arc<Notify>,
    link: watch::Sender<LinkState>,
) {
    let mut backoff_secs = BACKOFF_INITIAL_SECS;

    loop {
        let result = connect_and_subscribe(
            &redis_url,
            &broadcast_tx,
            desired_topics.clone(),
            &mut subscription_rx,
            &subscription_changed,
            &link,
            Keepalive::DEFAULT,
        )
        .await;
        if link.borrow().up {
            // Messages published while the link is down are not replayed.
            mark_loss(&link, false);
        }
        match result {
            Ok(()) => {
                // Stream ended cleanly (Redis returned None). The connection was
                // established and ran successfully, so reset backoff to the initial
                // value — a brief Redis restart should reconnect quickly.
                backoff_secs = BACKOFF_INITIAL_SECS;
                tracing::warn!("Redis pub/sub stream ended (clean disconnect) — reconnecting in {backoff_secs}s");
            }
            Err(e) => {
                tracing::error!("Redis pub/sub error: {e} — reconnecting in {backoff_secs}s");
            }
        }

        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
        backoff_secs = (backoff_secs * 2).min(BACKOFF_MAX_SECS);

        tracing::info!("Attempting to reconnect to Redis pub/sub...");
    }
}

/// Establish a Redis pub/sub connection, subscribe to the current desired-topic
/// snapshot, and run the fan-out / command loop until the connection ends.
async fn connect_and_subscribe(
    redis_url: &str,
    broadcast_tx: &broadcast::Sender<ChannelEvent>,
    desired_topics: DesiredTopics,
    subscription_rx: &mut mpsc::Receiver<SubscriptionCommand>,
    subscription_changed: &Notify,
    link: &watch::Sender<LinkState>,
    keepalive: Keepalive,
) -> Result<(), redis::RedisError> {
    let (mut sink, mut stream) = keepalive.connect(redis_url).await?;
    let mut active_topics = HashSet::new();

    // Confirm the loss channel before advertising an up link or confirming
    // any event topic. A reader can never be live without loss coverage.
    keepalive.bounded(sink.subscribe(SYNC_LOSS_CHANNEL)).await?;

    let initial_topics: Vec<EventTopicKey> = {
        let desired = desired_topics.lock().await;
        desired
            .iter()
            .filter_map(|(topic, count)| (*count > 0).then_some(*topic))
            .collect()
    };

    for topic in initial_topics {
        let channel = topic.redis_channel();
        keepalive.bounded(sink.subscribe(&channel)).await?;
        active_topics.insert(channel);
    }

    tracing::info!(
        topic_count = active_topics.len(),
        "Redis pub/sub subscriber connected with dynamic scoped subscriptions"
    );
    mark_loss(link, true);

    let heartbeat = keepalive.heartbeat(sink.clone());
    tokio::pin!(heartbeat);
    loop {
        tokio::select! {
            err = &mut heartbeat => return Err(err),
            () = subscription_changed.notified() => {
                // Retains signal this besides their best-effort queue hint.
                // Re-read the source of truth so a hint lost to a full queue
                // cannot leave the live connection missing a topic.
                for topic in missing_desired_topics(&desired_topics, &active_topics).await {
                    let channel = topic.redis_channel();
                    keepalive.bounded(sink.subscribe(&channel)).await?;
                    active_topics.insert(channel);
                }
            }
            Some(command) = subscription_rx.recv() => {
                match command {
                    SubscriptionCommand::Subscribe(topic) => {
                        let channel = topic.redis_channel();
                        if active_topics.insert(channel.clone()) {
                            keepalive.bounded(sink.subscribe(&channel)).await?;
                        }
                    }
                    SubscriptionCommand::Confirm(topic, reply) => {
                        if desired_refcount(&desired_topics, topic).await == 0 {
                            let _ = reply.send(None);
                            continue;
                        }
                        let channel = topic.redis_channel();
                        if !active_topics.contains(&channel) {
                            keepalive.bounded(sink.subscribe(&channel)).await?;
                            active_topics.insert(channel);
                        }
                        let _ = reply.send(Some(link.borrow().epoch));
                    }
                    SubscriptionCommand::UnsubscribeIfIdle(topic) => {
                        if desired_refcount(&desired_topics, topic).await == 0 {
                            let channel = topic.redis_channel();
                            if active_topics.remove(&channel) {
                                keepalive.bounded(sink.unsubscribe(&channel)).await?;
                            }
                        }
                    }
                }
            }
            msg = stream.next() => {
                let Some(msg) = msg else {
                    // Stream returned None — Redis connection closed.
                    return Ok(());
                };

                let payload: String = match msg.get_payload() {
                    Ok(p) => p,
                    Err(e) => {
                        tracing::warn!("Failed to get pub/sub message payload: {e}");
                        mark_loss(link, true);
                        continue;
                    }
                };

                let channel_name = msg.get_channel_name();
                if channel_name == SYNC_LOSS_CHANNEL {
                    // Even an unfamiliar control payload means possible loss.
                    mark_loss(link, true);
                    continue;
                }
                let topic_key = match EventTopicKey::parse_redis_channel(channel_name) {
                    Ok(topic_key) => topic_key,
                    Err(_) => {
                        tracing::warn!("Received pub/sub message on unexpected channel: {channel_name}");
                        continue;
                    }
                };

                let (event, channel_id) =
                    match crate::addressed::decode_payload(topic_key.topic, &payload) {
                        Ok(decoded) => decoded,
                        Err(e) => {
                            tracing::warn!("Failed to deserialize event from pub/sub: {e}");
                            mark_loss(link, true);
                            continue;
                        }
                    };

                let channel_event = ChannelEvent {
                    community_id: topic_key.community_id,
                    topic: topic_key.topic,
                    channel_id,
                    event,
                };

                if let Err(_e) = broadcast_tx.send(channel_event) {
                    tracing::trace!(topic = %channel_name, "No broadcast receivers for topic — message dropped");
                }
            }
            else => {
                // Command channel closed and stream ended; let the reconnect loop retry.
                return Ok(());
            }
        }
    }
}

/// Retained topics the live connection has not subscribed yet.
pub(crate) async fn missing_desired_topics(
    desired_topics: &DesiredTopics,
    active_topics: &HashSet<String>,
) -> Vec<EventTopicKey> {
    desired_topics
        .lock()
        .await
        .iter()
        .filter_map(|(topic, count)| {
            (*count > 0 && !active_topics.contains(&topic.redis_channel())).then_some(*topic)
        })
        .collect()
}

async fn desired_refcount(desired_topics: &DesiredTopics, topic: EventTopicKey) -> usize {
    desired_topics
        .lock()
        .await
        .get(&topic)
        .copied()
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use buzz_core::{CommunityId, TenantContext};
    use uuid::Uuid;

    fn topic(id: u128) -> EventTopicKey {
        let ctx = TenantContext::resolved(CommunityId::from_uuid(Uuid::from_u128(id)), "test");
        EventTopicKey::from_context(&ctx, crate::EventTopic::Global)
    }

    // A fake Redis transport drives the production subscriber. Removing the
    // control subscription or epoch update makes this journey fail.
    #[tokio::test]
    async fn control_subscription_covers_ready_readers_and_never_forwards_events() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("redis://{}", listener.local_addr().unwrap());
        let subscriptions = Arc::new(Mutex::new(Vec::new()));
        let seen = subscriptions.clone();
        let (frames, mut incoming) = mpsc::channel::<Option<String>>(4);
        let peer = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (read, mut write) = socket.into_split();
            let mut read = BufReader::new(read);
            loop {
                tokio::select! {
                    frame = incoming.recv() => {
                        let Some(Some(frame)) = frame else { return; };
                        write.write_all(frame.as_bytes()).await.unwrap();
                    }
                    command = async {
                        let mut line = String::new();
                        read.read_line(&mut line).await.unwrap();
                        let count: usize = line.trim().strip_prefix('*').unwrap().parse().unwrap();
                        let mut args = Vec::new();
                        for _ in 0..count {
                            line.clear();
                            read.read_line(&mut line).await.unwrap();
                            let len: usize = line.trim().strip_prefix('$').unwrap().parse().unwrap();
                            let mut bytes = vec![0; len + 2];
                            read.read_exact(&mut bytes).await.unwrap();
                            args.push(String::from_utf8(bytes[..len].to_vec()).unwrap());
                        }
                        args
                    } => {
                        if command[0].eq_ignore_ascii_case("subscribe") {
                            seen.lock().await.push(command[1].clone());
                            let response = format!("*3\r\n$9\r\nsubscribe\r\n${}\r\n{}\r\n:1\r\n", command[1].len(), command[1]);
                            write.write_all(response.as_bytes()).await.unwrap();
                        } else {
                            write.write_all(b"+OK\r\n").await.unwrap();
                        }
                    }
                }
            }
        });
        let (broadcast, mut events) = broadcast::channel(4);
        let (commands, command_rx) = mpsc::channel(4);
        let link = watch::Sender::new(LinkState::default());
        let mut status = link.subscribe();
        let desired = DesiredTopics::default();
        let task = tokio::spawn(run_subscriber(
            url,
            broadcast,
            Arc::clone(&desired),
            command_rx,
            Arc::default(),
            link,
        ));
        tokio::time::timeout(Duration::from_secs(2), status.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(status.borrow_and_update().up);
        assert_eq!(
            *subscriptions.lock().await,
            ["buzz:control:artifact-sync-loss"]
        );
        desired.lock().await.insert(topic(1), 1);
        let (reply, confirmed) = oneshot::channel();
        commands
            .send(SubscriptionCommand::Confirm(topic(1), reply))
            .await
            .unwrap();
        let epoch = confirmed.await.unwrap();
        assert_eq!(epoch, Some(status.borrow().epoch));
        for (channel, payload) in [
            (
                "buzz:control:artifact-sync-loss".to_string(),
                "$6\r\nresync\r\n",
            ),
            (
                "buzz:control:artifact-sync-loss".to_string(),
                "$7\r\nunknown\r\n",
            ),
            ("buzz:control:artifact-sync-loss".to_string(), "*-1\r\n"),
            (topic(1).redis_channel(), "$3\r\nbad\r\n"),
        ] {
            let before = status.borrow_and_update().epoch;
            frames
                .send(Some(format!(
                    "*3\r\n$7\r\nmessage\r\n${}\r\n{}\r\n{}",
                    channel.len(),
                    channel,
                    payload
                )))
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), status.changed())
                .await
                .unwrap()
                .unwrap();
            assert!(status.borrow_and_update().epoch > before);
            assert!(
                events.try_recv().is_err(),
                "Control and undecodable entries must never become client events"
            );
        }
        frames.send(None).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), status.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(!status.borrow().up);
        peer.await.unwrap();
        task.abort();
    }

    #[tokio::test]
    async fn desired_refcount_returns_zero_for_absent_topic() {
        let desired = Arc::new(Mutex::new(HashMap::new()));
        assert_eq!(desired_refcount(&desired, topic(1)).await, 0);
    }

    #[tokio::test]
    async fn desired_refcount_reads_present_topic() {
        let desired = Arc::new(Mutex::new(HashMap::from([(topic(1), 3)])));
        assert_eq!(desired_refcount(&desired, topic(1)).await, 3);
    }

    mod keepalive {
        use std::sync::atomic::Ordering;
        use std::time::Duration;

        use super::*;
        use crate::keepalive::fake_redis::{FakeRedis, FAST};

        const BOUND: Duration = Duration::from_secs(2);

        #[tokio::test]
        async fn stalled_loss_control_subscription_keeps_link_down() {
            let fake = FakeRedis::start().await;
            fake.hold_subscribe.store(true, Ordering::SeqCst);
            let (tx, _rx) = broadcast::channel(8);
            let (_cmd_tx, mut cmd_rx) = mpsc::channel(8);
            let changed = Notify::new();
            let (link, link_rx) = watch::channel(LinkState::default());
            let error = tokio::time::timeout(
                BOUND,
                connect_and_subscribe(
                    &fake.url,
                    &tx,
                    DesiredTopics::default(),
                    &mut cmd_rx,
                    &changed,
                    &link,
                    FAST,
                ),
            )
            .await
            .expect("stalled control-channel SUBSCRIBE must end the connection")
            .unwrap_err();
            assert_eq!(error.kind(), redis::ErrorKind::Io);
            assert!(!link_rx.borrow().up, "an unconfirmed link must stay down");
            assert!(!link_rx.has_changed().expect("link still owned"));
            tokio::time::timeout(BOUND, fake.closed.notified())
                .await
                .expect("old socket must be closed");
        }

        #[tokio::test]
        async fn stalled_dynamic_confirm_is_not_confirmed_and_drops_socket() {
            let fake = FakeRedis::start().await;
            let (tx, _rx) = broadcast::channel(8);
            let desired = DesiredTopics::default();
            let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
            let changed = Notify::new();
            let (link, mut link_rx) = watch::channel(LinkState::default());
            let sub = connect_and_subscribe(
                &fake.url,
                &tx,
                Arc::clone(&desired),
                &mut cmd_rx,
                &changed,
                &link,
                FAST,
            );
            tokio::pin!(sub);

            let link_ready = async {
                assert!(link_rx.wait_for(|link| link.up).await.is_ok());
            };
            tokio::select! {
                () = link_ready => {}
                result = &mut sub => panic!("subscriber ended before setup: {result:?}"),
                () = tokio::time::sleep(BOUND) => panic!("subscriber never completed setup"),
            }
            desired.lock().await.insert(topic(1), 1);
            fake.hold_subscribe.store(true, Ordering::SeqCst);
            let (reply_tx, reply_rx) = oneshot::channel();
            cmd_tx
                .send(SubscriptionCommand::Confirm(topic(1), reply_tx))
                .await
                .unwrap();

            let err = tokio::time::timeout(BOUND, &mut sub)
                .await
                .expect("stalled SUBSCRIBE must end the connection")
                .unwrap_err();
            assert_eq!(err.kind(), redis::ErrorKind::Io);
            assert!(
                reply_rx.await.is_err(),
                "a stalled subscribe must not confirm"
            );
            tokio::time::timeout(BOUND, fake.closed.notified())
                .await
                .expect("old socket must be closed");
        }

        #[tokio::test]
        async fn confirmation_does_not_subscribe_after_the_last_release() {
            let fake = FakeRedis::start().await;
            let (tx, _rx) = broadcast::channel(8);
            let desired = DesiredTopics::default();
            let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
            let changed = Notify::new();
            let (link, mut link_rx) = watch::channel(LinkState::default());
            let subscriber =
                connect_and_subscribe(&fake.url, &tx, desired, &mut cmd_rx, &changed, &link, FAST);
            tokio::pin!(subscriber);
            // The initial control topic must be live before stalling later subscriptions.
            tokio::select! {
                ready = link_rx.wait_for(|state| state.up) => assert!(ready.is_ok()),
                result = &mut subscriber => panic!("subscriber ended during setup: {result:?}"),
                () = tokio::time::sleep(BOUND) => panic!("subscriber never completed setup"),
            }
            fake.hold_subscribe.store(true, Ordering::SeqCst);
            let (reply_tx, reply_rx) = oneshot::channel();
            cmd_tx
                .send(SubscriptionCommand::Confirm(topic(1), reply_tx))
                .await
                .unwrap();

            tokio::select! {
                answer = reply_rx => assert_eq!(answer, Ok(None)),
                result = &mut subscriber => panic!("unretained confirmation closed the link: {result:?}"),
                () = tokio::time::sleep(BOUND) => panic!("unretained confirmation did not answer"),
            }
        }

        #[tokio::test]
        async fn subscriber_drops_socket_when_pong_withheld() {
            let fake = FakeRedis::start().await;
            fake.hold_pong.store(true, Ordering::SeqCst);
            let (tx, _rx) = broadcast::channel(8);
            let (_cmd_tx, mut cmd_rx) = mpsc::channel(8);
            let changed = Notify::new();
            let (link, _link_rx) = watch::channel(LinkState::default());
            let err = tokio::time::timeout(
                BOUND,
                connect_and_subscribe(
                    &fake.url,
                    &tx,
                    DesiredTopics::default(),
                    &mut cmd_rx,
                    &changed,
                    &link,
                    FAST,
                ),
            )
            .await
            .expect("withheld PONG must end the connection")
            .unwrap_err();
            assert_eq!(err.kind(), redis::ErrorKind::Io);
            tokio::time::timeout(BOUND, fake.closed.notified())
                .await
                .expect("old socket must be closed");
        }
    }
}
