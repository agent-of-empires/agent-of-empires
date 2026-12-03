//! Prompts accepted before the session is assigned. A restart takes them once;
//! the old worker then skips them.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::sync::Mutex;

use super::commands::PromptInput;

enum State {
    Unassigned(Vec<PromptInput>),
    Assigned,
    HandedOff(Vec<u64>),
}

pub(super) struct PreAssignment {
    state: Mutex<State>,
    /// Tokens a force stop dropped; this client's loop skips them.
    discarded: Mutex<Vec<u64>>,
    next_token: AtomicU64,
    /// A turn adopted on resume is outstanding. Shared with the connection.
    pub(super) adopted_turn: Arc<AtomicBool>,
}

impl PreAssignment {
    /// Attached and resumed clients start assigned: they hold a session already.
    pub(super) fn new(assigned: bool) -> Self {
        Self {
            state: Mutex::new(if assigned {
                State::Assigned
            } else {
                State::Unassigned(Vec::new())
            }),
            discarded: Mutex::new(Vec::new()),
            next_token: AtomicU64::new(1),
            adopted_turn: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Tags `prompt` with a fresh token and keeps it while no session exists.
    pub(super) fn register(&self, mut prompt: PromptInput) -> PromptInput {
        prompt.token = self.next_token.fetch_add(1, Ordering::Relaxed);
        if let State::Unassigned(prompts) = &mut *self.state.lock().expect("pre-assignment mutex") {
            prompts.push(prompt.clone());
        }
        prompt
    }

    /// For a prompt that never reached the command queue.
    pub(super) fn unregister(&self, token: u64) {
        if let State::Unassigned(prompts) = &mut *self.state.lock().expect("pre-assignment mutex") {
            prompts.retain(|prompt| prompt.token != token);
        }
    }

    /// Called right before `AcpSessionAssigned` is emitted. A handed-off
    /// client stays handed off.
    pub(super) fn mark_assigned(&self) {
        let mut state = self.state.lock().expect("pre-assignment mutex");
        if matches!(&*state, State::Unassigned(_)) {
            *state = State::Assigned;
        }
    }

    /// Moves the unassigned prompts out, in order, and reports whether the
    /// session was assigned. Empty once assigned or already handed off; a client
    /// handed off already never ran a turn, so it does not count as assigned.
    pub(super) fn take_for_handoff(&self) -> (Vec<PromptInput>, bool) {
        let mut state = self.state.lock().expect("pre-assignment mutex");
        let assigned = matches!(&*state, State::Assigned);
        let State::Unassigned(prompts) = &mut *state else {
            return (Vec::new(), assigned);
        };
        let mut prompts = std::mem::take(prompts);
        *state = State::HandedOff(prompts.iter().map(|prompt| prompt.token).collect());
        // Tokens are per client; the replacement must not match one of its own.
        for prompt in &mut prompts {
            prompt.token = 0;
        }
        (prompts, false)
    }

    /// Drops the unassigned prompts without handing them off, and makes this
    /// client skip them; a later prompt is tracked again.
    pub(super) fn discard_unassigned(&self) {
        if let State::Unassigned(prompts) = &mut *self.state.lock().expect("pre-assignment mutex") {
            self.discarded
                .lock()
                .expect("pre-assignment mutex")
                .extend(prompts.drain(..).map(|prompt| prompt.token));
        }
    }

    /// True for a prompt this client must skip: a replacement worker owns it,
    /// or a force stop dropped it.
    pub(super) fn is_handed_off(&self, token: u64) -> bool {
        self.discarded
            .lock()
            .expect("pre-assignment mutex")
            .contains(&token)
            || matches!(&*self.state.lock().expect("pre-assignment mutex"), State::HandedOff(tokens) if tokens.contains(&token))
    }
}

/// Prompts a restart hands to its replacement worker. Shared between the
/// restart, its launch lease and the replacement's connection, which takes
/// them once its session exists.
#[derive(Debug, Clone, Default)]
pub(crate) struct CarriedPrompts(std::sync::Arc<Mutex<CarriedState>>);

#[derive(Debug, Default)]
struct CarriedState {
    prompts: Vec<PromptInput>,
    /// Set by a stop; later prompts are dropped instead of carried.
    closed: bool,
}

impl CarriedPrompts {
    pub(crate) fn extend(&self, prompts: Vec<PromptInput>) {
        let _ = self.try_extend(prompts);
    }

    /// Like `extend`, but hands the prompts back when a stop closed the list.
    pub(crate) fn try_extend(&self, prompts: Vec<PromptInput>) -> Result<(), Vec<PromptInput>> {
        let mut state = self.0.lock().expect("carried prompts mutex");
        if state.closed {
            return Err(prompts);
        }
        state.prompts.extend(prompts);
        Ok(())
    }

    /// Appends `prompt` only while the list is open and holds a prompt, so it
    /// stays behind the carried ones; otherwise hands it back.
    pub(crate) fn append_if_queued(&self, prompt: PromptInput) -> Result<(), PromptInput> {
        let mut state = self.0.lock().expect("carried prompts mutex");
        if state.closed || state.prompts.is_empty() {
            return Err(prompt);
        }
        state.prompts.push(prompt);
        Ok(())
    }

    /// Leaves the list empty, so each prompt is delivered or dropped once.
    pub(crate) fn take(&self) -> Vec<PromptInput> {
        std::mem::take(&mut self.0.lock().expect("carried prompts mutex").prompts)
    }

    /// The oldest prompt, left in the list until the worker takes it so a
    /// stop or a second restart still sees it.
    pub(crate) fn pop_front(&self) -> Option<PromptInput> {
        let mut state = self.0.lock().expect("carried prompts mutex");
        (!state.prompts.is_empty()).then(|| state.prompts.remove(0))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0
            .lock()
            .expect("carried prompts mutex")
            .prompts
            .is_empty()
    }

    /// Ends the turns of the remaining prompts in one step: `ended` runs under
    /// the list's lock, then the prompts drop. Nothing pops or stops them
    /// meanwhile, so the turns end once.
    pub(crate) fn end_turns(&self, ended: impl FnOnce()) {
        let mut state = self.0.lock().expect("carried prompts mutex");
        if !state.prompts.is_empty() {
            ended();
            state.prompts.clear();
        }
    }

    /// Drops the prompts and reports whether any remained.
    pub(crate) fn clear(&self) -> bool {
        !self.take().is_empty()
    }

    /// Like `clear`, and refuses every later `extend`.
    pub(crate) fn close_and_clear(&self) -> bool {
        self.close_and_clear_with(|| {})
    }

    /// Like `close_and_clear`; `claim` runs under the list's lock when
    /// prompts remained, so taking them and owning their `Stopped` is one step.
    pub(crate) fn close_and_clear_with(&self, claim: impl FnOnce()) -> bool {
        let mut state = self.0.lock().expect("carried prompts mutex");
        state.closed = true;
        let taken = !std::mem::take(&mut state.prompts).is_empty();
        if taken {
            claim();
        }
        taken
    }

    #[cfg(test)]
    pub(crate) fn for_test(texts: &[&str]) -> Self {
        let carried = Self::default();
        carried.extend(
            texts
                .iter()
                .map(|text| {
                    PromptInput::from(vec![agent_client_protocol::v1::schema::ContentBlock::Text(
                        agent_client_protocol::v1::schema::TextContent::new(*text),
                    )])
                })
                .collect(),
        );
        carried
    }

    #[cfg(test)]
    pub(crate) fn take_texts_for_test(&self) -> Vec<String> {
        self.take().iter().map(PromptInput::text).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(prompt: &PromptInput) -> String {
        prompt.text()
    }

    fn input(text: &str) -> PromptInput {
        PromptInput::from(vec![agent_client_protocol::v1::schema::ContentBlock::Text(
            agent_client_protocol::v1::schema::TextContent::new(text),
        )])
    }

    #[test]
    fn handoff_returns_unassigned_prompts_in_order_once() {
        let tracker = PreAssignment::new(false);
        let first = tracker.register(input("one"));
        let second = tracker.register(input("two"));
        let dropped = tracker.register(input("dropped"));
        tracker.unregister(dropped.token);

        let (taken, assigned) = tracker.take_for_handoff();
        assert!(!assigned);
        assert_eq!(taken.iter().map(text).collect::<Vec<_>>(), ["one", "two"]);
        assert!(tracker.is_handed_off(first.token));
        assert!(tracker.is_handed_off(second.token));
        assert!(!tracker.is_handed_off(dropped.token));
        let (taken, assigned) = tracker.take_for_handoff();
        assert!(taken.is_empty() && !assigned);
    }

    #[test]
    fn assignment_before_handoff_leaves_nothing_to_take() {
        let tracker = PreAssignment::new(false);
        let prompt = tracker.register(input("one"));
        tracker.mark_assigned();
        let (taken, assigned) = tracker.take_for_handoff();
        assert!(taken.is_empty() && assigned);
        assert!(!tracker.is_handed_off(prompt.token));
        // Assigned clients register nothing.
        let later = tracker.register(input("later"));
        assert!(tracker.take_for_handoff().0.is_empty());
        assert!(!tracker.is_handed_off(later.token));
    }

    #[test]
    fn late_assignment_does_not_revert_a_handoff() {
        let tracker = PreAssignment::new(false);
        let prompt = tracker.register(input("one"));
        assert_eq!(tracker.take_for_handoff().0.len(), 1);
        tracker.mark_assigned();
        assert!(tracker.is_handed_off(prompt.token));
        assert!(tracker.take_for_handoff().0.is_empty());
    }

    #[test]
    fn discarded_prompts_are_skipped_and_later_ones_are_tracked() {
        let tracker = PreAssignment::new(false);
        let one = tracker.register(input("one"));
        tracker.discard_unassigned();
        assert!(tracker.is_handed_off(one.token));
        let two = tracker.register(input("two"));
        assert!(!tracker.is_handed_off(two.token));
        tracker.mark_assigned();
        assert!(tracker.is_handed_off(one.token));
        assert!(tracker.take_for_handoff().0.is_empty());
    }

    #[test]
    fn a_closed_carried_list_refuses_later_prompts() {
        let carried = CarriedPrompts::for_test(&["a"]);
        assert!(carried.close_and_clear());
        carried.extend(vec![input("late")]);
        assert!(carried.take().is_empty());
        assert!(!carried.close_and_clear());
    }

    #[test]
    fn resumed_clients_start_assigned() {
        let tracker = PreAssignment::new(true);
        let prompt = tracker.register(input("one"));
        assert!(tracker.take_for_handoff().0.is_empty());
        assert!(!tracker.is_handed_off(prompt.token));
    }

    #[test]
    fn try_extend_hands_prompts_back_once_closed() {
        let carried = CarriedPrompts::for_test(&["a"]);
        assert!(carried.try_extend(vec![input("b")]).is_ok());
        assert_eq!(carried.take_texts_for_test(), ["a", "b"]);

        carried.close_and_clear();
        let back = carried.try_extend(vec![input("c")]).unwrap_err();
        assert_eq!(back.iter().map(text).collect::<Vec<_>>(), ["c"]);
        assert!(carried.is_empty());
    }

    #[test]
    fn append_if_queued_needs_an_open_non_empty_list() {
        let carried = CarriedPrompts::default();
        let back = carried.append_if_queued(input("a")).unwrap_err();
        assert_eq!(text(&back), "a");
        assert!(carried.is_empty());

        let carried = CarriedPrompts::for_test(&["a"]);
        assert!(carried.append_if_queued(input("b")).is_ok());
        assert_eq!(carried.take_texts_for_test(), ["a", "b"]);

        let carried = CarriedPrompts::for_test(&["a"]);
        carried.close_and_clear();
        assert!(carried.append_if_queued(input("b")).is_err());
        assert!(carried.is_empty());
    }
}
