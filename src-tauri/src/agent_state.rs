//! Explicit state machine for one agent run.
//!
//! OpenHands drives its agent with an `AgentController` state machine and
//! LangGraph makes transitions explicit graph edges. Both avoid the failure
//! mode of a loop whose progress lives in loose counters and booleans: a new
//! terminal condition has to be patched in several places, and the snapshot
//! can disagree with what the loop actually believes.
//!
//! Here the run has ONE authority (`RunState`). The controller feeds events
//! into `transition`; the returned `Option<RunStatus>` is the only way a run
//! reaches a terminal state. Counters that used to be scattered across the
//! loop (step no, LLM calls, unproven `done` claims, recovery failures) live
//! in this struct and change only through a transition.

use super::agent_policy::AcceptanceState;
use super::agent_runner::RunStatus;

/// Where a run is in its lifecycle. The last three states are terminal and
/// map one-to-one onto `RunStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum Phase {
    #[default]
    Planning,
    Executing,
    Replanning,
    Done,
    Failed,
    Stopped,
}

impl Phase {
    pub fn terminal(self) -> Option<RunStatus> {
        match self {
            Self::Done => Some(RunStatus::Done),
            Self::Failed => Some(RunStatus::Failed),
            Self::Stopped => Some(RunStatus::Stopped),
            _ => None,
        }
    }
}

/// The single authority for a run's progress and budget counters.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct RunState {
    pub phase: Phase,
    /// Executed steps. Bounded by `MAX_STEPS`.
    pub step_no: u32,
    /// Model calls. Bounded by `MAX_LLM_CALLS`.
    pub llm_calls: u32,
    pub verified_count: u32,
    pub assert_count: u32,
    /// Consecutive `done` claims without acceptance evidence.
    pub unproven_done: u32,
    /// Consecutive unusable actions / refused steps.
    pub recovery_fails: u32,
    /// Acceptance bookkeeping (required ids + evidence freshness).
    pub acceptance: AcceptanceState,
}

impl RunState {
    pub fn new() -> Self {
        Self {
            phase: Phase::Planning,
            ..Default::default()
        }
    }
}

/// Everything the controller can tell the state machine.
#[derive(Debug, Clone, Copy)]
pub enum RunEvent {
    /// Planner returned a usable plan. Plan approval is a UI wait state, not
    /// a controller phase, so this does not change `phase`.
    PlanReady,
    /// The whole-plan approval was granted.
    PlanApproved,
    /// A model call was made (planning or reactive step).
    LlmCalled,
    /// An action is about to be executed.
    StepStarted,
    /// A machine-checkable assertion was evaluated.
    AssertEvaluated,
    /// That assertion passed.
    AssertPassed,
    /// A step finished. `ok = false` means reality diverged → replan.
    StepFinished { ok: bool },
    /// The command was refused (blacklist / user rejection) without running.
    StepRefused,
    /// Acceptance was checked; `satisfied = true` is the only Done path.
    AcceptanceChecked { satisfied: bool },
    /// The model claimed `done` without acceptance evidence.
    UnprovenDone,
    /// The model returned an unusable action or a recovery failed.
    RecoveryFailed,
    /// Budget ceiling reached (calls, wall clock, or tokens).
    BudgetExceeded,
    /// User pressed stop.
    StopRequested,
}

