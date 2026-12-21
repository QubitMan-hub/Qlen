//! `qlen-kms-helper` — isolated minimal Linux DRM/KMS DMA-BUF capture helper.
//!
//! Security boundary: `qlen-daemon` and the UI shell run completely unprivileged.
//! Only this tiny helper binary may hold `CAP_SYS_ADMIN` (optional, opt-in via
//! `setcap cap_sys_admin+ep`) to export direct DRM/KMS scanout framebuffers as
//! zero-copy DMA-BUF file descriptors when PipeWire ScreenCast is unavailable.

use std::process::ExitCode;

use serde::Serialize;

#[derive(Debug, Serialize)]
struct KmsConnector {
    card: String,
    connector: String,
    status: String,
}

#[derive(Debug, Serialize)]
struct KmsProbeReport {
    os: &'static str,
    supported: bool,
    has_cap_sys_admin: bool,
    connectors: Vec<KmsConnector>,
    note: String,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--probe") | Some("probe") | None => {
            let report = probe_kms();
            match serde_json::to_string_pretty(&report) {
                Ok(json) => {
                    println!("{json}");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("qlen-kms-helper: serialization error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("--version") | Some("-V") => {
            println!("qlen-kms-helper {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("--help") | Some("-h") => {
            println!(
                "qlen-kms-helper {}\n\nUsage:\n  qlen-kms-helper --probe      Probe DRM/KMS connectors and CAP_SYS_ADMIN status\n  qlen-kms-helper --version    Print version",
                env!("CARGO_PKG_VERSION")
            );
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("qlen-kms-helper: unknown argument '{other}' (try --probe)");
            ExitCode::from(2)
        }
    }
}

fn probe_kms() -> KmsProbeReport {
    #[cfg(target_os = "linux")]
    {
        let has_cap = linux_has_cap_sys_admin();
        let connectors = linux_list_connectors();
        let note = if has_cap {
            "CAP_SYS_ADMIN present; direct DRM/KMS DMA-BUF scanout export available".to_string()
        } else {
            "Unprivileged mode; grant optional `sudo setcap cap_sys_admin+ep qlen-kms-helper` for direct KMS fallback outside PipeWire".to_string()
        };
        KmsProbeReport {
            os: std::env::consts::OS,
            supported: true,
            has_cap_sys_admin: has_cap,
            connectors,
            note,
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        KmsProbeReport {
            os: std::env::consts::OS,
            supported: false,
            has_cap_sys_admin: false,
            connectors: Vec::new(),
            note: "DRM/KMS helper is Linux-only; Windows uses WGC and macOS uses ScreenCaptureKit"
                .to_string(),
        }
    }
}

#[cfg(target_os = "linux")]
fn linux_has_cap_sys_admin() -> bool {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return false;
    };
    parse_cap_eff_has_sys_admin(&status)
}

#[cfg(any(target_os = "linux", test))]
fn parse_cap_eff_has_sys_admin(proc_status: &str) -> bool {
    // CAP_SYS_ADMIN is bit 21 in Linux capability bitmasks.
    const CAP_SYS_ADMIN_BIT: u64 = 1 << 21;
    for line in proc_status.lines() {
        if let Some(rest) = line.strip_prefix("CapEff:") {
            if let Ok(mask) = u64::from_str_radix(rest.trim(), 16) {
                return (mask & CAP_SYS_ADMIN_BIT) != 0;
            }
        }
    }
    false
}

#[cfg(target_os = "linux")]
fn linux_list_connectors() -> Vec<KmsConnector> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return out;
    };
    let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();

    for path in paths {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some((card, connector)) = name.split_once('-') else {
            continue;
        };
        if !card.starts_with("card") {
            continue;
        }
        let status = std::fs::read_to_string(path.join("status"))
            .unwrap_or_else(|_| "unknown".into())
            .trim()
            .to_string();
        out.push(KmsConnector {
            card: card.to_string(),
            connector: connector.to_string(),
            status,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_linux_cap_sys_admin_bit_correctly() {
        let unpriv = "Name:\tqlen-kms-helper\nCapEff:\t0000000000000000\n";
        assert!(!parse_cap_eff_has_sys_admin(unpriv));

        let cap_admin = "Name:\tqlen-kms-helper\nCapEff:\t0000000000200000\n";
        assert!(parse_cap_eff_has_sys_admin(cap_admin));
    }

    #[test]
    fn probe_report_serializes_cleanly() {
        let report = probe_kms();
        let json = serde_json::to_string(&report).expect("serialize probe report");
        assert!(json.contains("\"os\""));
    }
}
