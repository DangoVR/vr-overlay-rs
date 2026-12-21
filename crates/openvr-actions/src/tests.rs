use std::collections::VecDeque;

use super::*;

const ACTIONS: [&str; 2] = ["jump", "grab"];

#[derive(Default)]
struct FakeOpenVr {
    events: VecDeque<VrEvent>,
    states: [DigitalActionState; 2],
    update_error: Option<String>,
}

impl OpenVrBackend for FakeOpenVr {
    type Action = &'static str;

    fn actions(&self) -> &[Self::Action] {
        &ACTIONS
    }

    fn poll_event(&mut self) -> Option<VrEvent> {
        self.events.pop_front()
    }

    fn update_action_state(&mut self) -> Result<(), String> {
        self.update_error.take().map_or(Ok(()), Err)
    }

    fn digital_action_state(&mut self, index: usize) -> Result<DigitalActionState, String> {
        Ok(self.states[index])
    }
}

const PRESS: DigitalActionState = DigitalActionState {
    active: true,
    changed: true,
    state: true,
};

#[test]
fn dispatches_only_active_press_edges() {
    let mut backend = FakeOpenVr::default();
    let mut pressed = Vec::new();
    for state in [
        DigitalActionState {
            active: false,
            ..PRESS
        },
        PRESS,
        DigitalActionState {
            changed: false,
            ..PRESS
        },
        DigitalActionState {
            state: false,
            ..PRESS
        },
    ] {
        backend.states[0] = state;
        assert_eq!(
            poll_actions(&mut backend, |action| pressed.push(action)),
            Ok(StepOutcome::Continue)
        );
    }
    assert_eq!(pressed, [ACTIONS[0]]);

    pressed.clear();
    backend.states.fill(PRESS);
    poll_actions(&mut backend, |action| pressed.push(action)).unwrap();
    assert_eq!(pressed, ACTIONS);
}

#[test]
fn event_flood_does_not_starve_input() {
    let mut backend = FakeOpenVr {
        events: VecDeque::from([VrEvent::Other; MAX_EVENTS_PER_STEP + 1]),
        states: [PRESS; 2],
        ..Default::default()
    };
    let mut pressed = Vec::new();
    poll_actions(&mut backend, |action| pressed.push(action)).unwrap();
    assert_eq!(pressed, ACTIONS);
    assert_eq!(backend.events.len(), 1);
}

#[test]
fn quit_takes_priority_over_input() {
    let mut backend = FakeOpenVr {
        events: VecDeque::from([VrEvent::Other, VrEvent::Quit]),
        update_error: Some("session closed".into()),
        ..Default::default()
    };
    assert_eq!(
        poll_actions(&mut backend, |_| panic!("input after quit")),
        Ok(StepOutcome::Quit)
    );
}

#[test]
fn failed_update_returns_the_error_without_dispatching_stale_input() {
    let mut backend = FakeOpenVr {
        states: [PRESS; 2],
        update_error: Some("session lost".into()),
        ..Default::default()
    };
    assert_eq!(
        poll_actions(&mut backend, |_| panic!("stale input")),
        Err("session lost".into())
    );
}
