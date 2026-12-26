/*
This program is free software: you can redistribute it and/or modify
it under the terms of the GNU General Public License as published by
the Free Software Foundation, either version 3 of the License,
or (at your option) any later version.

This program is distributed in the hope that it will be useful, but
WITHOUT ANY WARRANTY; without even the implied warranty of
MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU
General Public License for more details.

You should have received a copy of the GNU General Public License
along with this program. If not, see <https://www.gnu.org/licenses/>
 */
use std::time::{Duration, Instant};
use uuid::Uuid;

/// A client that sends no keep-alive for this long is cut.
const KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(1);
/// A tuning is cut after this long, or at the time limit when that is shorter.
const TUNE_LIMIT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Transmit,
    Tune,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransmitEnd {
    Released,
    TimeLimit,
    KeepAliveLost,
    ClientGone,
    RigClosing,
    RigError,
    NotAllowed,
    Busy,
    Frequency,
    NoAudio,
    RigOff,
}

#[derive(Debug)]
struct OnAir {
    client: Uuid,
    activity: Activity,
    started: Instant,
    last_alive: Instant,
}

/// Decides who is on the air and when they are cut. Pure logic: no clock, no rig, no thread.
/// `now` is always given, and an instant earlier than a stored one never panics.
#[derive(Debug)]
pub struct TransmitArbiter {
    time_limit: Duration,
    on_air: Option<OnAir>,
    release_pending: Option<TransmitEnd>,
}

impl TransmitArbiter {
    pub fn new(time_limit: Duration) -> Self {
        Self {
            time_limit,
            on_air: None,
            release_pending: None,
        }
    }

    /// Puts the client on the air. The same client starting the same activity again is Ok, keeps its
    /// original start time (so it cannot stretch its time limit) and counts as a sign of life.
    /// Everything else is refused with `Busy`: another client, the other activity, or a release
    /// that the rig has not confirmed yet.
    pub fn start(
        &mut self,
        client: Uuid,
        activity: Activity,
        now: Instant,
    ) -> Result<(), TransmitEnd> {
        if self.release_pending.is_some() {
            return Err(TransmitEnd::Busy);
        }
        match &mut self.on_air {
            Some(on_air) if on_air.client == client && on_air.activity == activity => {
                on_air.last_alive = on_air.last_alive.max(now);
                Ok(())
            }
            Some(_) => Err(TransmitEnd::Busy),
            None => {
                self.on_air = Some(OnAir {
                    client,
                    activity,
                    started: now,
                    last_alive: now,
                });
                Ok(())
            }
        }
    }

    /// A sign of life of the client on the air. Ignored for anyone else, and once a release is pending.
    pub fn keep_alive(&mut self, client: Uuid, now: Instant) {
        if self.release_pending.is_some() {
            return;
        }
        if let Some(on_air) = self.on_air.as_mut().filter(|o| o.client == client) {
            on_air.last_alive = on_air.last_alive.max(now);
        }
    }

    /// True if this client was on the air: the release is then asked, with `end` unless one is already pending.
    pub fn stop(&mut self, client: Uuid, end: TransmitEnd) -> bool {
        if self.on_air.as_ref().is_some_and(|o| o.client == client) {
            self.release_pending.get_or_insert(end);
            true
        } else {
            false
        }
    }

    /// True if anybody was on the air: the release is then asked, with `end` unless one is already pending.
    pub fn stop_any(&mut self, end: TransmitEnd) -> bool {
        if self.on_air.is_some() {
            self.release_pending.get_or_insert(end);
            true
        } else {
            false
        }
    }

