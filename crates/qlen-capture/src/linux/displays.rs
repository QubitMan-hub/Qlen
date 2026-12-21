use std::fs;
use std::path::Path;

use crate::{CaptureResult, MonitorInfo};

/// Enumerates connected Linux displays directly from `/sys/class/drm/card*-*` (works identically
/// across Wayland, X11, and headless CI with zero GTK/Xlib/Wayland compile dependencies).
pub fn enumerate_linux_monitors() -> CaptureResult<Vec<MonitorInfo>> {
    let mut monitors = Vec::new();
    let drm_root = Path::new("/sys/class/drm");
    let Ok(entries) = fs::read_dir(drm_root) else {
        return Ok(monitors);
    };

    let mut dirs: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    dirs.sort();

    for path in dirs {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("card") || !name.contains('-') {
            continue;
        }
        let status = fs::read_to_string(path.join("status")).unwrap_or_default();
        if status.trim() != "connected" {
            continue;
        }

        let modes_raw = fs::read_to_string(path.join("modes")).unwrap_or_default();
        let (width, height) = modes_raw
            .lines()
            .next()
            .and_then(parse_mode_dims)
            .unwrap_or((1920, 1080));

        // Check CTA-861 HDR static metadata block signature in EDID if present (Lesson #7).
        let is_hdr = fs::read(path.join("edid"))
            .map(|edid| edid_hints_hdr10(&edid))
            .unwrap_or(false);

        let is_primary = monitors.is_empty();
        let connector = name.split_once('-').map(|(_, c)| c).unwrap_or(name);
        let label = if is_primary {
            format!("{connector} (Primary)")
        } else {
            connector.to_string()
        };

        monitors.push(MonitorInfo {
            id: name.to_string(),
            name: label,
            width,
            height,
            refresh_hz: 60,
            is_primary,
            is_hdr,
            x: 0,
            y: 0,
        });
    }

    Ok(monitors)
}

fn parse_mode_dims(line: &str) -> Option<(u32, u32)> {
    let trimmed = line.trim().trim_end_matches('i').trim_end_matches('p');
    let (w, h) = trimmed.split_once('x')?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

fn edid_hints_hdr10(edid: &[u8]) -> bool {
    // CTA-861 Extension Block (tag 0x02) -> Extended Tag 0x06 (HDR Static Metadata Data Block)
    if edid.len() < 256 || edid[128] != 0x02 {
        return false;
    }
    let dtd_offset = usize::from(edid[130]).clamp(4, 127);
    let mut i = 132usize;
    let end = 128 + dtd_offset;
    while i < end && i < edid.len() {
        let header = edid[i];
        let tag = (header >> 5) & 0x07;
        let len = usize::from(header & 0x1F);
        if tag == 7 && len >= 2 && i + 2 < edid.len() && edid[i + 1] == 0x06 {
            // Bit 2 of EOTF byte = SMPTE ST 2084 (PQ HDR10)
            return (edid[i + 2] & 0x04) != 0;
        }
        i += 1 + len;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_drm_mode_dimensions_cleanly() {
        assert_eq!(parse_mode_dims("2560x1440"), Some((2560, 1440)));
        assert_eq!(parse_mode_dims("1920x1080p\n"), Some((1920, 1080)));
        assert_eq!(parse_mode_dims("invalid"), None);
    }

    #[test]
    fn detects_cta861_hdr10_pq_static_metadata_in_edid() {
        let mut edid = vec![0u8; 256];
        // No CTA block -> SDR
        assert!(!edid_hints_hdr10(&edid));

        // Add CTA-861 extension block with extended tag 0x06 and PQ bit (0x04)
        edid[128] = 0x02;
        edid[130] = 10; // DTD offset
        edid[132] = (7 << 5) | 3; // extended tag, length 3
        edid[133] = 0x06; // HDR Static Metadata Data Block
        edid[134] = 0x04; // SMPTE ST 2084 (PQ HDR10)
        assert!(edid_hints_hdr10(&edid));
    }
}
