use crate::errors::HamLibError;
use crate::hamlib_raw;
use crate::hamlib_raw::{
    freq_range_t, rig_caps, rig_debug_level_e, rig_debug_level_e_RIG_DEBUG_BUG,
    rig_debug_level_e_RIG_DEBUG_CACHE, rig_debug_level_e_RIG_DEBUG_ERR,
    rig_debug_level_e_RIG_DEBUG_NONE, rig_debug_level_e_RIG_DEBUG_TRACE,
    rig_debug_level_e_RIG_DEBUG_VERBOSE, rig_debug_level_e_RIG_DEBUG_WARN, rig_errcode_e_RIG_OK,
    rig_load_all_backends, rmode_t, vfo_op_t, vfo_op_t_RIG_OP_TUNE, RIG_CONF_END, RIG_MODE_NONE,
};
use crate::rig::{Rig, RigFunction, RigLevel, RigVfoOperation, RIG_FUNC_RIT, RIG_PARM_BANDSELECT};
use std::collections::HashMap;
use std::ffi::{c_void, CStr, CString};
use std::os::raw::{c_int, c_long};
use std::ptr::null_mut;
use std::sync::{Mutex, OnceLock};

type HamlibToken = c_long;

#[derive(Clone, Debug)]
pub struct RigCaps {
    pub rig_model: u32,
    pub model_name: String,
    pub manufacturer_name: String,
    pub vfo_ops: Vec<RigVfoOperation>,
    pub rx_frequency_ranges: Vec<RigFrequencyRange>,
    pub tx_frequency_ranges: Vec<RigFrequencyRange>,
    /// The levels the rig can read and/or set.
    pub levels: Vec<RigLevelCaps>,
    /// The functions the rig can read and/or set.
    pub functions: Vec<RigFunctionCaps>,
    /// The gains of the preamplifier the rig offers, in dB (without 0, which is off).
    pub preamp_db: Vec<u32>,
    /// The attenuations of the attenuator the rig offers, in dB (without 0, which is off).
    pub attenuator_db: Vec<u32>,
    /// The receive filter widths of each mode that has a choice.
    pub filters: Vec<RigModeFilters>,
    /// Whether the rig has a clock hamlib can read and set.
    pub clock: RigClockCaps,
    pub power: RigPowerCaps,
    /// The RIT of the rig, `None` when it has none.
    pub rit: Option<RigRitCaps>,
    /// Whether hamlib can select a band on the rig (the BANDSELECT parameter).
    pub band_select: bool,
    pub transmit: RigTransmitCaps,
}

/// What the rig offers to transmit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RigTransmitCaps {
    /// Hamlib can switch the PTT of the rig by CAT. A rig keyed by DTR, RTS or GPIO, or without a PTT in its
    /// configuration (`ptt_type`), is reported as unable once it is open.
    pub ptt: bool,
    /// Hamlib can never switch the PTT of this rig: `ptt` is also `false` when the type of the PTT cannot be read.
    pub never_keyed: bool,
    /// The rig can start its antenna tuner cycle (RIG_OP_TUNE).
    pub tune: bool,
}

impl RigTransmitCaps {
    /// Of a rig whose PTT is of this type in hamlib, `None` when it cannot be read.
    pub(crate) fn with_ptt_type(self, ptt_type: Option<&str>) -> Self {
        let by_cat = matches!(ptt_type, Some("RIG" | "RIGMICDATA"));
        Self {
            ptt: self.ptt && by_cat,
            never_keyed: self.never_keyed || (ptt_type.is_some() && !by_cat),
            ..self
        }
    }
}

/// Whether the rig can tell whether it is on, and be powered on or off.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RigPowerCaps {
    pub readable: bool,
    pub settable: bool,
}

/// What the rig offers of the RIT.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RigRitCaps {
    /// The largest offset in either direction, in Hz.
    pub max_offset_hz: i32,
    /// The rig has a switch of the RIT apart from the offset (RIG_FUNC_RIT).
    pub switchable: bool,
    pub readable: bool,
    pub settable: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RigClockCaps {
    pub readable: bool,
    pub settable: bool,
}