    /// True if a limit has just been reached and the release is asked. When several limits are
    /// reached, the first one in time gives the reason. False when nobody is on the air, and when a
    /// release is already pending (the caller retries it with `release_pending`).
    pub fn check(&mut self, now: Instant) -> bool {
        if self.release_pending.is_some() {
            return false;
        }
        let Some(on_air) = &self.on_air else {
            return false;
        };
        let limit = match on_air.activity {
            Activity::Transmit => self.time_limit,
            Activity::Tune => self.time_limit.min(TUNE_LIMIT),
        };
        // Both deadlines are measured from the start; the time limit wins a tie.
        let keep_alive_deadline = on_air
            .last_alive
            .saturating_duration_since(on_air.started)
            .saturating_add(KEEP_ALIVE_TIMEOUT);
        let (deadline, end) = if limit <= keep_alive_deadline {
            (limit, TransmitEnd::TimeLimit)
        } else {
            (keep_alive_deadline, TransmitEnd::KeepAliveLost)
        };
        if now.saturating_duration_since(on_air.started) >= deadline {
            self.release_pending = Some(end);
            true
        } else {
            false
        }
    }

    /// The reason of the release asked and not yet confirmed by the rig.
    pub fn release_pending(&self) -> Option<TransmitEnd> {
        self.release_pending
    }

    /// The rig has confirmed the release: the next client may start.
    pub fn released(&mut self) {
        self.on_air = None;
        self.release_pending = None;
    }

