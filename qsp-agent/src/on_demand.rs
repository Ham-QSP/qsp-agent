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

//! A resource that is open only while someone uses it.

use anyhow::Result;
use std::ops::Deref;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tracing::info;

/// Opens a resource for the first lease, shares it between the leases, and closes it (drops it) once no lease
/// has been held for the idle delay.
/// What is done with the resource before it is dropped.
type Stop<R> = Box<dyn Fn(&R) + Send + Sync>;

pub struct OnDemand<R> {
    name: &'static str,
    start: Box<dyn Fn() -> Result<R> + Send + Sync>,
    /// Called with the resource before it is dropped.
    stop: Option<Stop<R>>,
    idle_delay: Duration,
    state: Mutex<State<R>>,
}

struct State<R> {
    resource: Option<Arc<R>>,
    leases: usize,
    /// Changes at each acquire and each last release: a pending close only counts if it is still the latest.
    generation: u64,
}

/// A use of the resource: it stays open at least as long as the lease lives.
pub struct Lease<R: Send + Sync + 'static> {
    owner: Arc<OnDemand<R>>,
    resource: Arc<R>,
}

impl<R: Send + Sync + 'static> OnDemand<R> {
    pub fn new(
        name: &'static str,
        start: impl Fn() -> Result<R> + Send + Sync + 'static,
        idle_delay: Duration,
    ) -> Arc<Self> {
        Self::build(name, Box::new(start), None, idle_delay)
    }

    /// Like `new`, with a `stop` that sees the resource before it is dropped (a rig is powered off before its
    /// connection is closed).
    pub fn with_stop(
        name: &'static str,
        start: impl Fn() -> Result<R> + Send + Sync + 'static,
        stop: impl Fn(&R) + Send + Sync + 'static,
        idle_delay: Duration,
    ) -> Arc<Self> {
        Self::build(name, Box::new(start), Some(Box::new(stop)), idle_delay)
    }

    fn build(
        name: &'static str,
        start: Box<dyn Fn() -> Result<R> + Send + Sync>,
        stop: Option<Stop<R>>,
        idle_delay: Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            name,
            start,
            stop,
            idle_delay,
            state: Mutex::new(State {
                resource: None,
                leases: 0,
                generation: 0,
            }),
        })
    }

    /// A lease on the resource, opened first if it is not. It blocks while the resource opens, and callers that
    /// come meanwhile wait for that same opening. A failed opening is not kept: the next call tries again.
    pub fn acquire(self: &Arc<Self>) -> Result<Lease<R>> {
        let mut state = self.state.lock().unwrap();
        let resource = match &state.resource {
            Some(resource) => resource.clone(),
            None => {
                let resource = Arc::new((self.start)()?);
                info!("{} opened", self.name);
                state.resource = Some(resource.clone());
                resource
            }
        };
        state.leases += 1;
        state.generation += 1;
        Ok(Lease {
            owner: self.clone(),
            resource,
        })
    }

    #[cfg(test)]
    pub fn is_open(&self) -> bool {
        self.state.lock().unwrap().resource.is_some()
    }

    fn release(self: &Arc<Self>) {
        let mut state = self.state.lock().unwrap();
        state.leases -= 1;
        if state.leases > 0 {
            return;
        }
        state.generation += 1;
        let generation = state.generation;
        if self.idle_delay.is_zero() {
            self.close(&mut state);
            return;
        }
        drop(state);
        let owner = self.clone();
        thread::spawn(move || {
            thread::sleep(owner.idle_delay);
            let mut state = owner.state.lock().unwrap();
            if state.leases == 0 && state.generation == generation {
                owner.close(&mut state);
            }
        });
    }

    /// Stops and drops the resource, under the lock: a lease asked meanwhile waits for the close to be over, then
    /// opens the resource again (two openings of the same port would collide).
    fn close(&self, state: &mut State<R>) {
        let Some(resource) = state.resource.take() else {
            return;
        };
        if let Some(stop) = &self.stop {
            stop(&resource);
        }
        drop(resource);
        info!("{} closed", self.name);
    }
}

impl<R: Send + Sync + 'static> Lease<R> {
    /// The shared resource, for what has to hold it beyond the lease.
    pub fn resource(&self) -> Arc<R> {
        self.resource.clone()
    }
}

impl<R: Send + Sync + 'static> Deref for Lease<R> {
    type Target = R;
    fn deref(&self) -> &R {
        &self.resource
    }
}

