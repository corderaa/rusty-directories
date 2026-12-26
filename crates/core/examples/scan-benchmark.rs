use rusty_directories_core::{scan_path_with_timings, NodeKind, ScanEvent};
use std::collections::hash_map::DefaultHasher;
use std::env;
use std::error::Error;
use std::fs::{self, File};
use std::hash::{Hash, Hasher};
use std::io::{self, Write};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args().skip(1);
    let profile = args.next().unwrap_or_else(|| "many-small".to_owned());
    let iterations = args
        .next()
        .map(|value| value.parse::<usize>())
        .transpose()?
        .unwrap_or(3);
    if iterations == 0 {
        return Err("iterations must be at least one".into());
    }

    let fixture = create_fixture(&profile)?;
    let rustc = command_output("rustc", &["--version"])?;
    let revision = command_output("git", &["rev-parse", "--short", "HEAD"])?;
    let dirty = !command_output("git", &["status", "--porcelain", "--untracked-files=all"])?
        .trim()
        .is_empty();
    println!("profile={profile}");
    println!("root={}", fixture.path().display());
    println!("os={} arch={}", env::consts::OS, env::consts::ARCH);
    println!("rustc={rustc}");
    println!("source_revision={revision} dirty={dirty}");

    for iteration in 1..=iterations {
        let (sender, receiver) = mpsc::sync_channel(64);
        let event_drain = thread::spawn(move || receiver.into_iter().collect::<Vec<_>>());
        let started = Instant::now();
        let result = scan_path_with_timings(fixture.path(), &AtomicBool::new(false), &sender);
        drop(sender);
        let events = event_drain
            .join()
            .map_err(|_| io::Error::other("scan event drain thread panicked"))?;
        let elapsed = started.elapsed();
        let (tree, timings) = result?;
        let entries = tree.nodes().len() as u64;
        let throughput = entries as f64 / elapsed.as_secs_f64();
        let peak_rss = peak_rss_kib()?;
        let fingerprint = result_fingerprint(&tree);
        let terminal = events.iter().find(|event| {
            matches!(
                event,
                ScanEvent::Finished { .. } | ScanEvent::Cancelled | ScanEvent::Failed { .. }
            )
        });
        if !matches!(terminal, Some(ScanEvent::Finished { .. })) {
            return Err(format!("scan did not finish successfully: {terminal:?}").into());
        }
        println!(
            "iteration={iteration} entries={entries} duration_ms={} entries_per_second={throughput:.1} traversal_ms={} tree_build_ms={} peak_rss_mib={:.1} errors={} fingerprint={fingerprint:016x}",
            elapsed.as_secs_f64() * 1_000.0,
            timings.traversal.as_secs_f64() * 1_000.0,
            timings.tree_build.as_secs_f64() * 1_000.0,
            peak_rss as f64 / 1024.0,
            tree.error_count()
        );
    }
    Ok(())
}

fn result_fingerprint(tree: &rusty_directories_core::ArenaTree) -> u64 {
    let mut hasher = DefaultHasher::new();
    let root = tree
        .path(tree.root())
        .expect("scan result root has a filesystem path");
    for node in tree.nodes() {
        let path = tree
            .path(node.id())
            .expect("scan result node has a filesystem path");
        path.strip_prefix(&root).unwrap_or(&path).hash(&mut hasher);
        match node.kind() {
            NodeKind::Directory => 0_u8,
            NodeKind::File => 1_u8,
            NodeKind::Link => 2_u8,
        }
        .hash(&mut hasher);
        let flags = node.flags();
        flags.sparse.hash(&mut hasher);
        flags.cloud_placeholder.hash(&mut hasher);
        flags.wsl_virtual_disk.hash(&mut hasher);
        flags.dev_cache.hash(&mut hasher);
        node.logical_size().hash(&mut hasher);
        node.physical_size().hash(&mut hasher);
        node.file_count().hash(&mut hasher);
    }
    tree.error_count().hash(&mut hasher);
    hasher.finish()
}

fn create_fixture(profile: &str) -> io::Result<tempfile::TempDir> {
    let fixture = tempfile::tempdir()?;
    match profile {
        "many-small" => {
            for index in 0..12_000 {
                fs::write(
                    fixture.path().join(format!("file-{index:05}.txt")),
                    b"small deterministic fixture\n",
                )?;
            }
        }
        "deep-tree" => {
            let mut current = fixture.path().to_path_buf();
            for _ in 0..96 {
                current.push("d");
                fs::create_dir(&current)?;
                fs::write(current.join("f.bin"), b"deep fixture")?;
            }
        }
        "mixed-size" => {
            for index in 0..512 {
                let directory = fixture.path().join(format!("group-{:02}", index % 16));
                fs::create_dir_all(&directory)?;
                let size = 1_024 + (index % 128) * 2_048;
                let path = directory.join(format!("file-{index:04}.dat"));
                let mut file = File::create(path)?;
                file.write_all(&vec![(index % 251) as u8; size])?;
            }
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "profile must be many-small, deep-tree, or mixed-size",
            ));
        }
    }
    Ok(fixture)
}

fn command_output(program: &str, args: &[&str]) -> io::Result<String> {
    let output = Command::new(program).args(args).output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "{program} exited with status {}",
            output.status
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[cfg(target_os = "linux")]
fn peak_rss_kib() -> io::Result<u64> {
    let status = fs::read_to_string("/proc/self/status")?;
    let high_water_mark = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .ok_or_else(|| io::Error::other("VmHWM is unavailable in /proc/self/status"))?;
    high_water_mark
        .split_whitespace()
        .next()
        .ok_or_else(|| io::Error::other("VmHWM has no value"))?
        .parse()
        .map_err(io::Error::other)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn peak_rss_kib() -> io::Result<u64> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    let result = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    let max_rss = unsafe { usage.assume_init() }.ru_maxrss as u64;
    #[cfg(target_os = "macos")]
    {
        Ok(max_rss.div_ceil(1024))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(max_rss)
    }
}

#[cfg(windows)]
fn peak_rss_kib() -> io::Result<u64> {
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let mut counters = std::mem::MaybeUninit::<PROCESS_MEMORY_COUNTERS>::zeroed();
    let result = unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            counters.as_mut_ptr(),
            std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        )
    };
    if result == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { counters.assume_init() }.PeakWorkingSetSize as u64 / 1024)
}

#[cfg(not(any(unix, windows)))]
fn peak_rss_kib() -> io::Result<u64> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "peak process memory is unsupported on this platform",
    ))
}
