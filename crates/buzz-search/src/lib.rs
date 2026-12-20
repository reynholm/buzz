#![deny(unsafe_code)]
#![warn(missing_docs)]
//! Buzz search — community-scoped message search over Buzz events.
//!
//! [`SearchService`] answers from one of two backends: Postgres full-text
//! search, described below, or the [`opensearch`] index, which
//! [`indexer::Indexer`] keeps in sync from the `search_outbox` queue. With
//! OpenSearch configured, the `buzz.relay.search.backend` flag picks for the whole relay
//! between them, or runs OpenSearch as a shadow of Postgres ([`backend`]).
//!
//! ## Postgres full-text search
//!
//! The index lives in the `events` table: `search_tsv TSVECTOR GENERATED
//! ALWAYS AS (to_tsvector('simple', content)) STORED`, with `GIN
//! (search_tsv)` as the access path. Because the column is `GENERATED ALWAYS`,
//! every row write *is* the index update — there is no separate indexer, no
//! mpsc queue, no reindex job, no consistency window to reason about. A
//! client cannot forge the tsvector out of sync with the content it signed.
//!
//! This crate is the **query** side. Indexing is the SQL row insert — owned
//! by `buzz-db`. The relay refetches canonical events through `buzz-db`'s
//! scoped fetcher and runs access checks per hit; search is never the access
//! boundary (conformance row 50).
//!
//! ## Multi-tenant fence
//!
//! Every [`SearchQuery`] carries a [`CommunityId`]. There is no construction
//! path through this crate that omits it, and every SQL execution binds
//! `community_id = $ctx` as the first predicate; every OpenSearch query
//! filters on the community first. A query bound to community
//! A cannot return events stored under community B, by construction.

mod aws_credentials;
/// Choosing the relay's search backend, and shadow comparisons.
pub mod backend;
#[doc(hidden)]
pub mod cancel;
/// Search error types.
pub mod error;
/// Operator changes of the search index generation.
pub mod generations;
/// The OpenSearch indexer worker.
pub mod indexer;
/// The OpenSearch message index.
pub mod opensearch;
/// Gauges over the indexer's queue.
pub mod outbox_metrics;
/// Search query execution.
pub mod query;
/// Which physical index searches read.
pub mod target;

pub use backend::{
    validate_search_has_filter, BackendSetting, SEARCH_BACKEND_FLAG, SHADOW_SAMPLE_PERCENT_FLAG,
};
pub use buzz_core::CommunityId;
pub use error::SearchError;
pub use indexer::{BACKFILL_ENABLED_FLAG, INDEXER_ENABLED_FLAG, INDEXER_WORKERS_FLAG};
pub use query::{
    search, search_profile_names, AuthorFilter, AuthorKind, ChannelScope, ScoreParts, ScoredHit,
    ScoredResult, SearchHas, SearchHit, SearchMode, SearchQuery, SearchResult, SearchSort,
    PROFILE_NAMES_PER_PAGE_MAX,
};

use std::sync::Arc;

use buzz_feature_flags::FlagEvaluator;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

/// Options for the pool behind [`SearchService`]: every new connection's
/// session `statement_timeout` is lowered to buzz-db's event-read deadline
/// ([`buzz_db::event::READ_STATEMENT_TIMEOUT`]) unless it is already
/// tighter. Searches cancel their statement when abandoned (see
/// [`cancel`]); this bounds the ones a cancel cannot reach.
pub fn pool_options() -> PgPoolOptions {
    PgPoolOptions::new().after_connect(|conn, _meta| {
        Box::pin(buzz_db::event::tighten_session_read_statement_timeout(conn))
    })
}

/// The single entry point for community-scoped message search: a
/// [`SearchQuery`] in, a [`SearchResult`] of hit keys out.
///
/// Which engine answers [`SearchService::search`] is internal to this type,
/// so callers and their tests don't depend on it: Postgres, unless the
/// service has an OpenSearch index, in which case [`backend`] chooses per
/// search. Profile name search always runs on Postgres.
#[derive(Debug, Clone)]
pub struct SearchService {
    pool: PgPool,
    git_primary_pool: Option<PgPool>,
    opensearch: Option<backend::OpenSearchBackend>,
}

