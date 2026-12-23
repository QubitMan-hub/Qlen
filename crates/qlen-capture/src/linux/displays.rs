use std::collections::HashMap;
use std::fs;
use std::path::Path;

use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as RandrExt;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as XprotoExt};

use crate::{CaptureResult, MonitorInfo, WindowInfo};

/// Enumerates connected Linux displays with real geometry `(x, y, w, h)`, real refresh rates,
/// and HDR10 EDID detection:
/// 1. When an X11/XWayland `DISPLAY` is reachable, queries RandR CRTCs + mode dot-clock timings.
/// 2. Falls back cleanly to `/sys/class/drm/card*-*` + EDID Detailed Timing Descriptors (DTD)
///    so pure Wayland and headless systems still report true refresh rates (e.g. 144/165/240 Hz).
pub fn enumerate_linux_monitors() -> CaptureResult<Vec<MonitorInfo>> {
    let drm_hdr = scan_drm_hdr_map();
    if let Ok(randr_monitors) = enumerate_randr_monitors(&drm_hdr) {
        if !randr_monitors.is_empty() {
            return Ok(randr_monitors);
        }
    }
    enumerate_drm_monitors()
}

/// Enumerates capturable top-level Linux windows via X11 EWMH (`_NET_CLIENT_LIST`) when running
/// on X11 or XWayland. On pure Wayland, window selection is also offered natively by
/// `xdg-desktop-portal` ScreenCast.
pub fn enumerate_linux_windows() -> CaptureResult<Vec<WindowInfo>> {
    let Ok((conn, screen_num)) = x11rb::connect(None) else {
        return Ok(Vec::new());
    };
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;

    let atom_client_list = intern_atom(&conn, b"_NET_CLIENT_LIST");
    let atom_wm_name = intern_atom(&conn, b"_NET_WM_NAME");
    let atom_utf8 = intern_atom(&conn, b"UTF8_STRING");
    let atom_wm_pid = intern_atom(&conn, b"_NET_WM_PID");
    let Some(client_list_atom) = atom_client_list else {
        return Ok(Vec::new());
    };

    let Some(reply) = conn
        .get_property(false, root, client_list_atom, AtomEnum::WINDOW, 0, 1024)
        .ok()
        .and_then(|c| c.reply().ok())
    else {
        return Ok(Vec::new());
    };

    let Some(win_ids) = reply.value32() else {
        return Ok(Vec::new());
    };

    let mut out = Vec::new();
    for wid in win_ids {
        let Some(geom) = conn.get_geometry(wid).ok().and_then(|c| c.reply().ok()) else {
            continue;
        };
        let w = u32::from(geom.width);
        let h = u32::from(geom.height);
        if w < 64 || h < 64 {
            continue;
        }

        let title = atom_wm_name
            .and_then(|a| {
                let ty = atom_utf8.unwrap_or(u32::from(AtomEnum::STRING));
                get_string_prop(&conn, wid, a, ty)
            })
            .or_else(|| {
                get_string_prop(
                    &conn,
                    wid,
                    u32::from(AtomEnum::WM_NAME),
                    u32::from(AtomEnum::STRING),
                )
            })
            .unwrap_or_default();

        let class_raw = get_string_prop(
            &conn,
            wid,
            u32::from(AtomEnum::WM_CLASS),
            u32::from(AtomEnum::STRING),
        )
        .unwrap_or_default();
        // Two names. The second is the app: Firefox says "Navigator", then "firefox".
        let process_name = class_raw
            .split('\0')
            .rfind(|s| !s.is_empty())
            .unwrap_or("")
            .to_string();

        let pid = atom_wm_pid
            .and_then(|a| {
                conn.get_property(false, wid, a, AtomEnum::CARDINAL, 0, 1)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .and_then(|r| r.value32()?.next())
            })
            .unwrap_or(0);

        if title.trim().is_empty() && process_name.is_empty() {
            continue;
        }
        out.push(WindowInfo {
            id: u64::from(wid),
            title: if title.trim().is_empty() {
                process_name.clone()
            } else {
                title
            },
            process_name,
            pid,
            width: w,
            height: h,
        });
    }
    Ok(out)
}

