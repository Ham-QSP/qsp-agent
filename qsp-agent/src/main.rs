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

mod audio;
mod command_line;
mod configuration;
mod hardware;
mod on_demand;
mod server_config;
mod signaling;
mod subsystem_status;
mod webrtc;

use crate::audio::AudioSource;
use crate::configuration::{Configuration, TracingLogLevel};
use crate::hardware::audio_device::AudioSession;
use crate::hardware::transceiver::band::BandMemory;
use crate::hardware::transceiver::transceiver_manager::TransceiverManager;
use crate::on_demand::OnDemand;
use crate::signaling::signaling_server_manager::{IrrecoverableError, SignalingServerManager};
use crate::webrtc::webrtc_session_manager::{
    AudioResource, TransceiverResource, WebrtcSessionManager,
};
use anyhow::anyhow;
use clap::Parser;
use nix::fcntl::{open, Flock, FlockArg, OFlag};
use nix::sys::stat::Mode;
use nix::unistd::{dup2_stderr, dup2_stdin, dup2_stdout, fork, setsid, ForkResult};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::io::{Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, IntoRawFd};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, error, info};
use tracing_subscriber::prelude::*;

const APPLICATION_VERSION: &str = env!("CARGO_PKG_VERSION");
const AGENT_TYPE_NAME: &str = "QSP Agent";

/// Exit status when starting again cannot help: the signaling server reports an irrecoverable error (a wrong
/// secret, for instance), or the configuration cannot be loaded (an invalid file, the old `url`). It is
/// EX_CONFIG of sysexits.h. The systemd service lists it in RestartPreventExitStatus, so that systemd does
/// not start the daemon again either.
const EXIT_STATUS_IRRECOVERABLE: u8 = 78;

fn main() {
    let cli = command_line::Cli::parse();
    let config_path = cli.config.clone().unwrap_or("config.toml".parse().unwrap());
    let config = match configuration::load_config(config_path) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("Failed to load configuration: {error}");
            std::process::exit(i32::from(EXIT_STATUS_IRRECOVERABLE));
        }
    };

    if let Err(error) = daemonize(&cli) {
        eprintln!("Failed to daemonize: {error}");
        return;
    }

    if let Err(error) = init_tracing(cli.daemon, config.agent_log_level) {
        eprintln!("Failed to initialize tracing: {error}");
        return;
    }

    let _lock_file = match lock_file(&config.lock_file) {
        Ok(lock_file) => lock_file,
        Err(error) => {
            error!(
                "Failed to lock file '{}': {}",
                config.lock_file.display(),
                error
            );
            return;
        }
    };

    if let Err(error) = write_pid_file(&config.pid_file) {
        error!(
            "Failed to write PID file '{}': {}",
            config.pid_file.display(),
            error
        );
        return;
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            error!("Failed to create Tokio runtime: {}", error);
            return;
        }
    };

    let band_memory = Arc::new(BandMemory::load(config.band_memory_file()));

    // Returns when the signaling server reports an error that retrying cannot fix, or on SIGTERM or SIGINT. The
    // lock file is released by the system when the process ends.
    let stop = runtime.block_on(start_server(config, band_memory.clone()));
    band_memory.save_and_log("the agent stops");
    std::process::exit(match stop {
        Stop::Irrecoverable(error) => irrecoverable_exit_status(&error),
        Stop::Signal(name) => {
            info!("{name} received: the agent stops");
            0
        }
    });
}

/// Why the agent stops.
enum Stop {
    Irrecoverable(IrrecoverableError),
    /// SIGTERM (systemctl stop) or SIGINT (Ctrl+C).
    Signal(&'static str),
}

/// Listens to SIGTERM and SIGINT from the call on, and resolves with the name of the first one that comes; never
/// resolves when they cannot be listened to.
fn stop_signal() -> impl std::future::Future<Output = &'static str> {
    use tokio::signal::unix::{signal, SignalKind};
    let signals = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    );
    async move {
        let (Ok(mut terminate), Ok(mut interrupt)) = signals else {
            error!("Failed to listen to SIGTERM and SIGINT: the band memory is saved only when the rig closes");
            return std::future::pending().await;
        };
        tokio::select! {
            _ = terminate.recv() => "SIGTERM",
            _ = interrupt.recv() => "SIGINT",
        }
    }
}

/// Logs why the agent stops and returns the exit status of the process.
fn irrecoverable_exit_status(error: &IrrecoverableError) -> i32 {
    error!("{error}. The agent stops and must not be started again before the cause is fixed.");
    i32::from(EXIT_STATUS_IRRECOVERABLE)
}

