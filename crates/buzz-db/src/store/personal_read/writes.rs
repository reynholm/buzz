use super::model::*;
use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::{observability, AdmittedTx, Db, Result};

pub(super) fn event_id(value: &str) -> Option<Vec<u8>> {
    parse_event_id(value).map(|id| id.to_vec())
}

/// `carry_unread` intents ignored because the person's carryover had already
/// closed. Each one is a scope that NIP-RS showed unread and the relay does
/// not: a client that let another intent ahead of its carryover, a late
/// retry, or a second device upgrading after the first.
const CARRY_AFTER_CLOSE: &str = "buzz_db_activity_carry_unread_after_close_total";

/// An intent's ids, decoded before any database work: a malformed one is
/// `invalid`, never `blocked`, and takes no lock.
pub(super) struct Operands {
    /// The thread root, empty for a channel timeline.
    root: Vec<u8>,
    /// What the intent changes.
    op: Op,
}

/// An intent's change, with the message it names, if it names one.
enum Op {
    At(At),
    Unread,
    Carry,
    /// The stored state: `set_state`'s, or `set_follow`'s.
    State(&'static str),
}

/// An intent that names a message: what it does, and the message's id.
struct At {
    what: AtMessage,
    id: [u8; 32],
}

/// What an intent that names a message does with it.
#[derive(Clone, Copy)]
enum AtMessage {
    /// `mark_through`.
    Through,
    /// `mark_read`.
    Read,
    /// `mark_unread` with a `message_id`.
    UnreadFrom,
}

pub(super) fn operands(intent: &ReadIntent) -> Option<Operands> {
    let root = match &intent.target().root_id {
        Some(root) => parse_event_id(root)?.to_vec(),
        None => Vec::new(),
    };
    let at = |what, id: &str| {
        Some(Op::At(At {
            what,
            id: parse_event_id(id)?,
        }))
    };
    let op = match intent {
        ReadIntent::MarkThrough { message_id, .. } => at(AtMessage::Through, message_id)?,
        ReadIntent::MarkRead { message_id, .. } => at(AtMessage::Read, message_id)?,
        ReadIntent::MarkUnread {
            message_id: Some(message_id),
            ..
        } => at(AtMessage::UnreadFrom, message_id)?,
        ReadIntent::MarkUnread {
            message_id: None, ..
        } => Op::Unread,
        ReadIntent::CarryUnread { .. } => Op::Carry,
        ReadIntent::SetState { state, .. } => Op::State(state.as_str()),
        // A follow is a thread's: a channel timeline has none.
        ReadIntent::SetFollow { target, .. } if target.root_id.is_none() => return None,
        ReadIntent::SetFollow { follow, .. } => Op::State(follow.stored()),
    };
    Some(Operands { root, op })
}

pub(crate) async fn deadlines(conn: &mut PgConnection) -> Result<()> {
    sqlx::query("SET LOCAL statement_timeout = '2000ms'")
        .execute(&mut *conn)
        .await?;
    sqlx::query("SET LOCAL lock_timeout = '500ms'")
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Take the person's account row, starting the account if this is their
/// first personal write. Returns the next value of their change counter and
/// whether their NIP-RS carryover is still open: they have made no mark or
/// unread here, and a `set_state` or `set_follow` of any kind leaves it open.
/// Holding the row serializes the person's own writes, never shared
/// conversation rows, so counter order is commit order.
async fn lock_account(
    tx: &mut AdmittedTx,
    community: CommunityId,
    actor: &[u8],
) -> Result<(i64, bool)> {
    Ok(sqlx::query_as(
        "INSERT INTO personal_read_accounts AS a (community_id,actor,started_at,seq)
         VALUES ($1,$2,now(),1)
         ON CONFLICT (community_id,actor) DO UPDATE
         SET started_at=COALESCE(a.started_at, now()), seq=a.seq+1
         RETURNING seq, carry_closed_at IS NULL",
    )
    .bind(community.as_uuid())
    .bind(actor)
    .fetch_one(tx.conn())
    .await?)
}

/// Resource access is independent of roster membership. Do not row-lock shared
/// conversation tables: private progress must not serialize legacy ingest or
/// deletion. A racing revoke hides projections; it need not erase private intent.
async fn access(
    conn: &mut PgConnection,
    community: CommunityId,
    actor: &[u8],
    channel: Uuid,
) -> Result<bool> {
    let visibility: Option<String> = sqlx::query_scalar(
        "SELECT visibility::text FROM channels
         WHERE community_id=$1 AND id=$2 AND deleted_at IS NULL",
    )
    .bind(community.as_uuid())
    .bind(channel)
    .fetch_optional(&mut *conn)
    .await?;
    match visibility.as_deref() {
        None => Ok(false),
        Some("open") => Ok(true),
        Some(_) => Ok(sqlx::query_scalar::<_, Vec<u8>>(
            "SELECT pubkey FROM channel_members WHERE community_id=$1 AND channel_id=$2
             AND pubkey=$3 AND removed_at IS NULL",
        )
        .bind(community.as_uuid())
        .bind(channel)
        .bind(actor)
        .fetch_optional(&mut *conn)
        .await?
        .is_some()),
    }
}

struct Message {
    id: Vec<u8>,
    received_at: DateTime<Utc>,
    root: Option<Vec<u8>>,
    /// A depth-1 reply broadcast to the channel: part of both timelines.
    broadcast: bool,
}

/// A channel event and its canonical ancestry. `kinds` bounds the lookup: an
/// anchor must be a kind that can be unread; a thread root need not be.
async fn message(
    conn: &mut PgConnection,
    community: CommunityId,
    channel: Uuid,
    id: &[u8],
    kinds: Option<&[i32]>,
) -> Result<Option<Message>> {
    let row = sqlx::query(
        "SELECT e.id, e.received_at, e.tags, tm.root_event_id,
             COALESCE(tm.depth = 1 AND tm.broadcast, false) AS broadcast
         FROM events e LEFT JOIN thread_metadata tm ON tm.community_id=e.community_id
             AND tm.event_created_at=e.created_at AND tm.event_id=e.id AND tm.channel_id=e.channel_id
         WHERE e.community_id=$1 AND e.channel_id=$2 AND e.id=$3
             AND ($4::int4[] IS NULL OR e.kind=ANY($4))
         LIMIT 1",
    ).bind(community.as_uuid()).bind(channel).bind(id).bind(kinds).fetch_optional(&mut *conn).await?;
    row.map(|row| {
        let received_at: DateTime<Utc> = row.try_get("received_at")?;
        let id: Vec<u8> = row.try_get("id")?;
        let root: Option<Vec<u8>> = row.try_get("root_event_id")?;
        let tags: serde_json::Value = row.try_get("tags")?;
        let tags: Vec<Vec<String>> = serde_json::from_value(tags)
            .map_err(|_| crate::DbError::InvalidData("invalid message tags".into()))?;
        let markers =
            buzz_core::nip10::parse_thread_markers_from_parts(tags.iter().map(Vec::as_slice));
        if markers.resolve().is_some() && root.is_none() {
            return Err(crate::DbError::InvalidData(
                "unresolved message ancestry".into(),
            ));
        }
        Ok(Message {
            id,
            received_at,
            root,
            broadcast: row.try_get("broadcast")?,
        })
    })
    .transpose()
}

/// Whose write this is, and what `lock_account` read for it.
#[derive(Clone, Copy)]
struct Account<'a> {
    community: CommunityId,
    actor: &'a [u8],
    /// The value of their change counter this write takes.
    seq: i64,
    /// Whether their NIP-RS carryover is still open.
    carry_open: bool,
}

/// What an intent changes: a channel's timeline, or one thread of it (`root`
/// is empty for the timeline).
#[derive(Clone, Copy)]
struct Context<'a> {
    channel: Uuid,
    root: &'a [u8],
}

