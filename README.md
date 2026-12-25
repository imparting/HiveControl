# HiveControl

HiveControl is a trusted-LAN, multi-machine remote-control system for Windows
10 22H2 and Windows 11 x64. One installer and one executable provide both the
Host UI/console and the Agent service; the Agent listens only after being
explicitly enabled.

The management UI uses `gpui-kit 0.12`, the same UI framework used by uulan.
Low-latency video tiles use native Win32 child windows with D3D11 rendering.

## Implemented

- Versioned HiveControl control protocol and uulan v2 input payloads for
  keyboard, all five standard mouse buttons (left, right, middle, X1, X2),
  vertical/horizontal scroll, absolute/relative mouse motion and release-all,
  carried over TCP or the token-authenticated UDP channel.
- Machine-wide Host/Agent role coordination across user sessions and the
  SYSTEM service using Windows named mutexes. A controlled machine cannot act
  as a Host; a machine hosting sessions cannot be controlled by another Host.
- One-controller leases, reconnect reserve, pause authorization, forced
  takeover that requires the previous controller to confirm release of all
  input, and fail-safe release on disconnect, pause, sink switch or kick.
- Multi-session Host policy for 1/4/9 layouts, focus, zoom, static groups,
  focused/targeted/global broadcast, per-device/group targeting, resolution
  consistency and fail-safe pause.
- A Host pool that creates up to nine loopback or LAN sessions, applies video
  profiles, routes input through a safety gate, waits for release
  acknowledgements and provides deterministic synchronisation barriers.
- Video packetisation matching uulan's 8-byte UDP header, fragmentation,
  ordered reassembly, fast frame-end-heartbeat NACKs, retransmit history and a
  continuous Host-side UDP receiver. The Agent paces at uulan's 750 Mbit/s
  default while keeping NACK retransmits ahead of queued video, and repeated
  viewer heartbeats no longer trigger periodic keyframes.
- Five fixed quality presets (性能 / 流畅 / 标准 / 高清 / 超高清) apply
  uniformly to every layout and zoom mode. Resolution, frame rate and bitrate
  are hard-coded; the main settings page only chooses which tiers appear in the
  console ButtonGroup. A brief startup probe encodes and decodes one frame at
  each tier and disables tiers the local machine may not support. The console
  re-encodes the current picture immediately when the selected preset changes,
  even on a static desktop. The Agent backs off bitrate on NACK, pacer
  backlog, keyframe storms and UDP send errors; complete UDP frames go straight
  from the receiver into bounded per-tile queues, the reassembler NACKs only
  real holes (heartbeats catch lost tails), and the sender uses uulan's 16 KB
  burst credit. The viewer decodes a batch and presents only the newest picture
  instead of presenting every stale frame, and normal mode keeps the local
  cursor overlay out of the encoded video so pointer movement has no
  capture/encode latency.
- Compatibility-preserving LAN discovery: the existing Query/Reply protocol
  still carries TCP/media ports, primary display metadata, Agent-enabled state
  and a live Sink status snapshot, while a new event-driven Announce/Bye
  presence layer (independent packet version, boot id and monotonic sequence)
  broadcasts startup, role changes, state changes and graceful shutdown.
  Heartbeats are jittered over 24-36 seconds, stale peers expire after 90
  seconds with one unicast confirmation, and Controllers reconcile the full
  list only on startup, manual refresh, interface changes or a jittered
  4-6 minute fallback (60 seconds while legacy Agents are online).
- Windows Desktop Duplication capture, D3D11 GPU conversion, Media Foundation
  H.264 encode/decode and D3D11 video rendering. NVENC and Quick Sync currently
  have explicit disabled placeholders; Media Foundation is the active backend.
- Software injection, KM04 dynamic loading/translation, recording and simulated
  sinks, optional no-replay fallback and hardware error accounting. When a KM04
  is detected, the Agent defaults to the hardware sink without implicit
  software fallback; the Host can override the selection.
