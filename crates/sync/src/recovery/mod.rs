//! Shared recovery classification and stream-failure dispatch.

mod plan;
pub(crate) use plan::{
    HINTLESS_RETRY_WAIT, REOPEN_WAIT, RecoveryPlan, Terminal, dispatch_stream_failure,
    plan_recovery, reconcile_delay, retry_delay, scope_retry_deadline, sleep_for,
};
