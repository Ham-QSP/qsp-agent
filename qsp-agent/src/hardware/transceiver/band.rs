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

//! The bands, for a rig that hamlib cannot switch from band to band: their limits, the frequency and the mode to
//! start on, and the memory of the last frequency and mode used on each, kept on disk between two runs.

use crate::hardware::transceiver::transceiver_state::{TransceiverBand, TransceiverMode};
use hamlib::hamlib::{RigFrequencyRange, RigMode};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tracing::{debug, info, warn};

/// The name of the file of the band memory, in the state directory.
pub const BAND_MEMORY_FILE: &str = "band-memory.json";

/// A band: its limits (the widest of the three IARU regions) and where to start on it the first time.
#[derive(Clone, Copy, Debug)]
pub struct BandPlan {
    pub band: TransceiverBand,
    pub name: &'static str,
    pub lower_hz: u64,
    pub upper_hz: u64,
    pub default_frequency_hz: u64,
    pub default_mode: TransceiverMode,
}

const fn plan(
    band: TransceiverBand,
    name: &'static str,
    lower_hz: u64,
    upper_hz: u64,
    default_frequency_hz: u64,
    default_mode: TransceiverMode,
) -> BandPlan {
    BandPlan {
        band,
        name,
        lower_hz,
        upper_hz,
        default_frequency_hz,
        default_mode,
    }
}

/// The bands from the lowest to the highest; LSB below 10 MHz and USB above, as usual, CW where there is no voice.
#[rustfmt::skip]
pub const BAND_PLANS: [BandPlan; 24] = [
    plan(TransceiverBand::Band2200m, "2200m", 135_700, 137_800, 136_000, RigMode::Cw),
    plan(TransceiverBand::Band600m, "600m", 472_000, 479_000, 475_000, RigMode::Cw),
    plan(TransceiverBand::Band160m, "160m", 1_800_000, 2_000_000, 1_840_000, RigMode::Lsb),
    plan(TransceiverBand::Band80m, "80m", 3_500_000, 4_000_000, 3_700_000, RigMode::Lsb),
    plan(TransceiverBand::Band60m, "60m", 5_250_000, 5_450_000, 5_357_000, RigMode::Usb),
    plan(TransceiverBand::Band40m, "40m", 7_000_000, 7_300_000, 7_100_000, RigMode::Lsb),
    plan(TransceiverBand::Band30m, "30m", 10_100_000, 10_150_000, 10_116_000, RigMode::Cw),
    plan(TransceiverBand::Band20m, "20m", 14_000_000, 14_350_000, 14_200_000, RigMode::Usb),
    plan(TransceiverBand::Band17m, "17m", 18_068_000, 18_168_000, 18_130_000, RigMode::Usb),
    plan(TransceiverBand::Band15m, "15m", 21_000_000, 21_450_000, 21_250_000, RigMode::Usb),
    plan(TransceiverBand::Band12m, "12m", 24_890_000, 24_990_000, 24_950_000, RigMode::Usb),
    plan(TransceiverBand::Band10m, "10m", 28_000_000, 29_700_000, 28_500_000, RigMode::Usb),
    plan(TransceiverBand::Band6m, "6m", 50_000_000, 54_000_000, 50_150_000, RigMode::Usb),
    plan(TransceiverBand::Band4m, "4m", 70_000_000, 70_500_000, 70_200_000, RigMode::Usb),
    plan(TransceiverBand::Band2m, "2m", 144_000_000, 148_000_000, 144_300_000, RigMode::Usb),
    plan(TransceiverBand::Band125m, "1.25m", 222_000_000, 225_000_000, 222_100_000, RigMode::Usb),
    plan(TransceiverBand::Band70cm, "70cm", 420_000_000, 450_000_000, 432_200_000, RigMode::Usb),
    plan(TransceiverBand::Band33cm, "33cm", 902_000_000, 928_000_000, 903_100_000, RigMode::Usb),
    plan(TransceiverBand::Band23cm, "23cm", 1_240_000_000, 1_300_000_000, 1_296_200_000, RigMode::Usb),
    plan(TransceiverBand::Band13cm, "13cm", 2_300_000_000, 2_450_000_000, 2_320_200_000, RigMode::Usb),
    plan(TransceiverBand::Band9cm, "9cm", 3_300_000_000, 3_500_000_000, 3_400_100_000, RigMode::Usb),
    plan(TransceiverBand::Band5cm, "5cm", 5_650_000_000, 5_925_000_000, 5_760_100_000, RigMode::Usb),
    plan(TransceiverBand::Band3cm, "3cm", 10_000_000_000, 10_500_000_000, 10_368_100_000, RigMode::Usb),
    plan(TransceiverBand::Band12mm, "12mm", 24_000_000_000, 24_250_000_000, 24_048_100_000, RigMode::Usb),
];

