//! `cargo xtask record-device <out dir> ios <udid> <test...>` and
//! `cargo xtask record-device <out dir> android <adb> <test...>`: runs each
//! demo-app UI test alone while the simulator or emulator screen is
//! recorded, one video per test, named `slug(test name)`. Writes one
//! result row per test to $E2E_RESULTS when it is set. Exits 1 when any
//! test failed. A recorder that fails never stops a test: the test runs
//! unrecorded and its video is missing from the index.
//!
//! iOS: `xcrun simctl io <udid> recordVideo` runs during
//! `xcodebuild test-without-building -only-testing:<test>`, stopped with
//! SIGINT so it finishes the file. Android: the emulator console recorder
//! (`adb emu screenrecord start|stop`) runs during
//! `gradlew :e2e:connectedAndroidTest` filtered to the one test method.

use super::record::slug;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

const MAX_TESTS: usize = 64;
const SETTLE: Duration = Duration::from_secs(2);

/// Runs the command. Input: out dir, platform, device handle, tests.
/// Output: 0 when every test passed, else 1.
pub fn main(args: &[String]) -> Result<u8, String> {
    let usage = "usage: record-device <out dir> ios <udid>|android <adb> <test...>";
    let [out, platform, device, tests @ ..] = args else {
        return Err(usage.to_string());
    };
    if tests.is_empty() || tests.len() > MAX_TESTS {
        return Err(usage.to_string());
    }
    let out = PathBuf::from(out);
    std::fs::create_dir_all(&out).map_err(|e| format!("record-device: {}: {e}", out.display()))?;
    let mut failed = 0u8;
    for test in tests {
        let started = Instant::now();
        let passed = match platform.as_str() {
            "ios" => ios(&out, device, test)?,
            "android" => android(&out, device, test)?,
            _ => return Err(usage.to_string()),
        };
        if !passed {
            failed = 1;
            eprintln!("FAIL device test {test}");
        }
        row(platform, test, passed, started.elapsed());
    }
    Ok(failed)
}

/// Runs one iOS UI test while the simulator records. Input: out dir,
/// simulator udid, test id `Target/Class/method`. Output: whether it passed.
fn ios(out: &Path, udid: &str, test: &str) -> Result<bool, String> {
    let video = out.join(format!("{}.mov", slug(test)));
    let recorder = Command::new("xcrun")
        .args([
            "simctl",
            "io",
            udid,
            "recordVideo",
            "--codec=h264",
            "--force",
        ])
        .arg(&video)
        .spawn();
    if let Err(e) = &recorder {
        eprintln!(
            "record-device: simctl recordVideo failed for {test}, running it unrecorded: {e}"
        );
    }
    std::thread::sleep(SETTLE);
    let passed = Command::new("xcodebuild")
        .args([
            "test-without-building",
            "-project",
            "examples/ios/TroupekitDemo.xcodeproj",
        ])
        .args([
            "-scheme",
            "TroupekitDemo",
            "-derivedDataPath",
            "build/ios-demo",
        ])
        .arg("-destination")
        .arg(format!("id={udid}"))
        .arg(format!("-only-testing:{test}"))
        .arg("-resultBundlePath")
        .arg(out.join(format!("{}.xcresult", slug(test))))
        .status()
        .map_err(|e| format!("record-device: xcodebuild: {e}"))?
        .success();
    if let Ok(recorder) = recorder {
        if let Err(e) = stop_with_sigint(recorder) {
            eprintln!("{e}");
        }
    }
    Ok(passed)
}

/// Sends SIGINT to a recorder and waits for it to write its file.
/// Input: the recorder process. Output: Ok once it exited.
fn stop_with_sigint(mut recorder: Child) -> Result<(), String> {
    let sent = Command::new("kill")
        .args(["-INT", &recorder.id().to_string()])
        .status()
        .map_err(|e| format!("record-device: kill -INT: {e}"))?;
    if !sent.success() {
        return Err("record-device: could not stop the recorder".into());
    }
    recorder
        .wait()
        .map_err(|e| format!("record-device: recorder: {e}"))?;
    Ok(())
}

/// Runs one Android UI test while the emulator records. Input: out dir,
/// adb path, test id `package.Class#method`. Output: whether it passed.
fn android(out: &Path, adb: &str, test: &str) -> Result<bool, String> {
    let video = out.join(format!("{}.webm", slug(test)));
    let video = std::path::absolute(&video).map_err(|e| format!("record-device: {e}"))?;
    let start = Command::new(adb)
        .args(["emu", "screenrecord", "start"])
        .arg(&video)
        .status()
        .is_ok_and(|s| s.success());
    if !start {
        eprintln!("record-device: the emulator refused to record {test}, running it unrecorded");
    }
    let passed = Command::new("../../bindings/kotlin/gradlew")
        .current_dir("examples/android")
        .args(["--no-daemon", ":e2e:connectedAndroidTest"])
        .arg(format!(
            "-Pandroid.testInstrumentationRunnerArguments.class={test}"
        ))
        .status()
        .map_err(|e| format!("record-device: gradlew: {e}"))?
        .success();
    if start {
        let stop = Command::new(adb)
            .args(["emu", "screenrecord", "stop"])
            .status()
            .is_ok_and(|s| s.success());
        if !stop {
            eprintln!("record-device: the emulator did not stop recording {test}");
        }
    }
    Ok(passed)
}

/// Appends one result row for a device test to $E2E_RESULTS, when set.
/// Input: platform, test id, outcome, duration. Output: none.
fn row(platform: &str, test: &str, passed: bool, took: Duration) {
    let Ok(path) = std::env::var("E2E_RESULTS") else {
        return;
    };
    let source = match platform {
        "ios" => "examples/ios/TroupekitDemoUITests/KillResumeTests.swift",
        _ => "examples/android/e2e/src/main/kotlin/dev/troupekit/demo/e2e/KillResumeTest.kt",
    };
    let line = serde_json::json!({
        "feature": format!("device.{platform}"),
        "test": test,
        "source": source,
        "mode": "device",
        "status": if passed { "pass" } else { "fail" },
        "duration_ms": took.as_millis() as u64,
        "cost_usd_micros": null,
    });
    use std::io::Write;
    let written = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut f| writeln!(f, "{line}"));
    assert!(written.is_ok(), "write the device result row to {path}");
}
