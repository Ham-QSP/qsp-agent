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
use crate::errors::HamLibError;
use crate::hamlib;
use crate::hamlib::{rigcaps_mapper, RigCaps};
use crate::hamlib_raw;
use crate::hamlib_raw::{
    freq_t, pbwidth_t, powerstat_t, ptt_t, ptt_t_RIG_PTT_OFF, ptt_t_RIG_PTT_ON,
    rig_errcode_e_RIG_EINVAL, rig_errcode_e_RIG_OK, rmode_t, setting_t, value_t, vfo_op_t,
    vfo_op_t_RIG_OP_BAND_DOWN, vfo_op_t_RIG_OP_BAND_UP, vfo_op_t_RIG_OP_CPY, vfo_op_t_RIG_OP_DOWN,
    vfo_op_t_RIG_OP_FROM_VFO, vfo_op_t_RIG_OP_LEFT, vfo_op_t_RIG_OP_MCL, vfo_op_t_RIG_OP_RIGHT,
    vfo_op_t_RIG_OP_TOGGLE, vfo_op_t_RIG_OP_TO_VFO, vfo_op_t_RIG_OP_TUNE, vfo_op_t_RIG_OP_UP,
    vfo_op_t_RIG_OP_XCHG, vfo_t, RIG, RIG_MODE_NONE,
};
use std::ffi::{c_void, CStr, CString};
use std::os::raw::c_int;
use std::sync::atomic::{AtomicBool, Ordering};

/// RIG_VFO_CURR: the VFO in use. The levels and the VFO operations of hamlib refuse "no VFO" (0), which the frequency
/// and the mode accept.
/// The pause hamlib makes after each write while the clock is set: longer than the rig takes to handle one.
const CLOCK_WRITE_PAUSE_MS: u32 = 250;
const POST_WRITE_DELAY: &str = "post_write_delay";
/// Whether the rig is on. Standby counts as off and operate as on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RigPower {
    Off,
    On,
}

const RIG_POWER_OFF: powerstat_t = 0;
const RIG_POWER_ON: powerstat_t = 1;
const RIG_POWER_STANDBY: powerstat_t = 2;
const RIG_POWER_OPERATE: powerstat_t = 4;

fn rig_power_from_hamlib(status: powerstat_t) -> Option<RigPower> {
    match status {
        RIG_POWER_OFF | RIG_POWER_STANDBY => Some(RigPower::Off),
        RIG_POWER_ON | RIG_POWER_OPERATE => Some(RigPower::On),
        _ => None,
    }
}

/// A rig that is closed while it transmits is released this many times at most...
const RELEASE_TRIES: u32 = 3;
/// ...this long apart.
const RELEASE_RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(200);

const RIG_VFO_CURR: u32 = 1 << 29;
pub(crate) const RIG_PARM_BANDSELECT: u64 = 1024;
pub struct Rig {
    pub(crate) rig: *mut RIG,
    /// Boxed twice so that hamlib holds a thin pointer to it, which stays put while the rig lives.
    event_handler: Option<Box<RigEventHandler>>,
    /// The rig may be on the air: set before the PTT is asked on, and cleared only when the rig took the PTT off.
    transmitting: AtomicBool,
}

/// A change the rig reports by itself, or that hamlib reports after a change asked of it.
#[derive(Clone, Debug, PartialEq)]
pub enum RigEvent {
    Frequency {
        vfo: u32,
        freq_hz: f64,
    },
    Mode {
        vfo: u32,
        mode: String,
        width_hz: u32,
    },
}

/// Called by hamlib, from the thread that reads the rig or from the thread of the call that made the change: it
/// must not call hamlib.
pub type RigEventHandler = Box<dyn Fn(RigEvent) + Send + Sync>;

pub(crate) unsafe extern "C" fn freq_event(
    _rig: *mut RIG,
    vfo: vfo_t,
    freq: freq_t,
    handler: *mut c_void,
) -> c_int {
    if let Some(handler) = unsafe { handler.cast::<RigEventHandler>().as_ref() } {
        handler(RigEvent::Frequency { vfo, freq_hz: freq });
    }
    0
}

