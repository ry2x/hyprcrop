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

use crate::platform::capture::output::save_png;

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
    save_png(&cropped, &cfg.output_path())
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

    let axis_pixels = |start: u32, length: u32, logical_size, physical_size| {
        // Retain the last sampled pixel at the monitor edge or below unit scale.
        if compositor == CompositorKind::Hyprland
            || physical_size < logical_size
            || start.saturating_add(length) >= logical_size
        {
            return window_axis_pixels(start, length, logical_size, physical_size);
        }

        let scale = f64::from(physical_size) / f64::from(logical_size);
        let first = logical_to_physical(start, scale);
        let length = logical_to_physical(length, scale).min(physical_size.saturating_sub(first));
        (first, length)
    };
    let (phys_x, phys_w) = axis_pixels(rel_x, win_w, mon.rect.w as u32, mon_img.width());
    let (phys_y, phys_h) = axis_pixels(rel_y, win_h, mon.rect.h as u32, mon_img.height());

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

fn window_capture_region(
    mut monitors: Vec<MonitorInfo>,
    window: ScreenRect,
    border_size: u32,
) -> Result<(Vec<MonitorInfo>, ScreenRect)> {
    // A border alone must not pull in another output or make an offscreen window visible.
    monitors.retain(|monitor| window.intersection(monitor.rect).is_some());
    let offscreen = || AppError::Other("Window is entirely outside all monitor bounds".to_owned());
    if monitors.is_empty() {
        return Err(offscreen());
    }
    let bounds = screencopy::logical_bounds(&monitors)?;
    let region = window
        .expand(border_size)
        .intersection(bounds)
        .ok_or_else(offscreen)?;
    // Mirrored or overlapping outputs may show the same crop. Keep native
    // resolution if a single frame already contains the entire visible region.
    if let Some(index) = monitors
        .iter()
        .position(|monitor| region.intersection(monitor.rect) == Some(region))
    {
        monitors.swap(0, index);
        monitors.truncate(1);
    }
    Ok((monitors, region))
}

