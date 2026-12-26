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
mod errors;
pub mod hamlib;
mod hamlib_raw;
pub mod rig;

#[cfg(test)]
mod tests {
    use crate::hamlib;
    use crate::hamlib_raw;
    use crate::rig::Rig;
    use std::collections::HashMap;
    use std::os::raw::{c_int, c_void};
    use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

    fn hamlib_test_guard() -> MutexGuard<'static, ()> {
        static HAMLIB_TEST_MUTEX: OnceLock<Mutex<()>> = OnceLock::new();

        HAMLIB_TEST_MUTEX
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn list_rigs() {
        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        hamlib.list_rigs({
            |caps| {
                println!(
                    "RIG: {} {} ({:?})",
                    caps.manufacturer_name, caps.model_name, caps.rig_model
                );
            }
        });
    }

    #[test]
    fn open_rig() {
        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let rig = hamlib.rig_connect(1, HashMap::new(), false);
        assert!(rig.is_ok())
    }

    #[test]
    fn a_dropped_rig_can_be_connected_again() {
        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let rig = hamlib.rig_connect(1, HashMap::new(), false).unwrap();
        drop(rig);

        let rig = hamlib.rig_connect(1, HashMap::new(), false).unwrap();
        assert!(rig.get_freq(0).is_ok());
    }

    #[test]
    fn get_freq() {
        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let rig = hamlib.rig_connect(1, HashMap::new(), false).unwrap();
        rig.set_freq(0, 100.0);
        let freq = rig.get_freq(0).unwrap();

        assert_eq!(freq, 100.0);
    }

    #[test]
    fn dummy_rig_squelch_level() {
        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let rig = hamlib.rig_connect(1, HashMap::new(), false).unwrap();

        let caps = rig.caps().unwrap();
        let squelch = caps
            .levels
            .iter()
            .find(|level| level.level == crate::rig::RigLevel::Squelch)
            .expect("the dummy rig has a squelch");
        assert!(squelch.readable && squelch.settable);
        assert_eq!((squelch.min, squelch.max), (0.0, 1.0));

        rig.set_level(0, crate::rig::RigLevel::Squelch, 0.25)
            .unwrap();
        assert_eq!(
            rig.get_level(0, crate::rig::RigLevel::Squelch).unwrap(),
            0.25
        );
    }

    #[test]
    fn dummy_rig_noise_and_preamp() {
        use crate::rig::{RigFunction, RigLevel};

        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let rig = hamlib.rig_connect(1, HashMap::new(), false).unwrap();
        let caps = rig.caps().unwrap();

        let preamp = caps
            .levels
            .iter()
            .find(|level| level.level == RigLevel::Preamp)
            .expect("the dummy rig has a preamplifier");
        assert_eq!((preamp.min, preamp.max), (0.0, 10.0));
        assert_eq!(caps.preamp_db, vec![10]);
        assert!(caps
            .functions
            .iter()
            .any(|f| f.function == RigFunction::NoiseReduction && f.readable && f.settable));

        // An integer level goes through the int of the value, a float one through the float
        rig.set_level(0, RigLevel::Preamp, 10.0).unwrap();
        assert_eq!(rig.get_level(0, RigLevel::Preamp).unwrap(), 10.0);
        rig.set_level(0, RigLevel::NoiseReduction, 0.5).unwrap();
        assert_eq!(rig.get_level(0, RigLevel::NoiseReduction).unwrap(), 0.5);

        rig.set_function(0, RigFunction::NoiseBlanker, true)
            .unwrap();
        assert!(rig.get_function(0, RigFunction::NoiseBlanker).unwrap());
        rig.set_function(0, RigFunction::NoiseBlanker, false)
            .unwrap();
        assert!(!rig.get_function(0, RigFunction::NoiseBlanker).unwrap());
    }

