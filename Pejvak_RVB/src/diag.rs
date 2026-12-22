//! Temporary diagnostic logger. Enabled with `--features diag-log`.
//!
//! This writes a plain text file to `%TEMP%\pejvak_rvb_diag.log`. It is used
//! only to investigate host-specific bugs (Cubase UI clicks, FL resize and
//! noise). DO NOT enable it in a release build: the audio-thread logging is
//! intentionally NOT real-time safe.

use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

static FILE: OnceLock<Mutex<Option<std::fs::File>>> = OnceLock::new();

fn path() -> std::path::PathBuf {
    std::env::temp_dir().join("pejvak_rvb_diag.log")
}

fn file() -> &'static Mutex<Option<std::fs::File>> {
    FILE.get_or_init(|| {
        Mutex::new(
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path())
                .ok(),
        )
    })
}

fn stamp() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("{ms:>16}")
}

pub fn init_marker() {
    log(&format!("DIAG_INIT path={}", path().display()));
}

pub fn log(msg: &str) {
    if let Ok(mut guard) = file().lock() {
        if let Some(f) = guard.as_mut() {
            let _ = writeln!(f, "{} {}", stamp(), msg);
            let _ = f.flush();
        }
    }
}

/// True roughly once every `n` calls. Used to throttle per-block logging.
pub fn every(n: u64) -> bool {
    if n == 0 {
        return false;
    }
    static COUNT: AtomicU64 = AtomicU64::new(0);
    COUNT.fetch_add(1, Ordering::Relaxed).checked_rem(n) == Some(0)
}