    /// Who is on the air. Stays `Some` while a release is pending, until `released()`: the rig is still transmitting.
    pub fn active(&self) -> Option<(Uuid, Activity)> {
        self.on_air.as_ref().map(|o| (o.client, o.activity))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: Duration = Duration::from_secs(180);

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn new_arbiter() -> (TransmitArbiter, Instant) {
        (TransmitArbiter::new(LIMIT), Instant::now())
    }

    #[test]
    fn one_client_transmits_at_a_time() {
        let (mut arbiter, t0) = new_arbiter();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        assert_eq!(arbiter.start(a, Activity::Transmit, t0), Ok(()));
        assert_eq!(
            arbiter.start(b, Activity::Transmit, t0),
            Err(TransmitEnd::Busy)
        );
        assert_eq!(arbiter.active(), Some((a, Activity::Transmit)));
    }

    #[test]
    fn the_same_client_starting_twice_keeps_its_time_limit() {
        let (mut arbiter, t0) = new_arbiter();
        let a = Uuid::new_v4();
        arbiter.start(a, Activity::Transmit, t0).unwrap();
        // Starting again every 100 ms for 179 s keeps it alive but does not restart the timer.
        for i in 1..=1790 {
            let now = t0 + ms(i * 100);
            assert_eq!(arbiter.start(a, Activity::Transmit, now), Ok(()));
            assert!(!arbiter.check(now));
        }
        assert!(arbiter.check(t0 + LIMIT));
        assert_eq!(arbiter.release_pending(), Some(TransmitEnd::TimeLimit));
    }

    #[test]
    fn the_other_activity_is_refused_while_on_the_air() {
        let (mut arbiter, t0) = new_arbiter();
        let a = Uuid::new_v4();
        arbiter.start(a, Activity::Transmit, t0).unwrap();
        assert_eq!(arbiter.start(a, Activity::Tune, t0), Err(TransmitEnd::Busy));
        assert_eq!(arbiter.active(), Some((a, Activity::Transmit)));
    }

    #[test]
    fn a_client_that_keeps_alive_is_cut_at_the_time_limit() {
        let (mut arbiter, t0) = new_arbiter();
        let a = Uuid::new_v4();
        arbiter.start(a, Activity::Transmit, t0).unwrap();
        for i in 1..720 {
            let now = t0 + ms(i * 250);
            arbiter.keep_alive(a, now);
            assert!(!arbiter.check(now), "cut early at {now:?}");
        }
        arbiter.keep_alive(a, t0 + LIMIT);
        assert!(arbiter.check(t0 + LIMIT));
        assert_eq!(arbiter.release_pending(), Some(TransmitEnd::TimeLimit));
    }

    #[test]
    fn a_silent_client_is_cut_after_one_second() {
        let (mut arbiter, t0) = new_arbiter();
        let a = Uuid::new_v4();
        arbiter.start(a, Activity::Transmit, t0).unwrap();
        assert!(!arbiter.check(t0 + ms(999)));
        assert_eq!(arbiter.release_pending(), None);
        assert!(arbiter.check(t0 + ms(1000)));
        assert_eq!(arbiter.release_pending(), Some(TransmitEnd::KeepAliveLost));
    }

    #[test]
    fn a_keep_alive_postpones_the_loss_by_one_second() {
        let (mut arbiter, t0) = new_arbiter();
        let a = Uuid::new_v4();
        arbiter.start(a, Activity::Transmit, t0).unwrap();
        arbiter.keep_alive(a, t0 + ms(800));
        assert!(!arbiter.check(t0 + ms(1799)));
        assert!(arbiter.check(t0 + ms(1800)));
    }

    #[test]
    fn a_keep_alive_of_another_client_does_not_count() {
        let (mut arbiter, t0) = new_arbiter();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        arbiter.start(a, Activity::Transmit, t0).unwrap();
        arbiter.keep_alive(b, t0 + ms(900));
        assert!(arbiter.check(t0 + ms(1000)));
        assert_eq!(arbiter.release_pending(), Some(TransmitEnd::KeepAliveLost));
    }

    #[test]
    fn another_client_cannot_stop_a_transmission() {
        let (mut arbiter, t0) = new_arbiter();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        arbiter.start(a, Activity::Transmit, t0).unwrap();
        assert!(!arbiter.stop(b, TransmitEnd::Released));
        assert_eq!(arbiter.release_pending(), None);
        assert!(arbiter.stop(a, TransmitEnd::Released));
        assert_eq!(arbiter.release_pending(), Some(TransmitEnd::Released));
    }

    #[test]
    fn stop_any_cuts_whoever_is_on_the_air() {
        let (mut arbiter, t0) = new_arbiter();
        assert!(!arbiter.stop_any(TransmitEnd::RigClosing));
        assert_eq!(arbiter.release_pending(), None);
        arbiter
            .start(Uuid::new_v4(), Activity::Transmit, t0)
            .unwrap();
        assert!(arbiter.stop_any(TransmitEnd::RigClosing));
        assert_eq!(arbiter.release_pending(), Some(TransmitEnd::RigClosing));
    }

    #[test]
    fn a_tuning_ends_after_twenty_seconds() {
        let (mut arbiter, t0) = new_arbiter();
        let a = Uuid::new_v4();
        arbiter.start(a, Activity::Tune, t0).unwrap();
        for i in 1..80 {
            let now = t0 + ms(i * 250);
            arbiter.keep_alive(a, now);
            assert!(!arbiter.check(now), "cut early at {now:?}");
        }
        arbiter.keep_alive(a, t0 + Duration::from_secs(20));
        assert!(arbiter.check(t0 + Duration::from_secs(20)));
        assert_eq!(arbiter.release_pending(), Some(TransmitEnd::TimeLimit));
    }

    #[test]
    fn a_silent_tuning_is_cut_after_one_second() {
        let (mut arbiter, t0) = new_arbiter();
        arbiter.start(Uuid::new_v4(), Activity::Tune, t0).unwrap();
        assert!(!arbiter.check(t0 + ms(999)));
        assert!(arbiter.check(t0 + ms(1000)));
        assert_eq!(arbiter.release_pending(), Some(TransmitEnd::KeepAliveLost));
    }

    #[test]
    fn a_tuning_never_exceeds_the_time_limit() {
        let mut arbiter = TransmitArbiter::new(Duration::from_secs(10));
        let t0 = Instant::now();
        let a = Uuid::new_v4();
        arbiter.start(a, Activity::Tune, t0).unwrap();
        for i in 1..40 {
            let now = t0 + ms(i * 250);
            arbiter.keep_alive(a, now);
            assert!(!arbiter.check(now), "cut early at {now:?}");
        }
        arbiter.keep_alive(a, t0 + Duration::from_secs(10));
        assert!(arbiter.check(t0 + Duration::from_secs(10)));
        assert_eq!(arbiter.release_pending(), Some(TransmitEnd::TimeLimit));
    }

    #[test]
    fn the_first_limit_in_time_gives_the_reason() {
        // Silent at 1 s, checked only at 200 s: the keep-alive was lost first.
        let (mut arbiter, t0) = new_arbiter();
        arbiter
            .start(Uuid::new_v4(), Activity::Transmit, t0)
            .unwrap();
        assert!(arbiter.check(t0 + Duration::from_secs(200)));
        assert_eq!(arbiter.release_pending(), Some(TransmitEnd::KeepAliveLost));

        // Alive until 179.9 s, checked at 200 s: the time limit (180 s) comes before 180.9 s.
        let (mut arbiter, t0) = new_arbiter();
        let a = Uuid::new_v4();
        arbiter.start(a, Activity::Transmit, t0).unwrap();
        arbiter.keep_alive(a, t0 + ms(179_900));
        assert!(arbiter.check(t0 + Duration::from_secs(200)));
        assert_eq!(arbiter.release_pending(), Some(TransmitEnd::TimeLimit));
    }

    #[test]
    fn the_first_reason_is_kept_until_the_release_is_done() {
        let (mut arbiter, t0) = new_arbiter();
        let a = Uuid::new_v4();
        arbiter.start(a, Activity::Transmit, t0).unwrap();
        assert!(arbiter.stop(a, TransmitEnd::ClientGone));
        assert!(!arbiter.check(t0 + Duration::from_secs(500)));
        // A later request does not replace the first reason.
        assert!(arbiter.stop_any(TransmitEnd::RigError));
        assert_eq!(arbiter.release_pending(), Some(TransmitEnd::ClientGone));
    }

    #[test]
    fn nobody_starts_until_the_release_is_done() {
        let (mut arbiter, t0) = new_arbiter();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        arbiter.start(a, Activity::Transmit, t0).unwrap();
        assert!(arbiter.stop(a, TransmitEnd::Released));
        // The rig is still on the air.
        assert_eq!(arbiter.active(), Some((a, Activity::Transmit)));
        assert_eq!(
            arbiter.start(b, Activity::Transmit, t0 + ms(10)),
            Err(TransmitEnd::Busy)
        );
        assert_eq!(
            arbiter.start(a, Activity::Transmit, t0 + ms(10)),
            Err(TransmitEnd::Busy)
        );
        arbiter.keep_alive(a, t0 + ms(20));
        assert_eq!(arbiter.release_pending(), Some(TransmitEnd::Released));
        arbiter.released();
        assert_eq!(arbiter.release_pending(), None);
        assert_eq!(arbiter.active(), None);
        assert_eq!(arbiter.start(b, Activity::Transmit, t0 + ms(30)), Ok(()));
    }

    #[test]
    fn a_keep_alive_does_not_postpone_a_pending_release() {
        let (mut arbiter, t0) = new_arbiter();
        let a = Uuid::new_v4();
        arbiter.start(a, Activity::Transmit, t0).unwrap();
        assert!(arbiter.check(t0 + ms(1000)));
        arbiter.keep_alive(a, t0 + ms(1100));
        assert_eq!(arbiter.release_pending(), Some(TransmitEnd::KeepAliveLost));
    }

    #[test]
    fn an_instant_earlier_than_the_start_does_not_panic() {
        let (mut arbiter, t0) = new_arbiter();
        let a = Uuid::new_v4();
        let later = t0 + Duration::from_secs(5);
        arbiter.start(a, Activity::Transmit, later).unwrap();
        arbiter.keep_alive(a, t0);
        assert_eq!(arbiter.start(a, Activity::Transmit, t0), Ok(()));
        assert!(!arbiter.check(t0));
    }
}