/// The passband widths of the rig in one mode.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RigModeFilters {
    pub mode: RigMode,
    /// The width the rig takes by default in this mode.
    pub normal_width_hz: u32,
    /// All the widths of the rig in this mode, narrowest first.
    pub widths_hz: Vec<u32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RigFunctionCaps {
    pub function: RigFunction,
    pub readable: bool,
    pub settable: bool,
}

/// What the rig offers for one level.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RigLevelCaps {
    pub level: RigLevel,
    pub readable: bool,
    pub settable: bool,
    pub min: f32,
    pub max: f32,
    /// 0 when the rig does not give a step.
    pub step: f32,
}

#[derive(Clone, Debug)]
pub struct RigFrequencyRange {
    pub region: u8,
    pub lower_frequency_hz: u64,
    pub upper_frequency_hz: u64,
    pub modes: Vec<RigMode>,
    pub vfo: u32,
    pub antenna: u32,
    pub label: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RigMode {
    Cw,
    Usb,
    Lsb,
    Rtty,
    Fm,
    Wfm,
    Cwr,
    Rttyr,
    Ams,
    Pktlsb,
    Pktusb,
    Pktfm,
    Ecssusb,
    Ecsslsb,
    Fax,
    Sam,
    Dsb,
    Fmn,
    Pktam,
    P25,
    Dstar,
    Dpmr,
    Nxdnvn,
    NxdnN,
    Dcr,
    Amn,
    Psk,
    Pskr,
    Dd,
    C4fm,
    Pktfmn,
    Spec,
    Cwn,
    Am,
}

impl RigMode {
    pub fn as_hamlib_name(self) -> &'static str {
        match self {
            Self::Cw => "CW",
            Self::Usb => "USB",
            Self::Lsb => "LSB",
            Self::Rtty => "RTTY",
            Self::Fm => "FM",
            Self::Wfm => "WFM",
            Self::Cwr => "CWR",
            Self::Rttyr => "RTTYR",
            Self::Ams => "AMS",
            Self::Pktlsb => "PKTLSB",
            Self::Pktusb => "PKTUSB",
            Self::Pktfm => "PKTFM",
            Self::Ecssusb => "ECSSUSB",
            Self::Ecsslsb => "ECSSLSB",
            Self::Fax => "FAX",
            Self::Sam => "SAM",
            Self::Dsb => "DSB",
            Self::Fmn => "FMN",
            Self::Pktam => "PKTAM",
            Self::P25 => "P25",
            Self::Dstar => "DSTAR",
            Self::Dpmr => "DPMR",
            Self::Nxdnvn => "NXDNVN",
            Self::NxdnN => "NXDNN",
            Self::Dcr => "DCR",
            Self::Amn => "AMN",
            Self::Psk => "PSK",
            Self::Pskr => "PSKR",
            Self::Dd => "DD",
            Self::C4fm => "C4FM",
            Self::Pktfmn => "PKTFMN",
            Self::Spec => "SPEC",
            Self::Cwn => "CWN",
            Self::Am => "AM",
        }
    }