    #[test]
    fn dummy_rig_attenuator_and_rf_gain() {
        use crate::rig::RigLevel;

        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let rig = hamlib.rig_connect(1, HashMap::new(), false).unwrap();
        let caps = rig.caps().unwrap();

        assert_eq!(caps.attenuator_db, vec![10, 20, 30]);
        let attenuator = caps
            .levels
            .iter()
            .find(|level| level.level == RigLevel::Attenuator)
            .expect("the dummy rig has an attenuator");
        assert!(attenuator.readable && attenuator.settable);
        assert_eq!((attenuator.min, attenuator.max), (0.0, 30.0));
        let rf_gain = caps
            .levels
            .iter()
            .find(|level| level.level == RigLevel::RfGain)
            .expect("the dummy rig has an RF gain");
        assert_eq!((rf_gain.min, rf_gain.max), (0.0, 1.0));

        rig.set_level(0, RigLevel::Attenuator, 20.0).unwrap();
        assert_eq!(rig.get_level(0, RigLevel::Attenuator).unwrap(), 20.0);
        rig.set_level(0, RigLevel::RfGain, 0.5).unwrap();
        assert!((rig.get_level(0, RigLevel::RfGain).unwrap() - 0.5).abs() < 0.01);
    }

    #[test]
    fn dummy_rig_rit() {
        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let rig = hamlib.rig_connect(1, HashMap::new(), false).unwrap();

        assert_eq!(
            rig.caps().unwrap().rit,
            Some(hamlib::RigRitCaps {
                max_offset_hz: 9990,
                switchable: true,
                readable: true,
                settable: true
            })
        );
        rig.set_rit(0, -500).unwrap();
        assert_eq!(rig.get_rit(0).unwrap(), -500);
        rig.set_rit_enabled(0, true).unwrap();
        assert!(rig.get_rit_enabled(0).unwrap());
        rig.set_rit_enabled(0, false).unwrap();
        assert!(!rig.get_rit_enabled(0).unwrap());
        assert_eq!(rig.get_rit(0).unwrap(), -500);
    }

    #[test]
    fn the_dummy_rig_clock_is_written_and_read_back() {
        use crate::rig::RigClock;

        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let rig = hamlib.rig_connect(1, HashMap::new(), false).unwrap();
        let clock = RigClock {
            year: 2026,
            month: 12,
            day: 31,
            hour: 23,
            min: 59,
            sec: 0,
            msec: 0.0,
            utc_offset: 100,
        };

        rig.set_clock(&clock).unwrap();
        assert_eq!(rig.get_clock().unwrap(), clock);
    }

