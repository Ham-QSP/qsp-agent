/*
This program is free software: you can redistribute it and/or modify
it under the terms of the GNU General Public License as published by
the Free Software Foundation, either version 3 of the License,
or (at your option) any later version.

This program is distributed in the hope that it will be useful,
but WITHOUT ANY WARRANTY; without even the implied warranty of
MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
GNU General Public License for more details.

You should have received a copy of the GNU General Public License
along with this program. If not, see <https://www.gnu.org/licenses/>
 */

//! The preparation of the resources of a session: the rig and the audio capture open in parallel, and the session follows
//! where each one stands. The audio output opens next, for a client that may transmit with a rig that can.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use hamlib::rig::RigPower;
use tokio::sync::{watch, Notify};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::audio::{AudioEncodedFrame, AudioSink, AudioSource, SHORTEST_TAIL};
use crate::hardware::transceiver::transceiver_manager::TransceiverManager;
use crate::on_demand::{Availability, Lease, OnDemand};
use crate::subsystem_status::{SubsystemStatus, SubsystemStatuses, SubsystemStep};
use crate::webrtc::webrtc_session_manager::{
    AudioRxResource, AudioTxResource, TransceiverResource,
};

/// The waits before each new attempt to open the audio once the rig is ready (a USB sound card appears a few
/// seconds after the rig is powered on).
pub const AUDIO_RETRY_DELAYS: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
];

/// An audio output that still does not open is tried again after this long: a card may come back without the rig...
pub const AUDIO_TX_RETRY: Duration = Duration::from_secs(15);
/// ...then after twice as long each time, up to this: each attempt may write to the journal. A start refused for the lack
/// of an output does not wait.
pub const AUDIO_TX_RETRY_AT_MOST: Duration = Duration::from_secs(300);
/// An audio output in use is checked this often: its loss cuts the client on the air.
const AUDIO_TX_CHECK: Duration = Duration::from_millis(200);

/// One that is lost before this long counts as one that did not open: the next attempt comes later and later.
const AUDIO_TX_LASTS: Duration = Duration::from_secs(10);

/// Who the client of a session is for the agent, and what it may do.
#[derive(Clone, Copy, Debug)]
pub struct ClientAccess {
    /// One per session: an old session of a user can neither stop nor keep alive the transmission of the new one.
    pub id: Uuid,
    /// The right to transmit, as the signaling server gave it when the client connected.
    pub can_transmit: bool,
}

/// What a session sees of its resources, cloned by its parts (command session, audio sender, manager).
#[derive(Clone)]
pub struct SessionResourcesView {
    pub client: ClientAccess,
    pub statuses: watch::Receiver<SubsystemStatuses>,
    pub transceiver: watch::Receiver<Option<Arc<TransceiverManager>>>,
    /// The encoded audio of the capture; replaced when the capture is opened again.
    pub audio_rx: watch::Receiver<Option<flume::Receiver<AudioEncodedFrame>>>,
    /// Where the voice of the client goes while it is on the air; `None` while no audio output is open for it.
    pub voice: watch::Receiver<Option<Arc<dyn AudioSink>>>,
    /// Told when the client could not transmit because no audio output is open for it: it is tried again at once.
    pub audio_tx_wanted: Arc<Notify>,
}

pub struct ResourcePreparation {
    pub audio_retry_delays: Vec<Duration>,
    /// Then the audio output is tried again after this long, doubled each time...
    pub audio_tx_retry: Duration,
    /// ...up to this long.
    pub audio_tx_retry_at_most: Duration,
    /// The rig is powered on if it was turned off while its link stayed open.
    pub auto_power: bool,
}

impl ResourcePreparation {
    /// Starts the preparation; the task holds the leases until it is aborted (session dropped).
    pub fn start(
        &self,
        audio_rx: AudioRxResource,
        audio_tx: AudioTxResource,
        transceiver: TransceiverResource,
        client: ClientAccess,
    ) -> (SessionResourcesView, tokio::task::JoinHandle<()>) {
        let preparation = Preparation {
            statuses: watch::channel(SubsystemStatuses::default()).0,
            transceiver: watch::channel(None).0,
            audio_rx: watch::channel(None).0,
            voice: watch::channel(None).0,
            audio_retry_delays: self.audio_retry_delays.clone(),
            audio_tx_retry: self.audio_tx_retry,
            audio_tx_retry_at_most: self.audio_tx_retry_at_most,
            audio_tx_wanted: Arc::default(),
            auto_power: self.auto_power,
        };
        let view = SessionResourcesView {
            client,
            statuses: preparation.statuses.subscribe(),
            transceiver: preparation.transceiver.subscribe(),
            audio_rx: preparation.audio_rx.subscribe(),
            voice: preparation.voice.subscribe(),
            audio_tx_wanted: preparation.audio_tx_wanted.clone(),
        };
        let task = tokio::spawn(async move {
            // The leases stay in this task, which ends only when it is aborted: the resources are held as long as
            // the session lives. A lease an aborted `acquire` returns later is dropped with the output of its
            // blocking task, that nobody waits for anymore.
            let _leases = tokio::join!(
                preparation.prepare_transceiver(transceiver),
                preparation.prepare_audio_rx(audio_rx),
                preparation.keep_audio_tx(audio_tx, client)
            );
            std::future::pending::<()>().await
        });
        (view, task)
    }
}