- Standard mouse coverage is five buttons plus tilt/vertical wheel. Buttons
  beyond X1/X2 are not a Windows mouse event: when a multi-button mouse driver
  remaps them to a standard mouse button, wheel, or key combination, HiveControl
  captures and forwards that remapped input unchanged. Raw HID button numbers
  above 5 would require a protocol extension and are not supported by the KM04
  SDK.
- An Agent service supervisor that watches `agent.json`, launches/restarts the
  session worker in the active console session, and transports clipping,
  display-mode rollback and Sink status messages.
- A role-aware GPUI launcher. Controlled mode disables Controller-only
  discovery, device authentication/connection, workbench navigation and
  controller-specific settings without clearing their saved configuration, and
  shows only a read-only online Controller count. Controller mode disables the
  local Agent configuration controls while preserving their values, receives
  Announce/Bye presence on UDP 47812 instead of polling the LAN every five
  seconds, and keeps per-host remembered passwords and one-click reconnect from
  the discovered-device list. The manual IP:port box is removed; the launcher
  also shows live local Sink status and Agent enable/password controls. The
  release binary uses the Windows GUI subsystem so launching the UI does not
  open a console window; debug builds keep the console attached for diagnostics.
  The Agent control attempts direct write first and requests elevation through
  UAC when the protected configuration requires administrator access.
  Double-clicking the executable starts the UI directly when no arguments are
  supplied.
- Native Windows tray integration: left-click restores the main window, closing
  or minimizing hides the UI to the notification area, and the right-click menu
  can show the window or exit HiveControl cleanly. The application icon is
  embedded from `apps/hivecontrol/resources/app.ico` and also appears in Explorer
  and the taskbar.
- Portable single-file Agent fallback: when the `HiveControlAgent` Windows
  service is not installed, toggling Agent enablement in the UI starts a local
  `session-worker` child process from the same executable. It stays active
  while the UI is in the tray and is terminated when HiveControl exits. On
  installer-managed systems the UI continues to delegate to the service.
- A native Win32 control console with 1/4/9 tiles, zoom, policy menu, D3D11
  video rendering, global hotkeys, a native add-Agent dialog, force-takeover
  confirmation, display alignment/rollback, per-device/group targets, clipboard
  sync and per-tile Sink/stream badges (selection, fallback, fault,
  possible-interception errors, FPS/bitrate and clock-synchronised latency).
  Each tile decodes on a dedicated high-priority render thread. Video bypasses
  the window event queue, stays in a small bounded queue, and uses uulan-style
  catch-up: stale frames are dropped, the decoder is flushed, and a fresh
  keyframe is requested instead of letting latency accumulate.
- UTF-8 clipboard text bridging, display resolution alignment with automatic
  rollback, atomic Agent configuration replacement, role-aware logging and a
  Windows NSIS installer.

## Security and data locations

HiveControl is designed for a trusted LAN. It authenticates controllers with a
shared password; it does not provide end-to-end encryption or confidentiality
against a network attacker.

- Agent configuration: `%ProgramData%\HiveControl\agent.json`
- Non-secret Agent status snapshot for the UI:
  `%ProgramData%\HiveControl\agent-status.json`
- Short-lived local presence handoff for the controlled-mode Controller count:
  `%LOCALAPPDATA%\HiveControl\presence-status.json` (read-only UI display,
  ignored after 10 seconds without a refresh)
- UI startup/diagnostic log:
  `%LOCALAPPDATA%\HiveControl\logs\HiveControl.startup.log`. When that
  directory is not writable it falls back to
  `%USERPROFILE%\HiveControl\logs\HiveControl.startup.log`, then the
  temporary directory. Passwords in command-line arguments are redacted.
- Agent/service logs: `%ProgramData%\HiveControl\logs\agent.log` and
  `service.log` (rolling, 4 MiB per file, 5 backups)
