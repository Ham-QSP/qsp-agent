# QSP Agent

QSP Agent is a Rust daemon that connects a local radio transceiver to remote QSP
clients through a signaling server and WebRTC.

It is intended to run close to the hardware:
- it talks to the transceiver through Hamlib
- it captures local audio input
- it exposes the radio to remote clients through the QSP signaling flow

## What It Does

QSP Agent combines three responsibilities:

1. It connects to the QSP signaling server and authenticates itself as an agent.
2. It controls the local transceiver through Hamlib CAT commands.
3. It creates WebRTC sessions for remote clients and streams audio/control data.

## Repository Layout

- `qsp-agent/`: main daemon crate
- `lib-hamlib/`: Rust binding crate around Hamlib
- `package/`: Debian and systemd packaging assets

## Requirements

### Runtime Requirements

- A supported radio reachable through Hamlib
- A working audio input device
- Access to the QSP signaling server

### Linux Build Dependencies

For local builds on Debian or Ubuntu, install:

```bash
sudo apt-get update
sudo apt-get install -y --no-install-recommends \
  cmake \
  libasound2-dev \
  libhamlib-dev \
  pkg-config
```

For local builds on openSUSE (Tumbleweed or Leap), install:

```bash
sudo zypper install -y \
  alsa-devel \
  clang-devel \
  cmake \
  hamlib-devel \
  pkgconf-pkg-config
```

`cmake` builds the Opus library, which is linked statically into the agent.
`clang-devel` provides the `libclang` library that `bindgen` needs to generate
the Hamlib bindings.

## Build And Test

Build the full workspace:

```bash
cargo build --workspace --locked
```

Run tests:

```bash
cargo test --workspace --locked
```

Check formatting:

```bash
cargo fmt --all --check
```

Run Clippy:

```bash
cargo clippy --workspace --all-targets
```

## Configuration

The agent reads a TOML configuration file. By default it looks for `config.toml`
in the current working directory. A different file can be passed with
`--config`.

A packaged example configuration is provided in [`package/config.toml`](/Users/florian/dev/qsp/qsp-remote-agent/package/config.toml:1).

### Minimal Example

```toml
name = "My Station"
description = "Remote HF station"

[signaling_server]
serverUrl = "https://qspradio.top"
agentId = "YOUR_AGENT_ID"
agentSecret = "YOUR_AGENT_SECRET"

[transceiver]
model = 1

[transceiver.port]
rig_pathname = "/dev/ttyUSB0"
serial_speed = "115200"
```

### Configuration Reference

#### Top-Level Fields

- `name`: displayed agent name
- `description`: displayed agent description
- `agentLogLevel`: optional default log level. Allowed values: `Error`, `Warn`, `Info`, `Debug`, `Trace`
- `pidFile`: optional PID file path. Default: `qsp-agent.pid`
- `lockFile`: optional lock file path. Default: `qsp-agent.lock`
- `stateDirectory`: optional folder where the agent keeps what it remembers between two runs, the band memory
  (`band-memory.json`), and the file `transmitting`, which exists only while the rig is on the air: found at the start,
  after a crash, it makes the agent open the rig and release it, again every 5 seconds until the rig confirms. Default: the working directory, `/var/lib/qsp-agent` with the packaged systemd service

#### `[signaling_server]`

- `serverUrl`: address of the QSP server (`https://` or `http://`), for instance `https://qspradio.top`, the hosted server and the value of the packaged configuration. The agent reads its `/agent-config` to find the signaling servers and connects to all of them. It replaces the former `url` (a WebSocket URL), which the agent now refuses: replace it by `serverUrl` when you upgrade
- `agentId`: registered agent identifier
- `agentSecret`: secret used to authenticate the agent
- `connectionRetryDelaySeconds`: optional retry delay sequence in seconds

If `connectionRetryDelaySeconds` is omitted, the default sequence is:

```toml
[1, 1, 3, 5, 15, 30, 60]
```

The last value is reused indefinitely for later retries. Each delay is drawn at random below its value, by
half of it at most and by 10 seconds at most (between 50 and 60 seconds for 60), so that agents that lost
the server together (after a restart of the server) do not all connect again in the same instant.

When the signaling server announces that it pings its agents (`pingInterval` in its hello, protocol 0.2),
the agent takes a connection on which nothing came for 2.5 ping intervals as dead (dropped by a proxy or
the network without a close) and connects again.

Expert parameters, which should normally not be modified (a value out of its range is replaced by its
default, with a warning in the log):

- `retryJitterRatio`: part of each retry delay drawn at random, as a fraction of the delay (0 to 1). Default: `0.5`
- `retryJitterMaxSeconds`: largest part of a retry delay drawn at random, in seconds. Default: `10`
- `deadConnectionPingIntervals`: ping intervals of the server without anything received after which the
  connection is dead (more than 1). Default: `2.5`

