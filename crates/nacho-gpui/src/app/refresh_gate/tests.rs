use std::time::{Duration, Instant};

use super::RefreshGate;
use crate::transport::RefreshSignal::{ActionFinished, Event};

fn moments() -> (Instant, Instant, Instant) {
    let start = Instant::now();
    (
        start,
        start + Duration::from_millis(5),
        start + Duration::from_millis(10),
    )
}

#[test]
fn an_event_outside_an_action_fetches_once() {
    let mut gate = RefreshGate::default();
    let (at, fetched, _) = moments();
    assert!(gate.wants_snapshot(&[Event(at)], false));
    gate.covered_until = Some(fetched);
    assert!(!gate.wants_snapshot(&[], false));
}

#[test]
fn an_event_before_the_action_snapshot_started_is_covered_by_it() {
    let mut gate = RefreshGate::default();
    let (event, started, _) = moments();
    assert!(!gate.wants_snapshot(&[Event(event)], true));
    let finished = ActionFinished {
        snapshot_started: started,
    };
    assert!(!gate.wants_snapshot(&[finished], false));
}

#[test]
fn an_event_after_the_action_snapshot_started_fetches_when_it_finishes() {
    let mut gate = RefreshGate::default();
    let (_, started, event) = moments();
    assert!(!gate.wants_snapshot(&[Event(event)], true));
    let finished = ActionFinished {
        snapshot_started: started,
    };
    assert!(gate.wants_snapshot(&[finished], false));
}
