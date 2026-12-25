//! Local reason labels retained for request-protocol compatibility; no reporting client.
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelFallbackSkipReason {
    GateDisabled,
    UnsupportedHost,
    UnsupportedTurn,
    AccessUnknown,
    DaybreakOff,
    SourceIneligible,
    NoEligibleTarget,
    ModelLocked,
    IncompatibleSettings,
    ContextLimit,
    BudgetExhausted,
    AttemptUnsafe,
    ListenerUnavailable,
}
