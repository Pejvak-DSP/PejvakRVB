//! Self-update checker for PEJVAK RVB.
//!
//! # Flow
//!
//!   1. `check_now()` — hits the GitHub Releases API and compares the
//!      remote tag against `CARGO_PKG_VERSION`.
//!   2. If newer, returns `Available` with the installer URL, asset
//!      name, GitHub SHA-256 digest, and companion Minisign2 signature URL.
//!   3. `download_installer()` — verifies the pinned-key SLH-DSA
//!      signature and SHA-256 digest while streaming the installer.
//!   4. `launch_installer()` — opens the verified installer with the
//!      OS default handler. The user runs it after closing the DAW.
//!
//! # Security model
//!
//! * **HTTPS-only transport.** `AgentBuilder::https_only(true)`
//!   refuses any redirect from HTTPS to HTTP. ureq's default
//!   (`https_only = false`) would silently allow a downgrade to
//!   plaintext if the server or an intermediate proxy sent one.
//!
//! * **SHA-256 verification.** GitHub's Releases API returns a
//!   `digest` per asset. We hash the installer while it streams
//!   and abort on mismatch.
//!
//! * **Pinned Minisign2 verification.** Each installer must have
//!   an exact companion `<asset>.minisig2` file. Its signature is
//!   verified against the public key bundled with this plugin.
//!   The private signing key remains offline and is never used by CI.
//!
//! * **No digest → no install.** Releases that predate the `digest`
//!   field (or GitHub Enterprise instances that have not backfilled
//!   it) are rejected with an explicit error rather than falling
//!   back to "install whatever we downloaded".
//!
//! * **Explicit user confirmation** (in the UI layer) is required
//!   before `launch_installer()` is called. The plugin never runs
//!   a downloaded binary without the user clicking through a
//!   checkbox that says "I understand this will run an installer
//!   downloaded from the internet."
//!
//! None of this replaces code signing. For Windows SmartScreen and
//! macOS Gatekeeper to stop warning users, the installer must be
//! Authenticode- and Developer-ID-signed respectively. That is a
//! build-pipeline task, not a runtime one.

use std::io::{Read, Write};
use std::path::PathBuf;

pub const GITHUB_OWNER: &str = "Pejvak-DSP";
pub const GITHUB_REPO: &str = "PejvakRVB";

/// User-Agent header sent to GitHub. Their API rejects requests
/// without one.
const USER_AGENT: &str = concat!("PEJVAK-RVB/", env!("CARGO_PKG_VERSION"));

// ============================================================================
// HTTP agent
// ============================================================================

/// Single agent used for every HTTP call in this module.
///
/// `https_only(true)` is the primary security-relevant choice: ureq's
/// default would follow an HTTPS→HTTP redirect issued by the server
/// (or by an on-path attacker). With `https_only(true)` the request
/// fails instead, so a malicious mirror cannot downgrade the
/// connection to plaintext where it could serve a tampered file.
///
/// We also set a fixed User-Agent here so every request carries the
/// same identifier without repeating the header at each call site.
fn http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .https_only(true)
        .user_agent(USER_AGENT)
        .build()
        .new_agent()
}

// ============================================================================
fn create_private_update_dir() -> Result<PathBuf, String> {
    static NEXT_ID: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);

    const MAX_ATTEMPTS: usize = 32;

    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();

    for _ in 0..MAX_ATTEMPTS {
        let sequence =
            NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        let candidate = std::env::temp_dir().join(format!(
            "pejvak-rvb-update-{}-{timestamp}-{sequence}",
            std::process::id()
        ));

        let mut builder = std::fs::DirBuilder::new();

        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }

        match builder.create(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error)
                if error.kind() == std::io::ErrorKind::AlreadyExists =>
            {
                continue;
            }
            Err(error) => {
                return Err(format!(
                    "create private update directory: {error}"
                ));
            }
        }
    }

    Err("Could not allocate a unique update directory.".to_string())
}
// Update phase (shared with the UI)
// ============================================================================

