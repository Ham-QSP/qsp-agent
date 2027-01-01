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

use serde::Deserialize;
use std::collections::HashMap;
use std::fmt::{Display, Formatter};
use std::fs;
use std::path::{Path, PathBuf};
use url::Url;

#[derive(Deserialize, Debug, Clone)]
pub struct Configuration {
    pub name: String,
    pub description: String,
    #[serde(rename = "agentLogLevel", default = "default_tracing_log_level")]
    pub agent_log_level: TracingLogLevel,
    #[serde(rename = "pidFile", default = "default_pid_file")]
    pub pid_file: PathBuf,
    #[serde(rename = "lockFile", default = "default_lock_file")]
    pub lock_file: PathBuf,
    /// Where the agent keeps what it remembers between two runs; the working directory when absent (the
    /// StateDirectory of systemd, /var/lib/qsp-agent).
    #[serde(rename = "stateDirectory", default)]
    pub state_directory: Option<PathBuf>,
    pub signaling_server: SignalingServer,
    pub transceiver: Transceiver,
}

#[derive(Deserialize, Debug, Clone)]
pub struct Audio {
    /// The ALSA name of the capture device (`arecord -L`), the default one of the system when absent.
    #[serde(rename = "inputDevice", default)]
    pub input_device: Option<String>,
    /// The ALSA name of the device that plays the voice of the clients into the rig (`aplay -L`), the default one of the
    /// system when absent.
    #[serde(rename = "outputDevice", default)]
    pub output_device: Option<String>,
    /// Seconds the audio capture stays open once the last client has gone.
    #[serde(
        rename = "idleDelaySeconds",
        default = "default_audio_idle_delay_seconds"
    )]
    pub idle_delay_seconds: u64,
}

impl Default for Audio {
    fn default() -> Self {
        Self {
            input_device: None,
            output_device: None,
            idle_delay_seconds: default_audio_idle_delay_seconds(),
        }
    }
}

fn default_audio_idle_delay_seconds() -> u64 {
    30
}

#[derive(Deserialize, Debug, Clone)]
pub struct SignalingServer {
    /// Address of the QSP server (`http://` or `https://`). The agent reads its `/agent-config` to find the
    /// signaling servers to connect to.
    #[serde(rename = "serverUrl")]
    pub server_url: Url,
    #[serde(rename = "agentId")]
    pub agent_id: String,
    #[serde(rename = "agentSecret")]
    pub agent_secret: String,
    #[serde(
        rename = "connectionRetryDelaySeconds",
        default = "default_connection_retry_delay_seconds"
    )]
    pub connection_retry_delay_seconds: Vec<u64>,
    /// Part of each retry delay drawn at random, as a fraction of the delay (0 to 1).
    #[serde(rename = "retryJitterRatio", default = "default_retry_jitter_ratio")]
    pub retry_jitter_ratio: f64,
    /// Largest part of a retry delay drawn at random, in seconds.
    #[serde(
        rename = "retryJitterMaxSeconds",
        default = "default_retry_jitter_max_seconds"
    )]
    pub retry_jitter_max_seconds: u64,
    /// Ping intervals of the server without any frame after which the connection is dead (more than 1).
    #[serde(
        rename = "deadConnectionPingIntervals",
        default = "default_dead_connection_ping_intervals"
    )]
    pub dead_connection_ping_intervals: f64,
}

