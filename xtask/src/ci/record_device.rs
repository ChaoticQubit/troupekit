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
//!
//! A test listed in `KEY_SCREEN` opens the app's key screen, so it runs
//! with no screen video and no result bundle: a published recording never
//! shows a settings or key screen. Its row still lands in the results.

use super::record::slug;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

const MAX_TESTS: usize = 64;
/// The device tests that open the cloud API key screen.
pub const KEY_SCREEN: [&str; 2] = [
    "TroupekitDemoUITests/KillResumeTests/test_ios_key_changed_mid_run_rebuilds_next_call",
    "dev.troupekit.demo.e2e.KillResumeTest#android_key_changed_mid_run_rebuilds_next_call",
];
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
        let video = !KEY_SCREEN.contains(&test.as_str());
        if !video {
            eprintln!(
                "record-device: {test} opens the key screen, so it runs with no screen video"
            );
        }
        let passed = match platform.as_str() {
            "ios" => ios(&out, device, test, video)?,
            "android" => android(&out, device, test, video)?,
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

/// Runs one iOS UI test while the simulator records, or unrecorded with
/// no result bundle when `video` is false. Input: out dir, simulator
/// udid, test id `Target/Class/method`, video. Output: whether it passed.
fn ios(out: &Path, udid: &str, test: &str, video: bool) -> Result<bool, String> {
    if !video {
        return xcodebuild(udid, test, None);
    }
    let file = out.join(format!("{}.mov", slug(test)));
    let recorder = Command::new("xcrun")
        .args([
            "simctl",
            "io",
            udid,
            "recordVideo",
            "--codec=h264",
            "--force",
        ])
        .arg(&file)
        .spawn();
    if let Err(e) = &recorder {
        eprintln!(
            "record-device: simctl recordVideo failed for {test}, running it unrecorded: {e}"
        );
    }
    std::thread::sleep(SETTLE);
    let passed = xcodebuild(
        udid,
        test,
        Some(&out.join(format!("{}.xcresult", slug(test)))),
    );
    if let Ok(recorder) = recorder {
        if let Err(e) = stop_with_sigint(recorder) {
            eprintln!("{e}");
        }
    }
    passed
}

/// Runs one iOS UI test. Input: simulator udid, test id and the result
/// bundle path, if one is kept. Output: whether it passed.
fn xcodebuild(udid: &str, test: &str, bundle: Option<&Path>) -> Result<bool, String> {
    let mut cmd = Command::new("xcodebuild");
    cmd.args([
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
    .arg(format!("-only-testing:{test}"));
    if let Some(bundle) = bundle {
        cmd.arg("-resultBundlePath").arg(bundle);
    }
    Ok(cmd
        .status()
        .map_err(|e| format!("record-device: xcodebuild: {e}"))?
        .success())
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

/// Runs one Android UI test while the emulator records, or unrecorded
/// when `video` is false. Input: out dir, adb path, test id
/// `package.Class#method`, video. Output: whether it passed.
fn android(out: &Path, adb: &str, test: &str, video: bool) -> Result<bool, String> {
    let file = out.join(format!("{}.webm", slug(test)));
    let file = std::path::absolute(&file).map_err(|e| format!("record-device: {e}"))?;
    let start = video
        && Command::new(adb)
            .args(["emu", "screenrecord", "start"])
            .arg(&file)
            .status()
            .is_ok_and(|s| s.success());
    if video && !start {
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

#[cfg(test)]
mod tests {
    use super::*;
    use regex::Regex;

    /// The test functions in a UI test source whose body holds a marker.
    /// Input: the source and the marker. Output: the function names.
    fn opening(source: &str, marker: &str) -> Vec<String> {
        let starts = Regex::new(r"(?m)^\s*(?:fun|func) (\w+)\(").expect("regex");
        let found: Vec<(usize, String)> = starts
            .captures_iter(source)
            .filter_map(|c| Some((c.get(0)?.start(), c.get(1)?.as_str().to_string())))
            .collect();
        found
            .iter()
            .enumerate()
            .filter(|(i, (at, _))| {
                let end = found.get(i + 1).map_or(source.len(), |next| next.0);
                source[*at..end].contains(marker)
            })
            .map(|(_, (_, name))| name.clone())
            .collect()
    }

    #[test]
    fn every_test_that_opens_the_key_screen_runs_without_video() {
        let root = super::super::repo_root();
        let sources = [
            (
                "examples/android/e2e/src/main/kotlin/dev/troupekit/demo/e2e/KillResumeTest.kt",
                "tap(\"Key\")",
                '#',
            ),
            (
                "examples/ios/TroupekitDemoUITests/KillResumeTests.swift",
                "\"Cloud API key\"",
                '/',
            ),
        ];
        let mut names = Vec::new();
        for (path, marker, sep) in sources {
            let source = std::fs::read_to_string(root.join(path)).expect(path);
            for name in opening(&source, marker) {
                assert!(
                    KEY_SCREEN
                        .iter()
                        .any(|t| t.rsplit(sep).next() == Some(name.as_str())),
                    "{path}: {name} opens the key screen but is not in KEY_SCREEN"
                );
                names.push(name);
            }
        }
        assert_eq!(
            names.len(),
            KEY_SCREEN.len(),
            "KEY_SCREEN lists no stale test: {names:?}"
        );
    }
}