#[derive(Clone, Debug)]
pub enum UpdatePhase {
    Idle,
    Checking,
    UpToDate,
    Available {
        version: String,
        notes: String,
        download_url: Option<String>,
        asset_name: Option<String>,
        /// Format: `"sha256:<64 lowercase hex>"`. Comes straight from
        /// GitHub's Releases API and is immutable for a given asset.
        digest: Option<String>,
        /// URL of the detached Minisign2 signature asset.
        signature_url: Option<String>,
    },
    Downloading {
        version: String,
    },
    Downloaded {
        version: String,
        path: PathBuf,
    },
    Error(String),
}

/// Return payload of `check_inner` when a newer version is found:
///
/// * `version`       — remote tag, e.g. `"1.0.3"`
/// * `notes`         — the release body (markdown)
/// * `download_url`  — asset URL for the current platform
/// * `asset_name`    — the filename (`installer.exe`, `*.pkg`, …)
/// * `digest`        — `"sha256:<hex>"` from GitHub's Releases API
///
/// Factored into an alias so `check_inner`'s signature does not trip
/// `clippy::type_complexity`.
type CheckResult = Result<
    Option<(
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    )>,
    String,
>;

// ============================================================================
// Check for a new version
// ============================================================================

/// Blocking. Call from a background thread.
pub fn check_now() -> UpdatePhase {
    match check_inner() {
        Ok(Some((version, notes, url, name, digest, signature_url))) => UpdatePhase::Available {
            version,
            notes,
            download_url: url,
            asset_name: name,
            digest,
            signature_url,
        },
        Ok(None) => UpdatePhase::UpToDate,
        Err(e) => UpdatePhase::Error(e),
    }
}

/// Returns `Ok(Some(..))` when a newer version exists, `Ok(None)`
/// when the current version is already the latest, and `Err(..)`
/// for any network or parse failure.
///
/// The tuple layout is `(version, notes, download_url, asset_name,
/// digest, signature_url)`. Installer and signature URLs are only
/// populated when the matching detached signature asset is present.
fn check_inner() -> CheckResult {
    let url = format!(
        "https://api.github.com/repos/{}/{}/releases/latest",
        GITHUB_OWNER, GITHUB_REPO
    );
    let mut resp = http_agent()
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| format!("HTTP error: {e}"))?;

    let json: serde_json::Value = resp
        .body_mut()
        .read_json()
        .map_err(|e| format!("JSON parse: {e}"))?;

    let tag = json
        .get("tag_name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing tag_name".to_string())?;

    let remote_ver = tag.trim_start_matches('v');
    let current_ver = env!("CARGO_PKG_VERSION");

    if !is_newer(remote_ver, current_ver) {
        return Ok(None);
    }

    let notes = json
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    // Find the platform-appropriate asset by substring match on the
    // asset name. GitHub does not expose a structured platform field,
    // so the release workflow must name assets consistently.
    let os = std::env::consts::OS;
    // Prefer the installer asset for each platform. Portable archives
    // (.zip, .tar.gz) are offered in the release for users who want
    // manual installation, but the updater should hand the user the
    // installer so "Check for updates → Download & Install" produces
    // the same one-click experience the original installation did.
    //
    // For Linux, prefer .deb (installer-like) but accept .tar.gz
    // as a fallback for non-Debian distributions.
    let asset = json
        .get("assets")
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            let find = |pred: &dyn Fn(&str) -> bool| -> Option<(String, String, Option<String>, String)> {
                arr.iter().find_map(|a| {
                    let name = a.get("name")?.as_str()?;
                    if !pred(&name.to_lowercase()) {
                        return None;
                    }

                    let url = a.get("browser_download_url")?.as_str()?.to_string();
                    if !url.starts_with("https://") {
                        return None;
                    }

                    let signature_name = format!("{name}.minisig2");
                    let signature_url = arr.iter().find_map(|candidate| {
                        let candidate_name = candidate.get("name")?.as_str()?;
                        if candidate_name != signature_name {
                            return None;
                        }

                        let candidate_url = candidate
                            .get("browser_download_url")?
                            .as_str()?;

                        candidate_url
                            .starts_with("https://")
                            .then(|| candidate_url.to_string())
                    })?;

                    let digest = a
                        .get("digest")
                        .and_then(|d| d.as_str())
                        .map(|s| s.to_string());

                    Some((url, name.to_string(), digest, signature_url))
                })
            };

            match os {
                "windows" => find(&|l| {
                    (l.contains("windows") || l.contains("win")) && l.ends_with("-setup.exe")
                }),
                "macos" => {
                    find(&|l| (l.contains("macos") || l.contains("darwin")) && l.ends_with(".pkg"))
                }
                "linux" => find(&|l| l.contains("linux") && l.ends_with(".deb")).or_else(|| {
                    // Fallback: distros that are not Debian-based
                    // will not be able to `dpkg -i` the .deb, so
                    // fall through to the tarball.
                    find(&|l| l.contains("linux") && l.ends_with(".tar.gz"))
                }),
                _ => None,
            }
        });

    let (url, name, digest, signature_url) = match asset {
        Some((u, n, d, s)) => (Some(u), Some(n), d, Some(s)),
        None => (None, None, None, None),
    };

    Ok(Some((
        remote_ver.to_string(),
        notes,
        url,
        name,
        digest,
        signature_url,
    )))
}

