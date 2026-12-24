//! Zero-dependency pure-Rust SHA-256 + GitHub Releases atomic auto-updater.
//!
//! Security & reliability guarantees:
//! - Enforces HTTPS TLS 1.2+ (`--proto =https --tlsv1.2`) against GitHub Releases.
//! - Verifies the downloaded artifact against the exact SHA-256 digest published in
//!   `SHA256SUMS.txt` before touching the installed binary.
//! - Uses atomic swap + rollback without requiring the user to manually kill the app:
//!   - Windows: renames running `Qlen.exe` -> `Qlen.exe.old`, moves verified `Qlen.exe.new` ->
//!     `Qlen.exe`, spawns the updated binary (which deletes `Qlen.exe.old` on startup), and
//!     rolls back automatically if launch fails.
//!   - macOS / Linux: sets mode `0o755`, atomically renames over the current executable, and
//!     spawns the updated binary.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const DEFAULT_GITHUB_REPO: &str = "QubitMan-hub/Qlen";
pub const SHA256SUMS_ASSET_NAME: &str = "SHA256SUMS.txt";

#[derive(Debug, Error)]
pub enum UpdateError {
    #[error("network request failed: {0}")]
    Network(String),

    #[error("invalid release metadata: {0}")]
    InvalidMetadata(String),

    #[error("no release asset available for {os}/{arch} (expected {expected})")]
    AssetNotFound {
        os: &'static str,
        arch: &'static str,
        expected: String,
    },

    #[error("SHA-256 digest missing for asset '{0}' in SHA256SUMS.txt")]
    MissingDigest(String),

    #[error("SHA-256 verification failed for '{asset}': expected {expected}, got {actual}")]
    DigestMismatch {
        asset: String,
        expected: String,
        actual: String,
    },

    #[error("atomic self-update failed: {0}")]
    SwapFailed(String),

    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

pub type UpdateResult<T> = Result<T, UpdateError>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitHubRelease {
    pub tag_name: String,
    pub html_url: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateCheckReport {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub release_url: String,
    pub asset_name: Option<String>,
    pub asset_url: Option<String>,
    pub checksums_url: Option<String>,
    pub asset_size_bytes: Option<u64>,
    pub notes_summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppliedUpdateReport {
    pub previous_version: String,
    pub new_version: String,
    pub verified_sha256: String,
    pub installed_path: String,
    pub relaunched: bool,
    pub note: String,
}

/// Parses a semver tag like `"v0.2.1"` or `"0.2.1-beta.1"` into `(major, minor, patch, is_prerelease)`.
pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64, bool)> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let (core, is_pre) = match trimmed.split_once('-') {
        Some((c, _)) => (c, true),
        None => (trimmed, false),
    };
    let core = core.split('+').next().unwrap_or(core);
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    Some((major, minor, patch, is_pre))
}

/// Returns `true` strictly when `candidate` is newer than `current`.
pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    let (Some(cur), Some(cand)) = (parse_semver(current), parse_semver(candidate)) else {
        return false;
    };
    let cur_tuple = (cur.0, cur.1, cur.2);
    let cand_tuple = (cand.0, cand.1, cand.2);
    if cand_tuple != cur_tuple {
        return cand_tuple > cur_tuple;
    }
    // Stable release beats prerelease of the same numeric version.
    cur.3 && !cand.3
}

/// Returns the expected primary release asset name for the given OS, architecture, and version.
pub fn expected_asset_name(os: &str, arch: &str, version: &str) -> String {
    let v = version.trim().trim_start_matches(['v', 'V']);
    match (os, arch) {
        ("windows", _) => "Qlen.exe".to_string(),
        ("macos", "aarch64") => format!("Qlen-{v}-macos-arm64.dmg"),
        ("macos", _) => format!("Qlen-{v}-macos-x86_64.dmg"),
        ("linux", "aarch64") => format!("Qlen-{v}-linux-aarch64.AppImage"),
        ("linux", _) => format!("Qlen-{v}-linux-x86_64.AppImage"),
        _ => format!("Qlen-{v}-{os}-{arch}"),
    }
}

