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

use crate::hardware::transceiver::transmit::{Activity, TransmitEnd};
use hamlib::hamlib::RigMode;
use hamlib::rig::{RigFunction, RigLevel, RigPower};
use std::collections::BTreeMap;
use std::fmt;
use uuid::Uuid;

pub type TransceiverMode = RigMode;

#[derive(Clone)]
pub struct TransceiverState {
    pub main_vfo_freq: u64,
    /// The mode the clients see.
    pub main_vfo_mode: Option<TransceiverMode>,
    /// The mode as the rig has it: a data mode when `main_vfo_mode` hides it (see `DataModes`).
    pub rig_mode: Option<TransceiverMode>,
    /// The filter width of `rig_mode`, `None` while the rig has not given it: `main_vfo_filter_width_hz` still has the
    /// one of the former mode then.
    pub rig_filter_width_hz: Option<u32>,
    /// The width of the receive filter (the passband), in Hz.
    pub main_vfo_filter_width_hz: Option<u32>,
    /// The last value read from the rig of each level it offers.
    pub levels: BTreeMap<RigLevel, f32>,
    /// The last state read from the rig of each function it offers.
    pub functions: BTreeMap<RigFunction, bool>,
    /// The RIT of the rig, `None` while it has not been read or when the rig has none.
    pub rit: Option<RigRit>,
    /// Whether the rig is on, `None` while it has not been read or when the rig cannot tell.
    pub power: Option<RigPower>,
}

impl TransceiverState {
    /// Keeps the mode and the width as the rig gives them, 0 for a width it does not tell.
    pub fn rig_is_in(&mut self, mode: TransceiverMode, width_hz: u32) {
        if width_hz > 0 {
            self.rig_filter_width_hz = Some(width_hz);
        } else if self.rig_mode != Some(mode) {
            self.rig_filter_width_hz = None;
        }
        self.rig_mode = Some(mode);
    }
}

/// The RIT (receiver incremental tuning): the shift of the receive frequency, on or off.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RigRit {
    pub enabled: bool,
    pub offset_hz: i32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TransceiverStateMessage {
    pub subsystem: TransceiverSubsystem,
    pub parameter: TransceiverParameter,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TransceiverSubsystem {
    Vfo { id: u8 },
}

impl fmt::Display for TransceiverSubsystem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Vfo { id } => write!(f, "vfo:{id}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum TransceiverParameter {
    Frequency {
        freq: u64,
    },
    Mode {
        mode: TransceiverMode,
    },
    FilterWidth {
        width_hz: u32,
    },
    Level {
        level: RigLevel,
        value: f32,
    },
    Function {
        function: RigFunction,
        enabled: bool,
    },
    Power {
        power: RigPower,
    },
    Rit {
        rit: RigRit,
    },
    /// Who is on the air. `activity` is `None` when nobody is; `client` and `end` then tell who was cut, or refused, and
    /// why, when it has just happened. While somebody is on the air, `client` is that one, and `end` a refusal told to
    /// another client.
    Transmit {
        activity: Option<Activity>,
        client: Option<Uuid>,
        end: Option<TransmitEnd>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransceiverBand {
    Band2200m,
    Band600m,
    Band160m,
    Band80m,
    Band60m,
    Band40m,
    Band30m,
    Band20m,
    Band17m,
    Band15m,
    Band12m,
    Band10m,
    Band6m,
    Band4m,
    Band2m,
    Band125m,
    Band70cm,
    Band33cm,
    Band23cm,
    Band13cm,
    Band9cm,
    Band5cm,
    Band3cm,
    Band12mm,
}

impl TransceiverBand {
    pub fn as_hamlib_name(self) -> Option<&'static str> {
        match self {
            Self::Band2200m => Some("2200m"),
            Self::Band600m => Some("600m"),
            Self::Band160m => Some("160m"),
            Self::Band80m => Some("80m"),
            Self::Band60m => Some("60m"),
            Self::Band40m => Some("40m"),
            Self::Band30m => Some("30m"),
            Self::Band20m => Some("20m"),
            Self::Band17m => Some("17m"),
            Self::Band15m => Some("15m"),
            Self::Band12m => Some("12m"),
            Self::Band10m => Some("10m"),
            Self::Band6m => Some("6m"),
            Self::Band4m => Some("4m"),
            Self::Band2m => Some("2m"),
            Self::Band125m => Some("1.25m"),
            Self::Band70cm => Some("70cm"),
            Self::Band33cm => Some("33cm"),
            Self::Band23cm => Some("23cm"),
            Self::Band13cm => Some("13cm"),
            Self::Band9cm => Some("9cm"),
            Self::Band5cm => Some("5cm"),
            Self::Band3cm => Some("3cm"),
            Self::Band12mm => None,
        }
    }
}