    pub fn from_hamlib_name(mode: &str) -> Option<Self> {
        match mode.trim().to_ascii_uppercase().as_str() {
            "CW" => Some(Self::Cw),
            "USB" => Some(Self::Usb),
            "LSB" => Some(Self::Lsb),
            "RTTY" => Some(Self::Rtty),
            "FM" => Some(Self::Fm),
            "WFM" => Some(Self::Wfm),
            "CWR" => Some(Self::Cwr),
            "RTTYR" => Some(Self::Rttyr),
            "AMS" => Some(Self::Ams),
            "PKTLSB" => Some(Self::Pktlsb),
            "PKTUSB" => Some(Self::Pktusb),
            "PKTFM" => Some(Self::Pktfm),
            "ECSSUSB" => Some(Self::Ecssusb),
            "ECSSLSB" => Some(Self::Ecsslsb),
            "FAX" => Some(Self::Fax),
            "SAM" => Some(Self::Sam),
            "DSB" => Some(Self::Dsb),
            "FMN" => Some(Self::Fmn),
            "PKTAM" => Some(Self::Pktam),
            "P25" => Some(Self::P25),
            "DSTAR" => Some(Self::Dstar),
            "DPMR" => Some(Self::Dpmr),
            "NXDNVN" => Some(Self::Nxdnvn),
            "NXDNN" | "NXDN_N" => Some(Self::NxdnN),
            "DCR" => Some(Self::Dcr),
            "AMN" => Some(Self::Amn),
            "PSK" => Some(Self::Psk),
            "PSKR" => Some(Self::Pskr),
            "DD" => Some(Self::Dd),
            "C4FM" => Some(Self::C4fm),
            "PKTFMN" => Some(Self::Pktfmn),
            "SPEC" => Some(Self::Spec),
            "CWN" => Some(Self::Cwn),
            "AM" => Some(Self::Am),
            _ => None,
        }
    }

    fn all() -> &'static [Self] {
        &[
            Self::Cw,
            Self::Usb,
            Self::Lsb,
            Self::Rtty,
            Self::Fm,
            Self::Wfm,
            Self::Cwr,
            Self::Rttyr,
            Self::Ams,
            Self::Pktlsb,
            Self::Pktusb,
            Self::Pktfm,
            Self::Ecssusb,
            Self::Ecsslsb,
            Self::Fax,
            Self::Sam,
            Self::Dsb,
            Self::Fmn,
            Self::Pktam,
            Self::P25,
            Self::Dstar,
            Self::Dpmr,
            Self::Nxdnvn,
            Self::NxdnN,
            Self::Dcr,
            Self::Amn,
            Self::Psk,
            Self::Pskr,
            Self::Dd,
            Self::C4fm,
            Self::Pktfmn,
            Self::Spec,
            Self::Cwn,
            Self::Am,
        ]
    }
}

pub trait RigDebugCallback: Send {
    fn on_debug(&mut self, level: RigDebugLevel, message: &str);
}