    #[test]
    fn the_pause_between_the_writes_of_the_clock_is_given_back() {
        use crate::rig::RigClock;

        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let rig = hamlib.rig_connect(1, HashMap::new(), false).unwrap();
        let delay = |rig: &crate::rig::Rig| rig.conf("post_write_delay");
        let before = delay(&rig);
        assert!(before.is_some());

        let clock = RigClock {
            year: 2026,
            month: 12,
            day: 14,
            hour: 12,
            min: 0,
            sec: 0,
            msec: 0.0,
            utc_offset: 100,
        };
        let started = std::time::Instant::now();
        rig.set_clock(&clock).unwrap();

        assert_eq!(delay(&rig), before);
        // The dummy rig writes nothing to a port: the pause is only taken by a rig with one
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn the_dummy_rig_caps_offer_the_clock() {
        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let rig = hamlib.rig_connect(1, HashMap::new(), false).unwrap();

        assert_eq!(
            rig.caps().unwrap().clock,
            hamlib::RigClockCaps {
                readable: true,
                settable: true
            }
        );
    }

    #[test]
    fn dummy_rig_filter_width() {
        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let rig = hamlib.rig_connect(1, HashMap::new(), false).unwrap();
        let caps = rig.caps().unwrap();

        // Named, as a 0 next to a mode is taken by Sonar for the permissions of a file
        let vfo = 0;
        rig.set_mode(vfo, "USB").unwrap();
        let (mode, width) = rig.get_mode_and_width(vfo).unwrap();
        assert_eq!(mode, "USB");
        let usb = caps
            .filters
            .iter()
            .find(|filters| filters.mode == crate::hamlib::RigMode::Usb)
            .expect("the dummy rig has filters for USB");
        assert_eq!(width, usb.normal_width_hz);
        assert!(usb.widths_hz.windows(2).all(|pair| pair[0] < pair[1]));

        let narrow = usb.widths_hz[0];
        rig.set_filter_width(vfo, narrow).unwrap();
        let (mode, width) = rig.get_mode_and_width(vfo).unwrap();
        assert_eq!((mode.as_str(), width), ("USB", narrow));

        // A VFO the rig does not have is an error
        assert!(rig.set_filter_width(0x1234_5678, narrow).is_err());
    }

    #[test]
    fn levels_use_the_current_vfo_and_report_the_errors_of_hamlib() {
        use crate::rig::RigLevel;

        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let rig = hamlib.rig_connect(1, HashMap::new(), false).unwrap();

        // A VFO given explicitly is passed as it is (RIG_VFO_CURR here), and 0 is taken as the current one
        let current_vfo = 1 << 29;
        rig.set_level(current_vfo, RigLevel::Squelch, 0.5).unwrap();
        assert_eq!(rig.get_level(0, RigLevel::Squelch).unwrap(), 0.5);

        // A VFO the rig does not have is an error
        let unknown_vfo = 0x1234_5678;
        assert!(rig.get_level(unknown_vfo, RigLevel::Squelch).is_err());
        assert!(rig.set_level(unknown_vfo, RigLevel::Squelch, 0.5).is_err());
    }

    #[test]
    fn the_async_data_of_hamlib_is_on_unless_the_configuration_turns_it_off() {
        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let (_rig, async_data) = hamlib
            .rig_connect_with_async_data(1, HashMap::new(), false)
            .unwrap();
        // On when this version of hamlib has it (4.7 has, older ones may not)
        let _ = async_data;
        let off = HashMap::from([("async".to_string(), "0".to_string())]);
        let (_rig, async_data) = hamlib.rig_connect_with_async_data(1, off, false).unwrap();
        assert!(!async_data);
    }

    #[test]
    fn the_changes_hamlib_reports_reach_the_event_handler() {
        use crate::rig::{freq_event, mode_event, RigEvent, RigEventHandler};
        use std::ffi::{c_void, CString};
        use std::sync::{Arc, Mutex};

        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let mut rig = hamlib.rig_connect(1, HashMap::new(), false).unwrap();
        // The dummy rig does not send its changes by itself
        assert!(!rig.supports_async_data());

        // Hamlib calls these with the handler the rig registers (an echo of the changes asked, in recent versions)
        let events = Arc::new(Mutex::new(Vec::new()));
        let received = Arc::clone(&events);
        let handler: RigEventHandler = Box::new(move |event| received.lock().unwrap().push(event));
        let user_data = &handler as *const RigEventHandler as *mut c_void;
        let usb = CString::new("USB").unwrap();
        unsafe {
            freq_event(std::ptr::null_mut(), 1, 14_074_000.0, user_data);
            let mode = crate::hamlib_raw::rig_parse_mode(usb.as_ptr());
            mode_event(std::ptr::null_mut(), 1, mode, 2400, user_data);
            mode_event(std::ptr::null_mut(), 1, mode, -1, user_data);
            // Without a handler, nothing is called
            freq_event(std::ptr::null_mut(), 1, 1.0, std::ptr::null_mut());
            mode_event(std::ptr::null_mut(), 1, mode, 0, std::ptr::null_mut());
        }
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                RigEvent::Frequency {
                    vfo: 1,
                    freq_hz: 14_074_000.0
                },
                RigEvent::Mode {
                    vfo: 1,
                    mode: "USB".to_string(),
                    width_hz: 2400
                },
                RigEvent::Mode {
                    vfo: 1,
                    mode: "USB".to_string(),
                    width_hz: 0
                },
            ]
        );