/// Parses a `SHA256SUMS.txt` manifest (`<64-hex>  <filename>`) and looks up `asset_name`.
pub fn lookup_sha256_in_manifest(manifest: &str, asset_name: &str) -> Option<String> {
    for line in manifest.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(file_raw) = parts.next() else {
            continue;
        };
        let file = file_raw.trim_start_matches('*');
        let file_base = Path::new(file)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(file);
        if file_base.eq_ignore_ascii_case(asset_name)
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// Pure-Rust FIPS 180-4 SHA-256 streaming hasher (zero external crate bloat).
pub struct Sha256 {
    state: [u32; 8],
    total_len: u64,
    buf: [u8; 64],
    buf_len: usize,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    const INIT: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    pub fn new() -> Self {
        Self {
            state: Self::INIT,
            total_len: 0,
            buf: [0u8; 64],
            buf_len: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);

        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }

        let (chunks, rem) = data.as_chunks::<64>();
        for block in chunks {
            self.compress(block);
        }

        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    pub fn finalize_bytes(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;

        if self.buf_len > 56 {
            self.buf[self.buf_len..].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf.fill(0);
        } else {
            self.buf[self.buf_len..56].fill(0);
        }

        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    pub fn finalize_hex(self) -> String {
        let bytes = self.finalize_bytes();
        let mut s = String::with_capacity(64);
        for b in bytes {
            use std::fmt::Write;
            let _ = write!(&mut s, "{b:02x}");
        }
        s
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (&k_i, &w_i) in Self::K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k_i)
                .wrapping_add(w_i);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

/// Computes lowercase hex SHA-256 digest of a byte slice.
#[cfg(test)]
fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize_hex()
}

/// Computes lowercase hex SHA-256 digest of a file on disk using streaming reads.
pub fn sha256_file_hex(path: &Path) -> io::Result<String> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize_hex())
}

/// Verifies a downloaded file matches `expected_hex` (case-insensitive 64-hex SHA-256).
pub fn verify_sha256_file(
    path: &Path,
    asset_name: &str,
    expected_hex: &str,
) -> UpdateResult<String> {
    let actual = sha256_file_hex(path)?;
    let expected_norm = expected_hex.trim().to_ascii_lowercase();
    if actual != expected_norm {
        return Err(UpdateError::DigestMismatch {
            asset: asset_name.to_string(),
            expected: expected_norm,
            actual,
        });
    }
    Ok(actual)
}

/// Evaluates a parsed GitHub release against `current_version` and target `(os, arch)`.
pub fn evaluate_release(
    current_version: &str,
    release: &GitHubRelease,
    os: &str,
    arch: &str,
) -> UpdateCheckReport {
    let latest_clean = release.tag_name.trim().trim_start_matches(['v', 'V']);
    let update_available = is_newer_version(current_version, &release.tag_name);
    let want_asset = expected_asset_name(os, arch, latest_clean);
    let asset = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(&want_asset));
    let checksums = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(SHA256SUMS_ASSET_NAME));

    let notes_summary = release
        .body
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .unwrap_or("New release available on GitHub.")
        .chars()
        .take(180)
        .collect();

    UpdateCheckReport {
        current_version: current_version.to_string(),
        latest_version: latest_clean.to_string(),
        update_available,
        release_url: release.html_url.clone(),
        asset_name: asset.map(|a| a.name.clone()),
        asset_url: asset.map(|a| a.browser_download_url.clone()),
        checksums_url: checksums.map(|a| a.browser_download_url.clone()),
        asset_size_bytes: asset.map(|a| a.size),
        notes_summary,
    }
}

/// Queries GitHub Releases latest endpoint for `repo` (default `QubitMan-hub/Qlen`).
pub fn check_github_release(repo: &str, current_version: &str) -> UpdateResult<UpdateCheckReport> {
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let raw = https_get_bytes(&url)?;
    let release: GitHubRelease = serde_json::from_slice(&raw).map_err(|e| {
        UpdateError::InvalidMetadata(format!("GitHub release JSON parse error: {e}"))
    })?;
    Ok(evaluate_release(
        current_version,
        &release,
        std::env::consts::OS,
        std::env::consts::ARCH,
    ))
}

