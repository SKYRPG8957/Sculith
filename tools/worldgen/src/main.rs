//! Developer-only, synchronous check. The server has no dependency on this binary.
mod fixtures;
mod vulkan;

use std::{
    env,
    error::Error,
    fs::File,
    io::{self, Write},
    process::{Command, ExitCode},
    time::Instant,
};

use serde_json::{Value, json};
use vulkan::Vulkan;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

// Compile the repository shader and verify its ABI on each run. Never consume
// arbitrary SPIR-V supplied on the command line or reuse an old artifact.
fn shader() -> Result<Vec<u32>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("density.spv");
    let status = Command::new("python3")
        .arg("-I")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/compile_density_shader.py"
        ))
        .arg(&path)
        .stdout(std::process::Stdio::null())
        .status()?;
    if !status.success() {
        return Err("density shader compilation or verification failed".into());
    }
    let mut file = File::open(path)?;
    if file.metadata()?.len() > 64 * 1024 {
        return Err("density shader exceeds 64 KiB".into());
    }
    Ok(ash::util::read_spv(&mut file)?)
}

fn run() -> Result<Value> {
    const REPEAT_ERROR: &str = "--repeat requires a count in 1..=100";
    let mut args = env::args_os().skip(1);
    let mut software = false;
    let mut repetitions = None;
    while let Some(arg) = args.next() {
        if arg == "--software" && !software {
            software = true;
        } else if arg == "--repeat" && repetitions.is_none() {
            repetitions = Some(
                args.next()
                    .and_then(|value| value.to_str()?.parse::<usize>().ok())
                    .filter(|count| (1..=100).contains(count))
                    .ok_or(REPEAT_ERROR)?,
            );
        } else {
            return Err("usage: sculith-density-probe [--software] [--repeat 1..=100]".into());
        }
    }
    let repetitions = repetitions.unwrap_or(1);
    let mut adapter = Vulkan::open(software)?;
    adapter.prepare(&shader()?)?;
    let mut samples = 0;
    let mut details = Vec::new();
    for window in fixtures::windows() {
        let window = window?;
        let mut times = Vec::with_capacity(repetitions);
        for iteration in 1..=repetitions {
            let started = Instant::now();
            adapter
                .probe(&window.batch, &window.cpu)
                .map_err(|error| format!("{} run {iteration}: {error:?}", window.label))?;
            times.push(started.elapsed().as_secs_f64() * 1000.0);
        }
        let first_ms = times[0];
        let warm = &mut times[1..];
        warm.sort_unstable_by(f64::total_cmp);
        let warm_p50_ms = if warm.is_empty() {
            None
        } else {
            Some(warm[(warm.len() - 1) / 2])
        };
        details.push(json!({
            "window": window.label,
            "samples_per_run": window.cpu.len(),
            "first_dispatch_wall_ms": first_ms,
            "repeat_dispatch_wall_p50_ms": warm_p50_ms,
            "repeat_dispatch_wall_max_ms": warm.last(),
        }));
        samples += window.cpu.len() * repetitions;
    }
    Ok(json!({
        "status": "match",
        "authority": "cpu",
        "device_type": adapter.kind,
        "device_name": adapter.name,
        "driver_version": adapter.driver_version,
        "windows": details.len(),
        "repetitions": repetitions,
        "timing_scope": "dispatch wall time: buffers, submission, wait, readback, CPU comparison",
        "window_timings": details,
        "samples": samples,
    }))
}

fn main() -> ExitCode {
    let (report, code) = match run() {
        Ok(report) => (report, ExitCode::SUCCESS),
        Err(error) => (
            json!({"status": "error", "authority": "cpu", "error": error.to_string()}),
            ExitCode::FAILURE,
        ),
    };
    let mut output = io::stdout().lock();
    if serde_json::to_writer(&mut output, &report).is_err() || writeln!(output).is_err() {
        return ExitCode::FAILURE;
    }
    code
}
