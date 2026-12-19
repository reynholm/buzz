//! Community-admitted write transactions.

use std::collections::{BTreeMap, BTreeSet};

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use sqlx::{PgConnection, Postgres, Transaction};
use uuid::Uuid;

use crate::deletion::{DeletionStore, ServingWriteLease};
use crate::Result;

/// A transaction that has passed community write admission.
///
/// Its only constructors take the shared community admission lock (or
/// validate a serving write lease) on the transaction they wrap, for the
/// community they record, so construction and admission are one step.
/// Write helpers take `&mut AdmittedTx` and read the community from it,
/// so the compiler rejects a raw [`sqlx::Transaction`] or a transaction
/// admitted for a different community.
///
/// Outside this crate the value exposes neither the inner transaction nor its
/// connection, so code there can't swap in another connection or run
/// statements on it, and [`AdmittedTx::commit`] and [`AdmittedTx::rollback`]
/// are the only ways it can end the transaction. Inside the crate, the
/// `conn()` accessor hands statements the connection; the type can't stop
/// crate code from issuing a raw `COMMIT` through it, so the database
/// community write fences remain the backstop while deployed. Internal writers
/// must preserve this boundary and use `commit()` for staged follow-up work.
/// Dropping the value without committing rolls back, as with [`sqlx::Transaction`].
///
/// These are live regressions for the guarantee. Event-write helpers accept an
/// admitted transaction:
///
/// ```no_run
/// async fn write(tx: &mut buzz_db::AdmittedTx, event: &nostr::Event) {
///     let _ = buzz_db::event::insert_event_in_transaction(tx, event, None).await;
/// }
/// ```
///
/// but not a raw transaction, which carries no proof of admission:
///
/// ```compile_fail
/// async fn write(tx: &mut sqlx::Transaction<'static, sqlx::Postgres>, event: &nostr::Event) {
///     let _ = buzz_db::event::insert_event_in_transaction(tx, event, None).await;
/// }
/// ```
///
/// Code outside the crate cannot construct one through a conversion:
///
/// ```compile_fail
/// fn forge(tx: sqlx::Transaction<'static, sqlx::Postgres>) -> buzz_db::AdmittedTx {
///     tx.into()
/// }
/// ```
///
/// and cannot reach the connection to swap it out, through a dereference:
///
/// ```compile_fail
/// fn swap(tx: &mut buzz_db::AdmittedTx, other: &mut sqlx::PgConnection) {
///     std::mem::swap(&mut **tx, other);
/// }
/// ```
///
/// or through `AsMut`:
///
/// ```compile_fail
/// fn swap(tx: &mut buzz_db::AdmittedTx, other: &mut sqlx::PgConnection) {
///     std::mem::swap(AsMut::<sqlx::PgConnection>::as_mut(tx), other);
/// }
/// ```
#[must_use = "dropping an AdmittedTx rolls it back; call commit()"]
pub struct AdmittedTx {
    tx: Transaction<'static, Postgres>,
    scope: super::WriteScope,
    /// Channels whose TTL deadline [`AdmittedTx::commit`] refreshes.
    ttl_refresh_channels: BTreeSet<Uuid>,
    activity: BTreeMap<Uuid, crate::store::activity::Staged>,
    arrivals: Vec<Arrival>,
    pool: sqlx::PgPool,
}

/// Arrival time and thread for an event inserted on this transaction.
#[derive(Clone, Copy)]
pub(crate) struct Arrival {
    pub(crate) event_id: [u8; 32],
    pub(crate) received_at: DateTime<Utc>,
    pub(crate) root: Option<[u8; 32]>,
}

const MAX_ARRIVALS: usize = 64;

impl AdmittedTx {
    /// Take the shared community admission lock on `tx` and wrap it.
    pub(crate) async fn admit(
        tx: Transaction<'static, Postgres>,
        store: &DeletionStore,
        community: CommunityId,
    ) -> Result<Self> {
        Self::admit_scoped(tx, store, community.into()).await
    }