/// Returns `true` if `remote` is a strictly newer semantic version
/// than `current`.
///
/// The comparison is component-wise on numeric segments only. Any
/// suffix (`-rc1`, `-beta.2`, etc.) is ignored because this function
/// is only used to decide whether to *offer* an update — it is never
/// used to auto-install.
fn is_newer(remote: &str, current: &str) -> bool {
    let parse = |s: &str| -> Vec<u32> {
        s.split('.')
            .filter_map(|p| p.split(|c: char| !c.is_ascii_digit()).next())
            .filter_map(|p| p.parse().ok())
            .collect()
    };
    let r = parse(remote);
    let c = parse(current);
    for i in 0..r.len().max(c.len()) {
        let rv = r.get(i).copied().unwrap_or(0);
        let cv = c.get(i).copied().unwrap_or(0);
        if rv > cv {
            return true;
        }
        if rv < cv {
            return false;
        }
    }
    false
}

// ============================================================================
// Download + verify
// ============================================================================

/// Blocking. Call from a background thread.
///
/// Downloads the detached signature, then streams the installer into a
/// newly created per-download directory under the OS temporary directory.
/// On Unix, directory and file creation request modes 0700 and 0600
/// respectively (subject to umask). The installer file is created
/// exclusively so an existing path is never truncated. Failed verification
/// removes the partial file and its temporary directory.
///
/// # Errors
///
/// * The SHA-256 digest is missing or malformed
/// * Either URL is not HTTPS
/// * The signature is missing, malformed, or does not verify
/// * The HTTP request, download, or file write fails
/// * The downloaded bytes do not match the expected SHA-256 digest
pub fn download_installer(
    url: &str,
    signature_url: &str,
    asset_name: &str,
    expected_digest: Option<&str>,
) -> Result<PathBuf, String> {
    use sha2::Digest;

    const MAX_SIGNATURE_BYTES: u64 = 16 * 1024;
    const PUBLIC_KEY_TEXT: &str =
        include_str!("../../tests/fixtures/minisign2/public.key");

    let Some(expected) = expected_digest else {
        return Err("No SHA-256 digest available. Refusing to install.".to_string());
    };

    let expected_hex = expected
        .strip_prefix("sha256:")
        .unwrap_or(expected)
        .to_ascii_lowercase();

    if expected_hex.len() != 64 || !expected_hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!("Malformed SHA-256 digest: {expected}"));
    }

    if !url.starts_with("https://") || !signature_url.starts_with("https://") {
        return Err("Installer and signature URLs must use HTTPS.".to_string());
    }

    let safe_name = !asset_name.is_empty()
        && asset_name != "."
        && asset_name != ".."
        && asset_name.bytes().all(|b| {
            b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_'
        });

    if !safe_name {
        return Err("Invalid installer asset filename.".to_string());
    }

    // Fetch and parse the detached signature before creating the installer file.
    let signature_response = http_agent()
        .get(signature_url)
        .call()
        .map_err(|e| format!("Signature download HTTP error: {e}"))?;

    let mut signature_bytes = Vec::new();
    let signature_reader = signature_response.into_body().into_reader();

    signature_reader
        .take(MAX_SIGNATURE_BYTES + 1)
        .read_to_end(&mut signature_bytes)
        .map_err(|e| format!("Signature read error: {e}"))?;

    if signature_bytes.is_empty() || signature_bytes.len() as u64 > MAX_SIGNATURE_BYTES {
        return Err("Detached signature is empty or exceeds the size limit.".to_string());
    }

    let signature_text = std::str::from_utf8(&signature_bytes)
        .map_err(|_| "Detached signature is not valid UTF-8.".to_string())?;

    let public_key = minisign_verify::PublicKey::decode(PUBLIC_KEY_TEXT)
        .map_err(|e| format!("Pinned public key is invalid: {e:?}"))?;

    let signature = minisign_verify::Signature::decode(signature_text)
        .map_err(|e| format!("Detached signature is invalid: {e:?}"))?;

    let mut verifier = public_key
        .verify_stream(&signature)
        .map_err(|e| format!("Cannot initialize signature verifier: {e:?}"))?;

    // Download the installer while feeding identical bytes to SHA-256
    // and the pinned-key Minisign2 streaming verifier.
    let installer_response = http_agent()
        .get(url)
        .call()
        .map_err(|e| format!("Installer download HTTP error: {e}"))?;

    let dir = create_private_update_dir()?;
    let path = dir.join(asset_name);

    let mut file_options = std::fs::OpenOptions::new();
    file_options.write(true).create_new(true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        file_options.mode(0o600);
    }

    let mut file = match file_options.open(&path) {
        Ok(file) => file,
        Err(error) => {
            let _ = std::fs::remove_dir(&dir);
            return Err(format!(
                "create installer file exclusively: {error}"
            ));
        }
    };

    let mut reader = installer_response.into_body().into_reader();
    let mut hasher = sha2::Sha256::new();
    let mut buf = [0u8; 8192];

    let download_result = (|| -> Result<(), String> {
        loop {
            let n = reader.read(&mut buf).map_err(|e| format!("read: {e}"))?;
            if n == 0 {
                break;
            }

            file.write_all(&buf[..n]).map_err(|e| format!("write: {e}"))?;
            hasher.update(&buf[..n]);
            verifier.update(&buf[..n]);
        }

        file.sync_all().map_err(|e| format!("sync: {e}"))?;
        Ok(())
    })();

    drop(file);

    if let Err(error) = download_result {
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
        return Err(error);
    }

    if let Err(error) = verifier.finalize() {
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
        return Err(format!("Minisign2 signature verification failed: {error:?}"));
    }

    let actual_hex: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect();

    if actual_hex != expected_hex {
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
        return Err(format!(
            "SHA-256 mismatch. Expected: {expected_hex}; got: {actual_hex}"
        ));
    }

    Ok(path)
}
// ============================================================================
// Launch (user-driven, last step)
// ============================================================================