- Host groups: `%APPDATA%\HiveControl\groups.json`
- Host hotkey configuration: `%APPDATA%\HiveControl\hotkeys.json`
- Saved connection passwords and recent hosts:
  `%APPDATA%\HiveControl\connections.json`

The installer protects the Agent directory so standard users have read-only
access to logs and the non-secret `agent-status.json` snapshot, while
`agent.json` is readable and writable only by SYSTEM and Administrators.
Application writes also apply that protected DACL before the temporary config
file is renamed into place. The UI requests elevation before changing an
installed Agent configuration and preserves the existing password when it was
loaded only as `password_set`. Portable, service-free configurations instead
grant full access to the owning user, SYSTEM and Administrators, denying other
local users.

## Physical validation status and remaining release gates

- The attached AP-KM04 (firmware 1.0.0.8) has been physically exercised for
  cursor motion, click accuracy, Shift combinations, drag, relative mode and
  release-all. A Rust `Km04Sink` probe ran 165 clicks across Windows pointer
  speeds 1, 2, 4, 6, 8, 10, 12, 14, 16, 18 and 20; every click stayed within
  2px (1px at speeds up to 14, 2px at 16-20), and the original pointer speed
  was restored. Current-session display scaling at 125%, 150% and 175% was
  also tested with PerMonitorV2 physical coordinates: software absolute moves
  were 0px off and KM04 clicks were at most 1px off, then scaling was restored
  to 100%.
- SoftwareSink was physically regression-tested for absolute and relative
  motion, left/right/middle/X1/X2 down/up, vertical and horizontal wheel,
  Shift+A, and ReleaseAll; all passed (absolute click error 0px). KM04 firmware
  1.0.0.8 does not emit OS X1/X2 events (the SDK documents side-button support
  from firmware 1.0.1.0) and KM04 has no horizontal-wheel command. Those
  capability gaps are dropped without faulting the route; selecting Software
  provides X1/X2 and horizontal wheel on this machine.
- On 2026-12-20 the current build passed `media-probe` with the Media
  Foundation AMD H.264 encoder at 1920x1080, and repeated 60-frame loopback
  `connect-probe` runs delivered about 31 fps at 3.2 Mbit/s with capture-to-
  receive p50 13-16 ms and p95 22-24 ms. This is loopback evidence, not a
  substitute for the multi-machine lab run below.
- The current workstation account is not an administrator. Service
  registration, Session 1 worker launch, upgrade/uninstall, firewall behavior
  and UAC configuration write must still be verified in an administrator
  Windows VM.
- Real nine-machine video, mixed Wi-Fi 6/Ethernet operation, long-run
  stability and the `<30 ms` / `p95 <= 50 ms` latency target require a
  multi-machine lab run.

## Build and run

Requirements: Windows x64 and Rust stable (workspace MSRV 1.85). A release
build also needs a compiler target matching the intended artifact and the
Windows SDK (including `fxc.exe`) so GPUI shaders are embedded at build time;
the installer additionally needs NSIS. The MSVC target configuration statically
links the C runtime, so a onefile release built that way does not require the
Visual C++ redistributable.
Execute from the repository root:

```powershell
cargo test --workspace --no-fail-fast
cargo clippy --workspace --all-targets -- -D warnings
cargo run -q -p hivecontrol -- self-test
cargo run -q -p hivecontrol -- media-probe
cargo run -q -p hivecontrol -- ui
cargo run -q -p hivecontrol -- agent --listen 127.0.0.1:47810 --password secret
cargo run -q -p hivecontrol -- connect-probe --address 127.0.0.1:47810 --password secret
cargo run -q -p hivecontrol -- connect-probe --address 127.0.0.1:47810 --password secret --frames 180
```

`self-test` exercises the Host/Agent loopback path, ordered input, release
confirmation and fragmented UDP video transport. `connect-probe` connects to a
real Agent and prints the first video frame metadata; `--frames N` runs a
single-window sustained measurement with FPS, keyframe count, bitrate and
capture-to-receive latency percentiles. The release installer is built with:

