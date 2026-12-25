# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.0](https://github.com/cargo-bins/jobslot/compare/v0.3.0...v0.4.0) - 2026-12-25

### Added

- end a blocked read on macOS and the BSDs when its future is dropped ([#114](https://github.com/cargo-bins/jobslot/pull/114))
- `AsyncAcquireClient` on Windows ([#113](https://github.com/cargo-bins/jobslot/pull/113))
- [**breaking**] always use a fifo on unix, and let any number of tasks wait for tokens ([#110](https://github.com/cargo-bins/jobslot/pull/110))

### Other

- use one macOS runner instead of eight ([#111](https://github.com/cargo-bins/jobslot/pull/111))

## [0.3.0](https://github.com/cargo-bins/jobslot/compare/v0.2.26...v0.3.0) - 2026-12-19

### Added

- [**breaking**] replace configure_and_run with Client::configure + JobserverConfig, port upstream jobserver-rs fixes ([#108](https://github.com/cargo-bins/jobslot/pull/108))

## [0.2.26](https://github.com/cargo-bins/jobslot/compare/v0.2.25...v0.2.26) - 2026-12-16

### Fixed

- build docs on docs.rs with current nightly ([#104](https://github.com/cargo-bins/jobslot/pull/104))

## [0.2.25](https://github.com/cargo-bins/jobslot/compare/v0.2.24...v0.2.25) - 2026-12-04

### Other

- skip duplicate push runs and cancel superseded PR runs ([#103](https://github.com/cargo-bins/jobslot/pull/103))
- Update windows-sys requirement from 0.61.0 to 0.101.0 ([#102](https://github.com/cargo-bins/jobslot/pull/102))
- Bump actions/cache from 5 to 6 ([#101](https://github.com/cargo-bins/jobslot/pull/101))
- Bump actions/checkout from 6 to 7 ([#99](https://github.com/cargo-bins/jobslot/pull/99))
- Fix CHANGELOG.md format

## [0.2.24](https://github.com/cargo-bins/jobslot/compare/v0.2.23...v0.2.24) - 2026-02-02

### Other

- Update getrandom requirement from 0.3.0 to 0.4.0 ([#94](https://github.com/cargo-bins/jobslot/pull/94))
- Bump msrv to 1.85 ([#95](https://github.com/cargo-bins/jobslot/pull/95))
- Bump actions/cache from 4 to 5 ([#92](https://github.com/cargo-bins/jobslot/pull/92))
- Bump actions/checkout from 5 to 6 ([#90](https://github.com/cargo-bins/jobslot/pull/90))

## [0.2.23](https://github.com/cargo-bins/jobslot/compare/v0.2.22...v0.2.23) - 2025-09-05

### Other

- Update windows-sys requirement from 0.60.1 to 0.61.0 ([#88](https://github.com/cargo-bins/jobslot/pull/88))
- Bump msrv to 1.71 ([#89](https://github.com/cargo-bins/jobslot/pull/89))
- Bump actions/checkout from 4 to 5 ([#85](https://github.com/cargo-bins/jobslot/pull/85))

## [0.2.22](https://github.com/cargo-bins/jobslot/compare/v0.2.21...v0.2.22) - 2025-06-21

### Fixed

- insert `fifo:` in `--jobserver-auth=fifo:/PATH` ([#83](https://github.com/cargo-bins/jobslot/pull/83))

## [0.2.21](https://github.com/cargo-bins/jobslot/compare/v0.2.20...v0.2.21) - 2025-06-12

### Other

- Update windows-sys requirement from 0.59.0 to 0.60.1 ([#81](https://github.com/cargo-bins/jobslot/pull/81))

## [0.2.20](https://github.com/cargo-bins/jobslot/compare/v0.2.19...v0.2.20) - 2025-01-27

### Other

- Update getrandom requirement from 0.2.7 to 0.3.0 ([#78](https://github.com/cargo-bins/jobslot/pull/78))
- Fix wasm testing (#79)

## [0.2.19](https://github.com/cargo-bins/jobslot/compare/v0.2.18...v0.2.19) - 2024-07-31

### Other
- Update windows-sys requirement from 0.52.0 to 0.59.0 ([#76](https://github.com/cargo-bins/jobslot/pull/76))

## [0.2.18](https://github.com/cargo-bins/jobslot/compare/v0.2.17...v0.2.18) - 2024-07-05

### Other
- Rm `pre_exec` call on `Command` ([#75](https://github.com/cargo-bins/jobslot/pull/75))
- Remove code that should be replaced. ([#74](https://github.com/cargo-bins/jobslot/pull/74))
- Fix `Client::configure*` on unix ([#72](https://github.com/cargo-bins/jobslot/pull/72))
- Use release-plz in publish.yml ([#70](https://github.com/cargo-bins/jobslot/pull/70))