/// Opens the verified installer with the OS default handler.
///
/// The caller is responsible for having shown a confirmation UI
/// before this is invoked. This function does not verify the hash
/// again — `download_installer` already did — but it also does not
/// accept a path from the network or from the user's text input, so
/// the only way to reach it is through the verified flow above.
pub fn launch_installer(path: &std::path::Path) -> Result<(), String> {
    if !path.exists() {
        return Err(format!("Installer not found: {}", path.display()));
    }

    let path = path.to_path_buf();

    // Inno Setup installers take 1-3 seconds to extract and launch
    // their own UI. On the UI thread that would look like a hang to
    // the DAW's watchdog. Spawning a thread keeps the plugin
    // responsive while the installer starts up.
    std::thread::spawn(move || {
        #[cfg(target_os = "windows")]
        {
            let _ = std::process::Command::new(&path).spawn();
        }
        #[cfg(target_os = "macos")]
        {
            let _ = std::process::Command::new("open").arg(&path).spawn();
        }
        #[cfg(target_os = "linux")]
        {
            let _ = std::process::Command::new("xdg-open").arg(&path).spawn();
        }
    });

    Ok(())
}

/// Opens the project's "latest release" page in the user's browser.
/// Used as a fallback when no platform-matching asset was found in
/// the release (or when the user wants to install manually).
pub fn open_releases_page() {
    let url = format!(
        "https://github.com/{}/{}/releases/latest",
        GITHUB_OWNER, GITHUB_REPO
    );
    // Same reasoning as manual.rs::open_in_browser — the shell call
    // can block for seconds, so run it off the UI thread.
    std::thread::spawn(move || {
        let _ = open_url(&url);
    });
}