impl SearchService {
    /// Build a search service over an existing Postgres pool, searching with
    /// Postgres full-text search only.
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            git_primary_pool: None,
            opensearch: None,
        }
    }

    /// Use a separate primary pool for queries that require current Git visibility.
    pub fn with_git_primary_pool(mut self, pool: PgPool) -> Self {
        self.git_primary_pool = Some(pool);
        self
    }

    /// Build a search service that answers word-mode message searches from
    /// the OpenSearch `index`, whatever any flag says. For tests and tools.
    pub fn with_opensearch(pool: PgPool, index: opensearch::SearchIndex) -> Self {
        Self::with_selection(
            pool,
            index,
            backend::Selection::Fixed(BackendSetting::OpenSearch),
        )
    }

    /// Build a search service that chooses Postgres, shadow or OpenSearch
    /// for the whole relay from [`SEARCH_BACKEND_FLAG`] in `flags`, read on every
    /// search, sampling shadow searches by [`SHADOW_SAMPLE_PERCENT_FLAG`]; see
    /// [`backend`].
    pub fn with_opensearch_switch(
        pool: PgPool,
        index: opensearch::SearchIndex,
        flags: Arc<dyn FlagEvaluator>,
    ) -> Self {
        Self::with_selection(pool, index, backend::Selection::Flag(flags))
    }

    fn with_selection(
        pool: PgPool,
        index: opensearch::SearchIndex,
        selection: backend::Selection,
    ) -> Self {
        Self {
            pool,
            git_primary_pool: None,
            opensearch: Some(backend::OpenSearchBackend::new(index, selection)),
        }
    }

    /// Give shadow OpenSearch searches `deadline` instead of
    /// [`backend::SHADOW_DEADLINE`]. No effect without OpenSearch.
    pub fn with_shadow_deadline(mut self, deadline: std::time::Duration) -> Self {
        if let Some(opensearch) = &mut self.opensearch {
            opensearch.set_shadow_deadline(deadline);
        }
        self
    }

    /// Search the index of the active generation recorded in Postgres
    /// ([`buzz_db::search_index`]) rather than the configured one, reading
    /// the registry from the primary through `registry`. No effect without
    /// OpenSearch.
    pub fn with_index_registry(
        mut self,
        registry: buzz_db::search_index::SearchIndexStore,
    ) -> Self {
        if let Some(opensearch) = &mut self.opensearch {
            opensearch.use_index_registry(registry);
        }
        self
    }

    /// Verify that this relay can currently answer `search_has` queries:
    /// OpenSearch is the active serving backend and the active index
    /// generation supports the `has` field (mapping version 6+).
    ///
    /// Returns [`SearchError::Unsupported`] when Postgres/shadow or an older
    /// mapping is serving, and propagates transient registry errors (e.g.
    /// [`SearchError::Registry`]) so callers can distinguish 400 from 503.
    pub async fn ensure_search_has_supported(&self) -> Result<(), SearchError> {
        let Some(opensearch) = &self.opensearch else {
            return Err(SearchError::Unsupported("search_has requires OpenSearch"));
        };
        if !opensearch.is_opensearch_serving() {
            return Err(SearchError::Unsupported("search_has requires OpenSearch"));
        }
        let index = opensearch.target().resolve().await?;
        if !index.supports_has() {
            return Err(SearchError::Unsupported(
                "search_has requires mapping version 6 or newer",
            ));
        }
        Ok(())
    }

    /// Whether this relay can currently answer `search_has` queries (for
    /// conservative NIP-11 advertisement; transient registry errors yield
    /// `false`).
    pub async fn supports_search_has(&self) -> bool {
        self.ensure_search_has_supported().await.is_ok()
    }

    /// Execute a community-scoped message search.
    pub async fn search(&self, query: &SearchQuery) -> Result<SearchResult, SearchError> {
        self.search_inner(query, None).await
    }

    /// Apply current repository visibility before Postgres ranks or pages
    /// results. OpenSearch keeps its existing set of indexed kinds.
    pub async fn search_with_git_reader(
        &self,
        query: &SearchQuery,
        reader: Option<buzz_db::git_visibility::Reader>,
    ) -> Result<SearchResult, SearchError> {
        self.search_inner(query, reader).await
    }

    /// Hydrate event hits on their serving path, with a fresh Git visibility
    /// check on the dedicated primary search pool when applicable.
    pub async fn hydrate_hits(
        &self,
        db: &buzz_db::Db,
        community: CommunityId,
        path: &'static str,
        hits: &[([u8; 32], i64)],
        reader: Option<buzz_db::git_visibility::Reader>,
        search_result: &SearchResult,
    ) -> buzz_db::Result<Vec<buzz_core::StoredEvent>> {
        let is_git_metadata = |event: &buzz_core::StoredEvent| {
            buzz_db::git_visibility::KINDS.contains(&i32::from(event.event.kind.as_u16()))
        };
        let Some(reader) = reader else {
            let mut events = db
                .get_events_by_ids_at_routed(path, community, hits)
                .await?;
            if self.git_primary_pool.is_some() {
                events.retain(|event| !is_git_metadata(event));
            }
            return Ok(events);
        };
        let pool = self
            .git_primary_pool
            .as_ref()
            .ok_or(buzz_db::DbError::InvalidData(
                "Git visibility requires a primary search pool".into(),
            ))?;
        if search_result.includes_git_metadata() {
            return buzz_db::git_visibility::hydrate_search_results(pool, community, hits, reader)
                .await;
        }
        let events = db
            .get_events_by_ids_at_routed(path, community, hits)
            .await?;
        // A canonical row can carry Git metadata even when the search hit did not.
        if events.iter().any(is_git_metadata) {
            return buzz_db::git_visibility::hydrate_search_results(pool, community, hits, reader)
                .await;
        }
        Ok(events)
    }

    async fn search_inner(
        &self,
        query: &SearchQuery,
        git_reader: Option<buzz_db::git_visibility::Reader>,
    ) -> Result<SearchResult, SearchError> {
        use backend::{primary, Engine, Route};
        let route = match &self.opensearch {
            None if !query.has.is_empty() => {
                return Err(SearchError::Unsupported("search_has requires OpenSearch"));
            }
            None => Route::Postgres,
            Some(opensearch) => opensearch.route(query)?,
        };
        let postgres = || {
            let pool = if git_reader.is_some() {
                self.git_primary_pool
                    .as_ref()
                    .ok_or(SearchError::Unsupported(
                        "Git visibility requires a primary search pool",
                    ))
            } else {
                Ok(&self.pool)
            };
            primary(Engine::Postgres, query, async {
                query::search_authorized(pool?, query, git_reader.as_ref()).await
            })
        };
        match route {
            Route::Postgres => postgres().await,
            Route::OpenSearch(target) => {
                primary(Engine::OpenSearch, query, async {
                    target
                        .resolve()
                        .await?
                        .search(query, opensearch::SEARCH_TIMEOUT)
                        .await
                })
                .await
            }
            Route::Shadow(compare) => {
                let started = std::time::Instant::now();
                let result = postgres().await;
                let observation = backend::PostgresObservation {
                    hits: result.as_ref().ok().map(backend::top_hits),
                    elapsed: started.elapsed(),
                };
                // Fails only if the shadow task finished early or panicked; the result stands.
                let _ = compare.send(observation);
                result
            }
        }
    }

    /// [`SearchService::search`] with each hit's score parts, for tests and
    /// ranking evaluation. It asks the backend that would serve the search,
    /// Postgres while the relay shadows, and records no metrics.
    pub async fn search_scored(&self, query: &SearchQuery) -> Result<ScoredResult, SearchError> {
        let target = match &self.opensearch {
            None if !query.has.is_empty() => {
                return Err(SearchError::Unsupported("search_has requires OpenSearch"));
            }
            None => None,
            Some(opensearch) => opensearch.serving(query)?,
        };
        match target {
            Some(target) => {
                target
                    .resolve()
                    .await?
                    .search_scored(query, opensearch::SEARCH_TIMEOUT)
                    .await
            }
            None => query::search(&self.pool, query).await.map(Into::into),
        }
    }

    /// Find people by profile name, and by verified profile names signed by
    /// `verified_by`; see [`search_profile_names`].
    pub async fn search_profile_names(
        &self,
        community: CommunityId,
        q: &str,
        verified_by: Option<[u8; 32]>,
        page: u32,
        per_page: u32,
    ) -> Result<SearchResult, SearchError> {
        query::search_profile_names(&self.pool, community, q, verified_by, page, per_page).await
    }
}
