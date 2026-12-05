use crate::fs_safe::find_trusted_binary;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotUsage {
    pub total_bytes: u64,
    pub exclusive_bytes: u64,
    /// True when `btrfs filesystem du` exited with status 0 but emitted stderr
    /// warnings (e.g. `Permission denied`), so the reported totals may be incomplete.
    pub partial: bool,
    /// Concise warning summary from stderr when `partial` is true.
    pub warning: Option<String>,
}

/// Parses raw output of `btrfs filesystem du --raw -s`.
pub fn parse_du_output(output: &str) -> Result<SnapshotUsage, String> {
    for line in output.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() >= 4
            && let (Ok(total), Ok(exclusive), Ok(_set_shared)) = (
                fields[0].parse::<u64>(),
                fields[1].parse::<u64>(),
                fields[2].parse::<u64>(),
            )
        {
            return Ok(SnapshotUsage {
                total_bytes: total,
                exclusive_bytes: exclusive,
                partial: false,
                warning: None,
            });
        }
    }
    Err("unrecognized btrfs filesystem du output".to_string())
}

fn summarize_stderr(stderr: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stderr);
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    match lines.len() {
        0 => None,
        1 => Some(lines[0].to_string()),
        n => Some(format!("{} (+{} more)", lines[0], n - 1)),
    }
}

/// Interprets raw stdout/stderr bytes and exit status of `btrfs filesystem du --raw -s`.
pub fn parse_du_result(
    stdout: &[u8],
    stderr: &[u8],
    success: bool,
    status_desc: &str,
) -> Result<SnapshotUsage, String> {
    let warning = summarize_stderr(stderr);
    if !success {
        return Err(warning.unwrap_or_else(|| format!("btrfs du exited with {status_desc}")));
    }
    let stdout_text = String::from_utf8_lossy(stdout);
    let mut usage = parse_du_output(&stdout_text)?;
    if let Some(warn) = warning {
        usage.partial = true;
        usage.warning = Some(warn);
    }
    Ok(usage)
}

/// Computes `Total` and `Exclusive` data extent usage for a snapshot via
/// `/usr/bin/btrfs filesystem du --raw -s`. Supports cooperative cancellation via `cancel`.
pub fn compute_snapshot_usage(path: &Path, cancel: &AtomicBool) -> Result<SnapshotUsage, String> {
    let btrfs_bin =
        find_trusted_binary("btrfs").ok_or_else(|| "btrfs binary not found in PATH".to_string())?;
    let mut child = Command::new(btrfs_bin)
        .args(["filesystem", "du", "--raw", "-s", "--"])
        .arg(path)
        .env("LC_ALL", "C")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("btrfs du spawn failed: {e}"))?;

    let Some(stdout_pipe) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("btrfs du stdout unavailable".to_string());
    };
    let Some(stderr_pipe) = child.stderr.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("btrfs du stderr unavailable".to_string());
    };

    // Drain stdout and stderr concurrently as raw bytes so invalid UTF-8 never hides warnings.
    let stdout_handle = thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        let mut r = stdout_pipe;
        r.read_to_end(&mut buf)?;
        Ok(buf)
    });
    let stderr_handle = thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        let mut r = stderr_pipe;
        r.read_to_end(&mut buf)?;
        Ok(buf)
    });

    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_handle.join();
            let _ = stderr_handle.join();
            return Err("cancelled".to_string());
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout = stdout_handle
                    .join()
                    .map_err(|_| "btrfs du stdout reader panicked".to_string())?
                    .map_err(|e| format!("btrfs du stdout read failed: {e}"))?;
                let stderr = stderr_handle
                    .join()
                    .map_err(|_| "btrfs du stderr reader panicked".to_string())?
                    .map_err(|e| format!("btrfs du stderr read failed: {e}"))?;
                return parse_du_result(&stdout, &stderr, status.success(), &status.to_string());
            }
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err(format!("btrfs du wait failed: {e}"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_raw_btrfs_du_summary_with_distinct_set_shared() {
        // Two files referencing the same 4 KiB extent: Total=8192, Exclusive=0, Set shared=4096
        // (Set shared != Total - Exclusive).
        let sample = "\
     Total   Exclusive  Set shared  Filename
      8192           0        4096  /mnt/btrfs-top/@snapshots/@home.20261123T1400
";
        let usage = parse_du_output(sample).expect("parse du");
        assert_eq!(usage.total_bytes, 8192);
        assert_eq!(usage.exclusive_bytes, 0);
        assert!(!usage.partial);
        assert!(usage.warning.is_none());
    }

    #[test]
    fn marks_exit_zero_with_stderr_warning_as_partial() {
        let stdout = b"     Total   Exclusive  Set shared  Filename\n1048576  4096  1044480  /snap\n";
        let stderr = b"ERROR: cannot open /snap/root: Permission denied\nERROR: cannot open /snap/var: Permission denied\n";
        let usage = parse_du_result(stdout, stderr, true, "exit status: 0").expect("partial ok");
        assert_eq!(usage.total_bytes, 1_048_576);
        assert_eq!(usage.exclusive_bytes, 4096);
        assert!(usage.partial);
        assert_eq!(
            usage.warning.as_deref(),
            Some("ERROR: cannot open /snap/root: Permission denied (+1 more)")
        );
    }

    #[test]
    fn preserves_non_utf8_stderr_warnings() {
        let stdout = b"     Total   Exclusive  Set shared  Filename\n4096  4096  0  /snap/\xff\xfe\n";
        let stderr = b"ERROR: cannot open /snap/\xff\xfe: Permission denied\n";
        let usage = parse_du_result(stdout, stderr, true, "exit status: 0").expect("partial ok");
        assert!(usage.partial);
        let warn = usage.warning.as_deref().unwrap_or("");
        assert!(warn.contains("Permission denied"), "warning was: {warn}");
    }

    #[test]
    fn rejects_empty_or_incomplete_summary() {
        assert!(parse_du_output("").is_err());
        assert!(parse_du_output("     Total   Exclusive  Set shared  Filename\n").is_err());
        assert!(parse_du_output("12345  6789\n").is_err());
        assert!(parse_du_result(b"", b"", true, "exit status: 0").is_err());
    }

    #[test]
    fn reports_nonzero_exit_with_stderr_or_status() {
        let err = parse_du_result(b"", b"ERROR: not a btrfs filesystem\n", false, "exit status: 1")
            .unwrap_err();
        assert_eq!(err, "ERROR: not a btrfs filesystem");

        let err_empty = parse_du_result(b"", b"", false, "exit status: 1").unwrap_err();
        assert!(err_empty.contains("exit status: 1"));
    }
}