impl Context<'_> {
    /// Whether the message is one of the context's own: a channel's
    /// top-level message or broadcast reply, or a thread's root or reply.
    fn holds(&self, msg: &Message) -> bool {
        let root = self.root;
        if root.is_empty() {
            let is_reply = msg.root.as_ref().is_some_and(|r| r != &msg.id);
            return !is_reply || msg.broadcast;
        }
        msg.id == root || msg.root.as_deref() == Some(root)
    }
}

/// Whether the person may change the context: a channel they can access, and
/// for a thread, a root of that channel.
async fn valid_target(
    conn: &mut PgConnection,
    account: Account<'_>,
    context: Context<'_>,
) -> Result<bool> {
    let Account {
        community, actor, ..
    } = account;
    let Context { channel, root } = context;
    if !access(conn, community, actor, channel).await? {
        return Ok(false);
    }
    if !root.is_empty() {
        // Deleted roots still own living replies, and so do roots of a kind
        // that is never unread itself (a diff). Validate actual ancestry, not
        // absence of metadata: a missing index row is not a top-level proof.
        let Some(msg) = message(conn, community, channel, root, None).await? else {
            return Ok(false);
        };
        if msg.root.as_ref().is_some_and(|r| r != &msg.id) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether the intent unfollows a thread in a DM. An unfollow is stored as a
/// mute, and a DM always gets through: NIP-RS says an unfollow does not
/// suppress DMs. Checked after access, so it tells no one without access that
/// a channel is a DM.
async fn unfollows_a_dm(
    conn: &mut PgConnection,
    community: CommunityId,
    intent: &ReadIntent,
) -> Result<bool> {
    let ReadIntent::SetFollow {
        target,
        follow: Follow::Unfollowed,
    } = intent
    else {
        return Ok(false);
    };
    Ok(sqlx::query_scalar::<_, bool>(
        "SELECT channel_type::text = 'dm' FROM channels WHERE community_id=$1 AND id=$2",
    )
    .bind(community.as_uuid())
    .bind(target.channel_id)
    .fetch_optional(&mut *conn)
    .await?
    .unwrap_or(false))
}

/// Wrap an upsert of a person's frontier row, keyed by `$1`..`$4`, so the
/// statement returns whether the row's read state changed, not only its
/// counter stamp. `prev` is the row as the statement found it; a new row
/// counts as a change.
macro_rules! frontier_upsert {
    ($upsert:literal) => {
        // scope-lint: manual: `prev` filters community_id = $1 and each upsert writes it
        concat!(
            "WITH prev AS (
                SELECT through_timestamp, through_message_id, marked_unread, state
                FROM personal_read_frontiers
                WHERE community_id=$1 AND actor=$2 AND channel_id=$3 AND root_id=$4),
             written AS (",
            $upsert,
            " RETURNING through_timestamp, through_message_id, marked_unread, state)
             SELECT NOT EXISTS (SELECT 1 FROM prev) OR EXISTS (
                SELECT 1 FROM prev, written
                WHERE (prev.through_timestamp, prev.through_message_id,
                       prev.marked_unread, prev.state)
                   IS DISTINCT FROM (written.through_timestamp, written.through_message_id,
                       written.marked_unread, written.state))"
        )
    };
}

/// What an applied intent does to the context's row.
enum Change<'a> {
    /// Advance through a message and clear a manual unread.
    Through(&'a Message),
    Unread,
    State(&'static str),
    /// Stamp the row with the counter only, so `since` reports a change
    /// made beside it (a mention read on its own).
    Touch,
}

/// Write the person's row for a context, stamped with their counter. A read
/// position only advances: the anchor follows the greatest arrival, and an
/// equal arrival keeps the existing anchor. Whether the row's read state
/// changed: the counter is stamped either way, so `since` repeats the row.
///
/// A follow fills a missing engagement time with the epoch and keeps a real
/// one. A relay older than follows computes a thread's unread from
/// `engaged_at` alone, and a NULL there makes that unread NULL, which fails its
/// whole read; the epoch makes it false. This relay ignores `engaged_at` for a
/// followed thread, and the epoch is past every horizon, so nothing else reads
/// it differently from NULL.
async fn write(
    tx: &mut AdmittedTx,
    account: Account<'_>,
    context: Context<'_>,
    change: Change<'_>,
) -> Result<bool> {
    let (through, unread, state) = match change {
        Change::Through(msg) => (Some(msg), Some(false), None),
        Change::Unread => (None, Some(true), None),
        Change::State(state) => (None, None, Some(state)),
        Change::Touch => (None, None, None),
    };
    // scope-lint: manual: frontier_upsert's `prev` and the upsert both bind community_id = $1
    sqlx::query_scalar(frontier_upsert!(
        "INSERT INTO personal_read_frontiers AS f
         (community_id, actor, channel_id, root_id, through_timestamp, through_message_id,
            marked_unread, state, seq, engaged_at)
         VALUES ($1,$2,$3,$4,COALESCE($5,'epoch'::timestamptz),$6,COALESCE($7,false),COALESCE($8,'default'),$9,
            CASE WHEN $8 = 'followed' THEN 'epoch'::timestamptz END)
         ON CONFLICT (community_id, actor, channel_id, root_id) DO UPDATE
         SET through_message_id=CASE
                WHEN EXCLUDED.through_timestamp > COALESCE(f.through_timestamp,'-infinity')
                THEN EXCLUDED.through_message_id ELSE f.through_message_id END,
            through_timestamp=GREATEST(f.through_timestamp, EXCLUDED.through_timestamp),
            marked_unread=COALESCE($7, f.marked_unread),
            state=COALESCE($8, f.state),
            engaged_at=COALESCE(f.engaged_at, EXCLUDED.engaged_at),
            seq=EXCLUDED.seq"
    ))
    .bind(account.community.as_uuid())
    .bind(account.actor)
    .bind(context.channel)
    .bind(context.root)
    .bind(through.map(|msg| msg.received_at))
    .bind(through.map(|msg| msg.id.as_slice()))
    .bind(unread)
    .bind(state)
    .bind(account.seq)
    .fetch_one(tx.conn())
    .await
    .map_err(Into::into)
}

/// "Mark unread from here": the read position moves back to the instant
/// before the message's arrival, and the context is flagged unread. It only
/// moves back, so nothing before the message is read by it: a position
/// already earlier, or never set, stays as it is. Messages that share its
/// arrival stamp are unread with it, as they are read with it. Mentions read
/// on their own from that message on are unread again. A position it moves
/// back records the message and that position (`unread_from_message_id`,
/// `unread_from_at`): where every device draws the "New messages" line. They
/// are not cleared: a read shows the message only while the position is still
/// that one, with no anchor (`through_message_id`), so any later move, by any
/// relay build, hides it. Whether the row or any mention changed: the line
/// moves only with the position, which the row comparison sees.
async fn before(
    tx: &mut AdmittedTx,
    account: Account<'_>,
    context: Context<'_>,
    msg: &Message,
) -> Result<bool> {
    let position = msg.received_at - chrono::Duration::microseconds(1);
    // scope-lint: manual: frontier_upsert's `prev` and the upsert both bind community_id = $1
    let row_changed: bool = sqlx::query_scalar(frontier_upsert!(
        "INSERT INTO personal_read_frontiers AS f
         (community_id, actor, channel_id, root_id, through_timestamp, through_message_id,
            marked_unread, seq)
         VALUES ($1,$2,$3,$4,'epoch'::timestamptz,NULL,true,$6)
         ON CONFLICT (community_id, actor, channel_id, root_id) DO UPDATE
         SET through_message_id=CASE WHEN f.through_timestamp > $5
                THEN NULL ELSE f.through_message_id END,
            unread_from_message_id=CASE WHEN f.through_timestamp > $5
                THEN $7 ELSE f.unread_from_message_id END,
            unread_from_at=CASE WHEN f.through_timestamp > $5
                THEN $5 ELSE f.unread_from_at END,
            through_timestamp=CASE WHEN f.through_timestamp > $5
                THEN $5 ELSE f.through_timestamp END,
            marked_unread=true, seq=EXCLUDED.seq"
    ))
    .bind(account.community.as_uuid())
    .bind(account.actor)
    .bind(context.channel)
    .bind(context.root)
    .bind(position)
    .bind(account.seq)
    .bind(msg.id.as_slice())
    .fetch_one(tx.conn())
    .await?;
    // The mentions of the messages `anchor` accepts for this context: a
    // channel's top-level messages and broadcast replies, or a thread's root
    // and its replies.
    let mentions_changed = sqlx::query(
        "UPDATE event_mentions m SET read_at=NULL
         WHERE m.community_id=$1 AND m.pubkey_hex=$2 AND m.received_at >= $3
            AND m.channel_id=$4 AND m.read_at IS NOT NULL
            AND CASE WHEN $5 = ''::bytea
                THEN m.root_id IS NULL OR EXISTS (
                    SELECT 1 FROM thread_metadata tm
                    WHERE tm.community_id=m.community_id
                        AND tm.event_created_at=m.event_created_at
                        AND tm.event_id=m.event_id AND tm.channel_id=m.channel_id
                        AND tm.depth=1 AND tm.broadcast)
                ELSE m.root_id=$5 OR m.event_id=$5 END",
    )
    .bind(account.community.as_uuid())
    .bind(hex::encode(account.actor))
    .bind(msg.received_at)
    .bind(context.channel)
    .bind(context.root)
    .execute(tx.conn())
    .await?
    .rows_affected()
        > 0;
    Ok(row_changed || mentions_changed)
}

/// Record a mention read and report whether its unread status changed.
async fn read_mention(
    tx: &mut AdmittedTx,
    account: Account<'_>,
    context: Context<'_>,
    msg: &Message,
) -> Result<bool> {
    let was_unread: Option<bool> = sqlx::query_scalar(
        "UPDATE event_mentions m SET read_at=now()
         WHERE m.community_id=$1 AND m.pubkey_hex=$2 AND m.event_id=$3
           AND m.channel_id=$5 AND m.read_at IS NULL
         RETURNING m.received_at IS NOT NULL AND m.received_at > GREATEST(
             COALESCE((SELECT f.through_timestamp FROM personal_read_frontiers f
                 WHERE f.community_id=$1 AND f.actor=$4 AND f.channel_id=m.channel_id
                   AND f.root_id=COALESCE(m.root_id, ''::bytea)), '-infinity'),
             COALESCE((SELECT a.started_at FROM personal_read_accounts a
                 WHERE a.community_id=$1 AND a.actor=$4), 'infinity'))",
    )
    .bind(account.community.as_uuid())
    .bind(hex::encode(account.actor))
    .bind(msg.id.as_slice())
    .bind(account.actor)
    .bind(context.channel)
    .fetch_optional(tx.conn())
    .await?;
    Ok(was_unread == Some(true))
}

/// Whether the person's list shows this thread: they muted, flagged or
/// followed it, or were part of it within the horizon. The same test as the
/// list's and `since`'s removed threads.
async fn thread_listed(
    tx: &mut AdmittedTx,
    account: Account<'_>,
    context: Context<'_>,
) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM personal_read_frontiers f
            WHERE f.community_id=$1 AND f.actor=$2 AND f.channel_id=$3 AND f.root_id=$4
               AND (f.state<>'default' OR f.marked_unread
                    OR COALESCE(f.engaged_at >= now() - make_interval(secs => $5), false)))",
    )
    .bind(account.community.as_uuid())
    .bind(account.actor)
    .bind(context.channel)
    .bind(context.root)
    .bind(crate::store::activity::HORIZON_SECONDS as f64)
    .fetch_one(tx.conn())
    .await?)
}