/// Cleans up any leftover `<exe>.old` binary left behind after a Windows atomic self-update.
/// Safe to call unconditionally on every application startup.
pub fn cleanup_stale_old_binary(current_exe: &Path) {
    let old_path = old_backup_path(current_exe);
    if old_path.exists() {
        let _ = fs::remove_file(&old_path);
    }
}

fn old_backup_path(exe: &Path) -> PathBuf {
    let mut os_str = exe.as_os_str().to_os_string();
    os_str.push(".old");
    PathBuf::from(os_str)
}

/// Safely swaps `staged_new` into `current_exe` without leaving the user with a broken binary.
///
/// On Windows, a running `.exe` cannot be overwritten directly, but it CAN be renamed in place.
/// We rename `current_exe` -> `current_exe.old`, move `staged_new` -> `current_exe`, and run
/// `post_swap` (e.g., relaunching the updated binary). If `post_swap` fails, we roll back
/// `current_exe.old` -> `current_exe`.
pub fn atomic_swap_binary_with_rollback<F>(
    current_exe: &Path,
    staged_new: &Path,
    post_swap: F,
) -> UpdateResult<()>
where
    F: FnOnce(&Path) -> Result<(), String>,
{
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o755);
        fs::set_permissions(staged_new, perms)?;
    }

    let backup = old_backup_path(current_exe);
    if backup.exists() {
        let _ = fs::remove_file(&backup);
    }

    crate::config::atomic_rename_with_retry(current_exe, &backup).map_err(|e| {
        UpdateError::SwapFailed(format!("cannot stage backup {}: {e}", backup.display()))
    })?;

    if let Err(err) = crate::config::atomic_rename_with_retry(staged_new, current_exe) {
        let _ = crate::config::atomic_rename_with_retry(&backup, current_exe);
        return Err(UpdateError::SwapFailed(format!(
            "cannot move new binary into {}: {err}",
            current_exe.display()
        )));
    }

    if let Err(err) = post_swap(current_exe) {
        // Roll back to previous working binary cleanly.
        let failed_new = staged_new;
        let _ = crate::config::atomic_rename_with_retry(current_exe, failed_new);
        let _ = crate::config::atomic_rename_with_retry(&backup, current_exe);
        return Err(UpdateError::SwapFailed(format!(
            "post-swap verification/relaunch failed (rolled back cleanly): {err}"
        )));
    }

    // On Unix we can immediately delete the backup; on Windows the old running process still
    // holds a file lock on `.old` until it exits, so the newly spawned process cleans it up.
    #[cfg(not(target_os = "windows"))]
    {
        let _ = fs::remove_file(&backup);
    }

    Ok(())
}

/// Returns `true` only when the downloaded asset can safely replace the running executable in place.
///
/// On Windows, portable `Qlen.exe` always supports atomic in-place swap.
/// On Linux, `.AppImage` supports in-place swap ONLY when `$APPIMAGE` is set (actual AppImage
/// runtime); Flatpak (`/app/bin/Qlen`) and standalone ELF installs stage safely into `~/Downloads`.
pub fn can_in_place_swap_asset(os: &str, asset_name: &str, appimage_env: Option<&str>) -> bool {
    if os == "windows" {
        return true;
    }
    asset_name.ends_with(".AppImage")
        && appimage_env
            .map(str::trim)
            .is_some_and(|path| !path.is_empty())
}

/// Resolves the actual binary path to swap during an atomic self-update.
///
/// When running inside a Linux AppImage, `std::env::current_exe()` points inside the read-only
/// `/tmp/.mount_*` FUSE mount; `$APPIMAGE` holds the real writable `.AppImage` file on disk.
pub fn resolve_update_swap_target(
    current_exe: &Path,
    asset_name: &str,
    appimage_env: Option<&str>,
) -> PathBuf {
    if asset_name.ends_with(".AppImage") {
        if let Some(ai) = appimage_env.map(str::trim).filter(|s| !s.is_empty()) {
            return PathBuf::from(ai);
        }
    }
    current_exe.to_path_buf()
}