#[derive(Deserialize, Debug, Clone)]
pub struct Transceiver {
    #[serde(rename = "model")]
    pub rig_model: u32,
    #[serde(rename = "hamlibDebugLevel", default = "default_hamlib_debug_level")]
    pub hamlib_debug_level: HamlibDebugLevel,
    #[serde(
        rename = "statePollingInterval",
        default = "default_state_polling_interval_ms"
    )]
    pub state_polling_interval_ms: u64,
    /// Reads the frequency and the mode at each poll, even from a rig that sends its changes by itself.
    #[serde(rename = "forcePolling", default)]
    pub force_polling: bool,
    /// Sets the clock of the rig to the time of the host when it is off by more than a few seconds, at the connection.
    #[serde(rename = "syncTime", default)]
    pub sync_time: bool,
    #[serde(default)]
    pub port: HashMap<String, String>,
    #[serde(default)]
    pub audio: Audio,
    /// Seconds the rig stays connected (and powered on, with `autoPower`) once the last client has gone.
    #[serde(rename = "idleDelaySeconds", default = "default_idle_delay_seconds")]
    pub idle_delay_seconds: u64,
    /// Powers the rig on when the first client connects and off once the last one has been gone for the idle delay.
    #[serde(rename = "autoPower", default = "default_auto_power")]
    pub auto_power: bool,
    /// Who changes the band: the rig, through hamlib, or the agent, by setting the frequency and the mode.
    #[serde(rename = "bandControl", default)]
    pub band_control: BandControl,
    /// Seconds after which a transmission, or a tuning, is cut whatever the client does.
    #[serde(
        rename = "transmitTimeLimitSeconds",
        default = "default_transmit_time_limit_seconds",
        deserialize_with = "deserialize_transmit_time_limit_seconds"
    )]
    pub transmit_time_limit_seconds: u64,
    /// Transmits in the data mode of the voice mode (LSB-D for LSB), which the clients do not see.
    #[serde(rename = "overrideWithDataMode", default)]
    pub override_with_data_mode: bool,
    #[serde(default)]
    pub functions: Functions,
}

/// The functions of the rig that QSP offers when the rig has them; `false` takes one out. An unknown key is refused: a
/// function thought to be disabled would stay on.
#[derive(Deserialize, Debug, Clone, Copy)]
#[serde(default, deny_unknown_fields)]
pub struct Functions {
    #[serde(rename = "enableCompressor")]
    pub compressor: bool,
    #[serde(rename = "enableSquelch")]
    pub squelch: bool,
}

impl Default for Functions {
    fn default() -> Self {
        Self {
            compressor: true,
            squelch: true,
        }
    }
}

const TRANSMIT_TIME_LIMIT_SECONDS_RANGE: std::ops::RangeInclusive<u64> = 10..=900;

fn deserialize_transmit_time_limit_seconds<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let seconds = u64::deserialize(deserializer)?;
    if TRANSMIT_TIME_LIMIT_SECONDS_RANGE.contains(&seconds) {
        Ok(seconds)
    } else {
        Err(serde::de::Error::custom(format!(
            "transmitTimeLimitSeconds must be between {} and {} seconds, got {seconds}",
            TRANSMIT_TIME_LIMIT_SECONDS_RANGE.start(),
            TRANSMIT_TIME_LIMIT_SECONDS_RANGE.end()
        )))
    }
}

fn default_transmit_time_limit_seconds() -> u64 {
    180
}

/// Who changes the band, for the choice of a band and for the band up and down.
#[derive(Deserialize, Debug, Clone, Copy, Default, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum BandControl {
    /// The rig when hamlib can do it with the model, otherwise the agent.
    #[default]
    Auto,
    /// Always the rig, through hamlib.
    Rig,
    /// Always the agent: the last frequency and mode of the band, or a default one.
    Soft,
}

impl BandControl {
    /// Whether the rig changes the band, when hamlib `rig_can` do it with the model.
    pub fn uses_rig(self, rig_can: bool) -> bool {
        match self {
            Self::Auto => rig_can,
            Self::Rig => true,
            Self::Soft => false,
        }
    }
}

impl Configuration {
    /// The file of the band memory, in the state directory.
    pub fn band_memory_file(&self) -> PathBuf {
        self.state_file(crate::hardware::transceiver::band::BAND_MEMORY_FILE)
    }

    /// The file that exists while the rig is on the air, in the state directory: found at an opening, the agent
    /// ended without releasing the rig.
    pub fn transmit_marker_file(&self) -> PathBuf {
        self.state_file("transmitting")
    }

    fn state_file(&self, name: &str) -> PathBuf {
        self.state_directory.clone().unwrap_or_default().join(name)
    }
}

fn default_idle_delay_seconds() -> u64 {
    180
}

fn default_auto_power() -> bool {
    true
}

fn default_state_polling_interval_ms() -> u64 {
    500
}

fn default_connection_retry_delay_seconds() -> Vec<u64> {
    vec![1, 1, 3, 5, 15, 30, 60]
}

pub(crate) fn default_retry_jitter_ratio() -> f64 {
    0.5
}

pub(crate) fn default_retry_jitter_max_seconds() -> u64 {
    10
}

pub(crate) fn default_dead_connection_ping_intervals() -> f64 {
    2.5
}

fn default_pid_file() -> PathBuf {
    PathBuf::from("qsp-agent.pid")
}