fn intern_atom<C: Connection>(conn: &C, name: &[u8]) -> Option<u32> {
    conn.intern_atom(false, name)
        .ok()?
        .reply()
        .ok()
        .map(|r| r.atom)
        .filter(|&a| a != 0)
}

fn get_string_prop<C: Connection>(conn: &C, wid: u32, prop: u32, ty: u32) -> Option<String> {
    let reply = conn
        .get_property(false, wid, prop, ty, 0, 1024)
        .ok()?
        .reply()
        .ok()?;
    if reply.value.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&reply.value).into_owned())
}

fn enumerate_randr_monitors(drm_hdr: &HashMap<String, bool>) -> Result<Vec<MonitorInfo>, String> {
    let (conn, screen_num) = x11rb::connect(None).map_err(|e| e.to_string())?;
    let root = conn.setup().roots[screen_num].root;

    let res = conn
        .randr_get_screen_resources_current(root)
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| e.to_string())?;

    let primary_out = conn
        .randr_get_output_primary(root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.output)
        .unwrap_or(0);

    let mode_hz_map: HashMap<u32, u32> = res
        .modes
        .iter()
        .map(|m| {
            let denom = u64::from(m.htotal) * u64::from(m.vtotal);
            let hz = if denom > 0 && m.dot_clock > 0 {
                let mut f = (u64::from(m.dot_clock) as f64) / (denom as f64);
                // Interlaced flag (bit 4) halves frame rate; doublescan (bit 5) halves it.
                if (u32::from(m.mode_flags) & 0x10) != 0 {
                    f *= 2.0;
                }
                if (u32::from(m.mode_flags) & 0x20) != 0 {
                    f /= 2.0;
                }
                f.round().clamp(15.0, 480.0) as u32
            } else {
                60
            };
            (m.id, hz)
        })
        .collect();

    let mut monitors = Vec::new();
    for &output in &res.outputs {
        let Some(info) = conn
            .randr_get_output_info(output, res.config_timestamp)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            continue;
        };
        if info.crtc == 0 || info.connection != x11rb::protocol::randr::Connection::CONNECTED {
            continue;
        }
        let Some(crtc) = conn
            .randr_get_crtc_info(info.crtc, res.config_timestamp)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            continue;
        };
        if crtc.width == 0 || crtc.height == 0 {
            continue;
        }

        let connector = String::from_utf8_lossy(&info.name).into_owned();
        let is_primary = output == primary_out || (primary_out == 0 && monitors.is_empty());
        let refresh_hz = mode_hz_map.get(&crtc.mode).copied().unwrap_or(60);
        let norm = normalize_connector_key(&connector);
        let is_hdr = drm_hdr.get(&norm).copied().unwrap_or(false);
        let label = if is_primary {
            format!("{connector} (Primary)")
        } else {
            connector.clone()
        };

        monitors.push(MonitorInfo {
            id: connector,
            name: label,
            width: u32::from(crtc.width),
            height: u32::from(crtc.height),
            refresh_hz,
            is_primary,
            is_hdr,
            x: i32::from(crtc.x),
            y: i32::from(crtc.y),
        });
    }

    Ok(monitors)
}

fn scan_drm_hdr_map() -> HashMap<String, bool> {
    let mut map = HashMap::new();
    let Ok(entries) = fs::read_dir("/sys/class/drm") else {
        return map;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some((_, conn)) = name.split_once('-') else {
            continue;
        };
        if let Ok(edid) = fs::read(path.join("edid")) {
            map.insert(normalize_connector_key(conn), edid_hints_hdr10(&edid));
        }
    }
    map
}