fn open_url(url: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        // Same fix as manual.rs::open_path — avoid `cmd /c start`.
        // Currently the URL is a hardcoded GitHub link with no
        // metacharacters, but the pattern is a footgun that will
        // bite if a future URL includes a query string (`?a=1&b=2`).
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        let wide: Vec<u16> = std::ffi::OsStr::new(url)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                std::ptr::null(),
                wide.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            );
        }
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url)
            .spawn()
            .map_err(|e| format!("open: {e}"))?;
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map_err(|e| format!("open: {e}"))?;
    }
    Ok(())
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_comparison() {
        assert!(is_newer("1.0.3", "1.0.2"));
        assert!(is_newer("1.1.0", "1.0.9"));
        assert!(is_newer("2.0.0", "1.99.99"));
        assert!(!is_newer("1.0.2", "1.0.2"));
        assert!(!is_newer("1.0.1", "1.0.2"));
        assert!(!is_newer("0.9.9", "1.0.0"));
        // Trailing zero components are equivalent.
        assert!(!is_newer("1.0.0", "1"));
        assert!(!is_newer("1", "1.0.0"));
    }

    #[test]
    fn private_update_directories_are_unique_and_restrictive() {
        let first = create_private_update_dir()
            .expect("first private directory");

        let second = create_private_update_dir()
            .expect("second private directory");

        assert_ne!(first, second);
        assert!(first.is_dir());
        assert!(second.is_dir());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            for directory in [&first, &second] {
                let mode = std::fs::metadata(directory)
                    .expect("directory metadata")
                    .permissions()
                    .mode() & 0o777;

                assert_eq!(
                    mode & 0o077,
                    0,
                    "directory must not be accessible to group or others"
                );
            }
        }

        std::fs::remove_dir(&first)
            .expect("remove first test directory");

        std::fs::remove_dir(&second)
            .expect("remove second test directory");
    }

    #[test]
    fn digest_prefix_parsing() {
        let d = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let stripped = d.strip_prefix("sha256:").unwrap_or(d);
        assert_eq!(stripped.len(), 64);
        assert!(stripped.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn rejects_missing_digest() {
        let err = download_installer("https://example.com/x", "https://example.com/x.minisig2", "x", None).unwrap_err();
        assert!(err.contains("Refusing to install"));
    }

    #[test]
    fn rejects_malformed_digest() {
        let err = download_installer("https://example.com/x", "https://example.com/x.minisig2", "x", Some("sha256:not-a-hash"))
            .unwrap_err();
        assert!(err.contains("Malformed SHA-256"));
    }
}