impl RunState {
    /// Feed one event. Returns `Some(status)` only when the run just became
    /// terminal. A terminal run ignores all later events: history must not
    /// be rewritten by a late model reply or approval.
    pub fn transition(&mut self, event: RunEvent) -> Option<RunStatus> {
        if self.phase.terminal().is_some() {
            return None;
        }
        match event {
            RunEvent::PlanReady | RunEvent::PlanApproved => {}
            RunEvent::LlmCalled => self.llm_calls += 1,
            RunEvent::StepStarted => self.step_no += 1,
            RunEvent::AssertEvaluated => self.assert_count += 1,
            RunEvent::AssertPassed => self.verified_count += 1,
            RunEvent::StepFinished { ok } => {
                if !ok {
                    self.phase = Phase::Replanning;
                }
            }
            RunEvent::StepRefused => {
                self.phase = Phase::Replanning;
                self.recovery_fails += 1;
            }
            RunEvent::AcceptanceChecked { satisfied } => {
                self.phase = if satisfied {
                    Phase::Done
                } else {
                    Phase::Replanning
                };
            }
            RunEvent::UnprovenDone => self.unproven_done += 1,
            RunEvent::RecoveryFailed => self.recovery_fails += 1,
            RunEvent::BudgetExceeded => self.phase = Phase::Failed,
            RunEvent::StopRequested => self.phase = Phase::Stopped,
        }
        self.phase.terminal()
    }
}

/// What the controller must do after a `done` claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DoneVerdict {
    Finish(RunStatus),
    Abort,
    RequireVerification,
}

impl RunState {
    /// A `done` claim needs acceptance evidence. After `max_unproven` empty
    /// claims the run fails; this used to spin forever because the claim did
    /// not consume a step and `MAX_STEPS` could not protect the loop.
    pub fn judge_done(&mut self, acceptance_ok: bool, max_unproven: u32) -> DoneVerdict {
        if acceptance_ok {
            self.transition(RunEvent::AcceptanceChecked { satisfied: true });
            return DoneVerdict::Finish(RunStatus::Done);
        }
        self.transition(RunEvent::UnprovenDone);
        if self.unproven_done >= max_unproven {
            self.phase = Phase::Failed;
            return DoneVerdict::Abort;
        }
        DoneVerdict::RequireVerification
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_only_move_through_events() {
        let mut s = RunState::new();
        assert_eq!(s.phase, Phase::Planning);
        s.transition(RunEvent::LlmCalled);
        s.transition(RunEvent::PlanReady);
        s.transition(RunEvent::StepStarted);
        s.transition(RunEvent::AssertEvaluated);
        s.transition(RunEvent::AssertPassed);
        assert_eq!(s.llm_calls, 1);
        assert_eq!(s.step_no, 1);
        assert_eq!(s.assert_count, 1);
        assert_eq!(s.verified_count, 1);
        assert_eq!(s.phase.terminal(), None);
    }

    #[test]
    fn failed_step_switches_to_replanning() {
        let mut s = RunState::new();
        assert_eq!(s.transition(RunEvent::StepFinished { ok: false }), None);
        assert_eq!(s.phase, Phase::Replanning);
    }

    #[test]
    fn acceptance_is_the_only_done_path() {
        let mut s = RunState::new();
        assert_eq!(
            s.transition(RunEvent::AcceptanceChecked { satisfied: true }),
            Some(RunStatus::Done)
        );
        assert_eq!(s.phase, Phase::Done);
        assert_eq!(
            s.transition(RunEvent::AcceptanceChecked { satisfied: false }),
            None,
            "a terminal run must ignore later events"
        );
        assert_eq!(s.phase, Phase::Done);
    }

    #[test]
    fn unproven_done_aborts_after_limit() {
        let mut s = RunState::new();
        assert_eq!(s.judge_done(false, 3), DoneVerdict::RequireVerification);
        assert_eq!(s.judge_done(false, 3), DoneVerdict::RequireVerification);
        assert_eq!(s.judge_done(false, 3), DoneVerdict::Abort);
        assert_eq!(s.unproven_done, 3);
        assert_eq!(s.phase, Phase::Failed);
    }

    #[test]
    fn stop_and_budget_are_terminal() {
        let mut s = RunState::new();
        assert_eq!(
            s.transition(RunEvent::StopRequested),
            Some(RunStatus::Stopped)
        );
        let mut s = RunState::new();
        assert_eq!(
            s.transition(RunEvent::BudgetExceeded),
            Some(RunStatus::Failed)
        );
    }
}