/// Resolves the staging directory for a downloaded macOS `.dmg` installer (`~/Downloads`, never
/// inside `Qlen.app/Contents/MacOS/`).
pub fn resolve_macos_dmg_staging_dir(home_env: Option<&str>) -> PathBuf {
    if let Some(home) = home_env.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(home).join("Downloads");
    }
    std::env::temp_dir()
}

/// Downloads, SHA-256 verifies, and applies the latest release update for the running binary.
pub fn download_verify_and_apply_update(
    repo: &str,
    current_version: &str,
    current_exe: &Path,
    relaunch_args: &[&str],
) -> UpdateResult<AppliedUpdateReport> {
    let report = check_github_release(repo, current_version)?;
    if !report.update_available {
        return Ok(AppliedUpdateReport {
            previous_version: current_version.to_string(),
            new_version: report.latest_version,
            verified_sha256: String::new(),
            installed_path: current_exe.display().to_string(),
            relaunched: false,
            note: "Already on the latest release.".to_string(),
        });
    }

    let expected_name = expected_asset_name(
        std::env::consts::OS,
        std::env::consts::ARCH,
        &report.latest_version,
    );
    let Some(asset_name) = report.asset_name.clone() else {
        return Err(UpdateError::AssetNotFound {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            expected: expected_name,
        });
    };
    let Some(asset_url) = report.asset_url.clone() else {
        return Err(UpdateError::AssetNotFound {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            expected: expected_name,
        });
    };
    let Some(checksums_url) = report.checksums_url.clone() else {
        return Err(UpdateError::MissingDigest(asset_name));
    };

    let manifest_bytes = https_get_bytes(&checksums_url)?;
    let manifest_text = String::from_utf8_lossy(&manifest_bytes);
    let expected_sha = lookup_sha256_in_manifest(&manifest_text, &asset_name)
        .ok_or_else(|| UpdateError::MissingDigest(asset_name.clone()))?;

    // Portable single-executable self-update: Windows `Qlen.exe`, or Linux `.AppImage` ONLY when
    // actually running inside an AppImage (`$APPIMAGE` set). Flatpak, standalone ELF builds, or
    // read-only install directories (e.g. `C:\Program Files\Qlen\`) safely stage into Downloads.
    let appimage_env = std::env::var("APPIMAGE").ok();
    let swap_target = resolve_update_swap_target(current_exe, &asset_name, appimage_env.as_deref());
    let swap_parent = swap_target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let can_in_place_swap =
        can_in_place_swap_asset(std::env::consts::OS, &asset_name, appimage_env.as_deref())
            && is_dir_writable(&swap_parent);

    let stage_dir = if can_in_place_swap {
        swap_parent
    } else {
        // Read-only install dir, macOS `.dmg`, or Linux non-AppImage: stage inside Downloads.
        let home = std::env::var("HOME")
            .ok()
            .or_else(|| std::env::var("USERPROFILE").ok());
        let downloads = resolve_macos_dmg_staging_dir(home.as_deref());
        let _ = fs::create_dir_all(&downloads);
        downloads
    };

    let staged_path = stage_dir.join(format!("{asset_name}.qlen-update.tmp"));
    let _ = fs::remove_file(&staged_path);

    https_download_to_path(&asset_url, &staged_path)?;
    let verified_sha = match verify_sha256_file(&staged_path, &asset_name, &expected_sha) {
        Ok(h) => h,
        Err(err) => {
            let _ = fs::remove_file(&staged_path);
            return Err(err);
        }
    };

    if can_in_place_swap {
        let relaunch_owned: Vec<String> = relaunch_args.iter().map(|s| (*s).to_string()).collect();
        atomic_swap_binary_with_rollback(&swap_target, &staged_path, |new_exe| {
            let mut cmd = Command::new(new_exe);
            cmd.args(&relaunch_owned);
            cmd.spawn()
                .map(|_| ())
                .map_err(|e| format!("failed to relaunch {}: {e}", new_exe.display()))
        })?;
        Ok(AppliedUpdateReport {
            previous_version: current_version.to_string(),
            new_version: report.latest_version,
            verified_sha256: verified_sha,
            installed_path: swap_target.display().to_string(),
            relaunched: true,
            note: "Verified SHA-256 and swapped binary atomically; relaunched updated Qlen.".into(),
        })
    } else {
        // Non-in-place asset (macOS `.dmg`, Linux ELF/Flatpak, or read-only Windows dir):
        // stage verified file cleanly in Downloads.
        let final_asset = stage_dir.join(&asset_name);
        if final_asset.exists() {
            let _ = fs::remove_file(&final_asset);
        }
        crate::config::atomic_rename_with_retry(&staged_path, &final_asset)?;
        #[cfg(target_os = "macos")]
        {
            let _ = Command::new("open").arg(&final_asset).spawn();
        }
        Ok(AppliedUpdateReport {
            previous_version: current_version.to_string(),
            new_version: report.latest_version,
            verified_sha256: verified_sha,
            installed_path: final_asset.display().to_string(),
            relaunched: false,
            note: format!(
                "Verified SHA-256 and saved update to {}.",
                final_asset.display()
            ),
        })
    }
}