/// The plan of a band.
pub fn band_plan(band: TransceiverBand) -> &'static BandPlan {
    BAND_PLANS
        .iter()
        .find(|plan| plan.band == band)
        .expect("every band has a plan")
}

/// The band of a frequency, `None` outside the amateur bands.
pub fn band_at(frequency_hz: u64) -> Option<&'static BandPlan> {
    BAND_PLANS
        .iter()
        .find(|plan| plan.lower_hz <= frequency_hz && frequency_hz <= plan.upper_hz)
}

/// The bands the rig receives on: those that overlap one of its ranges. With no range known, all of them.
pub fn receivable_bands(ranges: &[RigFrequencyRange]) -> Vec<&'static BandPlan> {
    BAND_PLANS
        .iter()
        .filter(|plan| {
            ranges.is_empty()
                || ranges.iter().any(|range| {
                    range.lower_frequency_hz <= plan.upper_hz
                        && plan.lower_hz <= range.upper_frequency_hz
                })
        })
        .collect()
}

/// The band above (`up`) or below the frequency among `bands`, from the highest back to the lowest and the other
/// way round. Outside the bands, the first band above or below the frequency.
pub fn next_band(
    frequency_hz: u64,
    bands: &[&'static BandPlan],
    up: bool,
) -> Option<&'static BandPlan> {
    let (first, last) = (bands.first()?, bands.last()?);
    if up {
        Some(
            bands
                .iter()
                .find(|plan| plan.lower_hz > frequency_hz)
                .unwrap_or(first),
        )
    } else {
        Some(
            bands
                .iter()
                .rev()
                .find(|plan| plan.upper_hz < frequency_hz)
                .unwrap_or(last),
        )
    }
}

/// Whether the rig offers the mode at the frequency. With no range known, it is taken as offered.
pub fn mode_offered_at(
    ranges: &[RigFrequencyRange],
    frequency_hz: u64,
    mode: TransceiverMode,
) -> bool {
    ranges.is_empty()
        || ranges.iter().any(|range| {
            range.lower_frequency_hz <= frequency_hz
                && frequency_hz <= range.upper_frequency_hz
                && range.modes.contains(&mode)
        })
}

/// Whether the rig transmits in the mode at the frequency. With no range known, it does not transmit.
///
/// Hamlib leaves the data modes out of the transmit ranges of some rigs that do transmit in them, such as the
/// IC-7300: a data mode is also taken where its voice mode is.
pub fn transmitted_at(
    ranges: &[RigFrequencyRange],
    frequency_hz: u64,
    mode: TransceiverMode,
) -> bool {
    let voice_mode = match mode {
        TransceiverMode::Pktlsb => TransceiverMode::Lsb,
        TransceiverMode::Pktusb => TransceiverMode::Usb,
        TransceiverMode::Pktfm => TransceiverMode::Fm,
        TransceiverMode::Pktfmn => TransceiverMode::Fmn,
        TransceiverMode::Pktam => TransceiverMode::Am,
        other => other,
    };
    !ranges.is_empty()
        && (mode_offered_at(ranges, frequency_hz, mode)
            || mode_offered_at(ranges, frequency_hz, voice_mode))
}

/// Where the rig was on a band.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BandSetting {
    pub frequency_hz: u64,
    pub mode: TransceiverMode,
    /// The width of the receive filter, when the rig gives it.
    pub filter_width_hz: Option<u32>,
}

#[derive(Serialize, Deserialize, Default)]
struct BandMemoryFile {
    version: u32,
    bands: BTreeMap<String, StoredSetting>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq)]
struct StoredSetting {
    frequency: u64,
    mode: String,
    /// In Hz; absent from a file written before it was kept, and for a rig that gives no width.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    filter: Option<u32>,
}

struct Memory {
    bands: BTreeMap<String, StoredSetting>,
    /// Something changed since the file was read or written.
    changed: bool,
}

