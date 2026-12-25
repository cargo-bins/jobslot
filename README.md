# jobslot

An implementation of the GNU make jobserver for Rust

[![CI](https://github.com/cargo-bins/jobslot/actions/workflows/main.yml/badge.svg)](https://github.com/cargo-bins/jobslot/actions/workflows/main.yml)


[![Crates.io](https://img.shields.io/crates/v/jobslot)](https://crates.io/crates/jobslot)

[Documentation](https://docs.rs/jobslot)

## Differences from `jobserver`

 - `Client::new_with_fifo` creates a named pipe, and `JobserverConfig` says which environment variables to set
   and how to pass a named pipe
 - Works with `tokio::process::Command` or any other type that implements `jobslot::Command`
 - `AsyncAcquireClient` waits for a token without blocking the thread
 - `TryAcquireClient` and `AsyncAcquireClient` replace the helper thread, which needs a signal handler on unix

## Usage

```sh
cargo add jobslot
```

# License

This project is licensed under either of

 * Apache License, Version 2.0, ([LICENSE-APACHE](LICENSE-APACHE) or
   http://www.apache.org/licenses/LICENSE-2.0)
 * MIT license ([LICENSE-MIT](LICENSE-MIT) or
   http://opensource.org/licenses/MIT)

at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in jobslot by you, as defined in the Apache-2.0 license, shall be
dual licensed as above, without any additional terms or conditions.
