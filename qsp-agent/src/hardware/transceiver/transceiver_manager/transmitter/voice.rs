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

//! The voice of the client on the air: what separates the clients from the audio input of the rig.

use super::TransceiverManager;
use crate::audio::AudioSink;
use crate::hardware::transceiver::transmit::{Activity, TransmitEnd};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Instant;
use uuid::Uuid;

/// Open from the PTT-on to the PTT-off of a transmission, to its client only.
#[derive(Default)]
pub(super) struct VoiceGate(Mutex<Gate>);

#[derive(Default)]
struct Gate {
    open: Option<OpenGate>,
    /// The transmissions with a voice so far.
    transmissions: u64,
    /// When the sound card has played all it held of the last transmission.
    silent_at: Option<Instant>,
    /// Where the last voice went.
    last: Option<Arc<dyn AudioSink>>,
}

struct OpenGate {
    client: Uuid,
    transmission: u64,
    audio_tx: Arc<dyn AudioSink>,
    heard: bool,
}

impl VoiceGate {
    /// Even after a panic elsewhere with the lock held.
    fn lock(&self) -> MutexGuard<'_, Gate> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The rig is on the air with this client.
    pub fn open(&self, client: Uuid, audio_tx: Arc<dyn AudioSink>) {
        audio_tx.clear();
        let mut gate = self.lock();
        gate.transmissions += 1;
        gate.open = Some(OpenGate {
            client,
            transmission: gate.transmissions,
            audio_tx,
            heard: false,
        });
    }

    /// The transmission is over: what is not played yet never is.
    pub fn close(&self) {
        let mut gate = self.lock();
        if let Some(open) = gate.open.take() {
            open.audio_tx.clear();
            if open.heard {
                gate.silent_at = Some(Instant::now() + open.audio_tx.tail());
                gate.last = Some(open.audio_tx);
            }
        }
    }

    /// Waits until the sound card has played what it held of the last transmission, which cannot be cleared: it is not
    /// heard with the next client on the air.
    pub fn wait_for_the_tail(&self) {
        let silent_at = self.lock().silent_at;
        if let Some(silent_at) = silent_at {
            thread::sleep(silent_at.saturating_duration_since(Instant::now()));
        }
    }

    /// The sound card starts again after an error, with some of the last voice: it is played nobody knows when.
    pub fn may_still_be_played(&self) -> bool {
        self.lock()
            .last
            .as_ref()
            .is_some_and(|audio_tx| audio_tx.starts_again())
    }
}

impl TransceiverManager {
    /// The number of the transmission of this client whose voice is played now, if any.
    pub fn voice_on_the_air(&self, client: Uuid) -> Option<u64> {
        let gate = self.transmitter.voice.lock();
        let open = gate.open.as_ref().filter(|open| open.client == client)?;
        self.no_release_due().then_some(open.transmission)
    }

    /// Plays the voice of a client into the rig, if it is still in this transmission. Never waits for the rig.
    pub fn play_voice(&self, client: Uuid, transmission: u64, samples: &[f32]) {
        // Locked until the samples are pushed: the end of the transmission clears them
        let mut gate = self.transmitter.voice.lock();
        let Some(open) = gate
            .open
            .as_mut()
            .filter(|open| (open.client, open.transmission) == (client, transmission))
        else {
            return;
        };
        if self.no_release_due() {
            open.heard = true;
            open.audio_tx.push(samples);
        }
    }

    /// From the order to stop on, the client is not heard, even if the rig has not released the PTT yet.
    fn no_release_due(&self) -> bool {
        !self.transmitter.shared.lock().release_due()
    }

