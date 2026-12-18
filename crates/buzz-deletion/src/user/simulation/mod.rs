//! Resume the original simulation without running account cleanup handlers.

use std::time::Duration;
use uuid::Uuid;

mod handlers;
mod transition;
mod workflow;

pub(super) use handlers::dispatch;
pub(super) use transition::decide_next;
pub(super) use workflow::parse_stage;

#[derive(Debug, clap::Args)]
pub struct Options {
    /// Inject a retryable failure in the simulation.
    #[arg(long, value_parser = parse_stage)]
    fail_stage: Option<String>,
    /// Delay each simulated action for inspection (up to 60 seconds).
    #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u64).range(0..=60_000))]
    stage_delay_ms: u64,
    /// Simulate an empty agent roster in this community.
    #[arg(long = "demo-no-agents-in")]
    no_agents_in: Vec<Uuid>,
}

impl Options {
    pub(super) fn is_configured(&self) -> bool {
        self.fail_stage.is_some() || self.stage_delay_ms != 0 || !self.no_agents_in.is_empty()
    }

    fn stage_delay(&self) -> Duration {
        Duration::from_millis(self.stage_delay_ms)
    }
}