impl<F> RigDebugCallback for F
where
    F: FnMut(RigDebugLevel, &str) + Send,
{
    fn on_debug(&mut self, level: RigDebugLevel, message: &str) {
        self(level, message);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RigDebugLevel {
    None,
    Bug,
    Err,
    Warn,
    Verbose,
    Trace,
    Cache,
    Unknown(rig_debug_level_e),
}

impl From<rig_debug_level_e> for RigDebugLevel {
    fn from(level: rig_debug_level_e) -> Self {
        if level == rig_debug_level_e_RIG_DEBUG_NONE {
            Self::None
        } else if level == rig_debug_level_e_RIG_DEBUG_BUG {
            Self::Bug
        } else if level == rig_debug_level_e_RIG_DEBUG_ERR {
            Self::Err
        } else if level == rig_debug_level_e_RIG_DEBUG_WARN {
            Self::Warn
        } else if level == rig_debug_level_e_RIG_DEBUG_VERBOSE {
            Self::Verbose
        } else if level == rig_debug_level_e_RIG_DEBUG_TRACE {
            Self::Trace
        } else if level == rig_debug_level_e_RIG_DEBUG_CACHE {
            Self::Cache
        } else {
            Self::Unknown(level)
        }
    }
}

impl From<RigDebugLevel> for rig_debug_level_e {
    fn from(level: RigDebugLevel) -> Self {
        match level {
            RigDebugLevel::None => rig_debug_level_e_RIG_DEBUG_NONE,
            RigDebugLevel::Bug => rig_debug_level_e_RIG_DEBUG_BUG,
            RigDebugLevel::Err => rig_debug_level_e_RIG_DEBUG_ERR,
            RigDebugLevel::Warn => rig_debug_level_e_RIG_DEBUG_WARN,
            RigDebugLevel::Verbose => rig_debug_level_e_RIG_DEBUG_VERBOSE,
            RigDebugLevel::Trace => rig_debug_level_e_RIG_DEBUG_TRACE,
            RigDebugLevel::Cache => rig_debug_level_e_RIG_DEBUG_CACHE,
            RigDebugLevel::Unknown(level) => level,
        }
    }
}

static DEBUG_CALLBACK: OnceLock<Mutex<Option<Box<dyn RigDebugCallback>>>> = OnceLock::new();

pub type RigListCallbackFn = fn(RigCaps);

#[cfg(hamlib_vprintf_cb_uses_va_list_pointer)]
type HamlibDebugVaList = *mut hamlib_raw::__va_list_tag;

#[cfg(not(hamlib_vprintf_cb_uses_va_list_pointer))]
type HamlibDebugVaList = hamlib_raw::va_list;

unsafe extern "C" fn list_rigs_callback(
    caps: *const rig_caps,
    arg2: *mut ::std::os::raw::c_void,
) -> ::std::os::raw::c_int {
    let callback: RigListCallbackFn = core::mem::transmute(arg2);
    callback(rigcaps_mapper(caps));

    1
}

pub(crate) unsafe fn rigcaps_mapper(caps: *const rig_caps) -> RigCaps {
    let model_name = unsafe { CStr::from_ptr((*caps).model_name) };
    let model_name = model_name.to_str().unwrap().to_string();

    let manufacturer_name = unsafe { CStr::from_ptr((*caps).mfg_name) };
    let manufacturer_name = manufacturer_name.to_str().unwrap().to_string();
    let rig = RigCaps {
        rig_model: (*caps).rig_model,
        model_name,
        manufacturer_name,
        vfo_ops: vfo_ops_mapper((*caps).vfo_ops),
        rx_frequency_ranges: freq_ranges_mapper(&[
            (1, &(*caps).rx_range_list1),
            (2, &(*caps).rx_range_list2),
            (3, &(*caps).rx_range_list3),
            (4, &(*caps).rx_range_list4),
            (5, &(*caps).rx_range_list5),
        ]),
        tx_frequency_ranges: freq_ranges_mapper(&[
            (1, &(*caps).tx_range_list1),
            (2, &(*caps).tx_range_list2),
            (3, &(*caps).tx_range_list3),
            (4, &(*caps).tx_range_list4),
            (5, &(*caps).tx_range_list5),
        ]),
        levels: levels_mapper(caps),
        functions: functions_mapper(caps),
        preamp_db: preamp_mapper(caps),
        attenuator_db: attenuator_mapper(caps),
        filters: filters_mapper(caps),
        clock: unsafe {
            RigClockCaps {
                readable: (*caps).get_clock.is_some(),
                settable: (*caps).set_clock.is_some(),
            }
        },
        power: unsafe {
            RigPowerCaps {
                readable: (*caps).get_powerstat.is_some(),
                settable: (*caps).set_powerstat.is_some(),
            }
        },
        rit: rit_mapper(caps),
        band_select: unsafe { (*caps).has_set_parm & RIG_PARM_BANDSELECT != 0 },
        transmit: unsafe {
            RigTransmitCaps {
                ptt: (*caps).set_ptt.is_some(),
                never_keyed: (*caps).set_ptt.is_none(),
                tune: (*caps).vfo_ops & vfo_op_t_RIG_OP_TUNE != 0,
            }
        },
    };
    rig
}

fn rit_mapper(caps: *const rig_caps) -> Option<RigRitCaps> {
    let (max_rit, readable, settable, has_get, has_set) = unsafe {
        (
            (*caps).max_rit,
            (*caps).get_rit.is_some(),
            (*caps).set_rit.is_some(),
            (*caps).has_get_func,
            (*caps).has_set_func,
        )
    };
    if max_rit <= 0 || (!readable && !settable) {
        return None;
    }
    Some(RigRitCaps {
        max_offset_hz: max_rit as i32,
        switchable: has_get & RIG_FUNC_RIT != 0 && has_set & RIG_FUNC_RIT != 0,
        readable,
        settable,
    })
}

fn functions_mapper(caps: *const rig_caps) -> Vec<RigFunctionCaps> {
    let (has_get, has_set) = unsafe { ((*caps).has_get_func, (*caps).has_set_func) };
    RigFunction::all()
        .iter()
        .filter_map(|function| {
            let bit = function.setting();
            let readable = has_get & bit != 0;
            let settable = has_set & bit != 0;
            (readable || settable).then_some(RigFunctionCaps {
                function: *function,
                readable,
                settable,
            })
        })
        .collect()
}

/// The filter list of the rig ends with an entry without mode. The first width listed for a mode is its normal
/// one, as hamlib takes it (rig_passband_normal).
fn filters_mapper(caps: *const rig_caps) -> Vec<RigModeFilters> {
    let filters = unsafe { &(*caps).filters };
    let entries: Vec<(rmode_t, u32)> = filters
        .iter()
        .take_while(|filter| filter.modes != 0)
        .filter(|filter| filter.width > 0)
        .map(|filter| (filter.modes, filter.width as u32))
        .collect();

    parsed_modes()
        .iter()
        .filter_map(|(mode, bit)| {
            let mut widths: Vec<u32> = entries
                .iter()
                .filter(|(modes, _)| modes & *bit == *bit)
                .map(|(_, width)| *width)
                .collect();
            let normal_width_hz = *widths.first()?;
            widths.sort_unstable();
            widths.dedup();
            Some(RigModeFilters {
                mode: *mode,
                normal_width_hz,
                widths_hz: widths,
            })
        })
        .collect()
}

/// The list of the preamplifier gains ends with a 0.
fn preamp_mapper(caps: *const rig_caps) -> Vec<u32> {
    unsafe { (*caps).preamp }
        .iter()
        .take_while(|db| **db > 0)
        .map(|db| *db as u32)
        .collect()
}

/// The list of the attenuations ends with a 0.
fn attenuator_mapper(caps: *const rig_caps) -> Vec<u32> {
    unsafe { (*caps).attenuator }
        .iter()
        .take_while(|db| **db > 0)
        .map(|db| *db as u32)
        .collect()
}

fn levels_mapper(caps: *const rig_caps) -> Vec<RigLevelCaps> {
    RigLevel::all()
        .iter()
        .filter_map(|level| {
            let bit = level.setting();
            let (has_get, has_set, gran) = unsafe {
                (
                    (*caps).has_get_level,
                    (*caps).has_set_level,
                    (*caps).level_gran[level.index()],
                )
            };
            let readable = has_get & bit != 0;
            let settable = has_set & bit != 0;
            if !readable && !settable {
                return None;
            }
            let (min, max, step) = unsafe {
                if level.is_integer() {
                    (gran.min.i as f32, gran.max.i as f32, gran.step.i as f32)
                } else {
                    (gran.min.f, gran.max.f, gran.step.f)
                }
            };
            let (min, max) = level_range(*level, min, max);
            // The preamplifier and the attenuator give their values as a list: the range runs to the largest, whatever
            // the range of the rig says (the IC-7300 gives its attenuator 0 to 12 dB, and the single value 20 dB)
            let max = match level {
                RigLevel::Preamp => listed_level_max(max, unsafe { &(*caps).preamp }),
                RigLevel::Attenuator => listed_level_max(max, unsafe { &(*caps).attenuator }),
                _ => max,
            };
            Some(RigLevelCaps {
                level: *level,
                readable,
                settable,
                min,
                max,
                step,
            })
        })
        .collect()
}

/// The largest value of a level given as a list of values (0 ends the list): the range of the rig when it goes
/// further, otherwise this value.
fn listed_level_max(max: f32, list: &[i32]) -> f32 {
    let largest = list
        .iter()
        .copied()
        .take_while(|db| *db > 0)
        .max()
        .unwrap_or(0) as f32;
    max.max(largest)
}

/// Hamlib leaves the range of a level undefined (all zero), and gives a float level only a step: its
/// maximum is then 1.0.
fn level_range(level: RigLevel, min: f32, max: f32) -> (f32, f32) {
    if min == 0.0 && max == 0.0 && !level.is_integer() {
        (0.0, 1.0)
    } else {
        (min, max)
    }
}

fn vfo_ops_mapper(vfo_ops: vfo_op_t) -> Vec<RigVfoOperation> {
    RigVfoOperation::all()
        .iter()
        .filter_map(|(operation, bit)| {
            if vfo_ops & *bit == *bit {
                Some(*operation)
            } else {
                None
            }
        })
        .collect()
}

fn freq_ranges_mapper(range_lists: &[(u8, &[freq_range_t; 30])]) -> Vec<RigFrequencyRange> {
    range_lists
        .iter()
        .flat_map(|(region, ranges)| {
            ranges
                .iter()
                .take_while(|range| range.startf != 0.0 || range.endf != 0.0)
                .map(|range| RigFrequencyRange {
                    region: *region,
                    lower_frequency_hz: range.startf as u64,
                    upper_frequency_hz: range.endf as u64,
                    modes: modes_mapper(range.modes),
                    vfo: range.vfo,
                    antenna: range.ant,
                    label: label_mapper(range.label),
                })
        })
        .collect()
}

fn modes_mapper(modes: rmode_t) -> Vec<RigMode> {
    parsed_modes()
        .iter()
        .filter_map(|(mode, bit)| {
            if modes & *bit == *bit {
                Some(*mode)
            } else {
                None
            }
        })
        .collect()
}

fn parsed_modes() -> &'static [(RigMode, rmode_t)] {
    static PARSED_MODES: OnceLock<Vec<(RigMode, rmode_t)>> = OnceLock::new();

    PARSED_MODES.get_or_init(|| {
        RigMode::all()
            .iter()
            .filter_map(|mode| {
                let mode_name = CString::new(mode.as_hamlib_name()).ok()?;
                let bit = unsafe { hamlib_raw::rig_parse_mode(mode_name.as_ptr()) };
                if bit == RIG_MODE_NONE as rmode_t {
                    None
                } else {
                    Some((*mode, bit))
                }
            })
            .collect()
    })
}

fn label_mapper(label: *mut ::std::os::raw::c_char) -> Option<String> {
    if label.is_null() {
        None
    } else {
        Some(
            unsafe { CStr::from_ptr(label) }
                .to_string_lossy()
                .into_owned(),
        )
    }
}

unsafe extern "C" fn hamlib_debug_callback_trampoline(
    level: rig_debug_level_e,
    _arg: *mut c_void,
    fmt: *const ::std::os::raw::c_char,
    ap: HamlibDebugVaList,
) -> c_int {
    let mut rendered = null_mut();
    let formatted_len = unsafe { vasprintf_with_va_list(&mut rendered, fmt, ap) };
    unsafe { dispatch_debug_message(level, rendered, formatted_len) }
}

unsafe fn dispatch_debug_message(
    level: rig_debug_level_e,
    rendered: *mut ::std::os::raw::c_char,
    formatted_len: c_int,
) -> c_int {
    if formatted_len < 0 || rendered.is_null() {
        return formatted_len;
    }

    let message = unsafe { CStr::from_ptr(rendered) }
        .to_string_lossy()
        .into_owned();
    unsafe { free(rendered.cast()) };

    if let Some(callback_slot) = DEBUG_CALLBACK.get() {
        if let Some(callback) = callback_slot.lock().unwrap().as_mut() {
            callback.on_debug(level.into(), &message);
        }
    }

    formatted_len
}

unsafe fn vasprintf_with_va_list(
    rendered: *mut *mut ::std::os::raw::c_char,
    fmt: *const ::std::os::raw::c_char,
    ap: HamlibDebugVaList,
) -> c_int {
    unsafe { vasprintf(rendered, fmt, ap) }
}

unsafe extern "C" {
    fn vasprintf(
        rendered: *mut *mut ::std::os::raw::c_char,
        fmt: *const ::std::os::raw::c_char,
        ap: HamlibDebugVaList,
    ) -> c_int;

    fn free(ptr: *mut c_void);
}

pub struct Hamlib {
    pub(crate) all_backends_loaded: bool,
}

impl Hamlib {
    pub fn new() -> Hamlib {
        Hamlib {
            all_backends_loaded: false,
        }
    }

    pub fn rig_set_debug_callback(callback: Option<Box<dyn RigDebugCallback>>) {
        let callback_slot = DEBUG_CALLBACK.get_or_init(|| Mutex::new(None));
        let has_callback = callback.is_some();
        *callback_slot.lock().unwrap() = callback;

        unsafe {
            hamlib_raw::rig_set_debug_callback(
                if has_callback {
                    Some(hamlib_debug_callback_trampoline)
                } else {
                    None
                },
                null_mut(),
            );
        }
    }

    pub fn rig_set_debug(level: RigDebugLevel) {
        unsafe {
            hamlib_raw::rig_set_debug(level.into());
        }
    }

    pub fn list_rigs(&mut self, callback: RigListCallbackFn) {
        if !self.all_backends_loaded {
            unsafe {
                rig_load_all_backends();
            }
            self.all_backends_loaded = true;
        }
        unsafe {
            hamlib_raw::rig_list_foreach(Some(list_rigs_callback), core::mem::transmute(callback));
        }
    }

    pub fn rig_connect(
        &mut self,
        rig_model: u32,
        config: HashMap<String, String>,
        power_on: bool,
    ) -> Result<Rig, HamLibError<'_>> {
        unsafe {
            let rig = hamlib_raw::rig_init(rig_model);
            rig_open_with(rig, with_power_on(rig, config, power_on))
        }
    }

    /// Connects to the rig with the async data of hamlib on (it reads the changes the rig sends by itself), unless
    /// the configuration turns it off or this version of hamlib does not have it. Also tells whether it is on.
    pub fn rig_connect_with_async_data(
        &mut self,
        rig_model: u32,
        config: HashMap<String, String>,
        power_on: bool,
    ) -> Result<(Rig, bool), HamLibError<'_>> {
        unsafe {
            let rig = hamlib_raw::rig_init(rig_model);
            let mut config = with_power_on(rig, config, power_on);
            if rig_token_lookup(rig, ASYNC_DATA).is_ok() {
                config
                    .entry(ASYNC_DATA.to_string())
                    .or_insert_with(|| "1".to_string());
            }
            let async_data = config
                .get(ASYNC_DATA)
                .is_some_and(|value| value.trim() != "0");
            Ok((rig_open_with(rig, config)?, async_data))
        }
    }
}