/// An eligible message of the context: a channel's timeline message, or a
/// thread's root or reply.
async fn anchor(
    conn: &mut PgConnection,
    community: CommunityId,
    context: Context<'_>,
    id: &[u8],
) -> Result<Option<Message>> {
    let msg = message(conn, community, context.channel, id, Some(&ELIGIBLE_KINDS)).await?;
    Ok(msg.filter(|msg| context.holds(msg)))
}

/// Close the carryover on the person's first mark or unread. A `set_state` or
/// `set_follow` of any kind leaves it open.
async fn close_carry(tx: &mut AdmittedTx, account: Account<'_>) -> Result<()> {
    sqlx::query(
        "UPDATE personal_read_accounts SET carry_closed_at=now()
         WHERE community_id=$1 AND actor=$2 AND carry_closed_at IS NULL",
    )
    .bind(account.community.as_uuid())
    .bind(account.actor)
    .execute(tx.conn())
    .await?;
    Ok(())
}

async fn apply_to_account(
    tx: &mut AdmittedTx,
    account: Account<'_>,
    intent: &ReadIntent,
    operands: &Operands,
) -> Result<IntentResult> {
    let result = apply_one(tx, account, intent, operands).await?;
    // A state change leaves it open: moving mutes over is the client's other
    // one-time startup step, a follow may come at any time, and a later carry
    // cannot undo a mute (a muted scope never shows unread).
    let closes_carry = account.carry_open
        && result.outcome == IntentOutcome::Applied
        && !matches!(
            intent,
            ReadIntent::CarryUnread { .. }
                | ReadIntent::SetState { .. }
                | ReadIntent::SetFollow { .. }
        );
    if closes_carry {
        close_carry(tx, account).await?;
    }
    Ok(result)
}

