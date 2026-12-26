# rusty-directories

Rusty Directories is a standalone desktop disk-usage explorer. It scans a
directory off the UI thread, then presents its hierarchy, file extensions, and
size distribution without modifying files.

## Build and run

Install a Rust toolchain with Cargo, then run:

```sh
cargo run -p rusty-directories-app
```

To copy just the files needed to build the app natively on Windows from WSL2,
run this from the repository root:

```sh
./scripts/copy-windows-source.sh /mnt/c/Users/<WindowsUser>/Documents
```

This creates `rusty-directories` in Documents with the Cargo manifests,
lockfile, and app/dependency source code. On Windows, install Rust with the
MSVC toolchain and Visual Studio C++ Build Tools, then build from PowerShell:

```powershell
cd "$HOME\Documents\rusty-directories"
cargo build --release -p rusty-directories-app
```

The executable will be at
`target\release\rusty-directories-app.exe`.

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

## Exploring scan results

Choose **Choose folder…** to set the scan path; choosing a folder does not start
the scan. The path can also be entered directly. While scanning, the status
area shows progress and recoverable errors, and **Cancel** discards partial
results.

The result table's search matches entry names or full paths without changing
the extension legend or treemap. Search composes with the active result filter.
Use the table's sort controls to order by name, logical size, physical size, or
file count in either direction; equal values are ordered by full path. Double
click a directory in the treemap to zoom in, then use the clickable breadcrumbs,
**Up**, or **Root** to navigate the scope.

## Size reporting

Logical sizes are read from filesystem metadata. On Windows, physical sizes use
the best-effort allocation size reported by the filesystem and may fall back to
logical sizes when that probe is unavailable. On non-Windows platforms, physical
sizes currently fall back to logical sizes. Sparse and cloud-placeholder flags
are best-effort Windows metadata probes; name-derived development-cache and
`.vhdx` flags are portable.

## Scanner benchmarks

Run the release-mode benchmark with a repeat count (default is three):

```sh
cargo run --release -p rusty-directories-core --example scan-benchmark -- many-small 5
cargo run --release -p rusty-directories-core --example scan-benchmark -- deep-tree 5
cargo run --release -p rusty-directories-core --example scan-benchmark -- mixed-size 5
```

The profiles create deterministic temporary trees containing 12,000 small
files, a 96-level tree, or 512 mixed-size files. The report includes total scan
duration, entries per second, traversal and result-tree-build durations, peak
process RSS, entry/error counts, a result fingerprint, OS/architecture, Rust
version, and Git revision/dirty state. Peak RSS uses the host OS process high
water mark. Run all profiles on an otherwise idle machine, keep the command
output as the baseline before changing scanner internals, and compare medians
from repeated runs on the same host and toolchain. The fingerprint is
root-path-independent and should match between baseline and optimized runs.

On Linux x86_64 with rustc 1.100.1 (Git revision `ab15a3a`; the benchmark
harness and timing instrumentation were uncommitted), five repeated scans gave
these median baseline-to-optimized results:

| Profile | Duration | Entries/second | Traversal | Tree build | Peak RSS |
| --- | ---: | ---: | ---: | ---: | ---: |
| Many small | 60.09 → 35.35 ms | 199,712 → 339,505 | 49.12 → 23.85 ms | 11.07 → 11.41 ms | 11.2 → 9.5 MiB |
| Deep tree | 5.89 → 4.38 ms | 32,775 → 44,073 | 5.56 → 4.05 ms | 0.26 → 0.26 ms | 4.0 → 3.9 MiB |
| Mixed size | 2.60 → 2.48 ms | 203,650 → 213,645 | 1.79 → 1.61 ms | 0.73 → 0.80 ms | 3.8 → 3.9 MiB |

The measured improvement came from avoiding repeated metadata probes during
traversal; the result-tree construction time was effectively unchanged. These
host-specific measurements are evidence for the optimization, not portable
performance thresholds.

## Large-result view validation

Run the opt-in 100,000-entry result-view benchmark with:

```sh
cargo test -p rusty-directories-app large_result_view_benchmark_100k -- --ignored --nocapture
```

The fixture creates 100,000 files across 32 extension types in 100 group
directories, each with 10 subdirectories, then reports fixture creation,
filesystem scanning, full view preparation, unchanged snapshot reuse, and
canvas hit-test timings separately. It verifies that every entry remains in
the table, all 100,000 files have individual tiles, directory regions are
retained, and sibling areas respect the one-half cap for two children and the
one-third cap for three or more children throughout the hierarchy. It also checks that focusing a group
lays out its complete child scope, exact byte labels are retained, unchanged
snapshots reuse cached rows and geometry, and viewport transforms reach every
file tile and directory header. Compare repeated runs on the same host and
toolchain; treat timings as measurements, not fixed performance thresholds.

For the interactive check, scan a similarly large directory in the app and
confirm the block count matches the eligible files. Double-click a directory
region or select a directory and choose **Focus directory** to inspect its
complete child hierarchy. Check that file tiles show exact byte counts and
hover details retain exact logical and physical byte totals. Increase the zoom
slider, drag the treemap to inspect other regions, and use **Fit** to restore
the whole focused scope; selection and hover should work at nested boundaries.
Resize the window and scroll a long extension legend independently, checking
that the treemap remains visible with usable space.