pub(crate) unsafe extern "C" fn mode_event(
    _rig: *mut RIG,
    vfo: vfo_t,
    mode: rmode_t,
    width: pbwidth_t,
    handler: *mut c_void,
) -> c_int {
    if let Some(handler) = unsafe { handler.cast::<RigEventHandler>().as_ref() } {
        let mode = unsafe { CStr::from_ptr(hamlib_raw::rig_strrmode(mode)) };
        handler(RigEvent::Mode {
            vfo,
            mode: mode.to_string_lossy().into_owned(),
            width_hz: width.max(0) as u32,
        });
    }
    0
}

/// The date and the time of the rig, as hamlib has them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RigClock {
    pub year: i32,
    pub month: i32,
    pub day: i32,
    pub hour: i32,
    pub min: i32,
    pub sec: i32,
    pub msec: f64,
    /// The offset of the local time to UTC, as hamlib has it: hours and minutes (+01:00 is 100, -05:30 is -530).
    pub utc_offset: i32,
}

/// A level of the rig that can be read and set.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum RigLevel {
    Squelch,
    NoiseReduction,
    NoiseBlanker,
    /// The gain of the preamplifier, in dB (0: off).
    Preamp,
    /// The attenuation of the attenuator, in dB (0: off).
    Attenuator,
    /// The gain of the receiver (RF gain), from 0.0 to 1.0.
    RfGain,
    /// The transmit power, from 0.0 to 1.0.
    RfPower,
    /// The level of the speech compressor, from 0.0 to 1.0.
    Compressor,
}

/// The hamlib bit of the RIT function (RIG_FUNC_RIT): not a `RigFunction`, the RIT has its own methods.
pub(crate) const RIG_FUNC_RIT: setting_t = 1u64 << 24;

/// A function of the rig that is on or off.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum RigFunction {
    NoiseBlanker,
    NoiseReduction,
    /// The speech compressor (RIG_FUNC_COMP).
    Compressor,
    /// The antenna tuner (RIG_FUNC_TUNER).
    Tuner,
}

impl RigFunction {
    pub fn all() -> &'static [Self] {
        &[
            Self::NoiseBlanker,
            Self::NoiseReduction,
            Self::Compressor,
            Self::Tuner,
        ]
    }

    /// The hamlib bit of the function (RIG_FUNC_NB is bit 1, RIG_FUNC_NR bit 9, RIG_FUNC_COMP bit 2, RIG_FUNC_TUNER
    /// bit 30).
    pub(crate) fn setting(self) -> setting_t {
        match self {
            Self::NoiseBlanker => 1u64 << 1,
            Self::NoiseReduction => 1u64 << 9,
            Self::Compressor => 1u64 << 2,
            Self::Tuner => 1u64 << 30,
        }
    }
}