/// The last frequency and mode of each band, read from a file at the start and written back to it when the rig
/// closes and when the agent stops.
pub struct BandMemory {
    path: Option<PathBuf>,
    memory: Mutex<Memory>,
}

impl BandMemory {
    /// The memory of the file, empty when the file is missing or cannot be read.
    pub fn load(path: PathBuf) -> Self {
        let bands = match fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<BandMemoryFile>(&text) {
                Ok(file) => {
                    info!("Band memory read from '{}'", path.display());
                    file.bands
                }
                Err(error) => {
                    warn!(
                        "Band memory '{}' unreadable, started empty: {error}",
                        path.display()
                    );
                    BTreeMap::new()
                }
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => {
                warn!(
                    "Band memory '{}' unreadable, started empty: {error}",
                    path.display()
                );
                BTreeMap::new()
            }
        };
        Self {
            path: Some(path),
            memory: Mutex::new(Memory {
                bands,
                changed: false,
            }),
        }
    }

    /// A memory kept nowhere, for the tests.
    #[cfg(test)]
    pub fn in_memory() -> Self {
        Self {
            path: None,
            memory: Mutex::new(Memory {
                bands: BTreeMap::new(),
                changed: false,
            }),
        }
    }

    /// Remembers where the rig is, on the band of the frequency; nothing outside the amateur bands.
    pub fn remember(
        &self,
        frequency_hz: u64,
        mode: Option<TransceiverMode>,
        filter_width_hz: Option<u32>,
    ) {
        let (Some(plan), Some(mode)) = (band_at(frequency_hz), mode) else {
            return;
        };
        let setting = StoredSetting {
            frequency: frequency_hz,
            mode: mode.as_hamlib_name().to_string(),
            filter: filter_width_hz,
        };
        let mut memory = self.memory.lock().unwrap();
        if memory.bands.get(plan.name) == Some(&setting) {
            return;
        }
        memory.bands.insert(plan.name.to_string(), setting);
        memory.changed = true;
    }

    /// Where the rig was last on the band, if it has been on it.
    pub fn recall(&self, band: TransceiverBand) -> Option<BandSetting> {
        let plan = band_plan(band);
        let memory = self.memory.lock().unwrap();
        let stored = memory.bands.get(plan.name)?;
        let mode = TransceiverMode::from_hamlib_name(&stored.mode)?;
        // A frequency edited by hand out of its band is left out
        (plan.lower_hz <= stored.frequency && stored.frequency <= plan.upper_hz).then_some(
            BandSetting {
                frequency_hz: stored.frequency,
                mode,
                filter_width_hz: stored.filter,
            },
        )
    }

    /// Writes the memory to its file when it changed, and tells whether it did. The file is replaced at once: a
    /// stop during the write leaves the former one.
    pub fn save(&self) -> io::Result<bool> {
        let Some(path) = &self.path else {
            return Ok(false);
        };
        let mut memory = self.memory.lock().unwrap();
        if !memory.changed {
            return Ok(false);
        }
        let file = BandMemoryFile {
            version: 1,
            bands: memory.bands.clone(),
        };
        let text = serde_json::to_string_pretty(&file).map_err(io::Error::other)?;
        write_replacing(path, text.as_bytes())?;
        memory.changed = false;
        Ok(true)
    }

    /// Writes the memory and logs the outcome.
    pub fn save_and_log(&self, when: &str) {
        match self.save() {
            Ok(true) => {
                if let Some(path) = &self.path {
                    info!("Band memory saved to '{}' ({when})", path.display());
                }
            }
            Ok(false) => debug!("Band memory unchanged, not saved ({when})"),
            Err(error) => {
                let path = self.path.as_deref().unwrap_or(Path::new(""));
                warn!(
                    "Failed to save the band memory to '{}' ({when}): {error}",
                    path.display()
                )
            }
        }
    }
}