/// Reads one mention on its own. A thread the person's list does not show
/// stamps the conversation instead, which is always listed, so `since`
/// reports the change and never a thread it did not list as removed.
async fn mark_read(
    tx: &mut AdmittedTx,
    account: Account<'_>,
    context: Context<'_>,
    msg: &Message,
) -> Result<IntentResult> {
    if !read_mention(tx, account, context, msg).await? {
        return Ok(IntentResult::applied(false));
    }
    let stamped = if context.root.is_empty() || thread_listed(tx, account, context).await? {
        context
    } else {
        Context {
            channel: context.channel,
            root: &[],
        }
    };
    write(tx, account, stamped, Change::Touch).await?;
    Ok(IntentResult::applied(true))
}

async fn apply_one(
    tx: &mut AdmittedTx,
    account: Account<'_>,
    intent: &ReadIntent,
    operands: &Operands,
) -> Result<IntentResult> {
    let context = Context {
        channel: intent.target().channel_id,
        root: &operands.root,
    };
    if !valid_target(tx.conn(), account, context).await? {
        return Ok(IntentResult::BLOCKED);
    }
    if unfollows_a_dm(tx.conn(), account.community, intent).await? {
        return Ok(IntentResult::INVALID);
    }
    let change = match &operands.op {
        Op::At(at) => return at_message(tx, account, context, at).await,
        Op::Unread => Change::Unread,
        Op::Carry if !account.carry_open => {
            // Still applied, so the client stops retrying it.
            metrics::counter!(CARRY_AFTER_CLOSE).increment(1);
            return Ok(IntentResult::applied(false));
        }
        Op::Carry => Change::Unread,
        Op::State(state) => Change::State(state),
    };
    let changed = write(tx, account, context, change).await?;
    Ok(IntentResult::applied(changed))
}