impl RigLevel {
    pub fn all() -> &'static [Self] {
        &[
            Self::Squelch,
            Self::NoiseReduction,
            Self::NoiseBlanker,
            Self::Preamp,
            Self::Attenuator,
            Self::RfGain,
            Self::RfPower,
            Self::Compressor,
        ]
    }

    /// The hamlib bit number of the level (RIG_LEVEL_SQL is bit 5): also its place in `level_gran`.
    pub(crate) fn index(self) -> usize {
        match self {
            Self::Preamp => 0,
            Self::Attenuator => 1,
            Self::RfGain => 4,
            Self::RfPower => 12,
            Self::Compressor => 16,
            Self::Squelch => 5,
            Self::NoiseReduction => 8,
            Self::NoiseBlanker => 38,
        }
    }

    pub(crate) fn setting(self) -> setting_t {
        1u64 << self.index()
    }

    /// Hamlib gives this level as an integer instead of a float.
    pub(crate) fn is_integer(self) -> bool {
        matches!(self, Self::Preamp | Self::Attenuator)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RigVfoOperation {
    Copy,
    Exchange,
    FromVfo,
    ToVfo,
    MemoryClear,
    Up,
    Down,
    BandUp,
    BandDown,
    Left,
    Right,
    Tune,
    Toggle,
}

impl RigVfoOperation {
    pub(crate) fn all() -> &'static [(Self, vfo_op_t)] {
        &[
            (Self::Copy, vfo_op_t_RIG_OP_CPY),
            (Self::Exchange, vfo_op_t_RIG_OP_XCHG),
            (Self::FromVfo, vfo_op_t_RIG_OP_FROM_VFO),
            (Self::ToVfo, vfo_op_t_RIG_OP_TO_VFO),
            (Self::MemoryClear, vfo_op_t_RIG_OP_MCL),
            (Self::Up, vfo_op_t_RIG_OP_UP),
            (Self::Down, vfo_op_t_RIG_OP_DOWN),
            (Self::BandUp, vfo_op_t_RIG_OP_BAND_UP),
            (Self::BandDown, vfo_op_t_RIG_OP_BAND_DOWN),
            (Self::Left, vfo_op_t_RIG_OP_LEFT),
            (Self::Right, vfo_op_t_RIG_OP_RIGHT),
            (Self::Tune, vfo_op_t_RIG_OP_TUNE),
            (Self::Toggle, vfo_op_t_RIG_OP_TOGGLE),
        ]
    }

    fn as_hamlib_vfo_op(self) -> vfo_op_t {
        match self {
            Self::Copy => vfo_op_t_RIG_OP_CPY,
            Self::Exchange => vfo_op_t_RIG_OP_XCHG,
            Self::FromVfo => vfo_op_t_RIG_OP_FROM_VFO,
            Self::ToVfo => vfo_op_t_RIG_OP_TO_VFO,
            Self::MemoryClear => vfo_op_t_RIG_OP_MCL,
            Self::Up => vfo_op_t_RIG_OP_UP,
            Self::Down => vfo_op_t_RIG_OP_DOWN,
            Self::BandUp => vfo_op_t_RIG_OP_BAND_UP,
            Self::BandDown => vfo_op_t_RIG_OP_BAND_DOWN,
            Self::Left => vfo_op_t_RIG_OP_LEFT,
            Self::Right => vfo_op_t_RIG_OP_RIGHT,
            Self::Tune => vfo_op_t_RIG_OP_TUNE,
            Self::Toggle => vfo_op_t_RIG_OP_TOGGLE,
        }
    }
}

impl Rig {
    pub(crate) fn new(rig: *mut RIG) -> Self {
        Rig {
            rig,
            event_handler: None,
            transmitting: AtomicBool::new(false),
        }
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        if self.event_handler.is_some() {
            unsafe {
                hamlib_raw::rig_set_freq_callback(self.rig, None, std::ptr::null_mut());
                hamlib_raw::rig_set_mode_callback(self.rig, None, std::ptr::null_mut());
            }
        }
        // A rig that is closed while it transmits stays on the air: it is released first
        self.release_before_closing();
        // Frees the port, so that the rig can be connected again
        unsafe {
            hamlib_raw::rig_close(self.rig);
            hamlib_raw::rig_cleanup(self.rig);
        }
    }
}

// SAFETY: Rig owns an opaque hamlib handle. Callers that share it across
// threads must provide synchronization around hamlib calls.
unsafe impl Send for Rig {}

impl Rig {
    /// What this rig can do, as it is configured.
    pub fn caps(&self) -> Option<RigCaps> {
        let mut caps = unsafe {
            let caps = (*self.rig).caps;
            if caps.is_null() {
                return None;
            }
            rigcaps_mapper(caps)
        };
        // The type of the PTT in use, which the configuration may change, is read through the configuration: the
        // structure that holds it is not the same in all the versions of hamlib
        caps.transmit = caps
            .transmit
            .with_ptt_type(self.conf("ptt_type").as_deref());
        Some(caps)
    }

    /// The rig can send its changes by itself (the transceive of Icom, the AI of Kenwood...), which hamlib reads
    /// when the configuration `async` is on.
    pub fn supports_async_data(&self) -> bool {
        unsafe {
            let caps = (*self.rig).caps;
            !caps.is_null() && (*caps).async_data_supported != 0
        }
    }

    /// Calls the handler on each change of the frequency or of the mode that hamlib reports.
    pub fn set_event_handler(&mut self, handler: RigEventHandler) {
        let handler = Box::new(handler);
        let user_data = &*handler as *const RigEventHandler as *mut c_void;
        unsafe {
            hamlib_raw::rig_set_freq_callback(self.rig, Some(freq_event), user_data);
            hamlib_raw::rig_set_mode_callback(self.rig, Some(mode_event), user_data);
        }
        // Replaced after hamlib holds the new one, so that it never holds a freed one
        self.event_handler = Some(handler);
    }

