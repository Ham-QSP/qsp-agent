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

//! The preparation of the resources of a session: the rig, the audio capture and, for a client that may transmit, the
//! audio output open in parallel, and the session follows where each one stands.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use hamlib::rig::RigPower;
use tokio::sync::watch;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::audio::{AudioEncodedFrame, AudioSink, AudioSource, SHORTEST_TAIL};
use crate::hardware::transceiver::transceiver_manager::TransceiverManager;
use crate::on_demand::{Availability, Lease, OnDemand};
use crate::subsystem_status::{SubsystemStatus, SubsystemStatuses, SubsystemStep};
use crate::webrtc::webrtc_session_manager::{
    AudioOutputResource, AudioResource, TransceiverResource,
};

/// The waits before each new attempt to open the audio once the rig is ready (a USB sound card appears a few
/// seconds after the rig is powered on).
pub const AUDIO_RETRY_DELAYS: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
];

/// An audio output that still does not open is tried again this often: a card may come back without the rig.
pub const OUTPUT_RETRY: Duration = Duration::from_secs(15);
/// An audio output in use is checked this often: its loss cuts the client on the air.
const OUTPUT_CHECK: Duration = Duration::from_millis(200);

/// One that is lost before this long is opened again after `output_retry` only.
const OUTPUT_LASTS: Duration = Duration::from_secs(10);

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
    pub audio: watch::Receiver<Option<flume::Receiver<AudioEncodedFrame>>>,
    /// Where the voice of the client goes while it is on the air; `None` while no audio output is open for it.
    pub voice: watch::Receiver<Option<Arc<dyn AudioSink>>>,
}

pub struct ResourcePreparation {
    pub audio_retry_delays: Vec<Duration>,
    /// Then the audio output is tried again this often.
    pub output_retry: Duration,
    /// The rig is powered on if it was turned off while its link stayed open.
    pub auto_power: bool,
}