impl<R: Send + Sync + 'static> Drop for Lease<R> {
    fn drop(&mut self) {
        self.owner.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const DELAY: Duration = Duration::from_millis(60);
    const LONG_ENOUGH: Duration = Duration::from_millis(200);

    struct Counted(Arc<AtomicUsize>);

    impl Drop for Counted {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// A resource counting its openings and its closings.
    fn counting(delay: Duration) -> (Arc<OnDemand<Counted>>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let starts = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let (started, dropped) = (starts.clone(), drops.clone());
        let resource = OnDemand::new(
            "Test resource",
            move || {
                started.fetch_add(1, Ordering::SeqCst);
                Ok(Counted(dropped.clone()))
            },
            delay,
        );
        (resource, starts, drops)
    }

    #[test]
    fn the_resource_is_started_by_the_first_lease_and_shared() {
        let (resource, starts, _) = counting(DELAY);
        assert!(!resource.is_open());
        assert_eq!(starts.load(Ordering::SeqCst), 0);

        let first = resource.acquire().unwrap();
        let second = resource.acquire().unwrap();

        assert!(resource.is_open());
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert!(Arc::ptr_eq(&first.resource(), &second.resource()));
    }

    #[test]
    fn the_resource_is_dropped_after_the_idle_delay_once_the_last_lease_is_gone() {
        let (resource, _, drops) = counting(DELAY);
        let first = resource.acquire().unwrap();
        let second = resource.acquire().unwrap();

        drop(first);
        thread::sleep(LONG_ENOUGH);
        assert_eq!(drops.load(Ordering::SeqCst), 0, "a lease is still held");

        drop(second);
        thread::sleep(DELAY / 3);
        assert_eq!(drops.load(Ordering::SeqCst), 0, "the delay has not passed");
        assert!(resource.is_open());
        thread::sleep(LONG_ENOUGH);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(!resource.is_open());
    }

    #[test]
    fn a_new_lease_cancels_the_pending_close() {
        let (resource, starts, drops) = counting(DELAY);
        drop(resource.acquire().unwrap());
        thread::sleep(DELAY / 2);

        let lease = resource.acquire().unwrap();
        thread::sleep(LONG_ENOUGH);

        assert_eq!(drops.load(Ordering::SeqCst), 0);
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        drop(lease);
    }

    #[test]
    fn a_close_scheduled_by_an_earlier_release_does_not_close_a_later_lease() {
        let (resource, _, drops) = counting(DELAY);
        drop(resource.acquire().unwrap());
        thread::sleep(DELAY / 2);
        // Another lease comes and goes: its own close is later than the first one
        drop(resource.acquire().unwrap());

        thread::sleep(DELAY * 3 / 4);
        assert_eq!(
            drops.load(Ordering::SeqCst),
            0,
            "the first timer has passed"
        );
        thread::sleep(LONG_ENOUGH);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn the_resource_is_started_again_after_it_was_dropped() {
        let (resource, starts, drops) = counting(DELAY);
        drop(resource.acquire().unwrap());
        thread::sleep(LONG_ENOUGH);
        assert_eq!(drops.load(Ordering::SeqCst), 1);

        let _lease = resource.acquire().unwrap();
        assert_eq!(starts.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_failed_start_is_not_kept() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let counted = attempts.clone();
        let resource = OnDemand::new(
            "Test resource",
            move || {
                if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err(anyhow!("the rig is off"))
                } else {
                    Ok(())
                }
            },
            DELAY,
        );

        let error = resource.acquire().err().unwrap();
        assert_eq!(error.to_string(), "the rig is off");
        assert!(!resource.is_open());

        assert!(resource.acquire().is_ok());
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn concurrent_acquires_start_the_resource_once() {
        let starts = Arc::new(AtomicUsize::new(0));
        let counted = starts.clone();
        let resource = OnDemand::new(
            "Test resource",
            move || {
                counted.fetch_add(1, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(50));
                Ok(())
            },
            DELAY,
        );

        let leases: Vec<_> = (0..8)
            .map(|_| {
                let resource = resource.clone();
                thread::spawn(move || resource.acquire().unwrap())
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();

        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert_eq!(leases.len(), 8);
    }

    #[test]
    fn a_zero_delay_drops_the_resource_with_the_last_lease() {
        let (resource, _, drops) = counting(Duration::ZERO);
        let lease = resource.acquire().unwrap();
        assert_eq!(drops.load(Ordering::SeqCst), 0);

        drop(lease);

        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(!resource.is_open());
    }

    /// A resource that notes in `events` when it starts, is stopped and is dropped.
    struct Noted(Arc<Mutex<Vec<&'static str>>>);

    impl Drop for Noted {
        fn drop(&mut self) {
            self.0.lock().unwrap().push("drop");
        }
    }

    fn noting(
        delay: Duration,
        stop_takes: Duration,
    ) -> (Arc<OnDemand<Noted>>, Arc<Mutex<Vec<&'static str>>>) {
        let events = Arc::new(Mutex::new(vec![]));
        let (started, stopped) = (events.clone(), events.clone());
        let resource = OnDemand::with_stop(
            "Test resource",
            move || {
                started.lock().unwrap().push("start");
                Ok(Noted(started.clone()))
            },
            move |_: &Noted| {
                thread::sleep(stop_takes);
                stopped.lock().unwrap().push("stop");
            },
            delay,
        );
        (resource, events)
    }

    #[test]
    fn the_stop_hook_sees_the_resource_before_it_is_dropped() {
        let (resource, events) = noting(DELAY, Duration::ZERO);
        drop(resource.acquire().unwrap());
        assert!(events.lock().unwrap().eq(&["start"]));

        thread::sleep(LONG_ENOUGH);

        assert_eq!(*events.lock().unwrap(), ["start", "stop", "drop"]);
        assert!(!resource.is_open());
    }

    #[test]
    fn a_new_lease_cancels_the_stop() {
        let (resource, events) = noting(DELAY, Duration::ZERO);
        drop(resource.acquire().unwrap());
        thread::sleep(DELAY / 2);

        let lease = resource.acquire().unwrap();
        thread::sleep(LONG_ENOUGH);

        assert_eq!(*events.lock().unwrap(), ["start"]);
        drop(lease);
    }

    #[test]
    fn a_zero_delay_stops_at_once() {
        let (resource, events) = noting(Duration::ZERO, Duration::ZERO);
        drop(resource.acquire().unwrap());
        assert_eq!(*events.lock().unwrap(), ["start", "stop", "drop"]);
    }

    #[test]
    fn a_lease_asked_while_the_resource_closes_waits_for_the_close() {
        let (resource, events) = noting(Duration::from_millis(20), Duration::from_millis(150));
        drop(resource.acquire().unwrap());
        // The delay is over and the stop hook is running
        thread::sleep(Duration::from_millis(80));

        let _lease = resource.acquire().unwrap();

        assert_eq!(*events.lock().unwrap(), ["start", "stop", "drop", "start"]);
    }
}
