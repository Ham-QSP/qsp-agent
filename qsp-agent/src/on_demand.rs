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

use anyhow::{anyhow, Result};
use std::ops::Deref;
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::thread;
use std::time::Duration;
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::sync::watch;
use tracing::info;

/// Runs something that blocks (a call to the rig, its closing). On a worker of the async runtime, the other tasks
/// go on elsewhere meanwhile; a runtime of one thread has no elsewhere, and blocks.
pub(crate) fn off_the_runtime<T>(blocking: impl FnOnce() -> T) -> T {
    match Handle::try_current() {
        Ok(runtime) if runtime.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(blocking)
        }
        _ => blocking(),
    }
}

/// Opens a resource for the first lease, shares it between the leases, and closes it (drops it) once no lease
/// has been held for the idle delay.
/// What is done with the resource before it is dropped.
type Stop<R> = Box<dyn Fn(&R) + Send + Sync>;

/// Where a resource stands, as published to those who watch it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Availability {
    Closed,
    Opening,
    Open,
    /// The last opening failed, with its error.
    Failed(String),
}

const RETIRED: &str = "the agent stops";

pub struct OnDemand<R> {
    name: &'static str,
    start: Box<dyn Fn() -> Result<R> + Send + Sync>,
    /// Called with the resource before it is dropped.
    stop: Option<Stop<R>>,
    idle_delay: Duration,
    state: Mutex<State<R>>,
    /// Woken when an opening ends, for the callers that wait for it.
    opened: Condvar,
    availability: watch::Sender<Availability>,
}

struct State<R> {
    resource: Option<Arc<R>>,
    leases: usize,
    /// Changes at each acquire and each last release: a pending close only counts if it is still the latest.
    generation: u64,
    /// The opening running (outside the lock), if any.
    opening: Option<Arc<Opening>>,
    /// The agent stops: no lease is given anymore.
    retired: bool,
}

/// One opening and its outcome, held by those who wait for it: a later opening cannot hide it from them.
#[derive(Default)]
struct Opening {
    /// Set once, when the opening ends: the error if it failed.
    outcome: OnceLock<Option<String>>,
}

/// Ends an opening whatever happens, even if `start` panics: waiters are never left hanging.
struct OpeningGuard<'a, R> {
    owner: &'a OnDemand<R>,
    opening: &'a Opening,
    done: bool,
}