/// The configuration that makes the opening of the rig power it on when it is off.
const AUTO_POWER_ON: &str = "auto_power_on";

/// The configuration asking hamlib to power the rig on while it opens it, when `power_on` and when the rig has
/// such a configuration (a rig without it is opened as it is).
unsafe fn with_power_on(
    rig: *mut hamlib_raw::RIG,
    mut config: HashMap<String, String>,
    power_on: bool,
) -> HashMap<String, String> {
    if power_on && unsafe { rig_token_lookup(rig, AUTO_POWER_ON) }.is_ok() {
        config
            .entry(AUTO_POWER_ON.to_string())
            .or_insert_with(|| "1".to_string());
    }
    config
}

/// The configuration that makes hamlib read the changes the rig sends by itself.
const ASYNC_DATA: &str = "async";

/// Opens the rig, freed when it does not open: it may be tried every few seconds.
unsafe fn rig_open_with<'a>(
    rig: *mut hamlib_raw::RIG,
    config: HashMap<String, String>,
) -> Result<Rig, HamLibError<'a>> {
    unsafe {
        let opened = configure_and_open(rig, config);
        if opened.is_err() && !rig.is_null() {
            hamlib_raw::rig_cleanup(rig);
        }
        opened.map(|()| Rig::new(rig))
    }
}

