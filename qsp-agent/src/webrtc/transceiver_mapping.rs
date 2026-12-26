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
use crate::hardware::transceiver::transceiver_state::{TransceiverBand, TransceiverMode};
use crate::hardware::transceiver::transmit::{Activity, TransmitEnd};
use hamlib::rig::{RigFunction, RigLevel, RigPower};
use qsp_proto_files::qsp::message::v1 as proto;
use qsp_proto_files::qsp::message::v1::Band;

pub(super) fn proto_level_to_rig_level(level: proto::RigLevel) -> Option<RigLevel> {
    match level {
        proto::RigLevel::Unspecified => None,
        proto::RigLevel::Squelch => Some(RigLevel::Squelch),
        proto::RigLevel::NoiseReduction => Some(RigLevel::NoiseReduction),
        proto::RigLevel::NoiseBlanker => Some(RigLevel::NoiseBlanker),
        proto::RigLevel::Preamp => Some(RigLevel::Preamp),
        proto::RigLevel::Attenuator => Some(RigLevel::Attenuator),
        proto::RigLevel::RfGain => Some(RigLevel::RfGain),
        proto::RigLevel::RfPower => Some(RigLevel::RfPower),
        proto::RigLevel::Compressor => Some(RigLevel::Compressor),
    }
}

pub(super) fn proto_function_to_rig_function(function: proto::RigFunction) -> Option<RigFunction> {
    match function {
        proto::RigFunction::Unspecified => None,
        proto::RigFunction::NoiseReduction => Some(RigFunction::NoiseReduction),
        proto::RigFunction::NoiseBlanker => Some(RigFunction::NoiseBlanker),
        proto::RigFunction::Compressor => Some(RigFunction::Compressor),
        proto::RigFunction::Tuner => Some(RigFunction::Tuner),
    }
}

pub(super) fn rig_function_to_proto_function(function: RigFunction) -> proto::RigFunction {
    match function {
        RigFunction::NoiseReduction => proto::RigFunction::NoiseReduction,
        RigFunction::NoiseBlanker => proto::RigFunction::NoiseBlanker,
        RigFunction::Compressor => proto::RigFunction::Compressor,
        RigFunction::Tuner => proto::RigFunction::Tuner,
    }
}

pub(super) fn rig_level_to_proto_level(level: RigLevel) -> proto::RigLevel {
    match level {
        RigLevel::Squelch => proto::RigLevel::Squelch,
        RigLevel::NoiseReduction => proto::RigLevel::NoiseReduction,
        RigLevel::NoiseBlanker => proto::RigLevel::NoiseBlanker,
        RigLevel::Preamp => proto::RigLevel::Preamp,
        RigLevel::Attenuator => proto::RigLevel::Attenuator,
        RigLevel::RfGain => proto::RigLevel::RfGain,
        RigLevel::RfPower => proto::RigLevel::RfPower,
        RigLevel::Compressor => proto::RigLevel::Compressor,
    }
}