fn default_lock_file() -> PathBuf {
    PathBuf::from("qsp-agent.lock")
}

fn default_tracing_log_level() -> TracingLogLevel {
    TracingLogLevel::Info
}

#[derive(Deserialize, Debug, Clone, Copy)]
pub enum TracingLogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl Display for TracingLogLevel {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let value = match self {
            TracingLogLevel::Error => "error",
            TracingLogLevel::Warn => "warn",
            TracingLogLevel::Info => "info",
            TracingLogLevel::Debug => "debug",
            TracingLogLevel::Trace => "trace",
        };

        f.write_str(value)
    }
}

fn default_hamlib_debug_level() -> HamlibDebugLevel {
    HamlibDebugLevel::Warn
}

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum HamlibDebugLevel {
    None,
    Bug,
    Err,
    Warn,
    Verbose,
    Trace,
    Cache,
}

impl Display for HamlibDebugLevel {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let value = match self {
            HamlibDebugLevel::None => "none",
            HamlibDebugLevel::Bug => "bug",
            HamlibDebugLevel::Err => "err",
            HamlibDebugLevel::Warn => "warn",
            HamlibDebugLevel::Verbose => "verbose",
            HamlibDebugLevel::Trace => "trace",
            HamlibDebugLevel::Cache => "cache",
        };

        f.write_str(value)
    }
}