#### `[transceiver]`

- `model`: Hamlib rig model number
- `hamlibDebugLevel`: Hamlib log level. Allowed values: `None`, `Bug`, `Err`, `Warn`, `Verbose`, `Trace`, `Cache`. Default: `Warn`
- `statePollingInterval`: transceiver polling interval in milliseconds. Default: `500`
- `syncTime`: when `true`, sets the clock of the rig to the time of the host (its local time and its offset to UTC) when the agent connects to the rig, if they differ by more than 5 seconds. The host must be on time itself (NTP). A rig that keeps no seconds, like the IC-7300, is on time within its minute and is set at the start of the next minute of the host, so the agent may wait up to 60 seconds. Default: `false`, `true` in the example configuration
- `idleDelaySeconds`: seconds the rig stays connected once the last client has gone. The rig connects when the
  first client connects, so the agent starts (and shows as available) even when the rig is off or unplugged: the
  client then gets an error. `0` closes it as soon as the last client leaves. Default: `180`
- `autoPower`: powers the rig on when the first client connects and off, just before the connection closes, once the
  last client has been gone for `idleDelaySeconds`. `false` leaves the power of the rig alone. Default: `true`
- `transmitTimeLimitSeconds`: seconds after which the agent ends any transmission, from `10` to `900`. Default: `180`.
  A tuning is cut after 20 seconds, or after this limit if it is shorter. It ends by itself when the antenna tuner has
  finished, if Hamlib tells a tuner that tunes from one in line, as it does for the Icom rigs; otherwise the client stops
  it.
  Only the clients the signaling server says may transmit (`canTransmit` of `CLIENT_INIT`) can put the rig on the air
  or change its power, its compressor and its antenna tuner; without this field, nobody can
- `overrideWithDataMode`: when `true`, transmits in the data mode of the rig (LSB-D for LSB, USB-D, AM-D, FM-D), for a
  rig that takes the USB sound only in these modes while its microphone keeps the normal ones. The clients still see
  LSB, USB, AM and FM. The rig changes to the data mode when a transmission starts and stays in it. Default: `false`
- `bandControl`: who changes the band when a client chooses one, or asks for the band up or down. `auto`: the rig,
  through Hamlib, when Hamlib can do it with the model (the `BANDSELECT` parameter, the `BAND_UP` and `BAND_DOWN`
  operations), otherwise the agent. `rig`: always the rig. `soft`: always the agent, which sets the last frequency,
  mode and receive filter used on the band, or a default frequency and mode the first time (14.200 MHz USB on 20 m,
  for instance); the band up and down go round the bands the rig receives. The agent remembers the last frequency,
  mode and filter of each band in `band-memory.json`, in `stateDirectory`, written when the rig closes and when the
  agent stops (SIGTERM, SIGINT). Default: `auto`

#### `[transceiver.functions]`

Functions of the rig that QSP offers. The section is optional.

- `enableCompressor`: the speech compressor and its level. Default: `true`
- `enableSquelch`: the squelch level. Default: `true`

With `false`, the clients do not see the function and the agent refuses their commands for it. `true` adds nothing to a
rig that lacks the function. The agent leaves the setting of the rig as it is: a squelch closed on the rig stays closed,
and a compressor that is on stays on. Any other value or key in this section stops the agent at its start. Restart the
agent after a change.

#### `[transceiver.port]`

This section is passed directly to Hamlib configuration tokens. Typical values
depend on your rig and connection type, for example:

- `rig_pathname`
- `serial_speed`
- network transport settings for TCP-connected radios
- `ptt_type`: how the transmitter is keyed, when the default of Hamlib for the rig is not right. The agent offers the
  transmission and the tuning only with `RIG` or `RIGMICDATA`, the PTT switched by CAT. The dummy rig of Hamlib
  (`model = 1`) has no PTT by default in some versions: `ptt_type = "RIG"` gives it one.

Use the appropriate Hamlib parameters for your hardware.

#### `[transceiver.audio]`

- `inputDevice`: optional ALSA name of the capture device, as listed by `arecord -L`, e.g.
  `plughw:CARD=CODEC,DEV=0`. Default: the default input device of the system.
- `outputDevice`: optional ALSA name of the device that plays the voice of the client that transmits into the rig, as
  listed by `aplay -L`, e.g. `plughw:CARD=CODEC,DEV=0`. It may be the sound card of the capture. Default: the default
  output device of the system. It is open only while a client allowed to transmit is connected, once the rig is open and
  if the agent can put it on the air; without any audio output, the agent still receives, and refuses to transmit. So
  it does until the device has started to play, which takes about 2 seconds on PulseAudio, and a moment with a `plughw`
  device. A device that does not open is tried again after 1, 2, 4, 8 and 15 seconds, then less and less often, up to
  every 5 minutes, and at once when the rig is powered on or when a client is refused for that reason. When it starts
  again after an underrun, the next transmission waits up to 2 seconds for the end of the previous voice.
