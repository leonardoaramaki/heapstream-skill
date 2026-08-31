//! Thin adb wrappers. ANDROID_SERIAL is honored by adb itself.

use anyhow::{bail, Result};
use std::process::Command;
use std::time::Duration;

pub fn adb(args: &[&str]) -> Result<String> {
    adb_timeout(args, Duration::from_secs(30))
}

pub fn adb_timeout(args: &[&str], timeout: Duration) -> Result<String> {
    let mut child = Command::new("adb")
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;

    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(_status) = child.try_wait()? {
            let out = child.wait_with_output()?;
            if !out.status.success() {
                bail!(
                    "adb {} failed: {}",
                    args.join(" "),
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            bail!("adb {} timed out after {:?}", args.join(" "), timeout);
        }
        std::thread::sleep(Duration::from_millis(30));
    }
}

/// adb that tolerates failure (returns stdout either way).
pub fn adb_unchecked(args: &[&str]) -> String {
    Command::new("adb")
        .args(args)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

pub fn get_pid(package: &str) -> Option<u32> {
    let out = adb_unchecked(&["shell", "pidof", "-s", package]);
    out.parse().ok()
}

pub fn get_device_abi() -> Result<String> {
    adb(&["shell", "getprop", "ro.product.cpu.abi"])
}

pub fn is_debuggable(package: &str) -> bool {
    adb_unchecked(&["shell", "run-as", package, "id"]).contains("uid=")
}

pub fn is_rooted() -> bool {
    adb_unchecked(&["shell", "id"]).contains("uid=0")
}

pub fn check_device() -> Result<()> {
    if adb(&["devices"]).is_err() {
        bail!("no adb device connected (is adb in PATH?)");
    }
    Ok(())
}
