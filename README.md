# rusty-directories

Rusty Directories is a standalone desktop disk-usage explorer. It scans a
directory off the UI thread, then presents its hierarchy, file extensions, and
size distribution without modifying files.

## Build and run

Install a Rust toolchain with Cargo, then run:

```sh
cargo run -p rusty-directories-app
```

For portable validation:

```sh
cargo test --workspace
cargo check --workspace
```

## Crates

- `rusty-directories-core` (`crates/core`) contains the portable scanner,
  arena-backed analysis result, aggregation, flags, and scan event protocol.
- `rusty-directories-treemap` (`crates/treemap`) contains the pure squarified
  weighted-rectangle layout.
- `rusty-directories-app` (`crates/app`) is the eframe/egui desktop interface.

## Size reporting

Logical sizes are read from filesystem metadata. On Windows, physical sizes use
the best-effort allocation size reported by the filesystem and may fall back to
logical sizes when that probe is unavailable. On non-Windows platforms, physical
sizes currently fall back to logical sizes. Sparse and cloud-placeholder flags
are best-effort Windows metadata probes; name-derived development-cache and
`.vhdx` flags are portable.
