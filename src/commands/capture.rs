use std::{
    path::PathBuf,
    process::{Command, Stdio},
};

use crate::domain::config::Config;
use crate::domain::error::{AppError, Result};
use crate::domain::geometry::{
    clamp_crop, logical_to_physical, monitor_origin, parse_slurp_geometry,
};
use crate::domain::types::{MonitorInfo, ScreenRect, WindowInfo};
use crate::platform::capture::{screencopy, toplevel_export};
use crate::platform::system::cmd::CMD_SLURP;
use crate::platform::system::compositor::{self, CompositorBackend, CompositorKind};

fn slurp_region() -> Result<String> {
    let output = Command::new(CMD_SLURP)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| AppError::CommandNotFound(CMD_SLURP.to_string(), e))?;

    if !output.status.success() {
        if output.status.code() == Some(1) {
            return Err(AppError::UserCancelled);
        }
        return Err(AppError::CommandFailed(
            CMD_SLURP.to_string(),
            output.status,
        ));
    }

    let region = String::from_utf8(output.stdout)
        .map_err(|_| AppError::Other("slurp output is not valid UTF-8".to_string()))?
        .trim()
        .to_owned();

    if region.is_empty() {
        return Err(AppError::EmptyGeometry);
    }

    Ok(region)
}

pub fn capture_crop(cfg: &Config) -> Result<PathBuf> {
    // Fetch monitor layout before blocking on slurp so the layout snapshot used to
    // interpret slurp's logical coordinates stays stable while the user selects.
    let backend = compositor::detect()?;
    let monitors = backend.monitors()?;
    let region = slurp_region()?;
    let (slurp_x, slurp_y, req_w, req_h) = parse_slurp_geometry(&region)?;

    // capture_all_monitors places (min_x, min_y) at image pixel (0, 0).
    // Slurp returns global logical coordinates, so we must subtract the origin
    // to get image-space coordinates. This matters for multi-monitor layouts
    // where some monitors sit at negative logical positions.
    let (min_x, min_y) = monitor_origin(&monitors);
    let x = (slurp_x - min_x).max(0) as u32;
    let y = (slurp_y - min_y).max(0) as u32;
    if slurp_x < min_x || slurp_y < min_y {
        eprintln!(
            "warning: crop origin ({slurp_x},{slurp_y}) is before monitor origin ({min_x},{min_y}), clamped to ({x},{y})"
        );
    }

    let full_img = screencopy::capture_all_monitors(&monitors)?;

    let (w, h, was_clamped) = clamp_crop(x, y, req_w, req_h, full_img.width(), full_img.height());
    if was_clamped {
        eprintln!(
            "warning: crop region ({slurp_x},{slurp_y} {req_w}x{req_h}) exceeds image bounds ({}x{}), clamped to {w}x{h}",
            full_img.width(),
            full_img.height(),
        );
    }
    if w == 0 || h == 0 {
        return Err(AppError::Other(format!(
            "Crop region ({slurp_x},{slurp_y} {req_w}x{req_h}) is entirely outside the image bounds ({}x{})",
            full_img.width(),
            full_img.height(),
        )));
    }

    let cropped = ::image::imageops::crop_imm(&full_img, x, y, w, h).to_image();
    let path = cfg.output_path();
    cropped.save(&path).map_err(AppError::from)?;
    Ok(path)
}

pub fn capture_window(cfg: &Config) -> Result<PathBuf> {
    capture_window_selection(cfg, None)
}

fn find_addressed_window(
    windows: Vec<WindowInfo>,
    kind: CompositorKind,
    address: &str,
) -> Result<WindowInfo> {
    let (parsed, expected) = match kind {
        CompositorKind::Hyprland => (
            address
                .strip_prefix("0x")
                .or_else(|| address.strip_prefix("0X"))
                .filter(|digits| digits.bytes().all(|byte| byte.is_ascii_hexdigit()))
                .and_then(|digits| u64::from_str_radix(digits, 16).ok()),
            "a 0x-prefixed hexadecimal Hyprland window address",
        ),
        CompositorKind::Mango => (
            address
                .bytes()
                .all(|byte| byte.is_ascii_digit())
                .then(|| address.parse::<u64>().ok())
                .flatten(),
            "a decimal MangoWM client ID",
        ),
    };
    let id = parsed
        .filter(|id| *id != 0)
        .ok_or_else(|| AppError::InvalidWindowAddress {
            address: address.to_owned(),
            expected,
        })?;

    windows
        .into_iter()
        .find(|window| window.address == id)
        .ok_or_else(|| AppError::WindowNotVisible(address.to_owned()))
}

