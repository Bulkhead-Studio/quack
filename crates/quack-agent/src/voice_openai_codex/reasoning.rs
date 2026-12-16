// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Measure time with at least one delegated Responses request in flight.
//! The voice transport and local tool execution are outside this interval.
//! A cancelled request stops contributing when its future is dropped.

use crate::trace::ReasoningActivity;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Default)]
pub(super) struct Meter(Mutex<Window>);

#[derive(Debug, Default)]
struct Window {
    requests: u64,
    in_flight: u64,
    since: Option<Instant>,
    active: Duration,
}

impl Window {
    fn start(&mut self, now: Instant) {
        self.since.get_or_insert(now);
        self.in_flight += 1;
        self.requests += 1;
    }

    fn finish(&mut self, now: Instant) {
        self.in_flight -= 1;
        if self.in_flight == 0
            && let Some(start) = self.since.take()
        {
            self.active += now.saturating_duration_since(start);
        }
    }

    fn take(&mut self, now: Instant) -> ReasoningActivity {
        if let Some(start) = &mut self.since {
            self.active += now.saturating_duration_since(*start);
            *start = now;
        }
        // A request straddling an interrupt is present in both windows.
        // Each millisecond belongs to exactly one of them.
        ReasoningActivity {
            requests: std::mem::replace(&mut self.requests, self.in_flight),
            active_ms: std::mem::take(&mut self.active).as_millis() as u64,
        }
    }
}

pub(super) struct Request<'a>(&'a Mutex<Window>);

impl Meter {
    pub fn start(&self) -> Request<'_> {
        self.0.lock().unwrap().start(Instant::now());
        Request(&self.0)
    }

    pub fn take(&self) -> ReasoningActivity {
        let sample = self.0.lock().unwrap().take(Instant::now());
        log::debug!(event = "codex_reasoning_activity", requests = sample.requests,
            active_ms = sample.active_ms; "Measured delegated requests in this turn");
        sample
    }
}

impl Drop for Request<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap().finish(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlaps_count_once_and_rotation_splits_an_in_flight_request() {
        let mut window = Window::default();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        window.start(at(80));
        window.start(at(120));
        window.finish(at(130));
        let first = window.take(at(220));
        assert_eq!((first.requests, first.active_ms), (2, 140));
        window.finish(at(250));
        window.start(at(800));
        window.finish(at(840));
        let next = window.take(at(900));
        assert_eq!((next.requests, next.active_ms), (2, 70));
        assert_eq!(window.take(at(990)), ReasoningActivity::default());
    }

    #[test]
    fn dropping_an_unfinished_request_releases_the_meter() {
        let meter = Meter::default();
        let pending = meter.start();
        assert_eq!(meter.take().requests, 1);
        drop(pending);
        assert_eq!(meter.take().requests, 1);
        assert_eq!(meter.take(), ReasoningActivity::default());
    }
}