/// The state of one preparation, owned by its task.
struct Preparation {
    statuses: watch::Sender<SubsystemStatuses>,
    transceiver: watch::Sender<Option<Arc<TransceiverManager>>>,
    audio_rx: watch::Sender<Option<flume::Receiver<AudioEncodedFrame>>>,
    voice: watch::Sender<Option<Arc<dyn AudioSink>>>,
    audio_retry_delays: Vec<Duration>,
    audio_tx_retry: Duration,
    audio_tx_retry_at_most: Duration,
    audio_tx_wanted: Arc<Notify>,
    auto_power: bool,
}

type AudioRxLease = Lease<Box<dyn AudioSource>>;
type AudioTxLease = Lease<Box<dyn AudioSink>>;
type TransceiverLease = Lease<Arc<TransceiverManager>>;

/// A lease on the resource, taken out of the runtime as the opening blocks.
async fn acquire<R: Send + Sync + 'static>(resource: &Arc<OnDemand<R>>) -> Result<Lease<R>> {
    let resource = resource.clone();
    tokio::task::spawn_blocking(move || resource.acquire())
        .await
        .unwrap_or_else(|error| Err(anyhow!("the opening failed: {error}")))
}

/// The audio output as a session sees it. The session no longer keeps it open once it is over, whoever still holds this
/// one.
struct SessionAudioTx {
    lease: Mutex<Option<AudioTxLease>>,
    /// The sound card itself, which the session of another client may keep open: what this one left in it can be cleared
    /// after its end. Only who is on the air clears it.
    card: Weak<Box<dyn AudioSink>>,
}