fn init_tracing(
    daemon: bool,
    log_level: TracingLogLevel,
) -> Result<(), Box<dyn std::error::Error>> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        tracing_subscriber::EnvFilter::builder()
            .with_default_directive(default_log_directive(log_level))
            .from_env_lossy()
            // The WebRTC core logs every packet written at debug level: keep it quiet unless RUST_LOG asks for it
            .add_directive("rtc=info".parse().expect("static log directive"))
    });

    if daemon {
        init_daemon_tracing(filter)
    } else {
        tracing_subscriber::registry()
            .with(filter)
            .with(tracing_subscriber::fmt::layer())
            .try_init()?;
        Ok(())
    }
}

fn default_log_directive(log_level: TracingLogLevel) -> tracing_subscriber::filter::Directive {
    match log_level {
        TracingLogLevel::Error => tracing_subscriber::filter::LevelFilter::ERROR.into(),
        TracingLogLevel::Warn => tracing_subscriber::filter::LevelFilter::WARN.into(),
        TracingLogLevel::Info => tracing_subscriber::filter::LevelFilter::INFO.into(),
        TracingLogLevel::Debug => tracing_subscriber::filter::LevelFilter::DEBUG.into(),
        TracingLogLevel::Trace => tracing_subscriber::filter::LevelFilter::TRACE.into(),
    }
}

#[cfg(target_os = "linux")]
fn init_daemon_tracing(
    filter: tracing_subscriber::EnvFilter,
) -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_journald::layer()?)
        .try_init()?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn init_daemon_tracing(
    filter: tracing_subscriber::EnvFilter,
) -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_oslog::OsLogger::new(
            "org.ham-qsp.qsp-agent",
            "daemon",
        ))
        .try_init()?;
    Ok(())
}

#[cfg(target_os = "windows")]
fn init_daemon_tracing(
    filter: tracing_subscriber::EnvFilter,
) -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_etw::LayerBuilder::new("HamQsp.QspAgent").build()?)
        .try_init()?;
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn init_daemon_tracing(
    _filter: tracing_subscriber::EnvFilter,
) -> Result<(), Box<dyn std::error::Error>> {
    Err(Box::new(io::Error::new(
        io::ErrorKind::Unsupported,
        "daemon tracing is not supported on this platform",
    )))
}

#[cfg(unix)]
fn daemonize(cli: &command_line::Cli) -> Result<(), io::Error> {
    if !cli.daemon {
        return Ok(());
    }
    debug!("Daemonized");
    match unsafe { fork() }.map_err(io::Error::other)? {
        ForkResult::Parent { .. } => std::process::exit(0),
        ForkResult::Child => {}
    }

    setsid().map_err(io::Error::other)?;

    let devnull = open("/dev/null", OFlag::O_RDWR, Mode::empty()).map_err(io::Error::other)?;
    dup2_stdin(&devnull).map_err(io::Error::other)?;
    dup2_stdout(&devnull).map_err(io::Error::other)?;
    dup2_stderr(&devnull).map_err(io::Error::other)?;
    if devnull.as_raw_fd() <= 2 {
        // /dev/null was opened on a standard descriptor: dropping it would close that descriptor
        let _ = devnull.into_raw_fd();
    }

    Ok(())
}

#[cfg(not(unix))]
fn daemonize(cli: &command_line::Cli) -> Result<(), io::Error> {
    if cli.daemon {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "daemon mode is only supported on unix platforms",
        ))
    } else {
        Ok(())
    }
}

fn write_pid_file(path: &Path) -> Result<(), io::Error> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }

    fs::write(path, format!("{}\n", std::process::id()))
}

/// The lock is held as long as the returned value lives.
fn lock_file(path: &Path) -> Result<Flock<File>, io::Error> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }

    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)?;

    let mut file = Flock::lock(file, FlockArg::LockExclusiveNonblock)
        .map_err(|(_, errno)| io::Error::other(errno))?;
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(format!("{}\n", std::process::id()).as_bytes())?;

    Ok(file)
}

/// The audio capture and the rig, which open for the first client and close a while after the last one has gone.
fn on_demand_resources(
    config: &Configuration,
    band_memory: Arc<BandMemory>,
) -> (AudioResource, TransceiverResource) {
    let rig_idle_delay = Duration::from_secs(config.transceiver.idle_delay_seconds);
    let audio_idle_delay = Duration::from_secs(config.transceiver.audio.idle_delay_seconds);
    let transceiver = rig_resource(config, rig_idle_delay, band_memory);
    let audio_configuration = config.transceiver.audio.clone();
    let audio = OnDemand::new(
        "Audio capture",
        move || Ok(Box::new(AudioSession::new(&audio_configuration)?) as Box<dyn AudioSource>),
        audio_idle_delay,
    );
    (audio, transceiver)
}