    /// The audio output of this client is lost. Its transmission ends, rather than go on in silence, and so do the
    /// starts that wait. A tuning goes on. Never waits for the rig.
    pub fn stop_without_audio_tx(&self, client: Uuid) {
        let mut state = self.transmitter.shared.lock();
        for start in &mut state.starting {
            if (start.client, start.activity) == (client, Activity::Transmit) {
                start.cancelled.get_or_insert(TransmitEnd::NoAudio);
            }
        }
        if state.arbiter.active() == Some((client, Activity::Transmit)) {
            // Everyone on the frequency is told this end. `NoAudio` is a refusal: another client that waits for the
            // answer to its own start would take it for that.
            state.arbiter.stop(client, TransmitEnd::RigError);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_rig::{rig, Order};
    use super::*;
    use crate::audio::test_voice::TestSink;
    use crate::hardware::transceiver::transceiver_state::{
        TransceiverParameter, TransceiverStateMessage,
    };
    use crate::webrtc::session_tests::hamlib_test_guard;
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    use tokio::sync::mpsc::UnboundedReceiver;

    #[track_caller]
    fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !condition() {
            assert!(Instant::now() < deadline, "never: {what}");
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn start(
        manager: &TransceiverManager,
        client: Uuid,
        activity: Activity,
        sink: Option<&Arc<TestSink>>,
    ) -> Result<(), TransmitEnd> {
        let voice = sink.map(|sink| sink.clone() as Arc<dyn AudioSink>);
        manager.start_transmitting(manager.ask_to_transmit(client, activity), voice)
    }

    fn stop(manager: &TransceiverManager, client: Uuid) {
        manager.stop_transmitting(client, TransmitEnd::Released);
        wait_until("released", || !manager.transmitter.on_the_air());
    }

    /// The ends told so far, with those they are about.
    fn ends(
        updates: &mut UnboundedReceiver<TransceiverStateMessage>,
    ) -> Vec<(Option<Uuid>, TransmitEnd)> {
        std::iter::from_fn(|| updates.try_recv().ok())
            .filter_map(|update| match update.parameter {
                TransceiverParameter::Transmit { client, end, .. } => Some((client, end?)),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn only_the_client_on_the_air_is_heard_and_only_then() {
        let _guard = hamlib_test_guard().await;
        let (manager, script, _state) = rig();
        let (client, other) = (Uuid::new_v4(), Uuid::new_v4());
        let sink = Arc::new(TestSink::default());
        let play = |client, transmission, sample| {
            manager.play_voice(client, transmission, &[sample; 10]);
        };
        assert_eq!(manager.voice_on_the_air(client), None);
        for transmission in 0..3 {
            play(client, transmission, 0.1);
        }

        // Not before the rig has taken the PTT
        let gate = script.block_the_start();
        let starting = {
            let (manager, sink) = (manager.clone(), sink.clone());
            thread::spawn(move || start(&manager, client, Activity::Transmit, Some(&sink)))
        };
        wait_until("the PTT asked", || script.count(Order::PttOn) == 1);
        assert_eq!(manager.voice_on_the_air(client), None);
        for transmission in 0..3 {
            play(client, transmission, 0.2);
        }
        drop(gate);
        starting.join().unwrap().unwrap();

        let first = manager.voice_on_the_air(client).expect("on the air");
        assert_eq!(manager.voice_on_the_air(other), None);
        play(other, first, 0.3);
        play(client, first, 0.4);
        assert_eq!(sink.heard(), [0.4; 10]);

        // Nor once the release is asked, even if the rig has not taken it yet
        let held = manager.hold_the_rig();
        manager.stop_transmitting(client, TransmitEnd::Released);
        assert_eq!(manager.voice_on_the_air(client), None);
        play(client, first, 0.5);
        drop(held);
        wait_until("released", || !manager.transmitter.on_the_air());
        play(client, first, 0.6);
        assert_eq!(sink.heard(), [0.4; 10]);
        wait_until("cleared", || sink.is_clear());

        // A sample of the first transmission does not go into the next one
        start(&manager, client, Activity::Transmit, Some(&sink)).unwrap();
        let second = manager.voice_on_the_air(client).expect("on the air");
        assert_ne!(first, second);
        play(client, first, 0.7);
        assert!(sink.is_clear());
        play(client, second, 0.8);
        assert_eq!(sink.heard()[10..], [0.8; 10]);
        stop(&manager, client);
    }

    #[tokio::test]
    async fn the_audio_tx_is_cleared_when_a_transmission_starts_and_before_its_end_is_told() {
        let _guard = hamlib_test_guard().await;
        let (manager, _, _state) = rig();
        let client = Uuid::new_v4();
        let sink = Arc::new(TestSink::default());
        // Whatever it comes from
        sink.push(&[1.0; 10]);
        start(&manager, client, Activity::Transmit, Some(&sink)).unwrap();
        assert!(sink.is_clear());

        for _ in 0..20 {
            let mut updates = manager.add_state_update_receiver();
            let transmission = manager.voice_on_the_air(client).unwrap();
            manager.play_voice(client, transmission, &[0.5; 10]);
            manager.stop_transmitting(client, TransmitEnd::Released);
            wait_until("the end told", || !ends(&mut updates).is_empty());
            assert!(sink.is_clear());
            start(&manager, client, Activity::Transmit, Some(&sink)).unwrap();
        }
        stop(&manager, client);
    }

    #[tokio::test]
    async fn a_tuning_has_no_voice_and_needs_no_output() {
        let _guard = hamlib_test_guard().await;
        let (manager, _, _state) = rig();
        let client = Uuid::new_v4();
        let sink = Arc::new(TestSink::default());
        for audio_tx in [None, Some(&sink)] {
            start(&manager, client, Activity::Tune, audio_tx).unwrap();
            assert_eq!(manager.voice_on_the_air(client), None);
            for transmission in 0..3 {
                manager.play_voice(client, transmission, &[0.5; 10]);
            }
            stop(&manager, client);
        }
        assert!(sink.heard().is_empty());
    }

    #[tokio::test]
    async fn a_start_without_an_audio_tx_is_refused_once_and_nothing_is_keyed() {
        let _guard = hamlib_test_guard().await;
        let (manager, script, _state) = rig();
        let client = Uuid::new_v4();
        let mut updates = manager.add_state_update_receiver();

        let answer = start(&manager, client, Activity::Transmit, None);

        assert_eq!(answer, Err(TransmitEnd::NoAudio));
        assert_eq!(
            ends(&mut updates),
            [(Some(client), TransmitEnd::NoAudio)],
            "told once"
        );
        // One already lost, or that has not proved yet that it plays, is none
        let sink = Arc::new(TestSink::default());
        for state in [&sink.lost, &sink.starting] {
            state.store(true, Ordering::SeqCst);
            let answer = start(&manager, client, Activity::Transmit, Some(&sink));
            assert_eq!(answer, Err(TransmitEnd::NoAudio));
            assert!(script.orders().is_empty() && !manager.ptt());
            state.store(false, Ordering::SeqCst);
        }
        let answer = start(&manager, client, Activity::Transmit, Some(&sink));
        assert_eq!(answer, Ok(()));
    }

    #[tokio::test]
    async fn a_start_the_rig_refuses_has_no_voice() {
        let _guard = hamlib_test_guard().await;
        let (manager, script, _state) = rig();
        let client = Uuid::new_v4();
        let sink = Arc::new(TestSink::default());
        script.refuse_start.store(true, Ordering::SeqCst);

        let answer = start(&manager, client, Activity::Transmit, Some(&sink));

        assert_eq!(answer, Err(TransmitEnd::RigError));
        assert_eq!(manager.voice_on_the_air(client), None);
        for transmission in 0..3 {
            manager.play_voice(client, transmission, &[0.5; 10]);
        }
        assert!(sink.heard().is_empty());
    }

    /// What the sound card has already taken cannot be cleared: it is played before the rig is on the air again, to
    /// transmit or to tune, with an output or not.
    #[tokio::test]
    async fn the_next_on_the_air_waits_for_the_end_of_the_sound_card() {
        let _guard = hamlib_test_guard().await;
        for (activity, order, audio_tx, tail_ms) in [
            (Activity::Transmit, Order::PttOn, true, 0),
            (Activity::Transmit, Order::PttOn, true, 300),
            (Activity::Tune, Order::Tune, true, 300),
            (Activity::Tune, Order::Tune, false, 300),
        ] {
            let (manager, script, _state) = rig();
            let (client, other) = (Uuid::new_v4(), Uuid::new_v4());
            let sink = Arc::new(TestSink::default());
            sink.tail_ms.store(tail_ms, Ordering::SeqCst);
            start(&manager, client, Activity::Transmit, Some(&sink)).unwrap();
            let transmission = manager.voice_on_the_air(client).unwrap();
            manager.play_voice(client, transmission, &[0.5; 10]);
            stop(&manager, client);

            start(&manager, other, activity, audio_tx.then_some(&sink)).unwrap();

            let at = |order| {
                let log = script.log.lock().unwrap();
                log.iter().rfind(|logged| logged.order == order).unwrap().at
            };
            // The last PTT-off, then the last order
            let waited = at(order) - at(Order::PttOff);
            assert!(waited >= sink.tail(), "{order:?} after {waited:?}");
            stop(&manager, other);
        }
    }

    /// `client` has been heard, and the sound card starts again with some of its voice. Not cut for that.
    fn heard_then_starts_again(manager: &TransceiverManager, client: Uuid) -> Arc<TestSink> {
        let sink = Arc::new(TestSink::default());
        start(manager, client, Activity::Transmit, Some(&sink)).unwrap();
        let transmission = manager.voice_on_the_air(client).unwrap();
        manager.play_voice(client, transmission, &[0.5; 10]);
        sink.starts_again.store(true, Ordering::SeqCst);
        manager.play_voice(client, transmission, &[0.5; 10]);
        assert_eq!(sink.heard().len(), 20);
        stop(manager, client);
        sink
    }

    #[tokio::test]
    async fn nobody_is_on_the_air_while_the_card_that_starts_again_holds_the_voice_of_another() {
        let _guard = hamlib_test_guard().await;
        for (activity, order, audio_tx) in [
            (Activity::Transmit, Order::PttOn, true),
            (Activity::Tune, Order::Tune, true),
            (Activity::Tune, Order::Tune, false),
        ] {
            let (manager, script, _state) = rig();
            let (client, other) = (Uuid::new_v4(), Uuid::new_v4());
            let sink = heard_then_starts_again(&manager, client);
            let mut updates = manager.add_state_update_receiver();
            let orders = script.orders().len();

            let starting = {
                let (manager, sink) = (manager.clone(), sink.clone());
                thread::spawn(move || start(&manager, other, activity, audio_tx.then_some(&sink)))
            };
            thread::sleep(Duration::from_millis(300));
            assert_eq!(script.orders().len(), orders, "{activity:?}");
            // The rig is free meanwhile
            assert_eq!(manager.rig_waiters(), 0);
            drop(manager.hold_the_rig());
            let over = Instant::now();
            sink.starts_again.store(false, Ordering::SeqCst);

            assert_eq!(starting.join().unwrap(), Ok(()), "{activity:?}");
            let last = *script.log.lock().unwrap().last().unwrap();
            assert!(last.order == order && last.at >= over);
            assert_eq!(ends(&mut updates), [], "no refusal");
            stop(&manager, other);
        }
    }

    #[tokio::test]
    async fn a_start_is_refused_once_when_the_card_does_not_play_again_in_time() {
        let _guard = hamlib_test_guard().await;
        let (manager, script, _state) = rig();
        let (client, other) = (Uuid::new_v4(), Uuid::new_v4());
        let sink = heard_then_starts_again(&manager, client);
        let mut updates = manager.add_state_update_receiver();
        let orders = script.orders().len();
        for activity in [Activity::Transmit, Activity::Tune] {
            let asked = Instant::now();
            let answer = start(&manager, other, activity, Some(&sink));
            assert_eq!(answer, Err(TransmitEnd::NoAudio), "{activity:?}");
            // The web client gives up after 3 s
            let waited = asked.elapsed();
            assert!((2000..2900).contains(&waited.as_millis()), "{waited:?}");
            assert_eq!(ends(&mut updates), [(Some(other), TransmitEnd::NoAudio)]);
        }
        assert_eq!(script.orders().len(), orders);

        // Once the card is closed, nothing of it is played anymore
        sink.starts_again.store(false, Ordering::SeqCst);
        let answer = start(&manager, other, Activity::Transmit, Some(&sink));
        assert_eq!(answer, Ok(()));
        stop(&manager, other);
    }

    #[tokio::test]
    async fn a_start_that_waits_for_the_card_ends_with_the_stop_of_its_client() {
        let _guard = hamlib_test_guard().await;
        let (manager, script, _state) = rig();
        let (client, other) = (Uuid::new_v4(), Uuid::new_v4());
        let sink = heard_then_starts_again(&manager, client);
        let orders = script.orders().len();
        let mut updates = manager.add_state_update_receiver();

        let request = manager.ask_to_transmit(other, Activity::Transmit);
        let starting = {
            let (manager, sink) = (manager.clone(), sink.clone() as Arc<dyn AudioSink>);
            thread::spawn(move || {
                (
                    manager.start_transmitting(request, Some(sink)),
                    Instant::now(),
                )
            })
        };
        thread::sleep(Duration::from_millis(100));
        assert!(!starting.is_finished());
        let stopped = Instant::now();
        manager.stop_transmitting(other, TransmitEnd::Released);
        let (answer, at) = starting.join().unwrap();
        assert_eq!(answer, Err(TransmitEnd::Released));
        assert!(at - stopped < Duration::from_millis(500));
        assert_eq!(ends(&mut updates), [(Some(other), TransmitEnd::Released)]);
        assert_eq!(script.orders().len(), orders);
    }

    #[tokio::test]
    async fn the_audio_tx_is_cleared_before_the_rig_goes_on_the_air() {
        let _guard = hamlib_test_guard().await;
        let (manager, script, _state) = rig();
        let client = Uuid::new_v4();
        for activity in [Activity::Transmit, Activity::Tune] {
            let sink = Arc::new(TestSink::default());
            // Whatever it comes from
            sink.push(&[1.0; 10]);
            let orders = script.orders().len();
            let gate = script.block_the_start();
            let starting = {
                let (manager, sink) = (manager.clone(), sink.clone());
                thread::spawn(move || start(&manager, client, activity, Some(&sink)))
            };
            wait_until("the order", || script.orders().len() > orders);

            let clear = sink.is_clear();
            drop(gate);
            starting.join().unwrap().unwrap();
            stop(&manager, client);
            assert!(clear, "{activity:?}");
        }
    }

    #[tokio::test]
    async fn a_lost_audio_tx_ends_the_transmission_but_not_a_tuning() {
        let _guard = hamlib_test_guard().await;
        let (manager, _, _state) = rig();
        let (client, other) = (Uuid::new_v4(), Uuid::new_v4());
        let sink = Arc::new(TestSink::default());
        let mut updates = manager.add_state_update_receiver();

        start(&manager, client, Activity::Tune, None).unwrap();
        manager.stop_without_audio_tx(client);
        assert!(!manager.release_due());
        stop(&manager, client);
        ends(&mut updates);

        start(&manager, client, Activity::Transmit, Some(&sink)).unwrap();
        // The output of another session
        manager.stop_without_audio_tx(other);
        assert!(!manager.release_due());
        manager.stop_without_audio_tx(client);
        wait_until("released", || !manager.transmitter.on_the_air());
        // Not a refusal: the others are told too, and none of them has asked anything
        let mut told = Vec::new();
        wait_until("the end told", || {
            told.extend(ends(&mut updates));
            !told.is_empty()
        });
        assert_eq!(told, [(Some(client), TransmitEnd::RigError)]);
        assert!(!manager.ptt());
    }

    #[tokio::test]
    async fn a_lost_audio_tx_ends_the_start_that_waits_for_the_rig() {
        let _guard = hamlib_test_guard().await;
        let (manager, script, _state) = rig();
        let client = Uuid::new_v4();
        let sink = Arc::new(TestSink::default());
        let mut updates = manager.add_state_update_receiver();
        for (activity, answer) in [
            (Activity::Transmit, Err(TransmitEnd::NoAudio)),
            (Activity::Tune, Ok(())),
        ] {
            let held = manager.hold_the_rig();
            let start = {
                let (manager, sink) = (manager.clone(), sink.clone());
                thread::spawn(move || start(&manager, client, activity, Some(&sink)))
            };
            wait_until("the start waits", || manager.rig_waiters() == 1);

            manager.stop_without_audio_tx(client);
            drop(held);

            assert_eq!(start.join().unwrap(), answer);
        }
        assert_eq!(ends(&mut updates), [(Some(client), TransmitEnd::NoAudio)]);
        assert_eq!(script.count(Order::PttOn), 0);
        stop(&manager, client);
    }
}