impl<R> Drop for OpeningGuard<'_, R> {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let mut state = self.owner.state.lock().unwrap_or_else(|e| e.into_inner());
        let message = "opening panicked".to_string();
        state.opening = None;
        let _ = self.opening.outcome.set(Some(message.clone()));
        self.owner
            .availability
            .send_replace(Availability::Failed(message));
        self.owner.opened.notify_all();
    }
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
                opening: None,
                retired: false,
            }),
            opened: Condvar::new(),
            availability: watch::channel(Availability::Closed).0,
        })
    }

    /// A lease on the resource, opened first if it is not. It blocks while the resource opens, and callers that
    /// come meanwhile wait for that same opening and share its outcome (the resource, or the same error). A failed
    /// opening is not kept: a call made after it tries again.
    pub fn acquire(self: &Arc<Self>) -> Result<Lease<R>> {
        let mut state = self.state.lock().unwrap();
        loop {
            if state.retired {
                return Err(anyhow!(RETIRED));
            }
            if let Some(resource) = state.resource.clone() {
                return Ok(self.lease(&mut state, resource));
            }
            let Some(opening) = state.opening.clone() else {
                break;
            };
            while opening.outcome.get().is_none() {
                state = self.opened.wait(state).unwrap();
            }
            if let Some(message) = opening.outcome.get().unwrap() {
                return Err(anyhow!("{message}"));
            }
        }

        // The opening runs outside the lock: the state stays readable, and a close cannot start meanwhile as there
        // is no resource to close.
        let opening = Arc::new(Opening::default());
        state.opening = Some(opening.clone());
        self.availability.send_replace(Availability::Opening);
        drop(state);

        let mut guard = OpeningGuard {
            owner: self,
            opening: &opening,
            done: false,
        };
        let result = (self.start)();
        guard.done = true;

        let mut state = self.state.lock().unwrap();
        state.opening = None;
        let outcome = match result {
            Ok(_) if state.retired => Err(anyhow!(RETIRED)),
            result => result,
        };
        let outcome = match outcome {
            Ok(resource) => {
                info!("{} opened", self.name);
                let resource = Arc::new(resource);
                state.resource = Some(resource.clone());
                let _ = opening.outcome.set(None);
                self.availability.send_replace(Availability::Open);
                Ok(self.lease(&mut state, resource))
            }
            Err(error) => {
                let _ = opening.outcome.set(Some(error.to_string()));
                self.availability
                    .send_replace(Availability::Failed(error.to_string()));
                Err(error)
            }
        };
        self.opened.notify_all();
        outcome
    }

    fn lease(self: &Arc<Self>, state: &mut State<R>, resource: Arc<R>) -> Lease<R> {
        state.leases += 1;
        state.generation += 1;
        Lease {
            owner: self.clone(),
            resource,
        }
    }

    /// No lease is given from now on, not even by an opening that is running: the agent stops. Gives the resource
    /// if it is open, whoever uses it. Waits for a closing in progress.
    pub fn retire(&self) -> Option<Arc<R>> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.retired = true;
        state.resource.clone()
    }

    /// Follows the resource (do not keep a borrowed `watch::Ref` while calling `acquire` or `is_open`): `Opening` while it opens, `Open`, `Failed` with the error, `Closed`.
    pub fn availability(&self) -> watch::Receiver<Availability> {
        self.availability.subscribe()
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
            // The last lease may be dropped by an async task
            off_the_runtime(|| self.close(&mut state));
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
        if let Some(resource) = state.resource.take() {
            if let Some(stop) = &self.stop {
                stop(&resource);
            }
            drop(resource);
            info!("{} closed", self.name);
            self.availability.send_replace(Availability::Closed);
        }
    }
}

