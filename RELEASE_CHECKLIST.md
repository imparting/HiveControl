# HiveControl Release Checklist

This checklist separates automated build verification from the hardware and
administrator-environment gates that can only be signed off on real Windows
machines. A release is not ready while any P0 item is unchecked.

## 1. Source and version

- [ ] Working tree clean and release commit reviewed.
- [ ] Workspace version in `Cargo.toml` bumped for the release.
- [ ] Annotated release tag created for the exact commit; do not use branch
      names as tags:
      `git tag -a vX.Y.Z -m "HiveControl vX.Y.Z"` and
      `git push origin vX.Y.Z`.
- [ ] Release notes list supported OS/architecture, known hardware limits and
      the trusted-LAN security boundary.

## 2. Automated verification

Run on a Windows x64 release runner with the MSVC Rust target, Windows SDK
`fxc.exe`, NSIS and `signtool.exe` available:

```powershell
cargo fmt --all -- --check
cargo test --workspace --no-fail-fast --locked
cargo test -p hive-console --test window_status -- --ignored --test-threads=1
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo audit
cargo run --locked -q -p hivecontrol -- self-test
.\tools\package-windows.ps1 -Target x86_64-pc-windows-msvc -RequireSignature
.\tools\package-onefile.ps1 -Target x86_64-pc-windows-msvc -RequireSignature
```

The ignored `window_status` tests require an interactive Windows desktop with
Media Foundation video decoding and must be run in the administrator VM/desktop
acceptance environment. They are intentionally excluded from headless CI.

The optional signing hooks use these environment variables:

- `HIVECONTROL_SIGN_CERT`: path to the PFX certificate.
- `HIVECONTROL_SIGN_PASSWORD`: PFX password, supplied from CI secrets.
- `HIVECONTROL_SIGNTOOL`: optional explicit `signtool.exe` path.
- `HIVECONTROL_TIMESTAMP_URL`: optional RFC 3161 timestamp URL.

Do not publish unsigned artifacts for a production release. Unsigned CI
artifacts are verification builds only.

### Signed release workflow

The `Publish Signed Release` workflow is triggered by an annotated `v*` tag
or manually via `workflow_dispatch`. Configure:

- Repository secrets `HIVECONTROL_SIGN_CERT_BASE64` (base64-encoded PFX) and
  `HIVECONTROL_SIGN_CERT_PASSWORD`.
- A protected GitHub environment named `release` with required reviewers.
- Optional repository variable `HIVECONTROL_TIMESTAMP_URL` for RFC 3161
  timestamping.

Tag-push releases create a draft GitHub Release by default. A manual dispatch
can explicitly set `draft=false` after reviewer approval. The workflow verifies
the annotated tag against the Cargo version, builds and signs both installer and
onefile artifacts, verifies every signature, and uploads signed artifacts with
their hashes and manifests.

## 3. Artifact verification

- [ ] `dist` was generated from the tagged commit, and `release-manifest.json`
      records `gitDirty: false` and that commit.
- [ ] EXE and installer file versions match the Cargo package version.
- [ ] Authenticode signatures are valid and timestamped.
- [ ] `SHA256SUMS.txt` and the onefile `.sha256` verify on a clean machine.
- [ ] `THIRD_PARTY_NOTICES.md` accompanies both installer and onefile builds.
- [ ] Onefile contains embedded DirectX shaders and KM04 runtime, and does not
      contain build-machine source paths.
- [ ] The generated `HiveControl.cdx.json`,
      `THIRD_PARTY_LICENSES.json`, `THIRD_PARTY_LICENSES.md` and RustSec
      vulnerability scan are attached to the release record.

## 4. Administrator Windows VM matrix

Complete on clean Windows 10 22H2 x64 and Windows 11 x64 VMs with a standard
user account. Run `tools\verify-installer-admin.ps1 -RequireSignature` from
an elevated interactive PowerShell session and attach its output:

- [ ] Fresh install as administrator; service is registered, starts, and runs
      with the expected recovery settings.
- [ ] `agent.json` is created from the packaged default template and its DACL
      grants access only to SYSTEM and Administrators without blocking atomic
      updates.
- [ ] `agent-status.json` is present and contains no password or DPAPI blob.
- [ ] Standard user can read logs and `agent-status.json` but cannot read or
      modify `agent.json`.
- [ ] The UI shows the correct enabled/name/listen state from the status
      snapshot, and saving without retyping the password preserves it.
- [ ] UI elevation updates `agent.json`; the replacement file retains the
      protected DACL.
- [ ] Portable mode without the service can read its owner-only config and its
      worker starts successfully.
- [ ] Enabling the Agent starts the session worker in the active console session.
- [ ] TCP 47810 and UDP 47811-47812 firewall rules exist only for
      domain/private profiles and the installed executable.
- [ ] Re-running the installer performs a clean upgrade while preserving the
      existing Agent configuration.
- [ ] Installer refuses to continue if the UI/worker is still running.
- [ ] Uninstall stops/removes the service and firewall rules, removes binaries,
      shortcuts, registry entries, Agent configuration and logs.
- [ ] Event Viewer and HiveControl logs contain no unexpected service, token,
      firewall or UAC errors.

## 5. Multi-machine acceptance

- [ ] Nine real Agents connect concurrently with 1/4/9 layouts.
- [ ] Mixed Wi-Fi 6 and Ethernet runs meet the documented latency targets
      (`<30 ms`, `p95 <= 50 ms`) or release notes state the measured limits.
- [ ] Long-run stability/soak test passes without leaks, stuck keys, stalled
      streams or controller-lease leaks.
- [ ] Disconnect, sleep/resume, network loss, pause and force-takeover release
      all held input reliably.
- [ ] KM04 firmware 1.0.0.8 side-button/horizontal-wheel limitations are listed
      in release notes, or tested against a supported firmware.

## 6. Legal and distribution sign-off

- [ ] Project license is present and approved for the intended distribution.
- [ ] KM04 redistribution authorization and scope are recorded.
- [ ] Third-party dependency notices and SBOM are complete.
- [ ] Signing certificate ownership and revocation/rotation process are defined.
