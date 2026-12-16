use std::process::Command;

use serde_json::Value;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn probe() -> Command {
    Command::new(env!("CARGO_BIN_EXE_sculith-density-probe"))
}

#[test]
fn no_driver_is_a_failed_probe_with_cpu_authority() -> TestResult {
    let empty = tempfile::tempdir()?;
    let missing = empty.path().join("missing.json");
    let output = probe()
        .env("VK_DRIVER_FILES", &missing)
        .env("VK_ICD_FILENAMES", &missing)
        .output()?;
    assert!(!output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(report["status"], "error");
    assert_eq!(report["authority"], "cpu");
    assert!(report["error"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(report.get("samples").is_none());
    Ok(())
}

#[test]
#[ignore = "requires a Vulkan loader with only a CPU ICD exposed, plus shaderc"]
fn software_vulkan_requires_opt_in_and_checks_every_window() -> TestResult {
    let rejected = probe().output()?;
    assert!(!rejected.status.success());
    let failure: Value = serde_json::from_slice(&rejected.stdout)?;
    assert_eq!(failure["status"], "error");
    assert_eq!(failure["authority"], "cpu");

    let output = probe().arg("--software").output()?;
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(report["status"], "match");
    assert_eq!(report["authority"], "cpu");
    assert_eq!(report["device_type"], "cpu");
    assert!(
        report["device_name"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
    assert_eq!(report["windows"], 6);
    assert_eq!(report["repetitions"], 1);
    let Some(windows) = report["window_timings"].as_array() else {
        return Err("expected per-window timings".into());
    };
    assert!(
        windows
            .iter()
            .all(|window| window["repeat_dispatch_wall_p50_ms"].is_null())
    );
    assert_eq!(
        report["samples"],
        2 * 16 * 384 * 16 + 16 * 512 * 16 + 5 * 7 * 6 + 8 * 8 * 8 + 1
    );
    let repeated = probe().args(["--software", "--repeat", "3"]).output()?;
    assert!(repeated.status.success(), "{repeated:?}");
    let repeated: Value = serde_json::from_slice(&repeated.stdout)?;
    assert_eq!(repeated["repetitions"], 3);
    assert_eq!(
        repeated["samples"].as_u64(),
        report["samples"].as_u64().map(|x| x * 3)
    );
    let Some(repeated_windows) = repeated["window_timings"].as_array() else {
        return Err("expected repeated per-window timings".into());
    };
    assert_eq!(repeated_windows.len(), 6);
    for window in repeated_windows {
        let median = window["repeat_dispatch_wall_p50_ms"].as_f64();
        let max = window["repeat_dispatch_wall_max_ms"].as_f64();
        assert!(
            median
                .zip(max)
                .is_some_and(|(median, max)| 0.0 <= median && median <= max)
        );
    }
    Ok(())
}

#[test]
fn repeat_limit_is_validated_before_opening_vulkan() -> TestResult {
    for value in ["0", "101", "invalid"] {
        let output = probe().args(["--repeat", value]).output()?;
        assert!(!output.status.success());
        let report: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(report["authority"], "cpu");
        assert!(
            report["error"]
                .as_str()
                .is_some_and(|s| s.contains("1..=100"))
        );
    }
    Ok(())
}