impl<R: Send + Sync + 'static> Lease<R> {
    /// The shared resource as long as somebody holds it open, without holding it open.
    pub fn downgrade(&self) -> Weak<R> {
        Arc::downgrade(&self.resource)
    }

    /// The shared resource, for the tests that check it is the same one.
    #[cfg(test)]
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

    #[test]
    fn a_retired_resource_is_given_back_and_no_longer_leased() {
        let (resource, starts, drops) = counting(DELAY);
        let lease = resource.acquire().unwrap();

        let retired = resource.retire().expect("the resource is open");

        assert!(Arc::ptr_eq(&retired, &lease.resource()));
        assert!(resource.acquire().is_err());
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_resource_retired_while_it_opens_is_leased_to_nobody() {
        let (resource, starts) = slow(false);
        let opener = {
            let resource = resource.clone();
            thread::spawn(move || resource.acquire().err().map(|e| e.to_string()))
        };
        while starts.load(Ordering::SeqCst) == 0 {
            thread::yield_now();
        }

        assert!(resource.retire().is_none());

        assert_eq!(opener.join().unwrap().as_deref(), Some("the agent stops"));
        assert!(!resource.is_open());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn closing_a_resource_from_a_task_does_not_block_the_runtime() {
        let (closing_tx, closing_rx) = std::sync::mpsc::channel::<()>();
        let closing_rx = Mutex::new(closing_rx);
        let resource = OnDemand::with_stop(
            "Test resource",
            || Ok(()),
            // Closes only once another task of the runtime has run
            move |_: &()| {
                let other = closing_rx.lock().unwrap();
                other.recv_timeout(Duration::from_secs(10)).unwrap();
            },
            Duration::ZERO,
        );
        let lease = resource.acquire().unwrap();

        let closing = tokio::spawn(async move { drop(lease) });
        let other = tokio::spawn(async move { closing_tx.send(()).unwrap() });

        other.await.unwrap();
        closing.await.unwrap();
        assert!(!resource.is_open());
    }

    fn availability_of<R: Send + Sync + 'static>(resource: &Arc<OnDemand<R>>) -> Availability {
        resource.availability().borrow().clone()
    }

    #[test]
    fn availability_follows_opening_and_closing() {
        let (resource, _, _) = counting(DELAY);
        assert_eq!(availability_of(&resource), Availability::Closed);

        let lease = resource.acquire().unwrap();
        assert_eq!(availability_of(&resource), Availability::Open);

        drop(lease);
        assert_eq!(availability_of(&resource), Availability::Open);
        thread::sleep(LONG_ENOUGH);
        assert_eq!(availability_of(&resource), Availability::Closed);
    }

    #[test]
    fn a_failed_opening_is_published() {
        let resource = OnDemand::new(
            "Test resource",
            || -> Result<()> { Err(anyhow!("boom")) },
            DELAY,
        );

        let error = resource.acquire().err().unwrap();

        assert_eq!(error.to_string(), "boom");
        assert_eq!(
            availability_of(&resource),
            Availability::Failed("boom".to_string())
        );
    }

    /// A resource whose opening takes 200 ms, then succeeds or fails, counting its calls.
    fn slow(fails: bool) -> (Arc<OnDemand<()>>, Arc<AtomicUsize>) {
        let starts = Arc::new(AtomicUsize::new(0));
        let counted = starts.clone();
        let resource = OnDemand::new(
            "Test resource",
            move || {
                counted.fetch_add(1, Ordering::SeqCst);
                thread::sleep(LONG_ENOUGH);
                if fails {
                    Err(anyhow!("boom"))
                } else {
                    Ok(())
                }
            },
            DELAY,
        );
        (resource, starts)
    }

    #[test]
    fn concurrent_callers_share_one_opening() {
        let (resource, starts) = slow(false);
        let callers: Vec<_> = (0..2)
            .map(|_| {
                let resource = resource.clone();
                thread::spawn(move || resource.acquire().unwrap())
            })
            .collect();
        thread::sleep(LONG_ENOUGH / 4);
        assert_eq!(availability_of(&resource), Availability::Opening);

        let leases: Vec<_> = callers.into_iter().map(|c| c.join().unwrap()).collect();

        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert!(Arc::ptr_eq(&leases[0].resource(), &leases[1].resource()));
        assert_eq!(availability_of(&resource), Availability::Open);
    }

    #[test]
    fn concurrent_callers_share_a_failed_opening() {
        let (resource, starts) = slow(true);
        let callers: Vec<_> = (0..2)
            .map(|_| {
                let resource = resource.clone();
                thread::spawn(move || resource.acquire().err().unwrap().to_string())
            })
            .collect();

        for caller in callers {
            assert_eq!(caller.join().unwrap(), "boom");
        }
        assert_eq!(starts.load(Ordering::SeqCst), 1);

        assert!(resource.acquire().is_err());
        assert_eq!(starts.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_waiter_gets_the_error_of_its_opening_and_a_later_caller_opens_again() {
        use std::sync::mpsc;
        let starts = Arc::new(AtomicUsize::new(0));
        let counted = starts.clone();
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let (entered_tx, go_rx) = (Mutex::new(entered_tx), Mutex::new(go_rx));
        let resource = OnDemand::new(
            "Test resource",
            move || -> Result<()> {
                let n = counted.fetch_add(1, Ordering::SeqCst) + 1;
                entered_tx.lock().unwrap().send(()).unwrap();
                go_rx.lock().unwrap().recv().unwrap();
                Err(anyhow!("boom {n}"))
            },
            DELAY,
        );
        let call = |resource: &Arc<OnDemand<()>>| {
            let resource = resource.clone();
            thread::spawn(move || resource.acquire().err().unwrap().to_string())
        };

        let opener = call(&resource);
        entered_rx.recv().unwrap(); // opening 1 is running
        let waiter = call(&resource);
        thread::sleep(Duration::from_millis(100)); // the waiter waits for opening 1
        go_tx.send(()).unwrap();
        assert_eq!(opener.join().unwrap(), "boom 1");
        assert_eq!(waiter.join().unwrap(), "boom 1");

        // A caller after the failure opens again
        let third = call(&resource);
        entered_rx.recv().unwrap();
        go_tx.send(()).unwrap();
        assert_eq!(third.join().unwrap(), "boom 2");
        assert_eq!(starts.load(Ordering::SeqCst), 2);
    }
}