- `idleDelaySeconds`: seconds the audio capture stays open once the last client has gone. `0` closes it as soon as
  the last client leaves. Default: `30`

For a USB sound card (the one inside an IC-7300 for instance), the default device of ALSA goes through
`dsnoop`. On a small computer like a Raspberry Pi, the capture can then overrun and lose half of the sound
(log `A buffer underrun or overrun occurred`); the `plughw` device of the card avoids it.

## Running The Agent

Run in the foreground:

```bash
cargo run -p qsp-agent -- --config ./config.toml
```

Or run the compiled binary directly:

```bash
./target/debug/qspd --config ./config.toml
```

### CLI Options

- `-c, --config <CONFIG_PATH>`: path to the TOML configuration file
- `-d, --daemon`: detach into the background on Unix platforms

## Logging

- In foreground mode, logs are written to the console.
- In daemon mode, logs are written to the platform logging backend:
  - Linux: `systemd-journald`
  - macOS: `os_log`
  - Windows: ETW

If `RUST_LOG` is set, it overrides the configured default log level.

Example:

```bash
RUST_LOG=debug ./target/debug/qspd --config ./config.toml
```

The WebRTC core (`rtc` target) logs every packet written at debug level, so it is capped at `info` even when the configured level is `debug` or `trace`. To see its debug logs, set `RUST_LOG` explicitly:

```bash
RUST_LOG=debug,rtc=debug ./target/debug/qspd --config ./config.toml
```

## Daemon Mode

On Unix, the agent can detach itself with:

```bash
./target/debug/qspd --config ./config.toml --daemon
```

This mode is useful for manual deployments. When using systemd, do not use
`--daemon`; the packaged service runs the agent in the foreground.

## Debian And Ubuntu Packaging

The repository includes Debian packaging assets under `package/`.

The generated package installs:

- binary: `/usr/bin/qspd`
- configuration: `/etc/qsp-agent/config.toml`, created from the example `/usr/share/doc/qsp-agent/examples/config.toml` when there is none; it is not a conffile, so an upgrade never asks about it nor replaces it
- systemd unit: `/lib/systemd/system/qsp-agent.service`
- man page: `/usr/share/man/man1/qspd.1.gz`

The package also creates a dedicated system user and group named `qsp-agent`.

### Packaged Service Behavior

The packaged systemd service:

- runs as `qsp-agent:qsp-agent`
- uses `/var/lib/qsp-agent` as working directory
- uses `/run/qsp-agent` for runtime files
- restarts on failure
- expects `/etc/qsp-agent/config.toml` to exist

The unit file is available in [`package/systemd/qsp-agent.service`](/Users/florian/dev/qsp/qsp-remote-agent/package/systemd/qsp-agent.service:1).

### Build Debian Packages

The repository includes a packaging script:

```bash
package/build-deb.sh
```

It expects a release binary to already exist at `target/release/qspd`.

Build manually:

```bash
cargo build --release --locked -p qsp-agent
package/build-deb.sh
```

Generated packages are written to `dist/`.

To check that an upgrade neither asks about the configuration nor changes it (needs docker, builds nothing in Rust):

```bash
package/test-upgrade.sh v0.7.0   # the tag of the package to upgrade from
```

## Systemd Usage

After installing the Debian package:

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now qsp-agent.service
```

Inspect logs:

```bash
journalctl -u qsp-agent.service
```

If your radio is exposed through `/dev/tty*` or `/dev/serial/*`, the
`qsp-agent` user may need access to a device group such as `dialout`.

## CI And Release Artifacts

GitHub Actions performs:

- workspace build and tests
- Debian package builds for:
  - `amd64`
  - `arm64`
  - `armhf`

On tags matching `v*`, the workflow publishes the generated `.deb` packages as
GitHub release assets.

Each package is built on a runner of its own architecture (`ubuntu-latest` for
`amd64`, `ubuntu-24.04-arm` for `arm64`), not under emulation. Running the
workflow by hand (Actions, "Run workflow") builds the packages without
publishing a release: they are kept as the artifacts of the run.

## Operational Notes

- The signaling connection automatically retries with backoff.
- The agent keeps a lock file to avoid running multiple instances on the same
  configuration.
- Audio capture depends on a valid local input device and a supported audio
  format.
- Transceiver behavior depends heavily on Hamlib support and rig-specific
  configuration tokens.

## License

This project is distributed under the GNU General Public License, version 3 or
later. See [`COPYING`](/Users/florian/dev/qsp/qsp-remote-agent/COPYING:1).