```powershell
.\tools\package-windows.ps1 -Target x86_64-pc-windows-msvc
```

The packaging script validates the KM04 hash, embedded shader/KM04 data and
Cargo version, copies the current executable and notices into `dist`, compiles
the NSIS installer, generates dependency license reports and a CycloneDX SBOM,
and writes `SHA256SUMS.txt` plus `release-manifest.json`. Omit `-Target`
to use the rustc host target; pass `-SkipBuild` only when the
matching release executable has already been built. To produce a standalone
single-file executable for copying between test machines, run:

```powershell
.\tools\package-onefile.ps1 -Target x86_64-pc-windows-msvc
```

The result is `dist\HiveControl-Windows-x64-OneFile.exe`, accompanied by its
`.sha256` file, `onefile-manifest.json`, `THIRD_PARTY_NOTICES.md`,
`THIRD_PARTY_LICENSES.json`, `THIRD_PARTY_LICENSES.md` and
`HiveControl.cdx.json`.
For signed releases, set `HIVECONTROL_SIGN_CERT` (PFX path),
`HIVECONTROL_SIGN_PASSWORD` and optionally `HIVECONTROL_SIGNTOOL` /
`HIVECONTROL_TIMESTAMP_URL`, then pass `-RequireSignature`. The complete
go/no-go checklist is in `RELEASE_CHECKLIST.md`.

In an elevated PowerShell session on a clean, interactive Windows 10/11 VM,
run the automated install/upgrade/uninstall acceptance harness with:

```powershell
.\tools\verify-installer-admin.ps1 -InstallerPath .\dist\HiveControl-Windows-x64-Setup.exe -RequireSignature
```

Tag pushes or manual dispatch of the `Publish Signed Release` workflow build,
sign, verify and attach a draft GitHub Release when the signing secrets and the
protected `release` environment are configured.
Double-clicking the
executable starts the desktop UI; `ui` remains available as an explicit command.
Each launch writes `%LOCALAPPDATA%\HiveControl\logs\HiveControl.startup.log`
(falling back to `%USERPROFILE%\HiveControl\logs` if read-only) with the
launch environment, UI/window/tray lifecycle and any fatal error. GPUI's DirectX shaders, the
application icon, UI assets/themes/translations and the pinned KM04 runtime are
compiled or embedded into the release executable; target machines do not need
the Cargo source tree, `fxc.exe`, or a separate `gbild64.dll`. The embedded KM04
runtime is materialized on first use under `%LOCALAPPDATA%\HiveControl\runtime`
(with a user-profile/temporary-directory fallback). `HIVECONTROL_KM04_DLL` is
reserved as an explicit debugging override.
`tools\package-windows.ps1` invokes `makensis.exe`; pass its path with
`MAKENSIS_PATH` when it is not on `PATH`.

## Workspace

- `hive-protocol`: frames, input payloads, control/discovery/sink messages and
  video negotiation.
- `hive-session`: leases, role safety, input safety gate and Host policy.
- `hive-video`: video fragmentation, reassembly, NACK and sender history.
- `hive-sinks`: software injection, KM04 FFI/translation, router and simulator.
- `hive-media`: Desktop Duplication, D3D11, Media Foundation and display modes.
- `hive-input`: Windows low-level capture, normalized input and hotkeys.
- `hive-clipboard`: Windows Unicode clipboard bridge.
- `hive-service`: config persistence, machine role locks, rolling logs and the
  Windows service supervisor.
- `hive-console`: native Win32 multi-session control console and backend.
- `hive-ui`: GPUI launcher and management surface.
- `hive-transport`: Agent server, Host client/pool and LAN discovery.
- `hivecontrol`: runnable application, probes, service worker and self-test.

The reference material under `docs/` is intentionally ignored by Git. Required
uulan attribution and the pinned KM04 runtime notice are in
`THIRD_PARTY_NOTICES.md`.