unsafe fn configure_and_open<'a>(
    rig: *mut hamlib_raw::RIG,
    config: HashMap<String, String>,
) -> Result<(), HamLibError<'a>> {
    unsafe {
        for (key, value) in config {
            let token = rig_token_lookup(rig, &key)?;
            rig_set_conf(rig, token, &value)?;
        }

        let open_result = hamlib_raw::rig_open(rig) as u32;
        if open_result == rig_errcode_e_RIG_OK {
            return Ok(());
        }
        Err(HamLibError::from_hamlib_error_code(open_result))
    }
}

pub(crate) unsafe fn rig_token_lookup<'a>(
    rig: *mut hamlib_raw::RIG,
    name: &str,
) -> Result<HamlibToken, HamLibError<'a>> {
    let name = CString::new(name).unwrap();
    let token = unsafe { hamlib_raw::rig_token_lookup(rig, name.as_ptr()) };
    if token == RIG_CONF_END as HamlibToken {
        return Err(HamLibError {
            error_code: RIG_CONF_END,
            message: "unknown hamlib config token".into(),
        });
    }

    Ok(token)
}

pub(crate) unsafe fn rig_set_conf<'a>(
    rig: *mut hamlib_raw::RIG,
    token: HamlibToken,
    value: &str,
) -> Result<(), HamLibError<'a>> {
    let value = CString::new(value).unwrap();
    let result = unsafe { hamlib_raw::rig_set_conf(rig, token, value.as_ptr()) as u32 };

    if result == rig_errcode_e_RIG_OK {
        Ok(())
    } else {
        Err(HamLibError::from_hamlib_error_code(result))
    }
}