    pub fn set_freq(&self, vfo: u32, freq: freq_t) {
        unsafe {
            hamlib_raw::rig_set_freq(self.rig, vfo, freq);
        }
    }

    /// Sets the mode with the normal width of the rig in it.
    pub fn set_mode(&self, vfo: u32, mode: &str) -> Result<(), HamLibError<'_>> {
        self.set_mode_and_width(vfo, mode, 0)
    }

    /// Sets the mode and the width of its passband, 0 for the normal one.
    pub fn set_mode_and_width(
        &self,
        vfo: u32,
        mode: &str,
        width_hz: u32,
    ) -> Result<(), HamLibError<'_>> {
        let mode = CString::new(mode).map_err(|_| HamLibError {
            error_code: 0,
            message: "mode contains an interior null byte".into(),
        })?;

        unsafe {
            let mode: rmode_t = hamlib_raw::rig_parse_mode(mode.as_ptr());
            if mode == RIG_MODE_NONE as rmode_t {
                return Err(HamLibError {
                    error_code: 0,
                    message: "unknown hamlib mode".into(),
                });
            }

            let width = match width_hz {
                0 => hamlib_raw::rig_passband_normal(self.rig, mode),
                width_hz => width_hz as pbwidth_t,
            };
            let ret = hamlib_raw::rig_set_mode(self.rig, vfo, mode, width) as u32;
            if ret == rig_errcode_e_RIG_OK {
                Ok(())
            } else {
                Err(HamLibError::from_hamlib_error_code(ret))
            }
        }
    }

    /// Sets the width of the passband, in the mode the rig is in.
    pub fn set_filter_width(&self, vfo: u32, width_hz: u32) -> Result<(), HamLibError<'_>> {
        let (mode, _) = self.raw_mode_and_width(vfo)?;
        let ret = unsafe { hamlib_raw::rig_set_mode(self.rig, vfo, mode, width_hz as pbwidth_t) };
        if ret as u32 == rig_errcode_e_RIG_OK {
            Ok(())
        } else {
            Err(HamLibError::from_hamlib_error_code(ret as u32))
        }
    }

    pub fn get_level(&self, vfo: u32, level: RigLevel) -> Result<f32, HamLibError<'_>> {
        unsafe {
            let mut value = value_t { i: 0 };
            let ret =
                hamlib_raw::rig_get_level(self.rig, level_vfo(vfo), level.setting(), &mut value)
                    as u32;
            if ret == rig_errcode_e_RIG_OK {
                Ok(if level.is_integer() {
                    value.i as f32
                } else {
                    value.f
                })
            } else {
                Err(HamLibError::from_hamlib_error_code(ret))
            }
        }
    }

    pub fn set_level(
        &self,
        vfo: u32,
        level: RigLevel,
        level_value: f32,
    ) -> Result<(), HamLibError<'_>> {
        unsafe {
            let value = if level.is_integer() {
                value_t {
                    i: level_value.round() as i32,
                }
            } else {
                value_t { f: level_value }
            };
            let ret =
                hamlib_raw::rig_set_level(self.rig, level_vfo(vfo), level.setting(), value) as u32;
            if ret == rig_errcode_e_RIG_OK {
                Ok(())
            } else {
                Err(HamLibError::from_hamlib_error_code(ret))
            }
        }
    }

    /// The offset of the RIT, in Hz.
    pub fn get_rit(&self, vfo: u32) -> Result<i32, HamLibError<'_>> {
        unsafe {
            let mut offset: hamlib_raw::shortfreq_t = 0;
            let ret = hamlib_raw::rig_get_rit(self.rig, level_vfo(vfo), &mut offset) as u32;
            if ret == rig_errcode_e_RIG_OK {
                Ok(offset as i32)
            } else {
                Err(HamLibError::from_hamlib_error_code(ret))
            }
        }
    }

    pub fn set_rit(&self, vfo: u32, offset_hz: i32) -> Result<(), HamLibError<'_>> {
        unsafe {
            let ret = hamlib_raw::rig_set_rit(
                self.rig,
                level_vfo(vfo),
                hamlib_raw::shortfreq_t::from(offset_hz),
            ) as u32;
            if ret == rig_errcode_e_RIG_OK {
                Ok(())
            } else {
                Err(HamLibError::from_hamlib_error_code(ret))
            }
        }
    }

    /// Whether the RIT is on, for a rig that has a switch of it apart from the offset.
    pub fn get_rit_enabled(&self, vfo: u32) -> Result<bool, HamLibError<'_>> {
        unsafe {
            let mut status: c_int = 0;
            let ret = hamlib_raw::rig_get_func(self.rig, level_vfo(vfo), RIG_FUNC_RIT, &mut status)
                as u32;
            if ret == rig_errcode_e_RIG_OK {
                Ok(status != 0)
            } else {
                Err(HamLibError::from_hamlib_error_code(ret))
            }
        }
    }

    pub fn set_rit_enabled(&self, vfo: u32, enabled: bool) -> Result<(), HamLibError<'_>> {
        unsafe {
            let ret = hamlib_raw::rig_set_func(
                self.rig,
                level_vfo(vfo),
                RIG_FUNC_RIT,
                c_int::from(enabled),
            ) as u32;
            if ret == rig_errcode_e_RIG_OK {
                Ok(())
            } else {
                Err(HamLibError::from_hamlib_error_code(ret))
            }
        }
    }

    pub fn get_function(&self, vfo: u32, function: RigFunction) -> Result<bool, HamLibError<'_>> {
        unsafe {
            let mut status: c_int = 0;
            let ret =
                hamlib_raw::rig_get_func(self.rig, level_vfo(vfo), function.setting(), &mut status)
                    as u32;
            if ret == rig_errcode_e_RIG_OK {
                Ok(status != 0)
            } else {
                Err(HamLibError::from_hamlib_error_code(ret))
            }
        }
    }

    pub fn set_function(
        &self,
        vfo: u32,
        function: RigFunction,
        enabled: bool,
    ) -> Result<(), HamLibError<'_>> {
        unsafe {
            let ret = hamlib_raw::rig_set_func(
                self.rig,
                level_vfo(vfo),
                function.setting(),
                c_int::from(enabled),
            ) as u32;
            if ret == rig_errcode_e_RIG_OK {
                Ok(())
            } else {
                Err(HamLibError::from_hamlib_error_code(ret))
            }
        }
    }

    /// Switches the PTT of the rig. The rig is taken for transmitting from the moment the PTT is asked on, even
    /// when the call fails: it may have heard the order. A failed PTT off leaves it so.
    pub fn set_ptt(&self, vfo: u32, on: bool) -> Result<(), HamLibError<'_>> {
        if on {
            self.transmitting.store(true, Ordering::SeqCst);
        }
        let ptt: ptt_t = if on {
            ptt_t_RIG_PTT_ON
        } else {
            ptt_t_RIG_PTT_OFF
        };
        let ret = unsafe { hamlib_raw::rig_set_ptt(self.rig, level_vfo(vfo), ptt) } as u32;
        if ret == rig_errcode_e_RIG_OK {
            if !on {
                self.transmitting.store(false, Ordering::SeqCst);
            }
            Ok(())
        } else {
            Err(HamLibError::from_hamlib_error_code(ret))
        }
    }

    pub fn get_ptt(&self, vfo: u32) -> Result<bool, HamLibError<'_>> {
        let mut ptt: ptt_t = ptt_t_RIG_PTT_OFF;
        let ret = unsafe { hamlib_raw::rig_get_ptt(self.rig, level_vfo(vfo), &mut ptt) } as u32;
        if ret == rig_errcode_e_RIG_OK {
            Ok(ptt != ptt_t_RIG_PTT_OFF)
        } else {
            Err(HamLibError::from_hamlib_error_code(ret))
        }
    }

    /// The raw value of the tuner function (RIG_FUNC_TUNER): 0 is off, and some rigs give other values while
    /// they tune.
    pub fn tuner_status(&self, vfo: u32) -> Result<i32, HamLibError<'_>> {
        let mut status: c_int = 0;
        let ret = unsafe {
            hamlib_raw::rig_get_func(
                self.rig,
                level_vfo(vfo),
                RigFunction::Tuner.setting(),
                &mut status,
            )
        } as u32;
        if ret == rig_errcode_e_RIG_OK {
            Ok(status)
        } else {
            Err(HamLibError::from_hamlib_error_code(ret))
        }
    }

    /// Takes the PTT off when the rig may be transmitting. Gives `true` when it did and the rig took it; `false`
    /// when the rig was not transmitting, or did not take the order (it is then still taken for transmitting, and
    /// the next call tries again).
    pub fn release_if_transmitting(&self) -> bool {
        if !self.transmitting.load(Ordering::SeqCst) {
            return false;
        }
        self.set_ptt(0, false).is_ok()
    }

    /// Takes the PTT off before the rig is closed: up to `RELEASE_TRIES` tries, `RELEASE_RETRY_PAUSE` apart. Does
    /// not wait when the first try works or when the rig was not transmitting.
    fn release_before_closing(&self) {
        for attempt in 1..=RELEASE_TRIES {
            if !self.transmitting.load(Ordering::SeqCst) || self.release_if_transmitting() {
                return;
            }
            if attempt < RELEASE_TRIES {
                std::thread::sleep(RELEASE_RETRY_PAUSE);
            }
        }
        eprintln!(
            "The PTT of the rig could not be released after {RELEASE_TRIES} tries: the rig may still be on the air"
        );
    }

    /// Selects a band on the rig by its hamlib name (BAND20M). BANDSELECT is a parameter of the string list of
    /// hamlib: its value is a string, not a number, which hamlib would read as a pointer.
    pub fn set_band_select(&self, band: &CStr) -> Result<(), HamLibError<'_>> {
        unsafe {
            let value = value_t { cs: band.as_ptr() };
            let ret = hamlib_raw::rig_set_parm(self.rig, RIG_PARM_BANDSELECT, value) as u32;
            if ret == rig_errcode_e_RIG_OK {
                Ok(())
            } else {
                Err(HamLibError::from_hamlib_error_code(ret))
            }
        }
    }

    pub fn set_band(&self, band: &str) -> Result<(), HamLibError<'_>> {
        let band = parse_band_select(band).ok_or(HamLibError {
            error_code: 0,
            message: "unknown hamlib band".into(),
        })?;
        self.set_band_select(band)
    }

    /// A tuning puts the rig on the air, as the PTT does: the rig is then released before it is closed.
    pub fn vfo_op(&self, vfo: u32, operation: RigVfoOperation) -> Result<(), HamLibError<'_>> {
        if operation == RigVfoOperation::Tune {
            self.transmitting.store(true, Ordering::SeqCst);
        }
        unsafe {
            // As the levels, some rigs refuse "no VFO" (0) for an operation: the VFO in use takes it
            let ret = hamlib_raw::rig_vfo_op(self.rig, level_vfo(vfo), operation.as_hamlib_vfo_op())
                as u32;
            if ret == rig_errcode_e_RIG_OK {
                Ok(())
            } else {
                Err(HamLibError::from_hamlib_error_code(ret))
            }
        }
    }

    /// The date and the time of the rig. Some rigs keep no seconds and answer 0.
    pub fn get_clock(&self) -> Result<RigClock, HamLibError<'_>> {
        let mut clock = RigClock {
            year: 0,
            month: 0,
            day: 0,
            hour: 0,
            min: 0,
            sec: 0,
            msec: 0.0,
            utc_offset: 0,
        };
        let ret = unsafe {
            hamlib_raw::rig_get_clock(
                self.rig,
                &mut clock.year,
                &mut clock.month,
                &mut clock.day,
                &mut clock.hour,
                &mut clock.min,
                &mut clock.sec,
                &mut clock.msec,
                &mut clock.utc_offset,
            )
        } as u32;
        if ret == rig_errcode_e_RIG_OK {
            Ok(clock)
        } else {
            Err(HamLibError::from_hamlib_error_code(ret))
        }
    }

    /// Sets the date, the time and the offset to UTC of the rig.
    ///
    /// The rig takes the three writes one after the other. With the async data of hamlib on, which does not wait
    /// for the answer of the rig, they leave in a burst and the rig keeps the first one only (the date): hamlib
    /// is asked to pause after each write while the clock is set.
    pub fn set_clock(&self, clock: &RigClock) -> Result<(), HamLibError<'_>> {
        let previous = unsafe { hamlib::rig_get_conf(self.rig, POST_WRITE_DELAY) };
        self.set_post_write_delay(&CLOCK_WRITE_PAUSE_MS.to_string());
        let result = self.write_clock(clock);
        if let Some(previous) = previous {
            self.set_post_write_delay(&previous);
        }
        result
    }

    /// The value of a configuration of the rig, `None` when hamlib has no such configuration.
    pub fn conf(&self, name: &str) -> Option<String> {
        unsafe { hamlib::rig_get_conf(self.rig, name) }
    }

    fn set_post_write_delay(&self, milliseconds: &str) {
        unsafe {
            if let Ok(token) = hamlib::rig_token_lookup(self.rig, POST_WRITE_DELAY) {
                let _ = hamlib::rig_set_conf(self.rig, token, milliseconds);
            }
        }
    }

    fn write_clock(&self, clock: &RigClock) -> Result<(), HamLibError<'_>> {
        let ret = unsafe {
            hamlib_raw::rig_set_clock(
                self.rig,
                clock.year,
                clock.month,
                clock.day,
                clock.hour,
                clock.min,
                clock.sec,
                clock.msec,
                clock.utc_offset,
            )
        } as u32;
        if ret == rig_errcode_e_RIG_OK {
            Ok(())
        } else {
            Err(HamLibError::from_hamlib_error_code(ret))
        }
    }

    pub fn get_power(&self) -> Result<RigPower, HamLibError<'_>> {
        let mut status: powerstat_t = 0;
        let ret = unsafe { hamlib_raw::rig_get_powerstat(self.rig, &mut status) } as u32;
        if ret != rig_errcode_e_RIG_OK {
            return Err(HamLibError::from_hamlib_error_code(ret));
        }
        rig_power_from_hamlib(status).ok_or(HamLibError {
            error_code: rig_errcode_e_RIG_EINVAL,
            message: "unknown power status".into(),
        })
    }

    pub fn set_power(&self, power: RigPower) -> Result<(), HamLibError<'_>> {
        let status = match power {
            RigPower::Off => RIG_POWER_OFF,
            RigPower::On => RIG_POWER_ON,
        };
        let ret = unsafe { hamlib_raw::rig_set_powerstat(self.rig, status) } as u32;
        if ret == rig_errcode_e_RIG_OK {
            Ok(())
        } else {
            Err(HamLibError::from_hamlib_error_code(ret))
        }
    }

    pub fn get_freq(&self, vfo: u32) -> Result<freq_t, HamLibError<'_>> {
        unsafe {
            let mut freq: freq_t = 0.0;
            let freq_ptr: *mut freq_t = &mut freq;

            let ret = hamlib_raw::rig_get_freq(self.rig, vfo, freq_ptr) as u32;
            if ret == rig_errcode_e_RIG_OK {
                return Ok(freq);
            }
            return Err(HamLibError::from_hamlib_error_code(ret));
        }
    }

    /// The mode and the width of its passband, in Hz.
    pub fn get_mode_and_width(&self, vfo: u32) -> Result<(String, u32), HamLibError<'_>> {
        let (mode, width) = self.raw_mode_and_width(vfo)?;
        let mode = unsafe { CStr::from_ptr(hamlib_raw::rig_strrmode(mode)) };
        Ok((mode.to_string_lossy().into_owned(), width))
    }

    /// The mode as Hamlib has it, and the width of its passband. A rig that answers without a mode (a VFO it does
    /// not have, for the dummy rig) is an error.
    fn raw_mode_and_width(&self, vfo: u32) -> Result<(rmode_t, u32), HamLibError<'_>> {
        let mut mode: rmode_t = RIG_MODE_NONE as rmode_t;
        let mut width: pbwidth_t = 0;
        let ret = unsafe { hamlib_raw::rig_get_mode(self.rig, vfo, &mut mode, &mut width) } as u32;
        if ret == rig_errcode_e_RIG_OK && mode != RIG_MODE_NONE as rmode_t {
            Ok((mode, width.max(0) as u32))
        } else {
            let code = if ret == rig_errcode_e_RIG_OK {
                rig_errcode_e_RIG_EINVAL
            } else {
                ret
            };
            Err(HamLibError::from_hamlib_error_code(code))
        }
    }
}

