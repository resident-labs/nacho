use std::time::Instant;

use crate::transport::RefreshSignal;

#[derive(Default)]
pub(super) struct RefreshGate {
    last_event: Option<Instant>,
    pub(super) covered_until: Option<Instant>,
}

impl RefreshGate {
    pub(super) fn wants_snapshot(&mut self, signals: &[RefreshSignal], in_flight: bool) -> bool {
        for signal in signals {
            match *signal {
                RefreshSignal::Event(at) => self.last_event = self.last_event.max(Some(at)),
                RefreshSignal::ActionFinished { snapshot_started } => {
                    self.covered_until = self.covered_until.max(Some(snapshot_started));
                }
            }
        }
        !in_flight && self.last_event > self.covered_until
    }
}

#[cfg(test)]
mod tests;