    pub(crate) async fn admit_scoped(
        mut tx: Transaction<'static, Postgres>,
        store: &DeletionStore,
        scope: super::WriteScope,
    ) -> Result<Self> {
        let community = scope.community();
        store.guard_transaction(&mut tx, community).await?;
        Ok(Self {
            tx,
            scope,
            ttl_refresh_channels: BTreeSet::new(),
            activity: BTreeMap::new(),
            arrivals: Vec::new(),
            pool: store.pool().clone(),
        })
    }

    /// Validate `lease` on `tx` under the community admission lock and wrap
    /// it for the lease's community.
    pub(super) async fn admit_with_serving_lease(
        mut tx: Transaction<'static, Postgres>,
        store: &DeletionStore,
        lease: &ServingWriteLease,
    ) -> Result<Self> {
        store
            .guard_transaction_with_serving_lease(&mut tx, lease)
            .await?;
        Ok(Self {
            tx,
            scope: lease.community_id.into(),
            ttl_refresh_channels: BTreeSet::new(),
            activity: BTreeMap::new(),
            arrivals: Vec::new(),
            pool: store.pool().clone(),
        })
    }

    /// The community this transaction was admitted for.
    pub fn community(&self) -> CommunityId {
        self.scope.community()
    }

    /// The scope the event writer requested at admission.
    pub fn scope(&self) -> super::WriteScope {
        self.scope
    }

    /// The admitted connection, for statements inside this crate.
    ///
    /// Crate-private on purpose: a public `&mut PgConnection` would let safe
    /// code `std::mem::swap` another connection in while keeping the proof of
    /// admission.
    /// The PostgreSQL backend holding this transaction.
    pub async fn backend_pid(&mut self) -> Result<i32> {
        Ok(sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(self.conn())
            .await?)
    }

    pub(crate) fn conn(&mut self) -> &mut PgConnection {
        &mut self.tx
    }

    /// Record that an event committed with this transaction belongs to
    /// `channel_id`, so [`AdmittedTx::commit`] refreshes the channel's TTL.
    pub(crate) fn record_channel_event(&mut self, channel_id: Option<Uuid>, kind: i32) {
        if let Some(channel) = crate::store::event_follow_up::ttl_refresh_channel(channel_id, kind)
        {
            self.ttl_refresh_channels.insert(channel);
        }
    }

    pub(crate) fn channel_activity(
        &mut self,
        channel: Uuid,
    ) -> &mut crate::store::activity::Staged {
        self.activity.entry(channel).or_default()
    }

    pub(crate) fn record_arrival(&mut self, arrival: Arrival) {
        if self.arrivals.len() < MAX_ARRIVALS {
            self.arrivals.push(arrival);
        }
    }

    pub(crate) fn arrival(&self, event_id: &[u8; 32]) -> Option<Arrival> {
        self.arrivals
            .iter()
            .rev()
            .find(|arrival| &arrival.event_id == event_id)
            .copied()
    }

    /// Refresh TTLs before taking locks on schedule rows. Channel deletion
    /// takes its channel lock before those rows, so the write uses the same order.
    pub async fn flush_channel_ttl_refreshes(&mut self) -> Result<()> {
        let channels = std::mem::take(&mut self.ttl_refresh_channels);
        if !channels.is_empty() {
            crate::store::event_follow_up::refresh_channel_ttls(
                &mut self.tx,
                self.scope.community(),
                &channels,
            )
            .await?;
        }
        Ok(())
    }

    /// Refresh channel TTLs and commit an admitted write.
    pub async fn commit(mut self) -> Result<()> {
        self.flush_channel_ttl_refreshes().await?;
        self.tx.commit().await?;
        if !self.activity.is_empty() {
            crate::store::activity::submit(&self.pool, self.scope.community(), self.activity);
        }
        Ok(())
    }

    /// Roll the transaction back explicitly.
    pub async fn rollback(self) -> Result<()> {
        self.tx.rollback().await?;
        Ok(())
    }
}

impl std::fmt::Debug for AdmittedTx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdmittedTx")
            .field("community", &self.community())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
#[path = "admitted_tx/postgres_tests.rs"]
mod postgres_tests;