pub(super) fn proto_vfo_mode_to_transceiver_mode(
    mode: proto::RigVfoMode,
) -> Option<TransceiverMode> {
    match mode {
        proto::RigVfoMode::Unspecified => None,
        proto::RigVfoMode::Cw => Some(TransceiverMode::Cw),
        proto::RigVfoMode::Usb => Some(TransceiverMode::Usb),
        proto::RigVfoMode::Lsb => Some(TransceiverMode::Lsb),
        proto::RigVfoMode::Rtty => Some(TransceiverMode::Rtty),
        proto::RigVfoMode::Fm => Some(TransceiverMode::Fm),
        proto::RigVfoMode::Wfm => Some(TransceiverMode::Wfm),
        proto::RigVfoMode::Cwr => Some(TransceiverMode::Cwr),
        proto::RigVfoMode::Rttyr => Some(TransceiverMode::Rttyr),
        proto::RigVfoMode::Ams => Some(TransceiverMode::Ams),
        proto::RigVfoMode::Pktlsb => Some(TransceiverMode::Pktlsb),
        proto::RigVfoMode::Pktusb => Some(TransceiverMode::Pktusb),
        proto::RigVfoMode::Pktfm => Some(TransceiverMode::Pktfm),
        proto::RigVfoMode::Ecssusb => Some(TransceiverMode::Ecssusb),
        proto::RigVfoMode::Exsslsb => Some(TransceiverMode::Ecsslsb),
        proto::RigVfoMode::Fax => Some(TransceiverMode::Fax),
        proto::RigVfoMode::Sam => Some(TransceiverMode::Sam),
        proto::RigVfoMode::Dsb => Some(TransceiverMode::Dsb),
        proto::RigVfoMode::Fmn => Some(TransceiverMode::Fmn),
        proto::RigVfoMode::Pktam => Some(TransceiverMode::Pktam),
        proto::RigVfoMode::P25 => Some(TransceiverMode::P25),
        proto::RigVfoMode::Dstar => Some(TransceiverMode::Dstar),
        proto::RigVfoMode::Dpmr => Some(TransceiverMode::Dpmr),
        proto::RigVfoMode::Nxdnvn => Some(TransceiverMode::Nxdnvn),
        proto::RigVfoMode::NxdnN => Some(TransceiverMode::NxdnN),
        proto::RigVfoMode::Dcr => Some(TransceiverMode::Dcr),
        proto::RigVfoMode::Amn => Some(TransceiverMode::Amn),
        proto::RigVfoMode::Psk => Some(TransceiverMode::Psk),
        proto::RigVfoMode::Pskr => Some(TransceiverMode::Pskr),
        proto::RigVfoMode::Dd => Some(TransceiverMode::Dd),
        proto::RigVfoMode::C4fm => Some(TransceiverMode::C4fm),
        proto::RigVfoMode::Pktfmn => Some(TransceiverMode::Pktfmn),
        proto::RigVfoMode::Spec => Some(TransceiverMode::Spec),
        proto::RigVfoMode::Cwn => Some(TransceiverMode::Cwn),
        proto::RigVfoMode::Am => Some(TransceiverMode::Am),
    }
}

pub(super) fn transceiver_mode_to_proto_vfo_mode(mode: TransceiverMode) -> proto::RigVfoMode {
    match mode {
        TransceiverMode::Cw => proto::RigVfoMode::Cw,
        TransceiverMode::Usb => proto::RigVfoMode::Usb,
        TransceiverMode::Lsb => proto::RigVfoMode::Lsb,
        TransceiverMode::Rtty => proto::RigVfoMode::Rtty,
        TransceiverMode::Fm => proto::RigVfoMode::Fm,
        TransceiverMode::Wfm => proto::RigVfoMode::Wfm,
        TransceiverMode::Cwr => proto::RigVfoMode::Cwr,
        TransceiverMode::Rttyr => proto::RigVfoMode::Rttyr,
        TransceiverMode::Ams => proto::RigVfoMode::Ams,
        TransceiverMode::Pktlsb => proto::RigVfoMode::Pktlsb,
        TransceiverMode::Pktusb => proto::RigVfoMode::Pktusb,
        TransceiverMode::Pktfm => proto::RigVfoMode::Pktfm,
        TransceiverMode::Ecssusb => proto::RigVfoMode::Ecssusb,
        TransceiverMode::Ecsslsb => proto::RigVfoMode::Exsslsb,
        TransceiverMode::Fax => proto::RigVfoMode::Fax,
        TransceiverMode::Sam => proto::RigVfoMode::Sam,
        TransceiverMode::Dsb => proto::RigVfoMode::Dsb,
        TransceiverMode::Fmn => proto::RigVfoMode::Fmn,
        TransceiverMode::Pktam => proto::RigVfoMode::Pktam,
        TransceiverMode::P25 => proto::RigVfoMode::P25,
        TransceiverMode::Dstar => proto::RigVfoMode::Dstar,
        TransceiverMode::Dpmr => proto::RigVfoMode::Dpmr,
        TransceiverMode::Nxdnvn => proto::RigVfoMode::Nxdnvn,
        TransceiverMode::NxdnN => proto::RigVfoMode::NxdnN,
        TransceiverMode::Dcr => proto::RigVfoMode::Dcr,
        TransceiverMode::Amn => proto::RigVfoMode::Amn,
        TransceiverMode::Psk => proto::RigVfoMode::Psk,
        TransceiverMode::Pskr => proto::RigVfoMode::Pskr,
        TransceiverMode::Dd => proto::RigVfoMode::Dd,
        TransceiverMode::C4fm => proto::RigVfoMode::C4fm,
        TransceiverMode::Pktfmn => proto::RigVfoMode::Pktfmn,
        TransceiverMode::Spec => proto::RigVfoMode::Spec,
        TransceiverMode::Cwn => proto::RigVfoMode::Cwn,
        TransceiverMode::Am => proto::RigVfoMode::Am,
    }
}