fn window_crop_bounds(
    mon_img: &screencopy::RgbaImage,
    mon: &MonitorInfo,
    window: ScreenRect,
    compositor: CompositorKind,
) -> Result<(u32, u32, u32, u32)> {
    // Derive scale from actual frame dimensions (handles HiDPI without a separate field).
    if mon.rect.w <= 0 || mon.rect.h <= 0 {
        return Err(AppError::Other(format!(
            "Monitor '{}' has invalid dimensions ({}x{}) in compositor IPC data",
            mon.name, mon.rect.w, mon.rect.h
        )));
    }
    let rel_x = (window.x - mon.rect.x).max(0) as u32;
    let rel_y = (window.y - mon.rect.y).max(0) as u32;
    let win_w = window.w.max(0) as u32;
    let win_h = window.h.max(0) as u32;

    let (phys_x, phys_y, phys_w, phys_h) = if compositor == CompositorKind::Hyprland {
        let (x, w) = window_axis_pixels(rel_x, win_w, mon.rect.w as u32, mon_img.width());
        let (y, h) = window_axis_pixels(rel_y, win_h, mon.rect.h as u32, mon_img.height());
        (x, y, w, h)
    } else {
        let scale_x = f64::from(mon_img.width()) / f64::from(mon.rect.w);
        let scale_y = f64::from(mon_img.height()) / f64::from(mon.rect.h);
        let x = logical_to_physical(rel_x, scale_x);
        let y = logical_to_physical(rel_y, scale_y);
        let w = logical_to_physical(win_w, scale_x).min(mon_img.width().saturating_sub(x));
        let h = logical_to_physical(win_h, scale_y).min(mon_img.height().saturating_sub(y));
        (x, y, w, h)
    };

    if phys_w == 0 || phys_h == 0 {
        return Err(AppError::Other(
            "Window crop region is entirely outside the monitor image bounds".to_string(),
        ));
    }

    Ok((phys_x, phys_y, phys_w, phys_h))
}

fn window_axis_pixels(
    start: u32,
    length: u32,
    logical_size: u32,
    physical_size: u32,
) -> (u32, u32) {
    let end = start.saturating_add(length).min(logical_size);
    let start = start.min(logical_size);
    let scale =
        |point| (u64::from(point) * u64::from(physical_size) / u64::from(logical_size)) as u32;
    let first = scale(start);
    if start == end || physical_size == 0 {
        return (first, 0);
    }
    // At sub-1 scale the exclusive edge can share the last logical pixel's
    // sample, so advance past that sample to retain it in the crop.
    let last = if physical_size < logical_size {
        scale(end - 1) + 1
    } else {
        scale(end)
    };
    (first, last - first)
}

pub fn capture_window_selection(cfg: &Config, address: Option<&str>) -> Result<PathBuf> {
    let backend = compositor::detect()?;
    let (target, monitors) = if let Some(address) = address {
        let monitors = backend.monitors()?;
        let windows = backend.window_snapshot()?.visible_windows(&monitors);
        let target = find_addressed_window(windows, backend.kind(), address)?;
        (target, monitors)
    } else {
        (backend.active_window()?, backend.monitors()?)
    };

    if cfg.window_use_toplevel_export && backend.kind() == CompositorKind::Hyprland {
        // The export protocol needs the title and class, which the visible
        // window snapshot provides. The active-window query only supplies geometry.
        let windows;
        let export_window = if address.is_some() {
            Some(&target)
        } else {
            windows = backend.window_snapshot()?.visible_windows(&monitors);
            target.find_matching_window(&windows)
        };

        if let Some(window) = export_window {
            let path = cfg.output_path();
            match toplevel_export::capture_toplevel_to_path(window, &path) {
                Ok(()) => return Ok(path),
                Err(e) => {
                    eprintln!(
                        "[hyprcrop] toplevel export failed ({}), falling back to screencopy",
                        e
                    );
                }
            }
        }
    }

    // Fallback: screencopy + crop (includes overlapping windows).
    let border_size = if cfg.capture_window_border {
        backend.border_style().border_size
    } else {
        0
    };

    let win_rect = target.rect.expand(border_size);

    let win_x = win_rect.x;
    let win_y = win_rect.y;

    // Identify the monitor that contains the window's top-left corner.
    // Windows spanning multiple monitors are captured from the monitor containing their top-left corner only.
    let mon = monitors
        .iter()
        .find(|m| {
            win_x >= m.rect.x
                && win_y >= m.rect.y
                && win_x < m.rect.x + m.rect.w
                && win_y < m.rect.y + m.rect.h
        })
        .ok_or_else(|| AppError::Other("Could not find monitor for window".to_string()))?;

    let mon_img = screencopy::capture_monitor_for_scene(mon)?;

    let (phys_x, phys_y, phys_w, phys_h) =
        window_crop_bounds(&mon_img, mon, win_rect, backend.kind())?;

    let cropped = ::image::imageops::crop_imm(&mon_img, phys_x, phys_y, phys_w, phys_h).to_image();
    let path = cfg.output_path();
    cropped.save(&path).map_err(AppError::from)?;
    Ok(path)
}

pub fn capture_monitor(cfg: &Config) -> Result<PathBuf> {
    let backend = compositor::detect()?;
    let focused = backend
        .monitors()?
        .into_iter()
        .find(|m| m.focused)
        .ok_or(AppError::NoFocusedMonitor)?;

    let img = screencopy::capture_monitor_for_scene(&focused)?;
    let path = cfg.output_path();
    img.save(&path).map_err(AppError::from)?;
    Ok(path)
}

