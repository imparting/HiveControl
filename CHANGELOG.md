# Changelog

## Unreleased

### Fixed

- Preserve the expected video frame id while waiting through the normal gap
  between frames. The previous 2 ms poll cleared it after a keyframe, causing
  all subsequent prediction frames to be ignored until another keyframe.
- Display installed Agent state to standard-user UIs through a non-secret
  `agent-status.json` snapshot, and preserve the existing protected password
  when saving settings without retyping it.
- Validate the Agent configuration before starting a session worker and fail
  closed on undecodable secrets.

### Security

- Protect installed `agent.json` with a SYSTEM/Administrators-only DACL and
  apply it before the atomic rename. Portable configurations grant access only
  to the owning user, SYSTEM and Administrators.
- Protect elevated Agent update requests at rest and keep passwords out of the
  status snapshot.
- Harden installer command error handling, running-process checks, service
  removal, firewall registration and uninstall data cleanup.

### Release engineering

- Embed Cargo-derived version metadata in the application and installer.
- Package default Agent configuration and status templates in the NSIS
  installer and verify their permissions.
- Add target-aware release packaging, artifact validation, SHA-256 manifests,
  optional Authenticode signing hooks, Windows CI and a release checklist.
- Add RustSec dependency audit to CI and document the remaining external
  go/no-go gates in `RELEASE_CHECKLIST.md`.
- Add an automated administrator VM acceptance script and a signed release
  workflow with annotated-tag/version validation, Authenticode verification and
  draft GitHub Release creation.
- Generate a target-filtered third-party license inventory and CycloneDX 1.5
  SBOM for each packaged release.