pub(super) fn band_to_transceiver_band(band: Band) -> Option<TransceiverBand> {
    match band {
        Band::Unspecified => None,
        Band::Band2200m => Some(TransceiverBand::Band2200m),
        Band::Band600m => Some(TransceiverBand::Band600m),
        Band::Band160m => Some(TransceiverBand::Band160m),
        Band::Band80m => Some(TransceiverBand::Band80m),
        Band::Band60m => Some(TransceiverBand::Band60m),
        Band::Band40m => Some(TransceiverBand::Band40m),
        Band::Band30m => Some(TransceiverBand::Band30m),
        Band::Band20m => Some(TransceiverBand::Band20m),
        Band::Band17m => Some(TransceiverBand::Band17m),
        Band::Band15m => Some(TransceiverBand::Band15m),
        Band::Band12m => Some(TransceiverBand::Band12m),
        Band::Band10m => Some(TransceiverBand::Band10m),
        Band::Band6m => Some(TransceiverBand::Band6m),
        Band::Band4m => Some(TransceiverBand::Band4m),
        Band::Band2m => Some(TransceiverBand::Band2m),
        Band::Band125m => Some(TransceiverBand::Band125m),
        Band::Band70cm => Some(TransceiverBand::Band70cm),
        Band::Band33cm => Some(TransceiverBand::Band33cm),
        Band::Band23cm => Some(TransceiverBand::Band23cm),
        Band::Band13cm => Some(TransceiverBand::Band13cm),
        Band::Band9cm => Some(TransceiverBand::Band9cm),
        Band::Band5cm => Some(TransceiverBand::Band5cm),
        Band::Band3cm => Some(TransceiverBand::Band3cm),
        Band::Band12mm => Some(TransceiverBand::Band12mm),
    }
}

pub(super) fn activity_to_proto_transmit_state(
    activity: Option<Activity>,
) -> proto::RigTransmitState {
    match activity {
        None => proto::RigTransmitState::Receive,
        Some(Activity::Transmit) => proto::RigTransmitState::Transmit,
        Some(Activity::Tune) => proto::RigTransmitState::Tune,
    }
}

pub(super) fn transmit_end_to_proto_transmit_end(
    end: Option<TransmitEnd>,
) -> proto::RigTransmitEnd {
    match end {
        None => proto::RigTransmitEnd::Unspecified,
        Some(TransmitEnd::Released) => proto::RigTransmitEnd::Released,
        Some(TransmitEnd::TimeLimit) => proto::RigTransmitEnd::TimeLimit,
        Some(TransmitEnd::KeepAliveLost) => proto::RigTransmitEnd::KeepAliveLost,
        Some(TransmitEnd::ClientGone) => proto::RigTransmitEnd::ClientGone,
        Some(TransmitEnd::RigClosing) => proto::RigTransmitEnd::RigClosing,
        Some(TransmitEnd::RigError) => proto::RigTransmitEnd::RigError,
        Some(TransmitEnd::NotAllowed) => proto::RigTransmitEnd::RefusedNotAllowed,
        Some(TransmitEnd::Busy) => proto::RigTransmitEnd::RefusedBusy,
        Some(TransmitEnd::Frequency) => proto::RigTransmitEnd::RefusedFrequency,
        Some(TransmitEnd::NoAudio) => proto::RigTransmitEnd::RefusedNoAudio,
        Some(TransmitEnd::RigOff) => proto::RigTransmitEnd::RefusedRigOff,
    }
}

/// The power a client asks, `None` when it asks nothing.
pub fn proto_power_state_to_rig_power(state: proto::RigPowerState) -> Option<RigPower> {
    match state {
        proto::RigPowerState::Unspecified => None,
        proto::RigPowerState::Off => Some(RigPower::Off),
        proto::RigPowerState::On => Some(RigPower::On),
    }
}