/// The rig: connected, and powered on with `autoPower`, for the first client; powered off, with `autoPower`, then
/// disconnected `idle_delay` after the last one has gone. Connection and power follow one cycle. The band memory
/// is saved when the rig closes, the end of a session on the air, so that a crash or a power cut loses little.
pub(crate) fn rig_resource(
    config: &Configuration,
    idle_delay: Duration,
    band_memory: Arc<BandMemory>,
) -> TransceiverResource {
    let rig_configuration = config.clone();
    let auto_power = config.transceiver.auto_power;
    let rig_band_memory = band_memory.clone();
    OnDemand::with_stop(
        "Transceiver",
        move || {
            TransceiverManager::new(rig_configuration.clone(), rig_band_memory.clone())
                .map_err(|e| anyhow!(e.message))
        },
        move |manager: &Arc<TransceiverManager>| {
            band_memory.save_and_log("the rig closes");
            if !auto_power {
                return;
            }
            if manager.power_off_if_on() {
                info!("No client for {idle_delay:?}: the rig is powered off");
            } else {
                info!(
                    "No client for {idle_delay:?}: the rig is left as it is (power: {:?})",
                    manager.power()
                );
            }
        },
        idle_delay,
    )
}

async fn start_server(config: Configuration, band_memory: Arc<BandMemory>) -> Stop {
    let (audio, transceiver) = on_demand_resources(&config, band_memory);
    let webrtc_session_manager = Arc::new(WebrtcSessionManager::new(
        audio,
        transceiver,
        config.transceiver.auto_power,
    ));

    let signal_server_session =
        SignalingServerManager::new(config.clone(), webrtc_session_manager.clone());

    tokio::select! {
        error = signal_server_session.run(config.signaling_server.server_url.clone()) => Stop::Irrecoverable(error),
        name = stop_signal() => Stop::Signal(name),
    }
}

#[cfg(test)]
mod tests {
    use super::lock_file;

    #[test]
    fn lock_file_is_exclusive_until_released() {
        let path = std::env::temp_dir().join(format!("qspd-lock-test-{}.lock", std::process::id()));

        let first = lock_file(&path).expect("first lock");
        assert!(
            lock_file(&path).is_err(),
            "a second lock must fail while the first is held"
        );

        drop(first);
        assert!(
            lock_file(&path).is_ok(),
            "the lock must be free once released"
        );
        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(test)]
mod exit_status_tests {
    use super::{irrecoverable_exit_status, IrrecoverableError};

    #[test]
    fn an_irrecoverable_error_gives_the_status_that_systemd_does_not_restart() {
        let error = IrrecoverableError {
            code: 104,
            message: "Agent authentication failed".to_string(),
        };

        // package/systemd/qsp-agent.service: RestartPreventExitStatus=78
        assert_eq!(irrecoverable_exit_status(&error), 78);
    }
}

#[cfg(test)]
mod resources_tests {
    use super::{on_demand_resources, Arc, BandMemory};
    use crate::configuration::Configuration;
    use crate::webrtc::session_tests::hamlib_test_guard;

    fn configuration(transceiver: &str) -> Configuration {
        toml::from_str(&format!(
            r#"
            name = "test agent"
            description = "test"

            [signaling_server]
            serverUrl = "http://localhost:1"
            agentId = "test"
            agentSecret = "test"

            [transceiver]
            {transceiver}
            "#
        ))
        .unwrap()
    }

    #[tokio::test]
    async fn nothing_is_open_until_a_client_needs_it_and_the_rig_opens_from_the_configuration() {
        let _guard = hamlib_test_guard().await;
        let (audio, transceiver) = on_demand_resources(
            &configuration("model = 1\nidleDelaySeconds = 0"),
            Arc::new(BandMemory::in_memory()),
        );
        assert!(!audio.is_open() && !transceiver.is_open());

        let lease = transceiver.acquire().expect("the dummy rig opens");
        assert!(transceiver.is_open());

        drop(lease);
        assert!(
            !transceiver.is_open(),
            "an idle delay of 0 closes it at once"
        );
    }

    #[tokio::test]
    async fn a_rig_that_does_not_open_is_an_error_not_a_panic() {
        let (_, transceiver) = on_demand_resources(
            &configuration("model = 99999"),
            Arc::new(BandMemory::in_memory()),
        );
        assert!(transceiver.acquire().is_err());
    }
}

#[cfg(test)]
mod stop_tests {
    use super::stop_signal;
    use std::time::Duration;

    #[tokio::test]
    async fn a_signal_stops_the_agent() {
        // Listened to before it is sent: the default action, which ends the process, no longer applies
        let stop = stop_signal();
        let status = std::process::Command::new("kill")
            .args(["-INT", &std::process::id().to_string()])
            .status()
            .expect("kill runs");
        assert!(status.success());
        let name = tokio::time::timeout(Duration::from_secs(5), stop)
            .await
            .expect("the signal comes");
        assert_eq!(name, "SIGINT");
    }
}
