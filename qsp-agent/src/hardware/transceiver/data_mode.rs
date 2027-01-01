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
//! The data modes of a rig (LSB-D, USB-D...), which some rigs need to take the voice from their USB sound card while
//! the microphone keeps the voice modes. With `overrideWithDataMode`, the clients only see the voice modes.

use crate::hardware::transceiver::transceiver_state::TransceiverMode;
use hamlib::hamlib::{RigCaps, RigFrequencyRange};

/// Each voice mode with its data mode.
const PAIRS: [(TransceiverMode, TransceiverMode); 5] = [
    (TransceiverMode::Lsb, TransceiverMode::Pktlsb),
    (TransceiverMode::Usb, TransceiverMode::Pktusb),
    (TransceiverMode::Am, TransceiverMode::Pktam),
    (TransceiverMode::Fm, TransceiverMode::Pktfm),
    (TransceiverMode::Fmn, TransceiverMode::Pktfmn),
];

/// The voice mode of a data mode, `None` for any other mode.
pub fn voice_mode_of(mode: TransceiverMode) -> Option<TransceiverMode> {
    PAIRS
        .iter()
        .find(|(_, data)| *data == mode)
        .map(|(voice, _)| *voice)
}

/// The data mode of a voice mode, `None` for any other mode.
pub fn data_mode_of(mode: TransceiverMode) -> Option<TransceiverMode> {
    PAIRS
        .iter()
        .find(|(voice, _)| *voice == mode)
        .map(|(_, data)| *data)
}

/// What to do with the mode of the rig before a transmission.
#[derive(Debug, PartialEq)]
pub enum DataModeChange {
    None,
    To(TransceiverMode),
    /// The rig does not have the data mode of the voice mode it is in.
    Missing(TransceiverMode),
}

/// The use of the data modes with this rig.
pub struct DataModes {
    enabled: bool,
    /// The data modes the rig has.
    offered: Vec<TransceiverMode>,
}

impl DataModes {
    /// `caps` as hamlib gives them. A data mode is offered when any range has it: hamlib leaves them out of the
    /// transmit ranges of some rigs that transmit in them.
    pub fn new(enabled: bool, caps: &RigCaps) -> Self {
        let ranges = || {
            caps.rx_frequency_ranges
                .iter()
                .chain(&caps.tx_frequency_ranges)
        };
        let offered = PAIRS
            .iter()
            .map(|(_, data)| *data)
            .filter(|data| ranges().any(|range| range.modes.contains(data)))
            .collect();
        Self { enabled, offered }
    }

    /// The mode the clients see, and the one set when they ask for this mode.
    pub fn shown(&self, mode: TransceiverMode) -> TransceiverMode {
        if self.enabled {
            voice_mode_of(mode).unwrap_or(mode)
        } else {
            mode
        }
    }

    /// The capabilities the clients see.
    pub fn shown_caps(&self, mut caps: RigCaps) -> RigCaps {
        if !self.enabled {
            return caps;
        }
        self.hide_in(&mut caps.rx_frequency_ranges);
        self.hide_in(&mut caps.tx_frequency_ranges);
        // The widths of the voice mode itself win over those of its data mode
        let listed: Vec<_> = caps.filters.iter().map(|filters| filters.mode).collect();
        caps.filters.retain_mut(|filters| {
            let Some(voice) = voice_mode_of(filters.mode) else {
                return true;
            };
            filters.mode = voice;
            !listed.contains(&voice)
        });
        caps
    }

    fn hide_in(&self, ranges: &mut [RigFrequencyRange]) {
        for range in ranges {
            let mut shown = Vec::with_capacity(range.modes.len());
            for mode in range.modes.iter().map(|mode| self.shown(*mode)) {
                if !shown.contains(&mode) {
                    shown.push(mode);
                }
            }
            range.modes = shown;
        }
    }