fn is_dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".qlen-write-probe-{}.tmp", std::process::id()));
    match fs::File::create(&probe) {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn curl_binary() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(sys_root) = std::env::var_os("SystemRoot").filter(|v| !v.is_empty()) {
            let sys = PathBuf::from(sys_root).join("System32").join("curl.exe");
            if sys.exists() {
                return sys;
            }
        }
        let fallback = PathBuf::from(r"C:\Windows\System32\curl.exe");
        if fallback.exists() {
            return fallback;
        }
        PathBuf::from("curl.exe")
    }
    #[cfg(not(target_os = "windows"))]
    {
        PathBuf::from("curl")
    }
}

fn configure_silent_command(cmd: &mut Command) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = cmd;
    }
}

fn validate_github_https_url(url: &str) -> UpdateResult<()> {
    let Some(rest) = url.strip_prefix("https://") else {
        return Err(UpdateError::Network(
            "refusing non-HTTPS update URL".to_string(),
        ));
    };
    let host = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let allowed = matches!(
        host.as_str(),
        "api.github.com"
            | "github.com"
            | "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
            | "github-releases.githubusercontent.com"
    );
    if !allowed {
        return Err(UpdateError::Network(format!(
            "refusing update URL from untrusted host '{host}'"
        )));
    }
    Ok(())
}

fn https_get_bytes(url: &str) -> UpdateResult<Vec<u8>> {
    validate_github_https_url(url)?;
    let mut cmd = Command::new(curl_binary());
    configure_silent_command(&mut cmd);
    let out = cmd
        .args([
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--tlsv1.2",
            "-fsSL",
            "--connect-timeout",
            "10",
            "--max-time",
            "30",
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            concat!("User-Agent: Qlen/", env!("CARGO_PKG_VERSION")),
            url,
        ])
        .output()
        .map_err(|e| UpdateError::Network(format!("curl launch failed: {e}")))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(UpdateError::Network(if stderr.is_empty() {
            format!("HTTP request failed with status {}", out.status)
        } else {
            stderr
        }));
    }
    Ok(out.stdout)
}

/// Microsoft's own installer for WebView2, about 2 MB. It gets the rest from Microsoft.
#[cfg(target_os = "windows")]
pub fn download_webview2_setup(dest: &Path) -> UpdateResult<()> {
    curl_to_file("https://go.microsoft.com/fwlink/p/?LinkId=2124703", dest)
}

fn https_download_to_path(url: &str, dest: &Path) -> UpdateResult<()> {
    validate_github_https_url(url)?;
    curl_to_file(url, dest)
}