fn normalize_connector_key(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn enumerate_drm_monitors() -> CaptureResult<Vec<MonitorInfo>> {
    let mut monitors = Vec::new();
    let drm_root = Path::new("/sys/class/drm");
    let Ok(entries) = fs::read_dir(drm_root) else {
        return Ok(monitors);
    };

    let mut dirs: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    dirs.sort();

    let mut next_x: i32 = 0;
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
        let edid = fs::read(path.join("edid")).ok();
        let edid_timing = edid.as_deref().and_then(parse_edid_preferred_timing);

        let (width, height) = modes_raw
            .lines()
            .next()
            .and_then(parse_mode_dims)
            .or_else(|| edid_timing.map(|(w, h, _)| (w, h)))
            .unwrap_or((1920, 1080));

        let refresh_hz = edid_timing.map(|(_, _, hz)| hz).unwrap_or(60);
        let is_hdr = edid.as_deref().is_some_and(edid_hints_hdr10);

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
            refresh_hz,
            is_primary,
            is_hdr,
            x: next_x,
            y: 0,
        });
        next_x = next_x.saturating_add(width as i32);
    }

    Ok(monitors)
}

fn parse_mode_dims(line: &str) -> Option<(u32, u32)> {
    let trimmed = line.trim().trim_end_matches('i').trim_end_matches('p');
    let (w, h) = trimmed.split_once('x')?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

/// Parses EDID 1.3/1.4 preferred Detailed Timing Descriptor (bytes 54..72) for real refresh Hz.
pub(crate) fn parse_edid_preferred_timing(edid: &[u8]) -> Option<(u32, u32, u32)> {
    if edid.len() < 72 {
        return None;
    }
    let dtd = &edid[54..72];
    let pixel_clock_10khz = u32::from(u16::from_le_bytes([dtd[0], dtd[1]]));
    if pixel_clock_10khz == 0 {
        return None;
    }
    let h_active = u32::from(dtd[2]) | (u32::from(dtd[4] & 0xF0) << 4);
    let h_blank = u32::from(dtd[3]) | (u32::from(dtd[4] & 0x0F) << 8);
    let v_active = u32::from(dtd[5]) | (u32::from(dtd[7] & 0xF0) << 4);
    let v_blank = u32::from(dtd[6]) | (u32::from(dtd[7] & 0x0F) << 8);
    let h_total = h_active + h_blank;
    let v_total = v_active + v_blank;
    if h_active == 0 || v_active == 0 || h_total == 0 || v_total == 0 {
        return None;
    }
    let pixel_clock_hz = u64::from(pixel_clock_10khz) * 10_000;
    let hz = ((pixel_clock_hz as f64) / ((u64::from(h_total) * u64::from(v_total)) as f64))
        .round()
        .clamp(15.0, 480.0) as u32;
    Some((h_active, v_active, hz))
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
    fn parses_edid_dtd_exact_144hz_timing() {
        let mut edid = vec![0u8; 128];
        // 1920x1080 @ 144 Hz: pixel clock ~325.08 MHz (32508 * 10 kHz), h_blank=160, v_blank=64
        // h_total=2080, v_total=1144 -> 325,080,000 / (2080*1144) = 136.6 -> let's use 34270 (144 Hz)
        let clk: u16 = 34270;
        edid[54..56].copy_from_slice(&clk.to_le_bytes());
        let h_act: u16 = 1920;
        let h_blk: u16 = 160;
        let v_act: u16 = 1080;
        let v_blk: u16 = 64;
        edid[56] = (h_act & 0xFF) as u8;
        edid[57] = (h_blk & 0xFF) as u8;
        edid[58] = (((h_act >> 8) & 0x0F) << 4) as u8 | ((h_blk >> 8) & 0x0F) as u8;
        edid[59] = (v_act & 0xFF) as u8;
        edid[60] = (v_blk & 0xFF) as u8;
        edid[61] = (((v_act >> 8) & 0x0F) << 4) as u8 | ((v_blk >> 8) & 0x0F) as u8;

        assert_eq!(parse_edid_preferred_timing(&edid), Some((1920, 1080, 144)));
    }

    #[test]
    fn detects_cta861_hdr10_pq_static_metadata_in_edid() {
        let mut edid = vec![0u8; 256];
        assert!(!edid_hints_hdr10(&edid));

        edid[128] = 0x02;
        edid[130] = 10;
        edid[132] = (7 << 5) | 3;
        edid[133] = 0x06;
        edid[134] = 0x04;
        assert!(edid_hints_hdr10(&edid));
    }
}