/// Apply an intent that names a message: blocked unless the message is in
/// its context.
async fn at_message(
    tx: &mut AdmittedTx,
    account: Account<'_>,
    context: Context<'_>,
    at: &At,
) -> Result<IntentResult> {
    let Some(msg) = anchor(tx.conn(), account.community, context, &at.id).await? else {
        return Ok(IntentResult::BLOCKED);
    };
    let changed = match at.what {
        AtMessage::Through => write(tx, account, context, Change::Through(&msg)).await?,
        AtMessage::UnreadFrom => before(tx, account, context, &msg).await?,
        AtMessage::Read => return mark_read(tx, account, context, &msg).await,
    };
    Ok(IntentResult::applied(changed))
}

pub(super) async fn apply(
    tx: &mut AdmittedTx,
    community: CommunityId,
    actor: &[u8],
    intent: &ReadIntent,
    operands: &Operands,
) -> Result<IntentResult> {
    let (seq, carry_open) = lock_account(tx, community, actor).await?;
    let account = Account {
        community,
        actor,
        seq,
        carry_open,
    };
    apply_to_account(tx, account, intent, operands).await
}

impl Db {
    /// Apply an independent intent and return its existing wire outcome.
    pub async fn apply_personal_read_intent(
        &self,
        community: CommunityId,
        actor: &nostr::PublicKey,
        intent: &ReadIntent,
    ) -> Result<IntentOutcome> {
        self.apply_personal_read_intent_tracked(community, actor, intent)
            .await
            .map(|result| result.outcome)
    }

    /// Apply an intent and report whether it changed state after commit.
    pub async fn apply_personal_read_intent_tracked(
        &self,
        community: CommunityId,
        actor: &nostr::PublicKey,
        intent: &ReadIntent,
    ) -> Result<IntentResult> {
        let Some(operands) = operands(intent) else {
            return Ok(IntentResult::INVALID);
        };
        let mut tx = crate::begin_community_write_transaction(
            &self.pool,
            community,
            observability::WriterOperation::EventWrite,
        )
        .await?;
        deadlines(tx.conn()).await?;
        let result = apply(&mut tx, community, &actor.to_bytes(), intent, &operands).await?;
        match result.outcome {
            IntentOutcome::Applied => tx.commit().await?,
            IntentOutcome::Blocked | IntentOutcome::Invalid => tx.rollback().await?,
        }
        Ok(result)
    }
}