impl SessionAudioTx {
    fn new(lease: AudioTxLease) -> Self {
        Self {
            card: lease.downgrade(),
            lease: Mutex::new(Some(lease)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<AudioTxLease>> {
        self.lease.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl AudioSink for SessionAudioTx {
    fn push(&self, samples: &[f32]) {
        if let Some(audio_tx) = self.lock().as_ref() {
            audio_tx.push(samples);
        }
    }

    fn clear(&self) {
        if let Some(card) = self.card.upgrade() {
            card.clear();
        }
    }

    fn tail(&self) -> Duration {
        self.card
            .upgrade()
            .map_or(SHORTEST_TAIL, |card| card.tail())
    }

    /// A card that is closed has dropped what it held.
    fn starts_again(&self) -> bool {
        self.card.upgrade().is_some_and(|card| card.starts_again())
    }

    fn is_lost(&self) -> bool {
        self.lock()
            .as_ref()
            .is_none_or(|audio_tx| audio_tx.is_lost())
    }

    fn plays(&self) -> bool {
        self.lock()
            .as_ref()
            .is_some_and(|audio_tx| audio_tx.plays())
    }
}

/// The audio output published to the session, until it is dropped.
struct PublishedAudioTx<'a> {
    voice: &'a watch::Sender<Option<Arc<dyn AudioSink>>>,
    audio_tx: Arc<SessionAudioTx>,
}

impl<'a> PublishedAudioTx<'a> {
    fn new(voice: &'a watch::Sender<Option<Arc<dyn AudioSink>>>, lease: AudioTxLease) -> Self {
        let audio_tx = Arc::new(SessionAudioTx::new(lease));
        voice.send_replace(Some(audio_tx.clone()));
        Self { voice, audio_tx }
    }
}

impl Drop for PublishedAudioTx<'_> {
    fn drop(&mut self) {
        self.voice.send_replace(None);
        // Unlocked first: the closing of the sound card may take a while
        let lease = self.audio_tx.lock().take();
        drop(lease);
    }
}

impl Preparation {
    fn set_transceiver(&self, status: SubsystemStatus) {
        self.statuses.send_modify(|s| s.transceiver = status);
    }

    fn set_audio_rx(&self, status: SubsystemStatus) {
        self.statuses.send_modify(|s| s.audio = status);
    }

    async fn prepare_transceiver(
        &self,
        transceiver: TransceiverResource,
    ) -> Option<TransceiverLease> {
        // The watch, not `is_open`: that one waits for the lock a closing holds while the rig powers off
        if *transceiver.availability().borrow() != Availability::Open {
            self.set_transceiver(SubsystemStatus::Initialization(
                SubsystemStep::TransceiverConnecting,
            ));
        }
        let lease = match acquire(&transceiver).await {
            Ok(lease) => lease,
            Err(error) => {
                warn!("The transceiver failed to open: {error}");
                self.set_transceiver(SubsystemStatus::Error(error.to_string()));
                return None;
            }
        };
        let manager: Arc<TransceiverManager> = (*lease).clone();
        // The rig a first client opens is powered on by its opening, one that was turned off since is not
        if self.auto_power && manager.is_off() {
            self.set_transceiver(SubsystemStatus::Initialization(
                SubsystemStep::TransceiverPoweringOn,
            ));
            let powered = manager.clone();
            let _ = tokio::task::spawn_blocking(move || powered.power_on_if_off()).await;
        }
        // The manager comes first: who sees the rig ready finds it.
        self.transceiver.send_replace(Some(manager));
        self.set_transceiver(SubsystemStatus::Ready);
        Some(lease)
    }

    /// Opens the audio capture; once open, its encoded frames are published and it is ready.
    async fn prepare_audio_rx(&self, audio_rx: AudioRxResource) -> Option<AudioRxLease> {
        let lease = self.open_audio_rx(&audio_rx).await?;
        self.audio_rx.send_replace(Some(lease.subscribe()));
        self.set_audio_rx(SubsystemStatus::Ready);
        Some(lease)
    }

    /// Holds the audio output open for a client that may transmit, once the rig is known to be able to, and opens it again
    /// when it is lost. The clients are not told of its state: a start without it is refused.
    async fn keep_audio_tx(&self, audio_tx: AudioTxResource, client: ClientAccess) {
        if !client.can_transmit {
            return;
        }
        let Some(mut power) = self.power_of_a_rig_that_transmits().await else {
            return;
        };
        // The attempts since the last thing that could bring the sound card back
        let mut failures = 0;
        loop {
            match acquire(&audio_tx).await {
                Ok(lease) => {
                    if self.publish_audio_tx(lease, client, &mut power).await >= AUDIO_TX_LASTS {
                        failures = 0;
                    }
                }
                Err(error) if failures == self.audio_retry_delays.len() => {
                    warn!("The audio output failed to open: {error}");
                }
                Err(error) => debug!("The audio output does not open: {error}"),
            }
            let wait = self.audio_tx_wait(failures);
            tokio::select! {
                () = tokio::time::sleep(wait) => failures += 1,
                // The rig powered on may bring its sound card back
                on = powered_on(&mut power) => match on {
                    true => failures = 0,
                    false => return,
                },
                // Not a failure of its own: the next wait is no longer than this one
                () = self.audio_tx_wanted.notified() => {}
            }
        }
    }

    /// Waits for a rig that transmits; its power is followed from now on. Without one, it waits for ever.
    async fn power_of_a_rig_that_transmits(&self) -> Option<watch::Receiver<Option<RigPower>>> {
        let mut transceiver = self.transceiver.subscribe();
        let manager = transceiver
            .wait_for(|manager| {
                manager
                    .as_ref()
                    .is_some_and(|manager| manager.get_caps().transmit.ptt)
            })
            .await
            .ok()?
            .clone()?;
        let mut power = manager.power_updates();
        power.borrow_and_update();
        Some(power)
    }

    /// The wait before the attempt that follows this many failures.
    fn audio_tx_wait(&self, failures: usize) -> Duration {
        match failures.checked_sub(self.audio_retry_delays.len()) {
            None => self.audio_retry_delays[failures],
            Some(more) => {
                let times = 2u32.saturating_pow(u32::try_from(more).unwrap_or(u32::MAX));
                self.audio_tx_retry
                    .saturating_mul(times)
                    .min(self.audio_tx_retry_at_most)
            }
        }
    }

    /// Gives the audio output to the client until it is lost, and tells how long it lasted.
    async fn publish_audio_tx(
        &self,
        lease: AudioTxLease,
        client: ClientAccess,
        power: &mut watch::Receiver<Option<RigPower>>,
    ) -> Duration {
        let opened = Instant::now();
        let published = PublishedAudioTx::new(&self.voice, lease);
        while !published.audio_tx.is_lost() {
            tokio::time::sleep(AUDIO_TX_CHECK).await;
        }
        error!(
            "The audio output is lost: the client {} does not transmit until it is open again",
            client.id
        );
        // First: no start gets it from now on
        self.voice.send_replace(None);
        power.borrow_and_update();
        let manager = self.transceiver.borrow().clone();
        if let Some(manager) = manager {
            manager.stop_without_audio_tx(client.id);
        }
        opened.elapsed()
    }

    /// Opens the audio capture at once, then, if it fails, again once the rig is ready (a sound card of the rig appears
    /// after it), and again each time the rig is powered on while it does not open. The status tells where it stands,
    /// until it is open.
    async fn open_audio_rx(&self, audio_rx: &AudioRxResource) -> Option<AudioRxLease> {
        let tell = |status| self.set_audio_rx(status);
        tell(SubsystemStatus::Initialization(SubsystemStep::AudioOpening));
        let error = match acquire(audio_rx).await {
            Ok(lease) => return Some(lease),
            Err(error) => error,
        };

        let mut statuses = self.statuses.subscribe();
        if !settled(&statuses.borrow().transceiver) {
            tell(SubsystemStatus::Initialization(
                SubsystemStep::AudioWaitingForTransceiver,
            ));
        }
        let transceiver = statuses
            .wait_for(|s| settled(&s.transceiver))
            .await
            .map(|s| s.transceiver.clone())
            .unwrap_or(SubsystemStatus::Error(String::new()));
        let published = self.transceiver.borrow().clone();
        let manager = match (transceiver, published) {
            (SubsystemStatus::Ready, Some(manager)) => manager,
            _ => {
                tell(SubsystemStatus::Error(error.to_string()));
                return None;
            }
        };

        // Followed from now on: a power on during the attempts is not missed.
        let mut power = manager.power_updates();
        power.borrow_and_update();
        drop(manager);
        let mut delays = self.audio_retry_delays.clone();
        let mut message = error.to_string();
        loop {
            match attempts(audio_rx, &delays, &tell, message).await {
                Ok(lease) => return Some(lease),
                Err(last) => message = last,
            }
            warn!("The audio failed to open: {message}");
            tell(SubsystemStatus::Error(message.clone()));
            // The rig powered on may bring its sound card back
            if !powered_on(&mut power).await {
                return None;
            }
            info!("The rig is on, the audio is opened again");
            delays = std::iter::once(Duration::ZERO)
                .chain(self.audio_retry_delays.iter().copied())
                .collect();
        }
    }
}

/// Waits until the rig is powered on; false when it is closed.
async fn powered_on(power: &mut watch::Receiver<Option<RigPower>>) -> bool {
    while power.changed().await.is_ok() {
        if *power.borrow_and_update() == Some(RigPower::On) {
            return true;
        }
    }
    false
}

/// An attempt after each delay, until one opens the sound card; the error of the last one (`message` if none is made)
/// is returned otherwise.
async fn attempts<R: Send + Sync + 'static>(
    sound: &Arc<OnDemand<R>>,
    delays: &[Duration],
    tell: &impl Fn(SubsystemStatus),
    mut message: String,
) -> Result<Lease<R>, String> {
    for delay in delays {
        if !delay.is_zero() {
            tokio::time::sleep(*delay).await;
        }
        tell(SubsystemStatus::Initialization(SubsystemStep::AudioOpening));
        match acquire(sound).await {
            Ok(lease) => return Ok(lease),
            Err(error) => message = error.to_string(),
        }
    }
    Err(message)
}

fn settled(status: &SubsystemStatus) -> bool {
    matches!(status, SubsystemStatus::Ready | SubsystemStatus::Error(_))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::test_voice::TestSink;
    use crate::audio::{AudioBroadcast, AudioSource};
    use crate::hardware::transceiver::transmit::{Activity, TransmitEnd};
    use crate::on_demand::OnDemand;
    use crate::subsystem_status::{SubsystemStatus, SubsystemStep};
    use crate::webrtc::session_tests::{
        dummy_transceiver, dummy_transceiver_without_a_ptt, hamlib_test_guard,
    };
    use anyhow::{anyhow, Result};
    use hamlib::rig::RigPower;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread;
    use tokio::task::JoinHandle;

    const TIMEOUT: Duration = Duration::from_secs(10);

    fn client() -> ClientAccess {
        ClientAccess {
            id: Uuid::new_v4(),
            can_transmit: false,
        }
    }

    fn client_that_transmits() -> ClientAccess {
        ClientAccess {
            can_transmit: true,
            ..client()
        }
    }

    fn preparation() -> ResourcePreparation {
        ResourcePreparation {
            audio_retry_delays: vec![Duration::from_millis(50), Duration::from_millis(50)],
            audio_tx_retry: Duration::from_millis(100),
            audio_tx_retry_at_most: Duration::from_millis(100),
            auto_power: false,
        }
    }

    /// An audio capture that opens while `opens` says so, counting its openings; closed with its last lease.
    fn audio_rx(
        opens: impl Fn() -> bool + Send + Sync + 'static,
    ) -> (AudioRxResource, Arc<AtomicUsize>) {
        let starts = Arc::new(AtomicUsize::new(0));
        let counted = starts.clone();
        let resource = OnDemand::new(
            "Test audio",
            move || {
                counted.fetch_add(1, Ordering::SeqCst);
                if opens() {
                    Ok(Box::new(AudioBroadcast::default()) as Box<dyn AudioSource>)
                } else {
                    Err(anyhow!("no audio input device"))
                }
            },
            Duration::ZERO,
        );
        (resource, starts)
    }

    /// An audio output that opens.
    fn audio_tx() -> AudioTxResource {
        audio_tx_that(|| true).0
    }

    /// An audio output that opens while `opens` says so, and each one opened; closed with its last lease.
    fn audio_tx_that(
        opens: impl Fn() -> bool + Send + Sync + 'static,
    ) -> (AudioTxResource, Arc<Mutex<Vec<Weak<TestSink>>>>) {
        let opened: Arc<Mutex<Vec<Weak<TestSink>>>> = Arc::default();
        let sinks = opened.clone();
        let resource = OnDemand::new(
            "Test audio output",
            move || {
                if !opens() {
                    return Err(anyhow!("no audio output device"));
                }
                let sink = Arc::new(TestSink::default());
                sinks.lock().unwrap().push(Arc::downgrade(&sink));
                Ok(Box::new(sink) as Box<dyn AudioSink>)
            },
            Duration::ZERO,
        );
        (resource, opened)
    }

    /// A rig opened by `open`, closed with its last lease.
    fn rig(
        open: impl Fn() -> Result<Arc<TransceiverManager>> + Send + Sync + 'static,
    ) -> TransceiverResource {
        OnDemand::new("Test transceiver", open, Duration::ZERO)
    }

    fn dummy_rig() -> TransceiverResource {
        rig(|| Ok(dummy_transceiver()))
    }

    /// The statuses once `wanted` holds.
    async fn statuses_when(
        view: &SessionResourcesView,
        wanted: impl FnMut(&SubsystemStatuses) -> bool,
    ) -> SubsystemStatuses {
        let mut statuses = view.statuses.clone();
        let found = tokio::time::timeout(TIMEOUT, statuses.wait_for(wanted))
            .await
            .expect("the statuses within TIMEOUT")
            .expect("the statuses are published")
            .clone();
        found
    }

    fn settled(status: &SubsystemStatus) -> bool {
        matches!(status, SubsystemStatus::Ready | SubsystemStatus::Error(_))
    }

    async fn until(condition: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + TIMEOUT;
        while !condition() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        condition()
    }

    /// Ends the preparation and lets go of what the view holds, before the hamlib guard is released.
    async fn finish(view: SessionResourcesView, task: JoinHandle<()>) {
        task.abort();
        let _ = task.await;
        drop(view);
    }

    #[tokio::test]
    async fn both_resources_become_ready() {
        let _guard = hamlib_test_guard().await;
        let (audio_rx, _) = audio_rx(|| true);

        let (view, task) = preparation().start(audio_rx, audio_tx(), dummy_rig(), client());

        statuses_when(&view, |s| {
            s.transceiver == SubsystemStatus::Ready && s.audio == SubsystemStatus::Ready
        })
        .await;
        assert!(view.transceiver.borrow().is_some());
        assert!(view.audio_rx.borrow().is_some());
        finish(view, task).await;
    }

    fn hears(view: &SessionResourcesView) -> bool {
        view.voice.borrow().is_some()
    }

    #[tokio::test]
    async fn the_audio_tx_opens_for_a_client_that_may_transmit_and_closes_with_its_session() {
        let _guard = hamlib_test_guard().await;
        let (audio_tx, opened) = audio_tx_that(|| true);
        let (view, task) = preparation().start(
            audio_rx(|| true).0,
            audio_tx.clone(),
            dummy_rig(),
            client_that_transmits(),
        );
        assert!(until(|| hears(&view)).await);
        let voice = view.voice.borrow().clone().unwrap();
        voice.push(&[0.5]);
        let sink = opened.lock().unwrap()[0].clone();
        assert_eq!(sink.upgrade().unwrap().heard(), [0.5]);
        assert!(!voice.is_lost() && voice.plays());
        let starting = |is| {
            let sink = sink.upgrade().unwrap();
            sink.starting.store(is, Ordering::SeqCst);
        };
        starting(true);
        assert!(!voice.is_lost() && !voice.plays());
        starting(false);
        let starts_again = |does| {
            let sink = sink.upgrade().unwrap();
            sink.starts_again.store(does, Ordering::SeqCst);
        };
        for does in [true, false] {
            starts_again(does);
            assert_eq!(voice.starts_again(), does);
        }

        task.abort();
        let _ = task.await;

        // Even if somebody still holds the voice
        assert!(!audio_tx.is_open() && sink.upgrade().is_none());
        assert!(voice.is_lost() && !voice.plays() && !voice.starts_again());
        voice.push(&[0.5]);
        drop((voice, view));
    }

    #[tokio::test]
    async fn the_audio_tx_stays_closed_for_a_client_that_only_listens() {
        let _guard = hamlib_test_guard().await;
        let (audio_tx, opened) = audio_tx_that(|| true);
        let (view, task) =
            preparation().start(audio_rx(|| true).0, audio_tx.clone(), dummy_rig(), client());
        statuses_when(&view, |s| settled(&s.transceiver) && settled(&s.audio)).await;

        assert!(!hears(&view) && !audio_tx.is_open());
        assert!(opened.lock().unwrap().is_empty());
        finish(view, task).await;
    }

    #[tokio::test]
    async fn the_audio_tx_stays_closed_for_a_rig_without_a_ptt() {
        let _guard = hamlib_test_guard().await;
        let attempts = Arc::new(AtomicUsize::new(0));
        let counted = attempts.clone();
        let (audio_tx, _) = audio_tx_that(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            true
        });
        let (view, task) = preparation().start(
            audio_rx(|| true).0,
            audio_tx,
            rig(|| Ok(dummy_transceiver_without_a_ptt())),
            client_that_transmits(),
        );
        statuses_when(&view, |s| {
            s.transceiver == SubsystemStatus::Ready && s.audio == SubsystemStatus::Ready
        })
        .await;

        // More than the time of the retries
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(!hears(&view));
        assert_eq!(attempts.load(Ordering::SeqCst), 0);
        finish(view, task).await;
    }

    #[tokio::test]
    async fn the_audio_tx_opens_once_the_rig_is_known() {
        let _guard = hamlib_test_guard().await;
        for opens in [true, false] {
            let (release, gate) = flume::unbounded::<()>();
            let transceiver = rig(move || {
                let _ = gate.recv_timeout(TIMEOUT);
                match opens {
                    true => Ok(dummy_transceiver()),
                    false => Err(anyhow!("the rig does not answer")),
                }
            });
            let attempts = Arc::new(AtomicUsize::new(0));
            let counted = attempts.clone();
            let (audio_tx, _) = audio_tx_that(move || {
                counted.fetch_add(1, Ordering::SeqCst);
                true
            });
            let (view, task) = preparation().start(
                audio_rx(|| true).0,
                audio_tx,
                transceiver,
                client_that_transmits(),
            );
            statuses_when(&view, |s| s.audio == SubsystemStatus::Ready).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(attempts.load(Ordering::SeqCst), 0, "the rig is not known");

            drop(release);
            statuses_when(&view, |s| settled(&s.transceiver)).await;
            if opens {
                assert!(until(|| hears(&view)).await);
            } else {
                tokio::time::sleep(Duration::from_millis(200)).await;
                assert_eq!(attempts.load(Ordering::SeqCst), 0, "there is no rig");
            }
            finish(view, task).await;
        }
    }

    /// An output that is tried again after an hour only, unless something brings it forward.
    fn patient_preparation() -> ResourcePreparation {
        ResourcePreparation {
            audio_retry_delays: Vec::new(),
            audio_tx_retry: Duration::from_secs(3600),
            audio_tx_retry_at_most: Duration::from_secs(3600),
            ..preparation()
        }
    }

    #[tokio::test]
    async fn the_audio_tx_opens_when_the_rig_is_powered_on_after_the_client_connected() {
        let _guard = hamlib_test_guard().await;
        let present = Arc::new(AtomicBool::new(false));
        let attempts = Arc::new(AtomicUsize::new(0));
        let (card, counted) = (present.clone(), attempts.clone());
        let (audio_tx, _) = audio_tx_that(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            card.load(Ordering::SeqCst)
        });
        let transceiver = rig(|| {
            let transceiver = dummy_transceiver();
            transceiver.set_power(RigPower::Off).unwrap();
            Ok(transceiver)
        });
        let (view, task) = patient_preparation().start(
            audio_rx(|| true).0,
            audio_tx,
            transceiver,
            client_that_transmits(),
        );
        assert!(until(|| attempts.load(Ordering::SeqCst) == 1).await);
        let manager = view.transceiver.borrow().clone().unwrap();
        assert!(!hears(&view) && manager.is_off());

        present.store(true, Ordering::SeqCst);
        manager.set_power(RigPower::On).unwrap();

        assert!(until(|| hears(&view)).await);
        drop(manager);
        finish(view, task).await;
    }