fn level_vfo(vfo: u32) -> u32 {
    if vfo == 0 {
        RIG_VFO_CURR
    } else {
        vfo
    }
}

/// The hamlib name of a band (2200m, 20m, 1.25m, 70cm...), as BANDSELECT takes it.
fn parse_band_select(band: &str) -> Option<&'static CStr> {
    let normalized = band
        .trim()
        .to_ascii_lowercase()
        .replace(['_', '-', ' '], "");

    match normalized.as_str() {
        "2200m" => Some(c"BAND2200M"),
        "600m" => Some(c"BAND600M"),
        "160m" => Some(c"BAND160M"),
        "80m" => Some(c"BAND80M"),
        "60m" => Some(c"BAND60M"),
        "40m" => Some(c"BAND40M"),
        "30m" => Some(c"BAND30M"),
        "20m" => Some(c"BAND20M"),
        "17m" => Some(c"BAND17M"),
        "15m" => Some(c"BAND15M"),
        "12m" => Some(c"BAND12M"),
        "10m" => Some(c"BAND10M"),
        "6m" => Some(c"BAND6M"),
        "4m" => Some(c"BAND4M"),
        "2m" => Some(c"BAND2M"),
        "125m" | "1.25m" => Some(c"BAND1_25M"),
        "70cm" => Some(c"BAND70CM"),
        "33cm" => Some(c"BAND33CM"),
        "23cm" => Some(c"BAND23CM"),
        "13cm" => Some(c"BAND13CM"),
        "9cm" => Some(c"BAND9CM"),
        "5cm" => Some(c"BAND5CM"),
        "3cm" => Some(c"BAND3CM"),
        "wfm" => Some(c"BANDWFM"),
        "gen" | "general" => Some(c"BANDGEN"),
        "mw" => Some(c"BANDMW"),
        "air" => Some(c"BANDAIR"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_band_has_its_hamlib_name() {
        let names = [
            ("2200m", "BAND2200M"),
            ("600m", "BAND600M"),
            ("160m", "BAND160M"),
            ("80m", "BAND80M"),
            ("60m", "BAND60M"),
            ("40m", "BAND40M"),
            ("30m", "BAND30M"),
            ("20m", "BAND20M"),
            ("17m", "BAND17M"),
            ("15m", "BAND15M"),
            ("12m", "BAND12M"),
            ("10m", "BAND10M"),
            ("6m", "BAND6M"),
            ("4m", "BAND4M"),
            ("2m", "BAND2M"),
            ("1.25m", "BAND1_25M"),
            ("125m", "BAND1_25M"),
            ("70cm", "BAND70CM"),
            ("33cm", "BAND33CM"),
            ("23cm", "BAND23CM"),
            ("13cm", "BAND13CM"),
            ("9cm", "BAND9CM"),
            ("5cm", "BAND5CM"),
            ("3cm", "BAND3CM"),
            ("WFM", "BANDWFM"),
            ("gen", "BANDGEN"),
            ("General", "BANDGEN"),
            ("mw", "BANDMW"),
            ("air", "BANDAIR"),
            (" 20 m ", "BAND20M"),
        ];
        for (band, name) in names {
            assert_eq!(
                parse_band_select(band).map(|name| name.to_str().unwrap()),
                Some(name),
                "{band}"
            );
        }
        assert_eq!(parse_band_select("11m"), None);
    }

    #[test]
    fn hamlib_power_status_maps_to_on_or_off() {
        assert_eq!(rig_power_from_hamlib(0), Some(RigPower::Off));
        assert_eq!(rig_power_from_hamlib(2), Some(RigPower::Off));
        assert_eq!(rig_power_from_hamlib(1), Some(RigPower::On));
        assert_eq!(rig_power_from_hamlib(4), Some(RigPower::On));
        assert_eq!(rig_power_from_hamlib(8), None);
    }
}