impl ResourcePreparation {
    /// Starts the preparation; the task holds the leases until it is aborted (session dropped).
    pub fn start(
        &self,
        audio: AudioResource,
        output: AudioOutputResource,
        transceiver: TransceiverResource,
        client: ClientAccess,
    ) -> (SessionResourcesView, tokio::task::JoinHandle<()>) {
        let preparation = Preparation {
            statuses: watch::channel(SubsystemStatuses::default()).0,
            transceiver: watch::channel(None).0,
            audio: watch::channel(None).0,
            voice: watch::channel(None).0,
            audio_retry_delays: self.audio_retry_delays.clone(),
            output_retry: self.output_retry,
            auto_power: self.auto_power,
        };
        let view = SessionResourcesView {
            client,
            statuses: preparation.statuses.subscribe(),
            transceiver: preparation.transceiver.subscribe(),
            audio: preparation.audio.subscribe(),
            voice: preparation.voice.subscribe(),
        };
        let task = tokio::spawn(async move {
            // The leases stay in this task, which ends only when it is aborted: the resources are held as long as
            // the session lives. A lease an aborted `acquire` returns later is dropped with the output of its
            // blocking task, that nobody waits for anymore.
            let _leases = tokio::join!(
                preparation.prepare_transceiver(transceiver),
                preparation.prepare_audio(audio),
                preparation.keep_output(output, client)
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
    audio: watch::Sender<Option<flume::Receiver<AudioEncodedFrame>>>,
    voice: watch::Sender<Option<Arc<dyn AudioSink>>>,
    audio_retry_delays: Vec<Duration>,
    output_retry: Duration,
    auto_power: bool,
}

type AudioLease = Lease<Box<dyn AudioSource>>;
type OutputLease = Lease<Box<dyn AudioSink>>;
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
struct SessionOutput {
    lease: Mutex<Option<OutputLease>>,
    /// The sound card itself, which the session of another client may keep open: what this one left in it can be cleared
    /// after its end. Only who is on the air clears it.
    card: Weak<Box<dyn AudioSink>>,
}

impl SessionOutput {
    fn new(lease: OutputLease) -> Self {
        Self {
            card: lease.downgrade(),
            lease: Mutex::new(Some(lease)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<OutputLease>> {
        self.lease.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl AudioSink for SessionOutput {
    fn push(&self, samples: &[f32]) {
        if let Some(output) = self.lock().as_ref() {
            output.push(samples);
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
        self.lock().as_ref().is_none_or(|output| output.is_lost())
    }

    fn plays(&self) -> bool {
        self.lock().as_ref().is_some_and(|output| output.plays())
    }
}

/// The audio output published to the session, until it is dropped.
struct PublishedOutput<'a> {
    voice: &'a watch::Sender<Option<Arc<dyn AudioSink>>>,
    output: Arc<SessionOutput>,
}

impl<'a> PublishedOutput<'a> {
    fn new(voice: &'a watch::Sender<Option<Arc<dyn AudioSink>>>, lease: OutputLease) -> Self {
        let output = Arc::new(SessionOutput::new(lease));
        voice.send_replace(Some(output.clone()));
        Self { voice, output }
    }
}

impl Drop for PublishedOutput<'_> {
    fn drop(&mut self) {
        self.voice.send_replace(None);
        // Unlocked first: the closing of the sound card may take a while
        let lease = self.output.lock().take();
        drop(lease);
    }
}

impl Preparation {
    fn set_transceiver(&self, status: SubsystemStatus) {
        self.statuses.send_modify(|s| s.transceiver = status);
    }

    fn set_audio(&self, status: SubsystemStatus) {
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
    async fn prepare_audio(&self, audio: AudioResource) -> Option<AudioLease> {
        let lease = self
            .open_sound(&audio, "audio", None, |status| self.set_audio(status))
            .await?;
        self.audio.send_replace(Some(lease.subscribe()));
        self.set_audio(SubsystemStatus::Ready);
        Some(lease)
    }

    /// Holds the audio output open for a client that may transmit, and opens it again when it is lost. The clients are
    /// not told of its state: a start without it is refused.
    async fn keep_output(&self, output: AudioOutputResource, client: ClientAccess) {
        if !client.can_transmit {
            return;
        }
        while let Some(lease) = self
            .open_sound(&output, "audio output", Some(self.output_retry), |_| {})
            .await
        {
            let opened = Instant::now();
            let published = PublishedOutput::new(&self.voice, lease);
            while !published.output.is_lost() {
                tokio::time::sleep(OUTPUT_CHECK).await;
            }
            error!(
                "The audio output is lost: the client {} does not transmit until it is open again",
                client.id
            );
            // First: no start gets it from now on
            self.voice.send_replace(None);
            let manager = self.transceiver.borrow().clone();
            let mut power = manager.as_ref().map(|manager| manager.power_updates());
            if let Some(power) = &mut power {
                power.borrow_and_update();
            }
            if let Some(manager) = manager {
                manager.stop_without_audio(client.id);
            }
            drop(published);
            // One that opens and does not last is not opened again and again
            let wait = match self.audio_retry_delays.first() {
                Some(delay) if opened.elapsed() >= OUTPUT_LASTS => *delay,
                _ => self.output_retry,
            };
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                _ = powered_on(power.as_mut()) => {}
            }
        }
    }

    /// Opens a sound card at once, then, if it fails, again once the rig is ready (a sound card of the rig appears
    /// after it), and again each time the rig is powered on while it does not open, or after each `retry`. `tell` gets
    /// where it stands, until it is open.
    async fn open_sound<R: Send + Sync + 'static>(
        &self,
        sound: &Arc<OnDemand<R>>,
        name: &str,
        retry: Option<Duration>,
        tell: impl Fn(SubsystemStatus),
    ) -> Option<Lease<R>> {
        tell(SubsystemStatus::Initialization(SubsystemStep::AudioOpening));
        let error = match acquire(sound).await {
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
            match attempts(sound, &delays, &tell, message).await {
                Ok(lease) => return Some(lease),
                Err(last) => message = last,
            }
            warn!("The {name} failed to open: {message}");
            tell(SubsystemStatus::Error(message.clone()));
            // The rig powered on may bring its sound card back
            loop {
                let Some(retry) = retry else {
                    if !powered_on(Some(&mut power)).await {
                        return None;
                    }
                    break;
                };
                tokio::select! {
                    on = powered_on(Some(&mut power)) => match on {
                        true => break,
                        false => return None,
                    },
                    () = tokio::time::sleep(retry) => match acquire(sound).await {
                        Ok(lease) => return Some(lease),
                        Err(error) => {
                            debug!("The {name} still does not open: {error}");
                            message = error.to_string();
                        }
                    },
                }
            }
            info!("The rig is on, the {name} is opened again");
            delays = std::iter::once(Duration::ZERO)
                .chain(self.audio_retry_delays.iter().copied())
                .collect();
        }
    }
}

/// Waits until the rig is powered on; false when it is closed. Without a rig, it waits for ever.
async fn powered_on(power: Option<&mut watch::Receiver<Option<RigPower>>>) -> bool {
    let Some(power) = power else {
        return std::future::pending().await;
    };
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
    use crate::webrtc::session_tests::{dummy_transceiver, hamlib_test_guard};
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
            output_retry: Duration::from_millis(100),
            auto_power: false,
        }
    }

    /// An audio capture that opens while `opens` says so, counting its openings; closed with its last lease.
    fn audio(
        opens: impl Fn() -> bool + Send + Sync + 'static,
    ) -> (AudioResource, Arc<AtomicUsize>) {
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
    fn output() -> AudioOutputResource {
        output_that(|| true).0
    }

    /// An audio output that opens while `opens` says so, and each one opened; closed with its last lease.
    fn output_that(
        opens: impl Fn() -> bool + Send + Sync + 'static,
    ) -> (AudioOutputResource, Arc<Mutex<Vec<Weak<TestSink>>>>) {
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
        let (audio, _) = audio(|| true);

        let (view, task) = preparation().start(audio, output(), dummy_rig(), client());

        statuses_when(&view, |s| {
            s.transceiver == SubsystemStatus::Ready && s.audio == SubsystemStatus::Ready
        })
        .await;
        assert!(view.transceiver.borrow().is_some());
        assert!(view.audio.borrow().is_some());
        finish(view, task).await;
    }

    fn hears(view: &SessionResourcesView) -> bool {
        view.voice.borrow().is_some()
    }

    #[tokio::test]
    async fn the_output_opens_for_a_client_that_may_transmit_and_closes_with_its_session() {
        let _guard = hamlib_test_guard().await;
        let (output, opened) = output_that(|| true);
        let (view, task) = preparation().start(
            audio(|| true).0,
            output.clone(),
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
        assert!(!output.is_open() && sink.upgrade().is_none());
        assert!(voice.is_lost() && !voice.plays() && !voice.starts_again());
        voice.push(&[0.5]);
        drop((voice, view));
    }

    #[tokio::test]
    async fn the_output_stays_closed_for_a_client_that_only_listens() {
        let _guard = hamlib_test_guard().await;
        let (output, opened) = output_that(|| true);
        let (view, task) =
            preparation().start(audio(|| true).0, output.clone(), dummy_rig(), client());
        statuses_when(&view, |s| settled(&s.transceiver) && settled(&s.audio)).await;

        assert!(!hears(&view) && !output.is_open());
        assert!(opened.lock().unwrap().is_empty());
        finish(view, task).await;
    }

    #[tokio::test]
    async fn an_output_that_does_not_open_delays_and_breaks_nothing_else() {
        let _guard = hamlib_test_guard().await;
        let (release, gate) = flume::unbounded::<()>();
        let (output, _) = output_that(move || gate.recv_timeout(TIMEOUT).is_ok());
        let (view, task) = preparation().start(
            audio(|| true).0,
            output,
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
    async fn the_output_is_tried_again_like_the_capture() {
        let _guard = hamlib_test_guard().await;
        let rig_on = Arc::new(AtomicBool::new(false));
        let sound_card = rig_on.clone();
        let (output, _) = output_that(move || sound_card.load(Ordering::SeqCst));
        let transceiver = rig(move || {
            thread::sleep(Duration::from_millis(200));
            rig_on.store(true, Ordering::SeqCst);
            Ok(dummy_transceiver())
        });

        let (view, task) = preparation().start(
            audio(|| true).0,
            output,
            transceiver,
            client_that_transmits(),
        );

        assert!(until(|| hears(&view)).await);
        finish(view, task).await;
    }

    /// The rig stays on: only the time that passes brings it back.
    #[tokio::test]
    async fn an_output_that_comes_back_late_is_opened_until_the_session_ends() {
        let _guard = hamlib_test_guard().await;
        let available = Arc::new(AtomicBool::new(false));
        let attempts = Arc::new(AtomicUsize::new(0));
        let (plugged, counted) = (available.clone(), attempts.clone());
        let (output, _) = output_that(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            plugged.load(Ordering::SeqCst)
        });
        let start = || {
            preparation().start(
                audio(|| true).0,
                output.clone(),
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
    async fn a_lost_output_cuts_the_client_then_opens_again() {
        let _guard = hamlib_test_guard().await;
        let available = Arc::new(AtomicBool::new(true));
        let plugged = available.clone();
        let (output, opened) = output_that(move || plugged.load(Ordering::SeqCst));
        let client = client_that_transmits();
        let (view, task) = preparation().start(audio(|| true).0, output, dummy_rig(), client);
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
        let (audio, _) = audio(|| false);
        let transceiver = rig(|| Err(anyhow!("the rig does not answer")));

        let (view, task) = preparation().start(audio, output(), transceiver, client());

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
        assert!(view.audio.borrow().is_none());
        finish(view, task).await;
    }

    #[tokio::test]
    async fn the_audio_waits_for_the_transceiver_then_opens() {
        let _guard = hamlib_test_guard().await;
        let rig_on = Arc::new(AtomicBool::new(false));
        let sound_card = rig_on.clone();
        let (audio, _) = audio(move || sound_card.load(Ordering::SeqCst));
        let transceiver = rig(move || {
            thread::sleep(Duration::from_millis(200));
            rig_on.store(true, Ordering::SeqCst);
            Ok(dummy_transceiver())
        });

        let (view, task) = preparation().start(audio, output(), transceiver, client());

        statuses_when(&view, |s| {
            s.audio == SubsystemStatus::Initialization(SubsystemStep::AudioWaitingForTransceiver)
        })
        .await;
        statuses_when(&view, |s| s.audio == SubsystemStatus::Ready).await;
        assert!(view.audio.borrow().is_some());
        finish(view, task).await;
    }

    #[tokio::test]
    async fn an_external_sound_card_is_ready_before_the_rig() {
        let _guard = hamlib_test_guard().await;
        let (audio, _) = audio(|| true);
        let transceiver = rig(|| {
            thread::sleep(Duration::from_millis(300));
            Ok(dummy_transceiver())
        });

        let (view, task) = preparation().start(audio, output(), transceiver, client());

        let statuses = statuses_when(&view, |s| s.audio == SubsystemStatus::Ready).await;
        assert_eq!(
            statuses.transceiver,
            SubsystemStatus::Initialization(SubsystemStep::TransceiverConnecting)
        );
        statuses_when(&view, |s| s.transceiver == SubsystemStatus::Ready).await;
        finish(view, task).await;
    }

    #[tokio::test]
    async fn the_audio_error_comes_after_the_retries() {
        let _guard = hamlib_test_guard().await;
        let (audio, audio_starts) = audio(|| false);
        let preparation = preparation();

        let (view, task) = preparation.start(audio, output(), dummy_rig(), client());

        let statuses = statuses_when(&view, |s| settled(&s.audio)).await;
        assert_eq!(
            statuses.audio,
            SubsystemStatus::Error("no audio input device".to_string())
        );
        assert_eq!(statuses.transceiver, SubsystemStatus::Ready);
        assert_eq!(
            audio_starts.load(Ordering::SeqCst),
            1 + preparation.audio_retry_delays.len()
        );
        finish(view, task).await;
    }

    #[tokio::test]
    async fn the_audio_is_tried_again_when_the_rig_is_powered_on() {
        let _guard = hamlib_test_guard().await;
        let sound_card = Arc::new(AtomicBool::new(false));
        let present = sound_card.clone();
        let (audio, _) = audio(move || present.load(Ordering::SeqCst));

        let (view, task) = preparation().start(audio, output(), dummy_rig(), client());
        statuses_when(&view, |s| matches!(s.audio, SubsystemStatus::Error(_))).await;
        assert!(view.audio.borrow().is_none());
        let manager = view.transceiver.borrow().clone().expect("the rig is ready");

        manager.set_power(RigPower::Off).unwrap();
        sound_card.store(true, Ordering::SeqCst);
        manager.set_power(RigPower::On).unwrap();

        statuses_when(&view, |s| s.audio == SubsystemStatus::Ready).await;
        assert!(view.audio.borrow().is_some());
        drop(manager);
        finish(view, task).await;
    }

    #[tokio::test]
    async fn aborting_the_task_releases_the_leases() {
        let _guard = hamlib_test_guard().await;
        let (audio, _) = audio(|| true);
        let transceiver = dummy_rig();
        let (view, task) =
            preparation().start(audio.clone(), output(), transceiver.clone(), client());
        statuses_when(&view, |s| {
            s.transceiver == SubsystemStatus::Ready && s.audio == SubsystemStatus::Ready
        })
        .await;
        assert!(transceiver.is_open() && audio.is_open());

        finish(view, task).await;

        assert!(!transceiver.is_open());
        assert!(!audio.is_open());
    }

    #[tokio::test]
    async fn aborting_the_task_while_the_rig_opens_releases_its_lease() {
        let _guard = hamlib_test_guard().await;
        let (audio, _) = audio(|| true);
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
        let (view, task) = preparation().start(audio, output(), transceiver.clone(), client());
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
