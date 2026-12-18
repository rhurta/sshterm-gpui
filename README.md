# SSHTerm GPUI

A native SSH terminal for Windows, built with Rust and GPUI. The application includes
SSH and SFTP sessions, connection and folder management, jump hosts, port forwarding,
a terminal workspace with split panes, command broadcasting, scripts, highlighting,
and an encrypted credential vault.

This repository contains the GPUI application only. The Tauri application is maintained
separately in [rhurta/sshterm](https://github.com/rhurta/sshterm).

## Workspace

- `crates/sshterm-gpui` — native GPUI application and user interface.
- `crates/sshterm-core` — SSH/SFTP transports, connection storage, vault, tunnels,
  logging, configuration and shared application services.
- `crates/sshterm-terminal` — terminal rendering and terminal interaction.

The workspace is managed from the root `Cargo.toml` and uses the committed
`Cargo.lock`.

## Requirements

- Rust stable (edition 2024).
- Windows 11 and the MSVC build tools for the supported Windows desktop build.
- The platform dependencies required by GPUI and its native windowing stack.

## Build and run

From the repository root:

```powershell
cargo run -p sshterm-gpui
```

Build an optimized executable:

```powershell
cargo build --workspace --locked --release
```

The Windows executable is written to:

```
target/release/sshterm-gpui.exe
```

## Validation

Run the workspace checks from the repository root:

```powershell
cargo fmt --all -- --check
cargo test --workspace --locked
cargo build --workspace --locked --release
```

GitHub Actions runs the same Rust formatting, test and release-build checks on
Windows. Successful runs publish the `sshterm-gpui-windows-x64` executable artifact.

## Configuration and data

The application stores its runtime data beside the executable, under its `config/`
and `logs/` directories. The vault contains encrypted connection credentials;
debug logs should be treated as sensitive when verbose input diagnostics are enabled.

See [ROADMAP.md](ROADMAP.md) and the files under [docs/](docs/) for implementation
status, architecture notes and manual verification procedures.