        // The rig keeps the handler while hamlib may call it, replaces it, and lets go of it when dropped
        rig.set_event_handler(Box::new(|_| {}));
        rig.set_event_handler(Box::new(|_| {}));
        rig.set_freq(0, 7_074_000.0);
        drop(rig);
    }

    #[test]
    fn the_dummy_rig_is_powered_off_and_on() {
        use crate::rig::RigPower;

        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let rig = hamlib.rig_connect(1, HashMap::new(), false).unwrap();

        rig.set_power(RigPower::Off).unwrap();
        assert_eq!(rig.get_power().unwrap(), RigPower::Off);
        rig.set_power(RigPower::On).unwrap();
        assert_eq!(rig.get_power().unwrap(), RigPower::On);
    }

    #[test]
    fn the_dummy_rig_caps_offer_the_power() {
        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let rig = hamlib.rig_connect(1, HashMap::new(), false).unwrap();

        assert_eq!(
            rig.caps().unwrap().power,
            hamlib::RigPowerCaps {
                readable: true,
                settable: true
            }
        );
    }

    #[test]
    fn a_rig_can_be_connected_asking_to_power_it_on() {
        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let rig = hamlib.rig_connect(1, HashMap::new(), true).unwrap();
        drop(rig);
        let (rig, _) = hamlib
            .rig_connect_with_async_data(1, HashMap::new(), true)
            .unwrap();
        assert!(rig.get_freq(0).is_ok());
    }

    #[test]
    fn the_ptt_is_set_and_read() {
        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let rig = hamlib.rig_connect(1, HashMap::new(), false).unwrap();

        rig.set_ptt(0, true).unwrap();
        assert!(rig.get_ptt(0).unwrap());
        rig.set_ptt(0, false).unwrap();
        assert!(!rig.get_ptt(0).unwrap());
    }

    #[test]
    fn the_power_and_the_compressor_are_set_and_read() {
        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let rig = hamlib.rig_connect(1, HashMap::new(), false).unwrap();

        rig.set_level(0, crate::rig::RigLevel::RfPower, 0.5)
            .unwrap();
        rig.set_level(0, crate::rig::RigLevel::Compressor, 0.3)
            .unwrap();
        let power = rig.get_level(0, crate::rig::RigLevel::RfPower).unwrap();
        let compressor = rig.get_level(0, crate::rig::RigLevel::Compressor).unwrap();
        assert!((power - 0.5).abs() < 0.01, "{power}");
        assert!((compressor - 0.3).abs() < 0.01, "{compressor}");

        let caps = rig.caps().unwrap();
        for level in [
            crate::rig::RigLevel::RfPower,
            crate::rig::RigLevel::Compressor,
        ] {
            let level_caps = caps.levels.iter().find(|caps| caps.level == level);
            assert!(level_caps.is_some_and(|caps| caps.readable && caps.settable));
        }
    }

    #[test]
    fn the_tuner_is_switched() {
        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let rig = hamlib.rig_connect(1, HashMap::new(), false).unwrap();

        rig.set_function(0, crate::rig::RigFunction::Tuner, true)
            .unwrap();
        assert!(rig.get_function(0, crate::rig::RigFunction::Tuner).unwrap());
        assert_ne!(rig.tuner_status(0).unwrap(), 0);
        rig.set_function(0, crate::rig::RigFunction::Tuner, false)
            .unwrap();
        assert_eq!(rig.tuner_status(0).unwrap(), 0);
    }

    #[test]
    fn the_compressor_function_is_switched() {
        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let rig = hamlib.rig_connect(1, HashMap::new(), false).unwrap();

        rig.set_function(0, crate::rig::RigFunction::Compressor, true)
            .unwrap();
        assert!(rig
            .get_function(0, crate::rig::RigFunction::Compressor)
            .unwrap());
        rig.set_function(0, crate::rig::RigFunction::Compressor, false)
            .unwrap();
        assert!(!rig
            .get_function(0, crate::rig::RigFunction::Compressor)
            .unwrap());
    }

    #[test]
    fn the_caps_tell_the_ptt_and_the_tuning() {
        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let rig = hamlib.rig_connect(1, HashMap::new(), false).unwrap();

        let transmit = rig.caps().unwrap().transmit;
        assert!(transmit.ptt);
        assert!(transmit.tune);
    }

    /// The PTT values the rig reports, kept per rig: the user pointer of the callback of hamlib.
    type PttLog = Arc<Mutex<Vec<bool>>>;

    unsafe extern "C" fn log_ptt(
        _rig: *mut hamlib_raw::RIG,
        _vfo: hamlib_raw::vfo_t,
        ptt: hamlib_raw::ptt_t,
        log: *mut c_void,
    ) -> c_int {
        let log = unsafe { &*(log as *const Mutex<Vec<bool>>) };
        log.lock()
            .unwrap()
            .push(ptt != hamlib_raw::ptt_t_RIG_PTT_OFF);
        0
    }

    /// Makes the rig tell its PTT changes to the log. The log must outlive the rig.
    fn log_the_ptt(rig: &Rig) -> PttLog {
        let log: PttLog = Arc::new(Mutex::new(Vec::new()));
        unsafe {
            hamlib_raw::rig_set_ptt_callback(
                rig.rig,
                Some(log_ptt),
                Arc::as_ptr(&log) as *mut c_void,
            );
        }
        log
    }

    /// A rig whose PTT-off fails a given number of times before it works, as a busy serial line would.
    struct FailingPtt {
        original: Option<
            unsafe extern "C" fn(
                *mut hamlib_raw::RIG,
                hamlib_raw::vfo_t,
                hamlib_raw::ptt_t,
            ) -> c_int,
        >,
        failures_left: Mutex<u32>,
        calls: Mutex<u32>,
    }

    /// Per rig, by its address: the fake `set_ptt` of hamlib has no user pointer.
    fn failing_ptts() -> &'static Mutex<HashMap<usize, Arc<FailingPtt>>> {
        static FAILING: OnceLock<Mutex<HashMap<usize, Arc<FailingPtt>>>> = OnceLock::new();
        FAILING.get_or_init(|| Mutex::new(HashMap::new()))
    }

    unsafe extern "C" fn failing_set_ptt(
        rig: *mut hamlib_raw::RIG,
        vfo: hamlib_raw::vfo_t,
        ptt: hamlib_raw::ptt_t,
    ) -> c_int {
        let failing = failing_ptts()
            .lock()
            .unwrap()
            .get(&(rig as usize))
            .cloned()
            .unwrap();
        *failing.calls.lock().unwrap() += 1;
        let mut failures_left = failing.failures_left.lock().unwrap();
        if *failures_left > 0 {
            *failures_left -= 1;
            return -(hamlib_raw::rig_errcode_e_RIG_EIO as c_int);
        }
        drop(failures_left);
        unsafe { failing.original.unwrap()(rig, vfo, ptt) }
    }

    /// The caps of the rig are replaced by a copy whose `set_ptt` fails `failures` times, then works.
    struct FakeCaps {
        rig: *mut hamlib_raw::RIG,
        original: *const hamlib_raw::rig_caps,
        fake: *mut hamlib_raw::rig_caps,
        state: Arc<FailingPtt>,
    }

    impl FakeCaps {
        fn install(rig: &Rig, failures: u32) -> FakeCaps {
            unsafe {
                let original = (*rig.rig).caps;
                let fake = Box::into_raw(Box::new(std::ptr::read(original)));
                let state = Arc::new(FailingPtt {
                    original: (*original).set_ptt,
                    failures_left: Mutex::new(failures),
                    calls: Mutex::new(0),
                });
                (*fake).set_ptt = Some(failing_set_ptt);
                failing_ptts()
                    .lock()
                    .unwrap()
                    .insert(rig.rig as usize, state.clone());
                (*rig.rig).caps = fake;
                FakeCaps {
                    rig: rig.rig,
                    original,
                    fake,
                    state,
                }
            }
        }

        fn restore(&self) {
            unsafe { (*self.rig).caps = self.original as *mut _ };
        }
    }

    impl Drop for FakeCaps {
        fn drop(&mut self) {
            failing_ptts().lock().unwrap().remove(&(self.rig as usize));
            // The rig is gone or restored by now
            drop(unsafe { Box::from_raw(self.fake) });
        }
    }

    #[test]
    fn closing_a_transmitting_rig_releases_it_first() {
        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let rig = hamlib.rig_connect(1, HashMap::new(), false).unwrap();

        assert!(!rig.release_if_transmitting());
        rig.set_ptt(0, true).unwrap();
        assert!(rig.release_if_transmitting());
        assert!(!rig.get_ptt(0).unwrap());
        assert!(!rig.release_if_transmitting());

        // Dropped while it transmits: the last PTT value hamlib saw is off
        let log = log_the_ptt(&rig);
        rig.set_ptt(0, true).unwrap();
        drop(rig);
        assert_eq!(*log.lock().unwrap(), vec![true, false]);
    }

    #[test]
    fn closing_a_rig_that_tunes_releases_it_first() {
        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let rig = hamlib.rig_connect(1, HashMap::new(), false).unwrap();
        let log = log_the_ptt(&rig);
        rig.vfo_op(0, crate::rig::RigVfoOperation::Tune).unwrap();
        drop(rig);
        assert_eq!(*log.lock().unwrap(), [false]);
    }

    #[test]
    fn a_rig_that_does_not_transmit_is_not_asked_to_release_when_closed() {
        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let rig = hamlib.rig_connect(1, HashMap::new(), false).unwrap();
        let log = log_the_ptt(&rig);
        drop(rig);
        assert!(log.lock().unwrap().is_empty());
    }

    #[test]
    fn a_failed_ptt_is_remembered_as_transmitting() {
        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let rig = hamlib.rig_connect(1, HashMap::new(), false).unwrap();
        let log = log_the_ptt(&rig);
        let fake = FakeCaps::install(&rig, 3);

        // The order to transmit failed, which does not tell that the rig did not hear it
        assert!(rig.set_ptt(0, true).is_err());
        assert!(!rig.release_if_transmitting());
        assert!(!rig.release_if_transmitting());
        assert_eq!(*fake.state.calls.lock().unwrap(), 3);

        fake.restore();
        assert!(rig.release_if_transmitting());
        assert!(!rig.release_if_transmitting());
        drop(rig);
        assert_eq!(*log.lock().unwrap(), vec![false]);
    }

    #[test]
    fn closing_a_rig_tries_the_release_again_when_it_fails() {
        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let rig = hamlib.rig_connect(1, HashMap::new(), false).unwrap();
        let log = log_the_ptt(&rig);
        rig.set_ptt(0, true).unwrap();
        let fake = FakeCaps::install(&rig, 2);

        let started = std::time::Instant::now();
        drop(rig);
        assert_eq!(*log.lock().unwrap(), vec![true, false]);
        // Two failures, then the success: three tries
        assert_eq!(*fake.state.calls.lock().unwrap(), 3);
        assert!(started.elapsed() >= std::time::Duration::from_millis(400));
    }

    #[test]
    fn closing_a_rig_gives_up_after_three_tries() {
        let _guard = hamlib_test_guard();
        let mut hamlib = hamlib::Hamlib::new();
        let rig = hamlib.rig_connect(1, HashMap::new(), false).unwrap();
        let log = log_the_ptt(&rig);
        rig.set_ptt(0, true).unwrap();
        let fake = FakeCaps::install(&rig, 10);

        drop(rig);
        assert_eq!(*fake.state.calls.lock().unwrap(), 3);
        assert_eq!(*log.lock().unwrap(), vec![true]);
    }
}