#[cfg(test)]
mod tests {
    use super::{listed_level_max, vfo_ops_mapper};
    use crate::hamlib_raw::{vfo_op_t_RIG_OP_BAND_UP, vfo_op_t_RIG_OP_CPY, vfo_op_t_RIG_OP_TUNE};
    use crate::rig::RigVfoOperation;

    #[test]
    fn a_listed_level_reaches_the_largest_value_of_its_list() {
        // The IC-7300 gives its attenuator a range of 0 to 12 dB and a single value of 20 dB
        assert_eq!(listed_level_max(12.0, &[20, 0, 0]), 20.0);
        assert_eq!(listed_level_max(0.0, &[10, 20, 0]), 20.0);
        // A range that already goes further is kept, and so is the range of a rig without a list
        assert_eq!(listed_level_max(30.0, &[10, 20, 0]), 30.0);
        assert_eq!(listed_level_max(12.0, &[0, 0]), 12.0);
    }

    #[test]
    fn maps_vfo_ops_bitfield_to_enum_list() {
        let mapped =
            vfo_ops_mapper(vfo_op_t_RIG_OP_CPY | vfo_op_t_RIG_OP_BAND_UP | vfo_op_t_RIG_OP_TUNE);

        assert_eq!(
            mapped,
            vec![
                RigVfoOperation::Copy,
                RigVfoOperation::BandUp,
                RigVfoOperation::Tune
            ]
        );
    }
}

/// The value of a configuration of the rig, `None` when this version of hamlib has no such configuration.
pub(crate) unsafe fn rig_get_conf(rig: *mut hamlib_raw::RIG, name: &str) -> Option<String> {
    unsafe {
        let token = rig_token_lookup(rig, name).ok()?;
        let mut value = [0 as std::os::raw::c_char; 128];
        let result = hamlib_raw::rig_get_conf2(rig, token, value.as_mut_ptr(), value.len() as i32);
        if result as u32 != rig_errcode_e_RIG_OK {
            return None;
        }
        Some(
            std::ffi::CStr::from_ptr(value.as_ptr())
                .to_string_lossy()
                .into_owned(),
        )
    }
}