fn compose_window_span(
    monitors: &[MonitorInfo],
    frames: &[screencopy::CapturedFrame],
    mut region: ScreenRect,
) -> Result<screencopy::RgbaImage> {
    // compose_region expects coordinates relative to the captured outputs only.
    let (x, y) = monitor_origin(monitors);
    region.x -= x;
    region.y -= y;
    let frames: Vec<_> = frames
        .iter()
        .map(|frame| screencopy::FrameRef {
            width: frame.width,
            height: frame.height,
            pixels: &frame.pixels,
        })
        .collect();
    screencopy::compose_region(monitors, &frames, Some(region))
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
            match toplevel_export::capture_toplevel(window) {
                Ok(img) => return save_png(&img, &path),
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

    let (outputs, region) = window_capture_region(monitors, target.rect, border_size)?;
    let cropped = if let [mon] = outputs.as_slice() {
        let image = screencopy::capture_monitor_for_scene(mon)?;
        let (x, y, w, h) = window_crop_bounds(&image, mon, region, backend.kind())?;
        image::imageops::crop_imm(&image, x, y, w, h).to_image()
    } else {
        let frames = screencopy::capture_all_monitors_physical(&outputs)?;
        compose_window_span(&outputs, &frames, region)?
    };
    save_png(&cropped, &cfg.output_path())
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
    save_png(&img, &path)
}

pub fn capture_all(cfg: &Config) -> Result<PathBuf> {
    let backend = compositor::detect()?;
    let monitors = backend.monitors()?;
    let img = screencopy::capture_all_monitors(&monitors)?;

    save_png(&img, &cfg.output_path())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::types::WorkspaceId;
    use crate::platform::system::hyprland::HyprClient;

    fn monitor_at(x: i32) -> MonitorInfo {
        MonitorInfo {
            rect: ScreenRect {
                x,
                y: 0,
                w: 1920,
                h: 1080,
            },
            screencopy_transform: 0,
            name: format!("monitor-{x}"),
            focused: true,
            active_workspace: WorkspaceId::Legacy { id: 1 },
            special_workspace: None,
        }
    }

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
    fn window_capture_clips_an_offscreen_corner_at_native_resolution() {
        let monitors = [monitor_at(0)];
        let window = ScreenRect {
            x: -50,
            y: 100,
            w: 300,
            h: 200,
        };
        let (outputs, region) = window_capture_region(monitors.to_vec(), window, 0).unwrap();
        assert_eq!(outputs, monitors);
        assert_eq!(
            region,
            ScreenRect {
                x: 0,
                w: 250,
                ..window
            }
        );

        let frame = screencopy::RgbaImage::new(3840, 2160);
        for compositor in [CompositorKind::Hyprland, CompositorKind::Mango] {
            let crop = window_crop_bounds(&frame, &outputs[0], region, compositor).unwrap();
            assert_eq!(crop, (0, 200, 500, 400));
        }
    }

    #[test]
    fn window_capture_clips_borders_to_the_output_with_the_window() {
        let monitors = [monitor_at(-1920), monitor_at(0)];
        let window = ScreenRect {
            x: 0,
            y: 0,
            w: 300,
            h: 200,
        };
        let expected = ScreenRect {
            w: 304,
            h: 204,
            ..window
        };

        for outputs in [&monitors[1..], &monitors[..]] {
            let (selected, region) = window_capture_region(outputs.to_vec(), window, 4).unwrap();
            assert_eq!(selected, &monitors[1..]);
            assert_eq!(region, expected);
        }
    }

    #[test]
    fn window_capture_rejects_a_fully_offscreen_window() {
        let monitors = [monitor_at(0)];
        let window = ScreenRect {
            x: -300,
            y: 100,
            w: 300,
            h: 200,
        };
        let error = window_capture_region(monitors.into(), window, 4).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Window is entirely outside all monitor bounds")
        );
    }

    #[test]
    fn window_capture_keeps_one_native_frame_when_outputs_overlap() {
        let window = ScreenRect {
            x: 1800,
            y: 10,
            w: 300,
            h: 200,
        };
        let primary = monitor_at(960);
        let mirror = MonitorInfo {
            name: "mirror".into(),
            ..primary.clone()
        };
        for monitors in [
            vec![primary.clone(), mirror],
            vec![monitor_at(0), primary.clone()],
        ] {
            let (outputs, region) = window_capture_region(monitors, window, 0).unwrap();
            assert_eq!(outputs, std::slice::from_ref(&primary));
            assert_eq!(region, window);
        }
    }

    #[test]
    fn window_capture_includes_both_sides_of_an_adjacent_output_boundary() {
        let monitors = [monitor_at(0), monitor_at(1920)];
        let window = ScreenRect {
            x: 1800,
            y: 0,
            w: 300,
            h: 200,
        };
        let (outputs, region) = window_capture_region(monitors.to_vec(), window, 0).unwrap();
        assert_eq!(outputs, monitors);
        assert_eq!(region, window);
        assert_eq!(
            region.intersection(outputs[0].rect),
            Some(ScreenRect { w: 120, ..window })
        );
        assert_eq!(
            region.intersection(outputs[1].rect),
            Some(ScreenRect {
                x: 1920,
                w: 180,
                ..window
            })
        );

        let (outputs, region) =
            window_capture_region(monitors.to_vec(), ScreenRect { y: -50, ..window }, 0).unwrap();
        assert_eq!(outputs, monitors);
        assert_eq!(region, ScreenRect { h: 150, ..window });
    }

    #[test]
    fn window_span_samples_mixed_dpi_frames_relative_to_selected_outputs() {
        let mut left = monitor_at(-4);
        left.rect = ScreenRect {
            x: -4,
            y: -1,
            w: 4,
            h: 3,
        };
        let mut right = monitor_at(0);
        right.rect = ScreenRect {
            x: 0,
            y: 0,
            w: 4,
            h: 3,
        };
        let window = ScreenRect {
            x: -2,
            y: -1,
            w: 4,
            h: 4,
        };
        let monitors = vec![monitor_at(-1924), left, right];
        let (outputs, region) = window_capture_region(monitors, window, 0).unwrap();
        assert_eq!(outputs.len(), 2);
        let frames = [(4, 3), (8, 6)].map(|(width, height)| screencopy::CapturedFrame {
            width,
            height,
            pixels: screencopy::RgbaImage::from_fn(width, height, |x, y| {
                image::Rgba([width as u8, x as u8, y as u8, 255])
            })
            .into_raw(),
        });
        let result = compose_window_span(&outputs, &frames, region).unwrap();
        assert_eq!(result.dimensions(), (4, 4));
        assert_eq!(result.get_pixel(0, 0).0, [4, 2, 0, 255]);
        assert_eq!(result.get_pixel(1, 2).0, [4, 3, 2, 255]);
        assert_eq!(result.get_pixel(2, 1).0, [8, 0, 0, 255]);
        assert_eq!(result.get_pixel(3, 3).0, [8, 2, 4, 255]);
        // The staggered outputs leave opposite corners uncovered.
        assert_eq!(result.get_pixel(3, 0).0, [0; 4]);
        assert_eq!(result.get_pixel(0, 3).0, [0; 4]);
    }

    #[test]
    fn mango_window_crop_reaches_the_physical_edge_at_fractional_scale() {
        let mut monitor = monitor_at(0);
        monitor.rect.w = 4;
        monitor.rect.h = 4;
        let monitors = [monitor];
        let window = ScreenRect {
            x: 1,
            y: 1,
            w: 4,
            h: 4,
        };
        let (outputs, region) = window_capture_region(monitors.into(), window, 0).unwrap();
        let frame = screencopy::RgbaImage::new(6, 6);
        let crop = window_crop_bounds(&frame, &outputs[0], region, CompositorKind::Mango).unwrap();
        assert_eq!(crop, (1, 1, 5, 5));
    }

    #[test]
    fn mango_window_crop_preserves_a_visible_strip_below_unit_scale() {
        let mut monitor = monitor_at(0);
        monitor.rect.w = 10;
        monitor.rect.h = 10;
        let monitors = [monitor];
        let window = ScreenRect {
            x: -3,
            y: 2,
            w: 4,
            h: 4,
        };
        let (outputs, region) = window_capture_region(monitors.into(), window, 0).unwrap();
        let frame = screencopy::RgbaImage::new(8, 8);
        let crop = window_crop_bounds(&frame, &outputs[0], region, CompositorKind::Mango).unwrap();
        assert_eq!(crop, (0, 1, 1, 4));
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