    #[tokio::test]
    async fn an_audio_tx_that_does_not_open_is_tried_less_and_less_often() {
        let _guard = hamlib_test_guard().await;
        let attempts: Arc<Mutex<Vec<Instant>>> = Arc::default();
        let made = attempts.clone();
        let (audio_tx, _) = audio_tx_that(move || {
            made.lock().unwrap().push(Instant::now());
            false
        });
        let preparation = ResourcePreparation {
            audio_retry_delays: vec![Duration::from_millis(10); 2],
            audio_tx_retry: Duration::from_millis(50),
            audio_tx_retry_at_most: Duration::from_millis(200),
            auto_power: false,
        };
        let (view, task) = preparation.start(
            audio_rx(|| true).0,
            audio_tx,
            dummy_rig(),
            client_that_transmits(),
        );
        assert!(until(|| attempts.lock().unwrap().len() >= 8).await);

        let attempts = attempts.lock().unwrap().clone();
        let waits: Vec<u128> = attempts
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).as_millis())
            .collect();
        for (wait, at_least) in waits.iter().zip([10, 10, 50, 100, 200, 200, 200]) {
            assert!(*wait >= at_least, "{waits:?}");
        }
        // Doubled without an end, it would be 800
        assert!(waits[6] < 800, "{waits:?}");
        finish(view, task).await;
    }

    #[tokio::test]
    async fn an_audio_tx_that_is_wanted_is_tried_again_at_once() {
        let _guard = hamlib_test_guard().await;
        let present = Arc::new(AtomicBool::new(false));
        let attempts = Arc::new(AtomicUsize::new(0));
        let (card, counted) = (present.clone(), attempts.clone());
        let (audio_tx, _) = audio_tx_that(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            card.load(Ordering::SeqCst)
        });
        let (view, task) = patient_preparation().start(
            audio_rx(|| true).0,
            audio_tx,
            dummy_rig(),
            client_that_transmits(),
        );
        assert!(until(|| attempts.load(Ordering::SeqCst) == 1).await);

        view.audio_tx_wanted.notify_one();
        assert!(until(|| attempts.load(Ordering::SeqCst) == 2).await);
        assert!(!hears(&view));

        present.store(true, Ordering::SeqCst);
        view.audio_tx_wanted.notify_one();
        assert!(until(|| hears(&view)).await);
        finish(view, task).await;
    }

    #[tokio::test]
    async fn an_audio_tx_that_does_not_open_delays_and_breaks_nothing_else() {
        let _guard = hamlib_test_guard().await;
        let (release, gate) = flume::unbounded::<()>();
        let (audio_tx, _) = audio_tx_that(move || gate.recv_timeout(TIMEOUT).is_ok());
        let (view, task) = preparation().start(
            audio_rx(|| true).0,
            audio_tx,
            dummy_rig(),
            client_that_transmits(),
        );

        // While it opens, then once it has failed
        for _ in 0..2 {
            statuses_when(&view, |s| {
                s.transceiver == SubsystemStatus::Ready && s.audio == SubsystemStatus::Ready
            })
            .await;
            assert!(!hears(&view));
        }
        drop(release);
        finish(view, task).await;
    }

    #[tokio::test]
    async fn the_audio_tx_is_tried_again_like_the_capture() {
        let _guard = hamlib_test_guard().await;
        let rig_on = Arc::new(AtomicBool::new(false));
        let sound_card = rig_on.clone();
        let (audio_tx, _) = audio_tx_that(move || sound_card.load(Ordering::SeqCst));
        let transceiver = rig(move || {
            thread::sleep(Duration::from_millis(200));
            rig_on.store(true, Ordering::SeqCst);
            Ok(dummy_transceiver())
        });

        let (view, task) = preparation().start(
            audio_rx(|| true).0,
            audio_tx,
            transceiver,
            client_that_transmits(),
        );

        assert!(until(|| hears(&view)).await);
        finish(view, task).await;
    }

    /// The rig stays on: only the time that passes brings it back.
    #[tokio::test]
    async fn an_audio_tx_that_comes_back_late_is_opened_until_the_session_ends() {
        let _guard = hamlib_test_guard().await;
        let available = Arc::new(AtomicBool::new(false));
        let attempts = Arc::new(AtomicUsize::new(0));
        let (plugged, counted) = (available.clone(), attempts.clone());
        let (audio_tx, _) = audio_tx_that(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            plugged.load(Ordering::SeqCst)
        });
        let start = || {
            preparation().start(
                audio_rx(|| true).0,
                audio_tx.clone(),
                dummy_rig(),
                client_that_transmits(),
            )
        };
        let (view, task) = start();
        // At once, twice after the delays, then on and on
        assert!(until(|| attempts.load(Ordering::SeqCst) >= 6).await);
        assert!(!hears(&view));
        available.store(true, Ordering::SeqCst);
        assert!(until(|| hears(&view)).await);
        finish(view, task).await;

        available.store(false, Ordering::SeqCst);
        attempts.store(0, Ordering::SeqCst);
        let (view, task) = start();
        assert!(until(|| attempts.load(Ordering::SeqCst) >= 4).await);
        finish(view, task).await;
        let last = attempts.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(attempts.load(Ordering::SeqCst) <= last + 1, "still tried");
    }

    #[tokio::test]
    async fn a_lost_audio_tx_cuts_the_client_then_opens_again() {
        let _guard = hamlib_test_guard().await;
        let available = Arc::new(AtomicBool::new(true));
        let plugged = available.clone();
        let (audio_tx, opened) = audio_tx_that(move || plugged.load(Ordering::SeqCst));
        let client = client_that_transmits();
        let (view, task) = preparation().start(audio_rx(|| true).0, audio_tx, dummy_rig(), client);
        statuses_when(&view, |s| s.transceiver == SubsystemStatus::Ready).await;
        assert!(until(|| hears(&view)).await);
        let manager = view.transceiver.borrow().clone().unwrap();
        let start = || {
            let voice = view.voice.borrow().clone();
            let start = manager.ask_to_transmit(client.id, Activity::Transmit);
            manager.start_transmitting(start, voice)
        };
        start().unwrap();

        available.store(false, Ordering::SeqCst);
        let first = opened.lock().unwrap()[0].clone();
        let sink = first.upgrade().unwrap();
        sink.lost.store(true, Ordering::SeqCst);
        drop(sink);

        assert!(until(|| !hears(&view)).await);
        assert!(until(|| !manager.ptt()).await);
        assert!(until(|| first.upgrade().is_none()).await, "released");
        assert_eq!(start(), Err(TransmitEnd::NoAudio));

        // The sound card comes back with the rig
        manager.set_power(RigPower::Off).unwrap();
        available.store(true, Ordering::SeqCst);
        manager.set_power(RigPower::On).unwrap();
        assert!(until(|| hears(&view)).await);
        assert_eq!(start(), Ok(()));
        manager.stop_transmitting(client.id, TransmitEnd::Released);
        assert!(until(|| !manager.ptt()).await);
        drop(manager);
        finish(view, task).await;
    }

    #[tokio::test]
    async fn the_transceiver_error_is_published() {
        let _guard = hamlib_test_guard().await;
        let (audio_rx, _) = audio_rx(|| false);
        let transceiver = rig(|| Err(anyhow!("the rig does not answer")));

        let (view, task) = preparation().start(audio_rx, audio_tx(), transceiver, client());

        let statuses = statuses_when(&view, |s| settled(&s.transceiver) && settled(&s.audio)).await;
        assert_eq!(
            statuses.transceiver,
            SubsystemStatus::Error("the rig does not answer".to_string())
        );
        assert_eq!(
            statuses.audio,
            SubsystemStatus::Error("no audio input device".to_string())
        );
        assert!(view.transceiver.borrow().is_none());
        assert!(view.audio_rx.borrow().is_none());
        finish(view, task).await;
    }

    #[tokio::test]
    async fn the_audio_rx_waits_for_the_transceiver_then_opens() {
        let _guard = hamlib_test_guard().await;
        let rig_on = Arc::new(AtomicBool::new(false));
        let sound_card = rig_on.clone();
        let (audio_rx, _) = audio_rx(move || sound_card.load(Ordering::SeqCst));
        let transceiver = rig(move || {
            thread::sleep(Duration::from_millis(200));
            rig_on.store(true, Ordering::SeqCst);
            Ok(dummy_transceiver())
        });

        let (view, task) = preparation().start(audio_rx, audio_tx(), transceiver, client());

        statuses_when(&view, |s| {
            s.audio == SubsystemStatus::Initialization(SubsystemStep::AudioWaitingForTransceiver)
        })
        .await;
        statuses_when(&view, |s| s.audio == SubsystemStatus::Ready).await;
        assert!(view.audio_rx.borrow().is_some());
        finish(view, task).await;
    }

    #[tokio::test]
    async fn an_external_sound_card_is_ready_before_the_rig() {
        let _guard = hamlib_test_guard().await;
        let (audio_rx, _) = audio_rx(|| true);
        let transceiver = rig(|| {
            thread::sleep(Duration::from_millis(300));
            Ok(dummy_transceiver())
        });

        let (view, task) = preparation().start(audio_rx, audio_tx(), transceiver, client());

        let statuses = statuses_when(&view, |s| s.audio == SubsystemStatus::Ready).await;
        assert_eq!(
            statuses.transceiver,
            SubsystemStatus::Initialization(SubsystemStep::TransceiverConnecting)
        );
        statuses_when(&view, |s| s.transceiver == SubsystemStatus::Ready).await;
        finish(view, task).await;
    }

    #[tokio::test]
    async fn the_audio_rx_error_comes_after_the_retries() {
        let _guard = hamlib_test_guard().await;
        let (audio_rx, audio_rx_starts) = audio_rx(|| false);
        let preparation = preparation();

        let (view, task) = preparation.start(audio_rx, audio_tx(), dummy_rig(), client());

        let statuses = statuses_when(&view, |s| settled(&s.audio)).await;
        assert_eq!(
            statuses.audio,
            SubsystemStatus::Error("no audio input device".to_string())
        );
        assert_eq!(statuses.transceiver, SubsystemStatus::Ready);
        assert_eq!(
            audio_rx_starts.load(Ordering::SeqCst),
            1 + preparation.audio_retry_delays.len()
        );
        finish(view, task).await;
    }

    #[tokio::test]
    async fn the_audio_rx_is_tried_again_when_the_rig_is_powered_on() {
        let _guard = hamlib_test_guard().await;
        let sound_card = Arc::new(AtomicBool::new(false));
        let present = sound_card.clone();
        let (audio_rx, _) = audio_rx(move || present.load(Ordering::SeqCst));

        let (view, task) = preparation().start(audio_rx, audio_tx(), dummy_rig(), client());
        statuses_when(&view, |s| matches!(s.audio, SubsystemStatus::Error(_))).await;
        assert!(view.audio_rx.borrow().is_none());
        let manager = view.transceiver.borrow().clone().expect("the rig is ready");

        manager.set_power(RigPower::Off).unwrap();
        sound_card.store(true, Ordering::SeqCst);
        manager.set_power(RigPower::On).unwrap();

        statuses_when(&view, |s| s.audio == SubsystemStatus::Ready).await;
        assert!(view.audio_rx.borrow().is_some());
        drop(manager);
        finish(view, task).await;
    }

    #[tokio::test]
    async fn aborting_the_task_releases_the_leases() {
        let _guard = hamlib_test_guard().await;
        let (audio_rx, _) = audio_rx(|| true);
        let transceiver = dummy_rig();
        let (view, task) =
            preparation().start(audio_rx.clone(), audio_tx(), transceiver.clone(), client());
        statuses_when(&view, |s| {
            s.transceiver == SubsystemStatus::Ready && s.audio == SubsystemStatus::Ready
        })
        .await;
        assert!(transceiver.is_open() && audio_rx.is_open());

        finish(view, task).await;

        assert!(!transceiver.is_open());
        assert!(!audio_rx.is_open());
    }

    #[tokio::test]
    async fn aborting_the_task_while_the_rig_opens_releases_its_lease() {
        let _guard = hamlib_test_guard().await;
        let (audio_rx, _) = audio_rx(|| true);
        let closed = Arc::new(AtomicBool::new(false));
        let stopped = closed.clone();
        let transceiver: TransceiverResource = OnDemand::with_stop(
            "Test transceiver",
            || {
                thread::sleep(Duration::from_millis(200));
                Ok(dummy_transceiver())
            },
            move |_| stopped.store(true, Ordering::SeqCst),
            Duration::ZERO,
        );
        let (view, task) = preparation().start(audio_rx, audio_tx(), transceiver.clone(), client());
        statuses_when(&view, |s| {
            s.transceiver == SubsystemStatus::Initialization(SubsystemStep::TransceiverConnecting)
        })
        .await;

        finish(view, task).await;

        assert!(
            until(|| closed.load(Ordering::SeqCst)).await,
            "the rig opened after the abort is closed"
        );
        assert!(!transceiver.is_open());
    }
}
