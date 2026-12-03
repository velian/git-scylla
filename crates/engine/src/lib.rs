//! The action engine: policy, planning, scheduling, job lifecycle.

mod engine;
pub mod handle;
pub mod plan;
pub mod policy;
pub mod probe_traffic;
pub mod route;
pub mod runner;
mod scans;
pub mod sched;
pub mod selection;
mod startup_cache;

pub use handle::{
    BatchStatus, CacheMode, Cmd, Config, Engine, EngineHandle, Event, Gone, ScanId, ScanOutcome,
    ScanStatus, EVENT_BACKLOG,
};
pub use plan::{
    plan, resolve, undo, ActionVariant, ConfirmGuard, Plan, PlanRow, PlanTemplate, PlanVariant,
    PlanView, RefAnswers, SkipGroup,
};
pub use policy::{
    after_attempt, due, evaluate, family_leaders, jitter, manual_attempt, Attempt, Eligibility,
    FetchPolicy, Policy, BACKGROUND_FETCH,
};
pub use probe_traffic::{ProbeTraffic, Why};
pub use route::{FixedRoute, KernelRoutes, Route};
pub use sched::{Launch, Limits, Scheduler, Ticket};
pub use selection::Selection;