pub(crate) fn load_config<P: AsRef<Path>>(
    path: P,
) -> Result<Configuration, Box<dyn std::error::Error>> {
    let content = fs::read_to_string(path)?;
    let table: toml::Table = content.parse()?;
    if table
        .get("signaling_server")
        .and_then(|section| section.get("url"))
        .is_some()
    {
        return Err("`url` in [signaling_server] is replaced by `serverUrl`, the address of the QSP server: serverUrl = \"https://qspradio.top\" (or the address of your own server)".into());
    }
    // A switch out of its section would be ignored, and its function stay on
    if let Some(transceiver) = table.get("transceiver") {
        for key in ["enableCompressor", "enableSquelch"] {
            if transceiver.get(key).is_some() {
                return Err(format!(
                    "`{key}` in [transceiver] is not read: write it in [transceiver.functions]"
                )
                .into());
            }
        }
        if transceiver.get("function").is_some() {
            return Err(
                "[transceiver.function] is not read: the section is [transceiver.functions]".into(),
            );
        }
    }
    // Read again from the text, so that an error says where it is (line and column)
    let config: Configuration = toml::from_str(&content)?;
    // The scheme also makes sure that the URL can be a base for /agent-config
    if !matches!(
        config.signaling_server.server_url.scheme(),
        "http" | "https"
    ) {
        return Err(format!(
            "serverUrl must start with http:// or https://, not {}",
            config.signaling_server.server_url
        )
        .into());
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transceiver(extra: &str) -> Transceiver {
        toml::from_str(&format!("model = 1\n{extra}")).unwrap()
    }

    #[test]
    fn the_rig_idles_for_three_minutes_and_the_audio_for_thirty_seconds() {
        assert_eq!(transceiver("").idle_delay_seconds, 180);
        assert_eq!(transceiver("").audio.idle_delay_seconds, 30);
        assert_eq!(transceiver("idleDelaySeconds = 5").idle_delay_seconds, 5);
        assert_eq!(transceiver("idleDelaySeconds = 0").idle_delay_seconds, 0);
        let audio = transceiver("[audio]\nidleDelaySeconds = 7").audio;
        assert_eq!(audio.idle_delay_seconds, 7);
        // The audio section without the delay
        assert_eq!(
            transceiver("[audio]\ninputDevice = \"x\"")
                .audio
                .idle_delay_seconds,
            30
        );
    }

    #[test]
    fn hamlib_logs_its_warnings_unless_the_configuration_sets_another_level() {
        assert_eq!(transceiver("").hamlib_debug_level, HamlibDebugLevel::Warn);
        assert_eq!(
            transceiver("hamlibDebugLevel = \"Trace\"").hamlib_debug_level,
            HamlibDebugLevel::Trace
        );
    }

    #[test]
    fn auto_power_is_on_unless_the_configuration_turns_it_off() {
        assert!(transceiver("").auto_power);
        assert!(!transceiver("autoPower = false").auto_power);
    }

    #[test]
    fn the_output_device_is_the_default_one_unless_the_audio_section_names_one() {
        assert_eq!(transceiver("").audio.output_device, None);
        assert_eq!(transceiver("[audio]").audio.output_device, None);
        let audio = transceiver("[audio]\noutputDevice = \"plughw:CARD=CODEC,DEV=0\"").audio;
        assert_eq!(
            audio.output_device.as_deref(),
            Some("plughw:CARD=CODEC,DEV=0")
        );
        assert_eq!(audio.input_device, None);
    }

    /// Once their line is uncommented.
    #[test]
    fn the_packaged_configuration_shows_the_transmit_settings_in_their_section() {
        let packaged = include_str!("../../package/config.toml");
        let read = |text: &str| toml::from_str::<Configuration>(text).unwrap().transceiver;
        let defaults = read(packaged);
        assert_eq!(defaults.transmit_time_limit_seconds, 180);
        assert_eq!(defaults.audio.output_device, None);

        let uncommented = packaged
            .replace(
                "#transmitTimeLimitSeconds = 180",
                "transmitTimeLimitSeconds = 42",
            )
            .replace("#outputDevice =", "outputDevice =");
        let set = read(&uncommented);
        assert_eq!(set.transmit_time_limit_seconds, 42);
        assert_eq!(
            set.audio.output_device.as_deref(),
            Some("plughw:CARD=CODEC,DEV=0")
        );
    }

    #[test]
    fn the_transmit_time_limit_is_three_minutes_unless_the_configuration_sets_it() {
        assert_eq!(transceiver("").transmit_time_limit_seconds, 180);
        assert_eq!(
            transceiver("transmitTimeLimitSeconds = 60").transmit_time_limit_seconds,
            60
        );
        assert_eq!(
            transceiver("transmitTimeLimitSeconds = 10").transmit_time_limit_seconds,
            10
        );
        assert_eq!(
            transceiver("transmitTimeLimitSeconds = 900").transmit_time_limit_seconds,
            900
        );
    }

    #[test]
    fn a_transmit_time_limit_out_of_range_is_refused_with_the_key_and_the_range() {
        for value in ["0", "9", "901"] {
            let error = toml::from_str::<Transceiver>(&format!(
                "model = 1\ntransmitTimeLimitSeconds = {value}"
            ))
            .unwrap_err()
            .to_string();
            assert!(error.contains("transmitTimeLimitSeconds"), "{error}");
            assert!(error.contains("10") && error.contains("900"), "{error}");
        }
    }

    #[test]
    fn the_functions_are_enabled_unless_the_configuration_disables_them() {
        let enabled = |extra: &str| {
            let functions = transceiver(extra).functions;
            (functions.compressor, functions.squelch)
        };
        assert_eq!(enabled(""), (true, true));
        assert_eq!(enabled("[functions]"), (true, true));
        assert_eq!(
            enabled("[functions]\nenableCompressor = false"),
            (false, true)
        );
        assert_eq!(enabled("[functions]\nenableSquelch = false"), (true, false));
    }

    #[test]
    fn a_wrong_value_or_an_unknown_key_of_the_functions_is_refused_with_the_key() {
        for (key, value) in [("enableSquelch", "\"no\""), ("enableSquelsh", "false")] {
            let error = load(&format!(
                "serverUrl = \"https://qspradio.top\"\n[transceiver.functions]\n{key} = {value}"
            ))
            .unwrap_err();
            assert!(error.contains(key), "{error}");
        }
    }

    /// Once their line is uncommented.
    #[test]
    fn the_packaged_configuration_shows_the_functions_in_their_section() {
        let packaged = include_str!("../../package/config.toml");
        let read = |text: &str| {
            let functions = toml::from_str::<Configuration>(text)
                .unwrap()
                .transceiver
                .functions;
            (functions.compressor, functions.squelch)
        };
        assert_eq!(read(packaged), (true, true));

        let uncommented = packaged
            .replace("#enableCompressor = true", "enableCompressor = false")
            .replace("#enableSquelch = true", "enableSquelch = false");
        assert_eq!(read(&uncommented), (false, false));
    }

    #[test]
    fn the_band_control_is_auto_unless_the_configuration_sets_it() {
        assert_eq!(transceiver("").band_control, BandControl::Auto);
        assert_eq!(
            transceiver("bandControl = \"rig\"").band_control,
            BandControl::Rig
        );
        assert_eq!(
            transceiver("bandControl = \"soft\"").band_control,
            BandControl::Soft
        );
        assert!(toml::from_str::<Transceiver>("model = 1\nbandControl = \"other\"").is_err());
    }

    #[test]
    fn auto_uses_the_rig_only_when_hamlib_can() {
        assert!(BandControl::Auto.uses_rig(true));
        assert!(!BandControl::Auto.uses_rig(false));
        assert!(BandControl::Rig.uses_rig(false));
        assert!(!BandControl::Soft.uses_rig(true));
    }

    fn configuration(extra: &str) -> Configuration {
        toml::from_str(&format!(
            r#"
            name = "test"
            description = "test"
            {extra}

            [signaling_server]
            serverUrl = "http://localhost:1"
            agentId = "test"
            agentSecret = "test"

            [transceiver]
            model = 1
            "#
        ))
        .unwrap()
    }

    #[test]
    fn the_band_memory_is_in_the_working_directory_unless_a_state_directory_is_set() {
        assert_eq!(
            configuration("").band_memory_file(),
            PathBuf::from("band-memory.json")
        );
        assert_eq!(
            configuration("stateDirectory = \"/var/lib/qsp-agent\"").band_memory_file(),
            PathBuf::from("/var/lib/qsp-agent/band-memory.json")
        );
    }

    #[test]
    fn the_transmit_marker_is_next_to_the_band_memory() {
        assert_eq!(
            configuration("").transmit_marker_file(),
            PathBuf::from("transmitting")
        );
        assert_eq!(
            configuration("stateDirectory = \"/var/lib/qsp-agent\"").transmit_marker_file(),
            PathBuf::from("/var/lib/qsp-agent/transmitting")
        );
    }

    /// Writes a configuration file whose [signaling_server] section is `signaling_server`, and loads it.
    fn load(signaling_server: &str) -> Result<Configuration, String> {
        load_sections(signaling_server, "")
    }

    /// The same, with `transceiver` written after the model in the [transceiver] section.
    fn load_sections(signaling_server: &str, transceiver: &str) -> Result<Configuration, String> {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "qspd-config-test-{}-{}.toml",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        fs::write(
            &path,
            format!(
                "name = \"test\"\ndescription = \"test\"\n[signaling_server]\nagentId = \"a\"\nagentSecret = \"s\"\n{signaling_server}\n[transceiver]\nmodel = 1\n{transceiver}\n"
            ),
        )
        .unwrap();
        let result = load_config(&path).map_err(|error| error.to_string());
        let _ = fs::remove_file(&path);
        result
    }

    #[test]
    fn a_function_switch_out_of_its_section_is_refused_with_where_to_write_it() {
        for (written, found) in [
            (
                "enableCompressor = false",
                "`enableCompressor` in [transceiver]",
            ),
            ("enableSquelch = false", "`enableSquelch` in [transceiver]"),
            (
                "[transceiver.function]\nenableSquelch = false",
                "[transceiver.function]",
            ),
        ] {
            let error = load_sections("serverUrl = \"https://qspradio.top\"", written).unwrap_err();
            assert!(error.contains(found), "{error}");
            assert!(error.contains("[transceiver.functions]"), "{error}");
        }
    }

    #[test]
    fn the_old_url_is_refused_with_a_clear_message() {
        let error = load("url = \"wss://qspradio.top/signaling/server/session\"").unwrap_err();
        assert!(
            error.contains("`url` in [signaling_server] is replaced by `serverUrl`"),
            "{error}"
        );
    }

    #[test]
    fn server_url_must_be_http_or_https() {
        let error = load("serverUrl = \"wss://qspradio.top\"").unwrap_err();
        assert!(
            error.contains("serverUrl must start with http:// or https://"),
            "{error}"
        );
        assert!(error.contains("wss://qspradio.top"), "{error}");
    }

    #[test]
    fn an_error_of_the_file_says_where_it_is() {
        let error =
            load("serverUrl = \"https://qspradio.top\"\nconnectionRetryDelaySeconds = \"x\"")
                .unwrap_err();
        assert!(error.contains("line"), "{error}");
    }

    #[test]
    fn server_url_is_read() {
        let config = load("serverUrl = \"https://qspradio.top\"").unwrap();
        assert_eq!(
            config.signaling_server.server_url.as_str(),
            "https://qspradio.top/"
        );
    }
}