pub fn capture_all(cfg: &Config) -> Result<PathBuf> {
    let backend = compositor::detect()?;
    let monitors = backend.monitors()?;
    let img = screencopy::capture_all_monitors(&monitors)?;

    let path = cfg.output_path();
    img.save(&path).map_err(AppError::from)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::types::WorkspaceId;
    use crate::platform::system::hyprland::HyprClient;

    fn visible_hyprland_windows() -> Vec<WindowInfo> {
        let client = |address: &str, workspace: i64, focus_history_id: i64| HyprClient {
            hidden: false,
            workspace: WorkspaceId::Legacy { id: workspace },
            at: [10, 10],
            size: [100, 100],
            title: address.to_owned(),
            class: "terminal".to_owned(),
            floating: true,
            pinned: false,
            focus_history_id,
            address: address.to_owned(),
        };
        let clients = vec![
            client("0x12", 1, 0),
            client("0x2a", 1, 1),
            client("0x34", 2, 2),
            client("", 1, 3),
            HyprClient {
                hidden: true,
                ..client("0x56", 1, 4)
            },
        ];
        let monitors = [MonitorInfo {
            screencopy_transform: 0,
            rect: ScreenRect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1080,
            },
            name: "DP-1".to_owned(),
            focused: true,
            active_workspace: WorkspaceId::Legacy { id: 1 },
            special_workspace: None,
        }];
        compositor::WindowSnapshot::Hyprland(clients).visible_windows(&monitors)
    }

    #[test]
    fn hyprland_window_crop_maps_both_fractional_edges() {
        use crate::platform::system::hyprland::parse_scene_monitors;

        let monitors = parse_scene_monitors(serde_json::from_str(r#"[
            {"name":"DP-1","x":-4,"y":8,"width":6,"height":6,"scale":1.5,"focused":true,"activeWorkspace":{"id":1}}
        ]"#).unwrap(), Some((0, 57, 2)), &Default::default());
        let image =
            screencopy::RgbaImage::from_fn(6, 6, |x, y| image::Rgba([x as u8, y as u8, 0, 255]));
        let window = ScreenRect {
            x: -3,
            y: 9,
            w: 1,
            h: 1,
        };
        let (x, y, w, h) =
            window_crop_bounds(&image, &monitors[0], window, CompositorKind::Hyprland).unwrap();
        let crop = ::image::imageops::crop_imm(&image, x, y, w, h).to_image();
        assert_eq!(crop.dimensions(), (2, 2));
        assert_eq!(crop.get_pixel(0, 0).0, [1, 1, 0, 255]);
        assert_eq!(crop.get_pixel(1, 1).0, [2, 2, 0, 255]);

        let frozen = screencopy::compose_region(
            &monitors,
            &[screencopy::FrameRef {
                width: 6,
                height: 6,
                pixels: image.as_raw(),
            }],
            Some(ScreenRect {
                x: 1,
                y: 1,
                w: 1,
                h: 1,
            }),
        )
        .unwrap();
        assert_eq!(frozen.get_pixel(0, 0), crop.get_pixel(0, 0));
    }

    #[test]
    fn hyprland_sub_one_window_crop_includes_every_selected_sample() {
        assert_eq!(window_axis_pixels(0, 1, 10, 8), (0, 1));
        assert_eq!(window_axis_pixels(2, 4, 10, 8), (1, 4));
        assert_eq!(window_axis_pixels(9, 2, 10, 8), (7, 1));
        assert_eq!(window_axis_pixels(5, 0, 10, 8), (4, 0));
    }

    #[test]
    fn finds_exact_hyprland_address_even_when_windows_share_geometry() {
        let target = find_addressed_window(
            visible_hyprland_windows(),
            CompositorKind::Hyprland,
            "0X002A",
        )
        .unwrap();
        assert_eq!(target.title, "0x2a");
        assert_eq!(target.focus_history_id, Some(1));
    }

    #[test]
    fn rejects_hidden_or_unknown_addresses() {
        for address in ["0x34", "0x56", "0x99"] {
            let result = find_addressed_window(
                visible_hyprland_windows(),
                CompositorKind::Hyprland,
                address,
            );
            assert!(matches!(result, Err(AppError::WindowNotVisible(_))));
        }
    }

    #[test]
    fn rejects_invalid_hyprland_addresses() {
        for address in [
            "",
            "0x",
            "0x0",
            "0x-12",
            "0x+12",
            "0xzz",
            "0x10000000000000000",
            "12",
        ] {
            let result = find_addressed_window(
                visible_hyprland_windows(),
                CompositorKind::Hyprland,
                address,
            );
            assert!(matches!(result, Err(AppError::InvalidWindowAddress { .. })));
        }
    }

    #[test]
    fn finds_mango_client_by_decimal_id() {
        let windows = visible_hyprland_windows();
        let target = find_addressed_window(windows.clone(), CompositorKind::Mango, "42").unwrap();
        assert_eq!(target.address, 42);
        assert!(matches!(
            find_addressed_window(windows, CompositorKind::Mango, "0x2a"),
            Err(AppError::InvalidWindowAddress { .. })
        ));
    }
}