    /// `rig_mode` is the mode as the rig has it, not the one shown.
    pub fn before_transmitting(&self, rig_mode: TransceiverMode) -> DataModeChange {
        match data_mode_of(rig_mode).filter(|_| self.enabled) {
            None => DataModeChange::None,
            Some(data) if self.offered.contains(&data) => DataModeChange::To(data),
            Some(data) => DataModeChange::Missing(data),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hamlib::hamlib::{RigClockCaps, RigPowerCaps, RigTransmitCaps};
    use hamlib::hamlib::{RigMode, RigModeFilters};

    fn range(modes: &[RigMode]) -> RigFrequencyRange {
        RigFrequencyRange {
            region: 1,
            lower_frequency_hz: 1_800_000,
            upper_frequency_hz: 30_000_000,
            modes: modes.to_vec(),
            vfo: 0,
            antenna: 0,
            label: None,
        }
    }

    fn filters(mode: RigMode, widths_hz: &[u32]) -> RigModeFilters {
        RigModeFilters {
            mode,
            normal_width_hz: widths_hz[0],
            widths_hz: widths_hz.to_vec(),
        }
    }

    /// A rig that lists its data modes for the reception only, as hamlib does for the IC-7300.
    fn caps(rx: &[&[RigMode]]) -> RigCaps {
        RigCaps {
            rig_model: 1,
            model_name: String::new(),
            manufacturer_name: String::new(),
            vfo_ops: Vec::new(),
            rx_frequency_ranges: rx.iter().map(|modes| range(modes)).collect(),
            tx_frequency_ranges: vec![range(&[RigMode::Lsb]), range(&[RigMode::Pktam])],
            levels: Vec::new(),
            functions: Vec::new(),
            preamp_db: Vec::new(),
            attenuator_db: Vec::new(),
            filters: vec![
                filters(RigMode::Lsb, &[1_800, 2_400]),
                filters(RigMode::Pktlsb, &[500]),
                filters(RigMode::Pktfm, &[7_000, 10_000]),
            ],
            clock: RigClockCaps {
                readable: false,
                settable: false,
            },
            power: RigPowerCaps {
                readable: false,
                settable: false,
            },
            rit: None,
            band_select: false,
            transmit: RigTransmitCaps {
                ptt: true,
                never_keyed: false,
                tune: false,
            },
        }
    }

    fn modes(ranges: &[RigFrequencyRange]) -> Vec<Vec<RigMode>> {
        ranges.iter().map(|range| range.modes.clone()).collect()
    }

    #[test]
    fn the_pairs_go_both_ways() {
        for (voice, data) in [
            (RigMode::Lsb, RigMode::Pktlsb),
            (RigMode::Usb, RigMode::Pktusb),
            (RigMode::Am, RigMode::Pktam),
            (RigMode::Fm, RigMode::Pktfm),
            (RigMode::Fmn, RigMode::Pktfmn),
        ] {
            assert_eq!(data_mode_of(voice), Some(data));
            assert_eq!(voice_mode_of(data), Some(voice));
            assert_eq!((data_mode_of(data), voice_mode_of(voice)), (None, None));
        }
        for mode in [RigMode::Cw, RigMode::Cwr, RigMode::Rtty] {
            assert_eq!((data_mode_of(mode), voice_mode_of(mode)), (None, None));
        }
    }

    #[test]
    fn off_nothing_is_translated() {
        let rig = caps(&[&[RigMode::Lsb, RigMode::Pktlsb]]);
        let data_modes = DataModes::new(false, &rig);
        assert_eq!(data_modes.shown(RigMode::Pktlsb), RigMode::Pktlsb);
        assert_eq!(
            data_modes.before_transmitting(RigMode::Lsb),
            DataModeChange::None
        );
        let shown = data_modes.shown_caps(rig.clone());
        assert_eq!(
            modes(&shown.rx_frequency_ranges),
            modes(&rig.rx_frequency_ranges)
        );
        assert_eq!(
            modes(&shown.tx_frequency_ranges),
            modes(&rig.tx_frequency_ranges)
        );
        assert_eq!(shown.filters, rig.filters);
    }

    #[test]
    fn on_the_data_modes_are_hidden() {
        let rig = caps(&[
            &[
                RigMode::Lsb,
                RigMode::Usb,
                RigMode::Cw,
                RigMode::Pktlsb,
                RigMode::Pktusb,
            ],
            &[RigMode::Pktam],
        ]);
        let data_modes = DataModes::new(true, &rig);
        assert_eq!(data_modes.shown(RigMode::Pktlsb), RigMode::Lsb);
        assert_eq!(data_modes.shown(RigMode::Cw), RigMode::Cw);

        let shown = data_modes.shown_caps(rig);
        assert_eq!(
            modes(&shown.rx_frequency_ranges),
            [
                vec![RigMode::Lsb, RigMode::Usb, RigMode::Cw],
                vec![RigMode::Am]
            ]
        );
        assert_eq!(
            modes(&shown.tx_frequency_ranges),
            [vec![RigMode::Lsb], vec![RigMode::Am]]
        );
        assert_eq!(
            shown.filters,
            [
                filters(RigMode::Lsb, &[1_800, 2_400]),
                filters(RigMode::Fm, &[7_000, 10_000])
            ]
        );
    }

    #[test]
    fn a_transmission_changes_the_mode_only_when_needed() {
        let rig = caps(&[&[RigMode::Lsb, RigMode::Pktlsb, RigMode::Fm, RigMode::Cw]]);
        let data_modes = DataModes::new(true, &rig);
        for (mode, change) in [
            (RigMode::Lsb, DataModeChange::To(RigMode::Pktlsb)),
            (RigMode::Pktlsb, DataModeChange::None),
            (RigMode::Cw, DataModeChange::None),
            (RigMode::Fm, DataModeChange::Missing(RigMode::Pktfm)),
            // Listed for the transmission only
            (RigMode::Am, DataModeChange::To(RigMode::Pktam)),
        ] {
            assert_eq!(data_modes.before_transmitting(mode), change, "{mode:?}");
        }
    }
}
