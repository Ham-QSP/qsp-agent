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
    }
}

pub(super) fn proto_function_to_rig_function(function: proto::RigFunction) -> Option<RigFunction> {
    match function {
        proto::RigFunction::Unspecified => None,
        proto::RigFunction::NoiseReduction => Some(RigFunction::NoiseReduction),
        proto::RigFunction::NoiseBlanker => Some(RigFunction::NoiseBlanker),
    }
}

pub(super) fn rig_function_to_proto_function(function: RigFunction) -> proto::RigFunction {
    match function {
        RigFunction::NoiseReduction => proto::RigFunction::NoiseReduction,
        RigFunction::NoiseBlanker => proto::RigFunction::NoiseBlanker,
    }
}

pub(super) fn rig_level_to_proto_level(level: RigLevel) -> proto::RigLevel {
    match level {
        RigLevel::Squelch => proto::RigLevel::Squelch,
        RigLevel::NoiseReduction => proto::RigLevel::NoiseReduction,
        RigLevel::NoiseBlanker => proto::RigLevel::NoiseBlanker,
        RigLevel::Preamp => proto::RigLevel::Preamp,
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
