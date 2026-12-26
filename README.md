# rust-eav-arc

The [EAV ARC board](https://github.com/alexraddas/eav-arc): audio from UniFi EAV-Bridges to eight amplifiers over HDMI ARC.

A [HomeControl](https://github.com/alexraddas) device driver in Rust, published so it can be reused as a starting point in other projects. It implements the `Driver` trait from [rust-driver-sdk](https://github.com/alexraddas/rust-driver-sdk) and has no dependency on the rest of HomeControl.

## What it does

The board looks like an audio matrix (`avswitch`): any bridge channel to any of its eight outputs. It talks to the board's [HTTP API](https://github.com/alexraddas/eav-arc/blob/main/02_firmware_8port_CURRENT/firmware/API.md), which needs firmware 0.3 or later.

- **Switching** is checked: a command fails if the board doesn't report the new channel.
- **Volume and mute** go to the amp over HDMI-CEC. CEC has volume keys, not levels, so the driver presses until it is as close as the amp's steps allow (2 points on a Sonos Amp). A big change takes a few seconds, and a newer request replaces one still under way.
- **After a restart** the board is back on its saved channels. The driver puts back the ones that were switched from here. It never saves them on the board, because saving mutes every output for a moment.
- `ON` and `OFF` do nothing: the board is always on.

## Interface

- Driver id: `eav-arc` (device: one instance per board, commands are addressed by binding id)
- Settings read (`ctx.prop`): `Host`, `Port` (80), `Poll Interval (ms)` (2000)
- Inputs: 1000 + bridge channel, up to 1999; 1000 is off. Outputs: 2001 to 2008
- Commands handled: `SET_INPUT {INPUT, OUTPUT}`, `SET_VOLUME_LEVEL {LEVEL, OUTPUT}`, `MUTE_ON {OUTPUT}`, `MUTE_OFF {OUTPUT}`, `ON`, `OFF`. Volume and mute can leave out `OUTPUT` when only one amp is connected
- State, each by output: `routes`, `streaming`, `amps` (`connected`, or `playing` once ARC is on), `volumes`, `mutes`. With one amp connected, also `volume` and `mute`
- Events: `INPUT_OUTPUT_CHANGED`, `VOLUME_LEVEL_CHANGED`, `MUTE_CHANGED`

## Using it in your own program

```toml
[dependencies]
rust-eav-arc = { git = "https://github.com/alexraddas/rust-eav-arc" }
hc-driver-sdk = { git = "https://github.com/alexraddas/rust-driver-sdk", tag = "v0.1.0" }
tokio = { version = "1", features = ["full"] }
```

`examples/control.rs` is a small program that uses it:

```sh
cargo run --example control -- BOARD_ADDRESS                    # show what the board reports
cargo run --example control -- BOARD_ADDRESS SET_INPUT INPUT=1003 OUTPUT=2001
```

See the [rust-driver-sdk README](https://github.com/alexraddas/rust-driver-sdk#readme) for the message format and the `Ctx` API.

## Development

```sh
cargo test
cargo clippy --all-targets -- -D warnings
```

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.