/// Writes a file through a temporary one next to it, renamed over it.
fn write_replacing(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    fs::write(&temporary, contents)?;
    fs::rename(&temporary, path).inspect_err(|_| {
        let _ = fs::remove_file(&temporary);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::webrtc::session_tests::log_everything;

    fn range(lower: u64, upper: u64, modes: &[RigMode]) -> RigFrequencyRange {
        RigFrequencyRange {
            region: 1,
            lower_frequency_hz: lower,
            upper_frequency_hz: upper,
            modes: modes.to_vec(),
            vfo: 0,
            antenna: 0,
            label: None,
        }
    }

    fn names(bands: &[&BandPlan]) -> Vec<&'static str> {
        bands.iter().map(|plan| plan.name).collect()
    }

    fn temporary_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("qspd-{name}-{}.json", std::process::id()))
    }

    #[test]
    fn a_plan_holds_what_it_is_given() {
        let plan = plan(
            TransceiverBand::Band20m,
            "20m",
            14_000_000,
            14_350_000,
            14_074_000,
            RigMode::Pktusb,
        );
        assert_eq!(
            (plan.name, plan.default_frequency_hz, plan.default_mode),
            ("20m", 14_074_000, RigMode::Pktusb)
        );
    }

    #[test]
    fn the_band_of_a_frequency() {
        assert_eq!(band_at(14_074_000).map(|plan| plan.name), Some("20m"));
        assert_eq!(band_at(432_100_000).map(|plan| plan.name), Some("70cm"));
        assert!(band_at(9_500_000).is_none());
    }

    #[test]
    fn the_plans_follow_the_bands_and_start_inside_them() {
        for plan in BAND_PLANS {
            assert!(
                plan.lower_hz <= plan.default_frequency_hz
                    && plan.default_frequency_hz <= plan.upper_hz
            );
            assert_eq!(band_plan(plan.band).name, plan.name);
        }
    }

    #[test]
    fn only_the_bands_the_rig_receives_are_kept() {
        let hf = [range(30_000, 74_800_000, &[RigMode::Usb])];
        assert_eq!(
            names(&receivable_bands(&hf)),
            [
                "2200m", "600m", "160m", "80m", "60m", "40m", "30m", "20m", "17m", "15m", "12m",
                "10m", "6m", "4m"
            ]
        );
        assert_eq!(receivable_bands(&[]).len(), BAND_PLANS.len());
    }

    #[test]
    fn the_next_band_loops_at_the_ends() {
        let bands = receivable_bands(&[range(1_800_000, 54_000_000, &[RigMode::Usb])]);
        assert_eq!(next_band(14_200_000, &bands, true).unwrap().name, "17m");
        assert_eq!(next_band(14_200_000, &bands, false).unwrap().name, "30m");
        assert_eq!(next_band(50_150_000, &bands, true).unwrap().name, "160m");
        assert_eq!(next_band(1_840_000, &bands, false).unwrap().name, "6m");
    }

    #[test]
    fn outside_the_bands_the_next_band_is_the_first_above_or_below() {
        let bands = receivable_bands(&[]);
        assert_eq!(next_band(9_500_000, &bands, true).unwrap().name, "30m");
        assert_eq!(next_band(9_500_000, &bands, false).unwrap().name, "40m");
    }

    #[test]
    fn a_mode_is_offered_where_a_range_has_it() {
        let ranges = [range(1_800_000, 30_000_000, &[RigMode::Usb, RigMode::Lsb])];
        assert!(mode_offered_at(&ranges, 7_100_000, RigMode::Lsb));
        assert!(!mode_offered_at(&ranges, 7_100_000, RigMode::Fm));
        assert!(!mode_offered_at(&ranges, 50_100_000, RigMode::Usb));
        assert!(mode_offered_at(&[], 50_100_000, RigMode::Usb));
    }

    #[test]
    fn a_data_mode_is_transmitted_where_its_voice_mode_is() {
        // As hamlib describes the IC-7300: no data mode but the AM one
        let modes = [RigMode::Lsb, RigMode::Usb, RigMode::Fm, RigMode::Pktam];
        let ranges = [range(3_500_000, 3_800_000, &modes)];
        for mode in [
            RigMode::Lsb,
            RigMode::Pktlsb,
            RigMode::Pktusb,
            RigMode::Pktfm,
            RigMode::Pktam,
        ] {
            assert!(transmitted_at(&ranges, 3_507_800, mode), "{mode:?}");
        }
        assert!(!transmitted_at(&ranges, 7_100_000, RigMode::Pktlsb));
        assert!(!transmitted_at(&ranges, 3_507_800, RigMode::Am));
        assert!(!transmitted_at(&ranges, 3_507_800, RigMode::Pktfmn));
        // A rig without any range does not transmit
        assert!(!transmitted_at(&[], 3_507_800, RigMode::Pktlsb));
    }

    #[test]
    fn the_memory_keeps_the_last_frequency_and_mode_of_each_band() {
        let memory = BandMemory::in_memory();
        memory.remember(14_074_000, Some(RigMode::Pktusb), Some(3_000));
        memory.remember(14_200_000, Some(RigMode::Usb), Some(2_400));
        memory.remember(9_500_000, Some(RigMode::Am), Some(6_000));
        memory.remember(7_100_000, None, None);
        assert_eq!(
            memory.recall(TransceiverBand::Band20m),
            Some(BandSetting {
                frequency_hz: 14_200_000,
                mode: RigMode::Usb,
                filter_width_hz: Some(2_400),
            })
        );
        assert_eq!(memory.recall(TransceiverBand::Band40m), None);
    }

    #[test]
    fn the_memory_is_written_and_read_back() {
        let path = temporary_path("band-memory");
        let _ = fs::remove_file(&path);
        let memory = BandMemory::load(path.clone());
        memory.remember(7_074_000, Some(RigMode::Pktusb), Some(3_000));
        memory.remember(14_074_000, Some(RigMode::Pktusb), None);
        assert!(memory.save().unwrap());

        let read = BandMemory::load(path.clone());
        assert_eq!(
            read.recall(TransceiverBand::Band40m),
            Some(BandSetting {
                frequency_hz: 7_074_000,
                mode: RigMode::Pktusb,
                filter_width_hz: Some(3_000),
            })
        );
        assert_eq!(
            read.recall(TransceiverBand::Band20m)
                .unwrap()
                .filter_width_hz,
            None
        );
        let mut temporary = path.as_os_str().to_owned();
        temporary.push(".tmp");
        assert!(!PathBuf::from(temporary).exists());
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn a_file_without_the_filters_is_still_read() {
        let path = temporary_path("band-memory-without-filters");
        fs::write(
            &path,
            r#"{"version":1,"bands":{"20m":{"frequency":14074000,"mode":"PKTUSB"}}}"#,
        )
        .unwrap();
        let setting = BandMemory::load(path.clone())
            .recall(TransceiverBand::Band20m)
            .unwrap();
        assert_eq!(
            (setting.frequency_hz, setting.filter_width_hz),
            (14_074_000, None)
        );
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn a_memory_that_cannot_be_read_or_written_is_logged_and_left_alone() {
        log_everything();
        // A directory in place of the file: it can be neither read nor replaced
        let path = temporary_path("band-memory-directory");
        let _ = fs::remove_dir_all(&path);
        fs::create_dir(&path).unwrap();
        let memory = BandMemory::load(path.clone());
        assert_eq!(memory.recall(TransceiverBand::Band20m), None);

        memory.remember(14_074_000, Some(RigMode::Pktusb), None);
        assert!(memory.save().is_err());
        memory.save_and_log("a test");
        let mut temporary = path.as_os_str().to_owned();
        temporary.push(".tmp");
        assert!(!PathBuf::from(temporary).exists());
        assert!(path.is_dir());
        let _ = fs::remove_dir_all(&path);
    }

    #[test]
    fn the_save_is_logged() {
        log_everything();
        let path = temporary_path("band-memory-logged");
        let _ = fs::remove_file(&path);
        let memory = BandMemory::load(path.clone());
        memory.save_and_log("unchanged");
        memory.remember(7_074_000, Some(RigMode::Pktusb), None);
        memory.save_and_log("changed");
        assert!(path.exists());
        let _ = fs::remove_file(&path);
        BandMemory::in_memory().save_and_log("kept nowhere");
    }

    #[test]
    fn a_missing_or_broken_file_gives_an_empty_memory() {
        let path = temporary_path("band-memory-broken");
        let _ = fs::remove_file(&path);
        assert_eq!(
            BandMemory::load(path.clone()).recall(TransceiverBand::Band20m),
            None
        );
        fs::write(&path, "not json").unwrap();
        assert_eq!(
            BandMemory::load(path.clone()).recall(TransceiverBand::Band20m),
            None
        );
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn an_unchanged_memory_is_not_written() {
        let path = temporary_path("band-memory-unchanged");
        let _ = fs::remove_file(&path);
        assert!(!BandMemory::load(path.clone()).save().unwrap());
        assert!(!path.exists());
    }
}