fn curl_to_file(url: &str, dest: &Path) -> UpdateResult<()> {
    use std::io::Read;
    use std::process::Stdio;

    // Stream curl stdout directly into a Rust `File` (UTF-16 `CreateFileW` on Windows) instead of
    // passing `-o <dest>`, because Windows `curl.exe` uses ANSI `fopen()` and breaks on non-ASCII
    // usernames or paths.
    let mut file = fs::File::create(dest)?;
    let mut cmd = Command::new(curl_binary());
    configure_silent_command(&mut cmd);
    let mut child = cmd
        .args([
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--tlsv1.2",
            "-fsSL",
            "--connect-timeout",
            "10",
            "--max-time",
            "180",
            "-H",
            concat!("User-Agent: Qlen/", env!("CARGO_PKG_VERSION")),
            url,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| UpdateError::Network(format!("curl download launch failed: {e}")))?;

    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| UpdateError::Network("curl stdout unavailable".into()))?;
    let mut stderr_pipe = child.stderr.take();
    let copy_res = std::io::copy(&mut stdout, &mut file);
    drop(stdout);

    let mut stderr_buf = Vec::new();
    if let Some(ref mut err_stream) = stderr_pipe {
        let _ = err_stream.read_to_end(&mut stderr_buf);
    }
    let status = child
        .wait()
        .map_err(|e| UpdateError::Network(format!("curl wait failed: {e}")))?;

    if let Err(io_err) = copy_res {
        let _ = fs::remove_file(dest);
        return Err(UpdateError::Io(io_err));
    }

    if !status.success() {
        let _ = fs::remove_file(dest);
        let stderr = String::from_utf8_lossy(&stderr_buf).trim().to_string();
        return Err(UpdateError::Network(if stderr.is_empty() {
            format!("download failed with status {status}")
        } else {
            stderr
        }));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn sha256_matches_nist_fips_180_4_test_vectors() {
        // Empty string
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        // "abc"
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // Multi-block input
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn semver_comparison_handles_tags_and_prereleases() {
        assert!(is_newer_version("0.1.0", "v0.1.1"));
        assert!(is_newer_version("0.1.0", "0.2.0"));
        assert!(is_newer_version("0.2.0-rc.1", "0.2.0"));
        assert!(!is_newer_version("0.2.0", "0.2.0"));
        assert!(!is_newer_version("0.2.0", "0.1.9"));
        assert!(!is_newer_version("0.2.0", "0.2.0-rc.1"));
    }

    #[test]
    fn parses_sha256sums_manifest_and_rejects_tampered_binary() {
        let dir = tempdir().expect("tempdir");
        let bin = dir.path().join("Qlen.exe");
        fs::write(&bin, b"genuine-qlen-binary-payload").expect("write");
        let good_hash = sha256_file_hex(&bin).expect("hash");

        let manifest = format!(
            "{good_hash}  Qlen.exe\n\
             0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  *Qlen-0.2.0-macos-arm64.dmg\n"
        );
        assert_eq!(
            lookup_sha256_in_manifest(&manifest, "Qlen.exe").as_deref(),
            Some(good_hash.as_str())
        );
        assert!(verify_sha256_file(&bin, "Qlen.exe", &good_hash).is_ok());

        // Tamper 1 byte -> must fail verification!
        fs::write(&bin, b"tampered-qlen-binary-payload").expect("tamper");
        let err = verify_sha256_file(&bin, "Qlen.exe", &good_hash).expect_err("must reject tamper");
        assert!(matches!(err, UpdateError::DigestMismatch { .. }));
    }

    #[test]
    fn atomic_swap_replaces_binary_and_rolls_back_on_relaunch_failure() {
        let dir = tempdir().expect("tempdir");
        let cur = dir.path().join("Qlen.exe");
        let staged = dir.path().join("Qlen.exe.new");

        // Case 1: Rollback when relaunch fails
        fs::write(&cur, b"v1-good-binary").expect("write v1");
        fs::write(&staged, b"v2-broken-binary").expect("write v2");
        let err = atomic_swap_binary_with_rollback(&cur, &staged, |_| {
            Err("simulated launch error".into())
        })
        .expect_err("must propagate launch failure");
        assert!(matches!(err, UpdateError::SwapFailed(_)));
        assert_eq!(fs::read(&cur).expect("read rolled back"), b"v1-good-binary");

        // Case 2: Successful atomic swap + stale `.old` cleanup
        fs::write(&staged, b"v2-good-binary").expect("write v2 good");
        atomic_swap_binary_with_rollback(&cur, &staged, |new_path| {
            assert_eq!(fs::read(new_path).expect("read new"), b"v2-good-binary");
            Ok(())
        })
        .expect("atomic swap");
        assert_eq!(fs::read(&cur).expect("read current"), b"v2-good-binary");

        cleanup_stale_old_binary(&cur);
        assert!(!old_backup_path(&cur).exists());
    }

    #[test]
    fn evaluates_github_release_for_each_os_cleanly() {
        let release = GitHubRelease {
            tag_name: "v0.2.0".into(),
            html_url: "https://github.com/QubitMan-hub/Qlen/releases/tag/v0.2.0".into(),
            body: "# Qlen 0.2.0\nFaster replay saves and native packaging.".into(),
            assets: vec![
                ReleaseAsset {
                    name: "Qlen.exe".into(),
                    browser_download_url: "https://github.com/QubitMan-hub/Qlen/releases/download/v0.2.0/Qlen.exe".into(),
                    size: 4_500_000,
                },
                ReleaseAsset {
                    name: "Qlen-0.2.0-macos-arm64.dmg".into(),
                    browser_download_url: "https://github.com/QubitMan-hub/Qlen/releases/download/v0.2.0/Qlen-0.2.0-macos-arm64.dmg".into(),
                    size: 5_100_000,
                },
                ReleaseAsset {
                    name: "SHA256SUMS.txt".into(),
                    browser_download_url: "https://github.com/QubitMan-hub/Qlen/releases/download/v0.2.0/SHA256SUMS.txt".into(),
                    size: 512,
                },
            ],
        };

        let win = evaluate_release("0.1.0", &release, "windows", "x86_64");
        assert!(win.update_available);
        assert_eq!(win.asset_name.as_deref(), Some("Qlen.exe"));
        assert!(win.checksums_url.is_some());

        let mac = evaluate_release("0.1.0", &release, "macos", "aarch64");
        assert!(mac.update_available);
        assert_eq!(
            mac.asset_name.as_deref(),
            Some("Qlen-0.2.0-macos-arm64.dmg")
        );
    }

    #[test]
    fn resolves_appimage_swap_target_and_macos_downloads_dir() {
        let fuse_exe = Path::new("/tmp/.mount_QlenABC/usr/bin/Qlen");
        let real_appimage = "/home/user/Applications/Qlen-0.2.0-linux-x86_64.AppImage";
        let resolved = resolve_update_swap_target(
            fuse_exe,
            "Qlen-0.2.0-linux-x86_64.AppImage",
            Some(real_appimage),
        );
        assert_eq!(resolved, PathBuf::from(real_appimage));

        let dmg_dir = resolve_macos_dmg_staging_dir(Some("/Users/alex"));
        assert_eq!(dmg_dir, PathBuf::from("/Users/alex").join("Downloads"));

        assert!(can_in_place_swap_asset("windows", "Qlen.exe", None));
        assert!(can_in_place_swap_asset(
            "linux",
            "Qlen-0.2.0-linux-x86_64.AppImage",
            Some(real_appimage)
        ));
        assert!(!can_in_place_swap_asset(
            "linux",
            "Qlen-0.2.0-linux-x86_64.AppImage",
            None
        ));
        assert!(!can_in_place_swap_asset(
            "linux",
            "Qlen-0.2.0-linux-x86_64.AppImage",
            Some("   ")
        ));
        assert!(!can_in_place_swap_asset(
            "macos",
            "Qlen-0.2.0-macos-arm64.dmg",
            None
        ));
    }
}