pub fn rig_power_to_proto_power_state(power: RigPower) -> proto::RigPowerState {
    match power {
        RigPower::Off => proto::RigPowerState::Off,
        RigPower::On => proto::RigPowerState::On,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODES: &[(proto::RigVfoMode, TransceiverMode)] = &[
        (proto::RigVfoMode::Cw, TransceiverMode::Cw),
        (proto::RigVfoMode::Usb, TransceiverMode::Usb),
        (proto::RigVfoMode::Lsb, TransceiverMode::Lsb),
        (proto::RigVfoMode::Rtty, TransceiverMode::Rtty),
        (proto::RigVfoMode::Fm, TransceiverMode::Fm),
        (proto::RigVfoMode::Wfm, TransceiverMode::Wfm),
        (proto::RigVfoMode::Cwr, TransceiverMode::Cwr),
        (proto::RigVfoMode::Rttyr, TransceiverMode::Rttyr),
        (proto::RigVfoMode::Ams, TransceiverMode::Ams),
        (proto::RigVfoMode::Pktlsb, TransceiverMode::Pktlsb),
        (proto::RigVfoMode::Pktusb, TransceiverMode::Pktusb),
        (proto::RigVfoMode::Pktfm, TransceiverMode::Pktfm),
        (proto::RigVfoMode::Ecssusb, TransceiverMode::Ecssusb),
        (proto::RigVfoMode::Exsslsb, TransceiverMode::Ecsslsb),
        (proto::RigVfoMode::Fax, TransceiverMode::Fax),
        (proto::RigVfoMode::Sam, TransceiverMode::Sam),
        (proto::RigVfoMode::Dsb, TransceiverMode::Dsb),
        (proto::RigVfoMode::Fmn, TransceiverMode::Fmn),
        (proto::RigVfoMode::Pktam, TransceiverMode::Pktam),
        (proto::RigVfoMode::P25, TransceiverMode::P25),
        (proto::RigVfoMode::Dstar, TransceiverMode::Dstar),
        (proto::RigVfoMode::Dpmr, TransceiverMode::Dpmr),
        (proto::RigVfoMode::Nxdnvn, TransceiverMode::Nxdnvn),
        (proto::RigVfoMode::NxdnN, TransceiverMode::NxdnN),
        (proto::RigVfoMode::Dcr, TransceiverMode::Dcr),
        (proto::RigVfoMode::Amn, TransceiverMode::Amn),
        (proto::RigVfoMode::Psk, TransceiverMode::Psk),
        (proto::RigVfoMode::Pskr, TransceiverMode::Pskr),
        (proto::RigVfoMode::Dd, TransceiverMode::Dd),
        (proto::RigVfoMode::C4fm, TransceiverMode::C4fm),
        (proto::RigVfoMode::Pktfmn, TransceiverMode::Pktfmn),
        (proto::RigVfoMode::Spec, TransceiverMode::Spec),
        (proto::RigVfoMode::Cwn, TransceiverMode::Cwn),
        (proto::RigVfoMode::Am, TransceiverMode::Am),
    ];

    const BANDS: &[(Band, TransceiverBand)] = &[
        (Band::Band2200m, TransceiverBand::Band2200m),
        (Band::Band600m, TransceiverBand::Band600m),
        (Band::Band160m, TransceiverBand::Band160m),
        (Band::Band80m, TransceiverBand::Band80m),
        (Band::Band60m, TransceiverBand::Band60m),
        (Band::Band40m, TransceiverBand::Band40m),
        (Band::Band30m, TransceiverBand::Band30m),
        (Band::Band20m, TransceiverBand::Band20m),
        (Band::Band17m, TransceiverBand::Band17m),
        (Band::Band15m, TransceiverBand::Band15m),
        (Band::Band12m, TransceiverBand::Band12m),
        (Band::Band10m, TransceiverBand::Band10m),
        (Band::Band6m, TransceiverBand::Band6m),
        (Band::Band4m, TransceiverBand::Band4m),
        (Band::Band2m, TransceiverBand::Band2m),
        (Band::Band125m, TransceiverBand::Band125m),
        (Band::Band70cm, TransceiverBand::Band70cm),
        (Band::Band33cm, TransceiverBand::Band33cm),
        (Band::Band23cm, TransceiverBand::Band23cm),
        (Band::Band13cm, TransceiverBand::Band13cm),
        (Band::Band9cm, TransceiverBand::Band9cm),
        (Band::Band5cm, TransceiverBand::Band5cm),
        (Band::Band3cm, TransceiverBand::Band3cm),
        (Band::Band12mm, TransceiverBand::Band12mm),
    ];

    #[test]
    fn every_proto_mode_maps_to_its_transceiver_mode_and_back() {
        assert_eq!(MODES.len(), 34);
        for (proto_mode, mode) in MODES {
            assert_eq!(proto_vfo_mode_to_transceiver_mode(*proto_mode), Some(*mode));
            assert_eq!(transceiver_mode_to_proto_vfo_mode(*mode), *proto_mode);
        }
        assert_eq!(
            proto_vfo_mode_to_transceiver_mode(proto::RigVfoMode::Unspecified),
            None
        );
    }

    #[test]
    fn every_proto_band_maps_to_its_transceiver_band() {
        assert_eq!(BANDS.len(), 24);
        for (band, transceiver_band) in BANDS {
            assert_eq!(band_to_transceiver_band(*band), Some(*transceiver_band));
        }
        assert_eq!(band_to_transceiver_band(Band::Unspecified), None);
    }

    #[test]
    fn the_levels_map_both_ways() {
        let table = [
            (proto::RigLevel::Squelch, RigLevel::Squelch),
            (proto::RigLevel::NoiseReduction, RigLevel::NoiseReduction),
            (proto::RigLevel::NoiseBlanker, RigLevel::NoiseBlanker),
            (proto::RigLevel::Preamp, RigLevel::Preamp),
            (proto::RigLevel::Attenuator, RigLevel::Attenuator),
            (proto::RigLevel::RfGain, RigLevel::RfGain),
            (proto::RigLevel::RfPower, RigLevel::RfPower),
            (proto::RigLevel::Compressor, RigLevel::Compressor),
        ];
        for (proto_level, level) in table {
            assert_eq!(proto_level_to_rig_level(proto_level), Some(level));
            assert_eq!(rig_level_to_proto_level(level), proto_level);
        }
        assert_eq!(proto_level_to_rig_level(proto::RigLevel::Unspecified), None);
    }

    #[test]
    fn the_functions_map_both_ways() {
        let table = [
            (
                proto::RigFunction::NoiseReduction,
                RigFunction::NoiseReduction,
            ),
            (proto::RigFunction::NoiseBlanker, RigFunction::NoiseBlanker),
            (proto::RigFunction::Compressor, RigFunction::Compressor),
            (proto::RigFunction::Tuner, RigFunction::Tuner),
        ];
        for (proto_function, function) in table {
            assert_eq!(
                proto_function_to_rig_function(proto_function),
                Some(function)
            );
            assert_eq!(rig_function_to_proto_function(function), proto_function);
        }
        assert_eq!(
            proto_function_to_rig_function(proto::RigFunction::Unspecified),
            None
        );
    }

    #[test]
    fn the_ends_of_a_transmission_map_to_exact_values() {
        // As the web client knows them
        let table = [
            (None, 0),
            (Some(TransmitEnd::Released), 1),
            (Some(TransmitEnd::TimeLimit), 2),
            (Some(TransmitEnd::KeepAliveLost), 3),
            (Some(TransmitEnd::ClientGone), 4),
            (Some(TransmitEnd::RigClosing), 5),
            (Some(TransmitEnd::RigError), 6),
            (Some(TransmitEnd::NotAllowed), 7),
            (Some(TransmitEnd::Busy), 8),
            (Some(TransmitEnd::Frequency), 9),
            (Some(TransmitEnd::NoAudio), 10),
            (Some(TransmitEnd::RigOff), 11),
        ];
        for (end, expected) in table {
            assert_eq!(transmit_end_to_proto_transmit_end(end) as i32, expected);
        }
    }

    #[test]
    fn the_power_states_map_to_exact_values() {
        assert_eq!(
            proto_power_state_to_rig_power(proto::RigPowerState::Off),
            Some(RigPower::Off)
        );
        assert_eq!(
            proto_power_state_to_rig_power(proto::RigPowerState::On),
            Some(RigPower::On)
        );
        assert_eq!(
            rig_power_to_proto_power_state(RigPower::Off),
            proto::RigPowerState::Off
        );
        assert_eq!(
            rig_power_to_proto_power_state(RigPower::On),
            proto::RigPowerState::On
        );
    }

    #[test]
    fn an_unspecified_power_state_is_no_command() {
        assert_eq!(
            proto_power_state_to_rig_power(proto::RigPowerState::Unspecified),
            None
        );
    }

    #[test]
    fn the_power_states_map_both_ways() {
        for power in [RigPower::Off, RigPower::On] {
            assert_eq!(
                proto_power_state_to_rig_power(rig_power_to_proto_power_state(power)),
                Some(power)
            );
        }
    }
}
