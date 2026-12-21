use wayland_client::{
    Dispatch, Proxy, QueueHandle, WEnum, delegate_noop,
    protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool},
};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1, zwlr_screencopy_manager_v1,
};

use crate::domain::error::{AppError, Result};
use crate::domain::types::{MonitorInfo, ScreenRect};
use image::{ImageBuffer, Rgba, imageops};
use memmap2::MmapMut;
use std::collections::HashMap;
use std::time::Duration;

pub struct CaptureState {
    pub shm: Option<wl_shm::WlShm>,
    pub screencopy_manager: Option<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1>,
    pub xdg_output_manager: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    pub outputs: Vec<OutputInfo>,
    pub frames: Vec<FrameInfo>,
}

pub struct OutputInfo {
    pub output: wl_output::WlOutput,
    pub name: Option<String>,
    pub xdg_output: Option<zxdg_output_v1::ZxdgOutputV1>,
    pub logical_size: Option<(i32, i32)>,
}

pub struct FrameInfo {
    pub frame: zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: Option<WEnum<wl_shm::Format>>,
    pub y_invert: bool,
    pub ready: bool,
    pub failed: bool,
    /// Populated when `failed` is true; carries diagnostic context.
    pub error_msg: Option<String>,
    pub mmap: Option<MmapMut>,
    pub buffer: Option<wl_buffer::WlBuffer>,
    pub name: String,
}

impl Default for CaptureState {
    fn default() -> Self {
        Self::new()
    }
}

impl CaptureState {
    pub fn new() -> Self {
        Self {
            shm: None,
            screencopy_manager: None,
            xdg_output_manager: None,
            outputs: Vec::new(),
            frames: Vec::new(),
        }
    }
}

struct CaptureResources(CaptureState);

impl Drop for CaptureResources {
    fn drop(&mut self) {
        let state = &self.0;
        for frame in &state.frames {
            frame.frame.destroy();
            if let Some(buffer) = &frame.buffer {
                buffer.destroy();
            }
        }
        for output in &state.outputs {
            if let Some(xdg_output) = &output.xdg_output {
                xdg_output.destroy();
            }
            if output.output.version() >= 3 {
                output.output.release();
            }
        }
        if let Some(manager) = &state.xdg_output_manager {
            manager.destroy();
        }
        if let Some(manager) = &state.screencopy_manager {
            manager.destroy();
        }
        if let Some(shm) = &state.shm
            && shm.version() >= 2
        {
            shm.release();
        }
    }
}

use super::wl_shared;

/// Discover globals and resolve xdg-output names.
fn init_wayland(
    session: &mut wl_shared::WaylandSession,
) -> Result<(wayland_client::EventQueue<CaptureState>, CaptureResources)> {
    let mut resources = CaptureResources(CaptureState::new());
    let state = &mut resources.0;
    let mut event_queue = session.discover_globals(state)?;
    let qh = event_queue.handle();

    let xdg_mgr = state
        .xdg_output_manager
        .as_ref()
        .ok_or_else(|| AppError::Wayland("zxdg_output_manager_v1 not available".to_string()))?
        .clone();

    for out in &mut state.outputs {
        out.xdg_output = Some(xdg_mgr.get_xdg_output(&out.output, &qh, ()));
    }

    event_queue
        .roundtrip(state)
        .map_err(|e| AppError::Wayland(format!("Wayland roundtrip failed: {e}")))?;

    Ok((event_queue, resources))
}

/// Fetch logical sizes from the same output discovery used for screencopy.
pub(crate) fn output_logical_sizes() -> Result<HashMap<String, (i32, i32)>> {
    let mut session = wl_shared::connect_wayland()?;
    let (_, resources) = init_wayland(&mut session)?;
    Ok(resources
        .0
        .outputs
        .iter()
        .filter_map(|out| Some((out.name.clone()?, out.logical_size?)))
        .collect())
}

// --- Dispatch impls ---

impl Dispatch<wl_registry::WlRegistry, ()> for CaptureState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &wayland_client::Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_output" => {
                    // Version 3 adds the release request. Xdg-output still supplies names.
                    let output =
                        registry.bind::<wl_output::WlOutput, _, _>(name, version.min(3), qh, ());
                    state.outputs.push(OutputInfo {
                        output,
                        name: None,
                        xdg_output: None,
                        logical_size: None,
                    });
                }
                "wl_shm" => {
                    state.shm =
                        Some(registry.bind::<wl_shm::WlShm, _, _>(name, version.min(2), qh, ()));
                }
                "zwlr_screencopy_manager_v1" => {
                    state.screencopy_manager = Some(
                        registry.bind::<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1, _, _>(
                            name,
                            version.min(1),
                            qh,
                            (),
                        ),
                    );
                }
                "zxdg_output_manager_v1" => {
                    // Cap at v3 (crate maximum); bind only what the compositor supports
                    // to avoid a protocol error on compositors that expose v1/v2 only.
                    state.xdg_output_manager = Some(
                        registry.bind::<zxdg_output_manager_v1::ZxdgOutputManagerV1, _, _>(
                            name,
                            version.min(3),
                            qh,
                            (),
                        ),
                    );
                }
                _ => {}
            }
        }
    }
}

delegate_noop!(CaptureState: ignore wl_output::WlOutput);
delegate_noop!(CaptureState: ignore wl_shm::WlShm);
delegate_noop!(CaptureState: zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1);
delegate_noop!(CaptureState: zxdg_output_manager_v1::ZxdgOutputManagerV1);

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, ()> for CaptureState {
    fn event(
        state: &mut Self,
        xdg_output: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        _: &(),
        _: &wayland_client::Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(out) = state
            .outputs
            .iter_mut()
            .find(|out| out.xdg_output.as_ref() == Some(xdg_output))
        else {
            return;
        };
        match event {
            zxdg_output_v1::Event::Name { name } => out.name = Some(name),
            zxdg_output_v1::Event::LogicalSize { width, height } if width > 0 && height > 0 => {
                out.logical_size = Some((width, height));
            }
            _ => {}
        }
    }
}

impl Dispatch<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1, ()> for CaptureState {
    fn event(
        state: &mut Self,
        frame: &zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &wayland_client::Connection,
        qh: &QueueHandle<Self>,
    ) {
        let Some(fi_idx) = state.frames.iter().position(|f| &f.frame == frame) else {
            return;
        };

        match event {
            zwlr_screencopy_frame_v1::Event::Buffer {
                format,
                width,
                height,
                stride,
            } => {
                // Reject unsupported layouts before allocating the capture buffer.
                let shm_format = match format {
                    WEnum::Value(
                        v @ (wl_shm::Format::Argb8888
                        | wl_shm::Format::Xrgb8888
                        | wl_shm::Format::Abgr8888
                        | wl_shm::Format::Xbgr8888
                        | wl_shm::Format::Rgb888
                        | wl_shm::Format::Bgr888),
                    ) => v,
                    _ => {
                        state.frames[fi_idx].failed = true;
                        state.frames[fi_idx].error_msg =
                            Some(format!("unsupported shm format: {format:?}"));
                        return;
                    }
                };

                let shm = match state.shm.as_ref() {
                    Some(s) => s.clone(),
                    None => {
                        state.frames[fi_idx].failed = true;
                        state.frames[fi_idx].error_msg =
                            Some("wl_shm global not available".to_string());
                        return;
                    }
                };

                match wl_shared::alloc_shm_buffer(&shm, width, height, stride, shm_format, qh) {
                    Ok((mmap, buffer)) => {
                        frame.copy(&buffer);
                        let fi = &mut state.frames[fi_idx];
                        fi.format = Some(WEnum::Value(shm_format));
                        fi.width = width;
                        fi.height = height;
                        fi.stride = stride;
                        fi.buffer = Some(buffer);
                        fi.mmap = Some(mmap);
                    }
                    Err(e) => {
                        let fi = &mut state.frames[fi_idx];
                        fi.failed = true;
                        fi.error_msg = Some(e.to_string());
                    }
                }
            }
            zwlr_screencopy_frame_v1::Event::Flags { flags } => {
                state.frames[fi_idx].y_invert =
                    u32::from(flags) & zwlr_screencopy_frame_v1::Flags::YInvert.bits() != 0;
            }
            zwlr_screencopy_frame_v1::Event::Ready { .. } => {
                state.frames[fi_idx].ready = true;
            }
            zwlr_screencopy_frame_v1::Event::Failed => {
                state.frames[fi_idx].failed = true;
                state.frames[fi_idx].error_msg =
                    Some("compositor rejected the screencopy request".to_string());
            }
            _ => {}
        }
    }
}

delegate_noop!(CaptureState: wl_shm_pool::WlShmPool);
delegate_noop!(CaptureState: ignore wl_buffer::WlBuffer);

// --- Public capture API ---

/// A physical-resolution monitor capture, tightly packed as RGBA.
///
/// The pixels are stored without stride padding so they can be moved directly
/// into an iced image handle or sampled by deferred composition.
#[derive(Debug)]
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// Borrowed physical-resolution RGBA pixels used to compose the final image.
#[derive(Clone, Copy)]
pub struct FrameRef<'a> {
    pub width: u32,
    pub height: u32,
    pub pixels: &'a [u8],
}

/// Type alias to reduce verbosity of per-monitor capture return types.
pub type RgbaImage = ImageBuffer<Rgba<u8>, Vec<u8>>;

struct ScreencopyBuffer<'a> {
    width: u32,
    height: u32,
    stride: u32,
    format: WEnum<wl_shm::Format>,
    y_invert: bool,
    pixels: &'a [u8],
    name: &'a str,
}

impl FrameInfo {
    fn buffer(&self) -> Result<ScreencopyBuffer<'_>> {
        let pixels = self.mmap.as_deref().ok_or_else(|| {
            AppError::Screencopy(format!("buffer missing for monitor '{}'", self.name))
        })?;
        let format = self.format.ok_or_else(|| {
            AppError::Screencopy(format!("format not set for monitor '{}'", self.name))
        })?;
        Ok(ScreencopyBuffer {
            width: self.width,
            height: self.height,
            stride: self.stride,
            format,
            y_invert: self.y_invert,
            pixels,
            name: &self.name,
        })
    }
}

impl ScreencopyBuffer<'_> {
    fn image(&self) -> Result<RgbaImage> {
        let pixels = wl_shared::rgba_pixels(
            self.pixels,
            self.width,
            self.height,
            self.stride,
            self.format,
            self.y_invert,
        )
        .map_err(|e| AppError::Screencopy(format!("monitor '{}': {e}", self.name)))?;
        RgbaImage::from_raw(self.width, self.height, pixels).ok_or_else(|| {
            AppError::Screencopy(format!(
                "invalid image dimensions for monitor '{}'",
                self.name
            ))
        })
    }

    fn scene_image(&self, monitor: &MonitorInfo) -> Result<RgbaImage> {
        Ok(orient_image(self.image()?, monitor.screencopy_transform))
    }
}

/// Convert native buffer axes to the logical output's axes (clockwise in image coordinates).
fn orient_image(image: RgbaImage, transform: u8) -> RgbaImage {
    let mut oriented = match transform {
        1 | 5 => imageops::rotate90(&image),
        2 | 6 => imageops::rotate180(&image),
        3 | 7 => imageops::rotate270(&image),
        _ => image,
    };
    if matches!(transform, 4..=7) {
        imageops::flip_horizontal_in_place(&mut oriented);
    }
    oriented
}

/// Helper to capture a set of outputs and provide the resulting frames to a closure.
fn capture_frames<F, R>(names: &[&str], f: F) -> Result<R>
where
    F: FnOnce(&[FrameInfo]) -> Result<R>,
{
    let mut session = wl_shared::connect_wayland()?;
    capture_initialized_frames(init_wayland(&mut session)?, names, f)
}

fn capture_initialized_frames<F, R>(
    (mut event_queue, mut resources): (wayland_client::EventQueue<CaptureState>, CaptureResources),
    names: &[&str],
    f: F,
) -> Result<R>
where
    F: FnOnce(&[FrameInfo]) -> Result<R>,
{
    let qh = event_queue.handle();
    let state = &mut resources.0;

    let screencopy_mgr = state
        .screencopy_manager
        .as_ref()
        .ok_or_else(|| AppError::Wayland("zwlr_screencopy_manager_v1 not available".to_string()))?;

    let mut unmatched: Vec<&str> = Vec::new();
    for &name in names {
        match state
            .outputs
            .iter()
            .find(|o| o.name.as_deref() == Some(name))
        {
            Some(output) => {
                let frame = screencopy_mgr.capture_output(0, &output.output, &qh, ());
                state.frames.push(FrameInfo {
                    frame,
                    width: 0,
                    height: 0,
                    stride: 0,
                    format: None,
                    y_invert: false,
                    ready: false,
                    failed: false,
                    error_msg: None,
                    mmap: None,
                    buffer: None,
                    name: name.to_string(),
                });
            }
            None => unmatched.push(name),
        }
    }
    if !unmatched.is_empty() {
        if unmatched.len() == 1 {
            return Err(AppError::Wayland(format!(
                "Monitor '{}' not found",
                unmatched[0]
            )));
        } else {
            return Err(AppError::Wayland(format!(
                "No Wayland output found for monitors: {}",
                unmatched.join(", ")
            )));
        }
    }

    wl_shared::dispatch_until(&mut event_queue, state, Duration::from_secs(10), |s| {
        s.frames.iter().all(|f| f.ready || f.failed)
    })?;

    let failures: Vec<String> = state
        .frames
        .iter()
        .filter(|f| f.failed)
        .map(|f| {
            format!(
                "'{}': {}",
                f.name,
                f.error_msg.as_deref().unwrap_or("unknown error")
            )
        })
        .collect();
    if !failures.is_empty() {
        return Err(AppError::Screencopy(format!(
            "failed for: {}",
            failures.join(", ")
        )));
    }

    f(&state.frames)
}

/// Capture a single monitor at full physical resolution.
pub fn capture_monitor(monitor_name: &str) -> Result<RgbaImage> {
    capture_frames(&[monitor_name], |frames| frames[0].buffer()?.image())
}

/// Capture a monitor in scene orientation, retaining its physical resolution.
pub(crate) fn capture_monitor_for_scene(monitor: &MonitorInfo) -> Result<RgbaImage> {
    capture_frames(&[&monitor.name], |frames| {
        frames[0].buffer()?.scene_image(monitor)
    })
}

/// Logical bounding box of all monitors in global coordinates.
pub(crate) fn logical_bounds(monitors: &[MonitorInfo]) -> Result<ScreenRect> {
    if monitors.is_empty() {
        return Err(AppError::Wayland(
            "No monitors provided to capture".to_string(),
        ));
    }

    let (mut min_x, mut min_y, mut max_x, mut max_y) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
    for monitor in monitors {
        let rect = monitor.rect;
        let invalid_dimensions = || {
            AppError::Wayland(format!(
                "Monitor '{}' has invalid geometry: ({}, {}) {}x{}",
                monitor.name, rect.x, rect.y, rect.w, rect.h
            ))
        };
        if rect.w <= 0 || rect.h <= 0 {
            return Err(invalid_dimensions());
        }
        min_x = min_x.min(rect.x);
        min_y = min_y.min(rect.y);
        max_x = max_x.max(rect.x.checked_add(rect.w).ok_or_else(invalid_dimensions)?);
        max_y = max_y.max(rect.y.checked_add(rect.h).ok_or_else(invalid_dimensions)?);
    }

    let overflow =
        || AppError::Wayland("Monitor layout exceeds the logical coordinate range".into());
    let width = max_x.checked_sub(min_x).ok_or_else(overflow)?;
    let height = max_y.checked_sub(min_y).ok_or_else(overflow)?;
    Ok(ScreenRect {
        x: min_x,
        y: min_y,
        w: width,
        h: height,
    })
}

fn rgba_len(width: u32, height: u32) -> Result<usize> {
    (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| {
            AppError::Screencopy(format!("RGBA image size overflow: {width} × {height}"))
        })
}

fn composite_buffer(width: u32, height: u32) -> Result<Vec<u8>> {
    let len = rgba_len(width, height)?;
    let mut output = Vec::new();
    output
        .try_reserve_exact(len)
        .map_err(|e| AppError::Screencopy(format!("could not allocate composite image: {e}")))?;
    output.resize(len, 0);
    Ok(output)
}

/// Capture all monitors in a single session and return physical-resolution
/// frames in the same order as `monitors`.
///
/// No logical composite is built: freeze mode shows these frames directly and
/// only composes the region the user selects, after the overlay closes.
pub fn capture_all_monitors_physical(monitors: &[MonitorInfo]) -> Result<Vec<CapturedFrame>> {
    let names = validated_monitor_names(monitors)?;
    capture_frames(&names, |frames| collect_physical_frames(frames, monitors))
}

/// Discover Wayland outputs now and request their frames when the closure is called.
pub(crate) fn prepare_physical_capture()
-> Result<impl FnOnce(&[MonitorInfo]) -> Result<Vec<CapturedFrame>>> {
    let mut session = wl_shared::connect_wayland()?;
    // Discovery may run concurrently with Hyprland metadata collection, which
    // also needs Wayland on older releases. Defer setup on shared sockets.
    let initialized = if session.is_inherited() {
        None
    } else {
        Some(init_wayland(&mut session)?)
    };
    Ok(move |monitors: &[MonitorInfo]| {
        let names = validated_monitor_names(monitors)?;
        let Some(initialized) = initialized else {
            return capture_frames(&names, |frames| collect_physical_frames(frames, monitors));
        };
        let (_, CaptureResources(state)) = &initialized;
        if names.iter().any(|name| {
            !state
                .outputs
                .iter()
                .any(|o| o.name.as_deref() == Some(*name))
        }) {
            // IPC may have discovered a newly connected output after the
            // concurrent Wayland discovery finished.
            return capture_frames(&names, |frames| collect_physical_frames(frames, monitors));
        }
        capture_initialized_frames(initialized, &names, |frames| {
            collect_physical_frames(frames, monitors)
        })
    })
}

fn validated_monitor_names(monitors: &[MonitorInfo]) -> Result<Vec<&str>> {
    logical_bounds(monitors)?;
    Ok(monitors.iter().map(|m| m.name.as_str()).collect())
}

fn collect_physical_frames(
    frames: &[FrameInfo],
    monitors: &[MonitorInfo],
) -> Result<Vec<CapturedFrame>> {
    frames
        .iter()
        .zip(monitors)
        .map(|(frame, monitor)| {
            let image = frame.buffer()?.scene_image(monitor)?;
            Ok(CapturedFrame {
                width: image.width(),
                height: image.height(),
                pixels: image.into_raw(),
            })
        })
        .collect()
}

/// Compose the full logical-space image for non-freeze all/crop captures.
/// Convert rows directly from shared memory when the axes already match.
fn compose_from_buffers<'a>(
    buffers: impl Iterator<Item = Result<ScreencopyBuffer<'a>>>,
    monitors: &[MonitorInfo],
) -> Result<RgbaImage> {
    let bounds = logical_bounds(monitors)?;
    let (total_w, total_h) = (bounds.w as u32, bounds.h as u32);
    let mut output = composite_buffer(total_w, total_h)?;

    // capture_frames returns one frame for each requested name, in request order.
    for (mon, buffer) in monitors.iter().zip(buffers) {
        let buffer = buffer?;
        if buffer.width == 0 || buffer.height == 0 {
            return Err(AppError::Screencopy(format!(
                "Monitor '{}' has an empty capture frame",
                mon.name
            )));
        }

        let pixel_size = wl_shared::bytes_per_pixel(buffer.format);
        if pixel_size == 0 {
            return Err(AppError::Screencopy(format!(
                "unsupported format for monitor '{}'",
                buffer.name
            )));
        }

        let oriented = if matches!(mon.screencopy_transform, 1..=7) {
            Some(buffer.scene_image(mon)?)
        } else {
            None
        };
        let (width, height) = oriented
            .as_ref()
            .map_or((buffer.width, buffer.height), RgbaImage::dimensions);
        let log_w = mon.rect.w as usize;
        let log_h = mon.rect.h as usize;
        let phys_xs: Vec<usize> = (0..log_w)
            .map(|lx| {
                ((lx as u64 * width as u64 / log_w as u64) as usize)
                    .min(width.saturating_sub(1) as usize)
            })
            .collect();

        let mut row = Vec::new();
        for ly in 0..log_h {
            let py = ((ly as u64 * height as u64 / log_h as u64) as usize)
                .min(height.saturating_sub(1) as usize);
            let rgba_row = if let Some(image) = &oriented {
                let start = py * width as usize * 4;
                &image.as_raw()[start..start + width as usize * 4]
            } else {
                let buffer_y = wl_shared::shm_row_index(py, height as usize, buffer.y_invert);
                let row_offset = buffer_y * buffer.stride as usize;
                let row_bytes = buffer.width as usize * pixel_size;
                let src = buffer
                    .pixels
                    .get(row_offset..row_offset + row_bytes)
                    .ok_or_else(|| {
                        AppError::Screencopy(format!(
                            "buffer too small for monitor '{}' row {py}",
                            buffer.name
                        ))
                    })?;
                wl_shared::rgba_row(src, buffer.width, buffer.format, &mut row)?;
                &row
            };

            let dst_row = ((mon.rect.y - bounds.y) as usize + ly) * total_w as usize * 4;
            let dst_col = (mon.rect.x - bounds.x) as usize;
            for (lx, &px) in phys_xs.iter().enumerate() {
                let dst = dst_row + (dst_col + lx) * 4;
                let src = px * 4;
                output[dst..dst + 4].copy_from_slice(&rgba_row[src..src + 4]);
            }
        }
    }

    RgbaImage::from_raw(total_w, total_h, output)
        .ok_or_else(|| AppError::Screencopy("failed to build logical composite".to_string()))
}

/// Capture all monitors and composite them into a single image in **logical pixel space**.
///
/// The output dimensions and pixel coordinates match what compositor IPC and slurp report,
/// so crop coordinates can be applied directly without coordinate conversion.
/// HiDPI monitors are downsampled to their logical size during compositing.
pub fn capture_all_monitors(monitors: &[MonitorInfo]) -> Result<RgbaImage> {
    let names: Vec<&str> = monitors.iter().map(|m| m.name.as_str()).collect();
    if names.is_empty() {
        return Err(AppError::Wayland(
            "No monitors provided to capture".to_string(),
        ));
    }

    capture_frames(&names, |frames| {
        compose_from_buffers(frames.iter().map(FrameInfo::buffer), monitors)
    })
}

/// Compose an optional region of the logical-space image from physical frames.
///
/// `frames` must be in the same order as `monitors`. Scanning proceeds monitor by
/// monitor, so only the requested pixels are converted and no full-screen
/// composite is allocated. Overlapping monitors behave like the previous
/// full-composite implementation: later monitors overwrite earlier ones, and
/// uncovered gaps stay transparent black.
pub fn compose_region(
    monitors: &[MonitorInfo],
    frames: &[FrameRef<'_>],
    region: Option<ScreenRect>,
) -> Result<RgbaImage> {
    if frames.len() != monitors.len() {
        return Err(AppError::Other(format!(
            "capture frame count ({}) does not match monitor count ({})",
            frames.len(),
            monitors.len()
        )));
    }

    let bounds = logical_bounds(monitors)?;
    let (total_w, total_h) = (bounds.w as u32, bounds.h as u32);

    let (x, y, width, height) = match region {
        None => (0, 0, total_w, total_h),
        Some(r) => {
            let x = r.x.max(0) as u32;
            let y = r.y.max(0) as u32;
            let width = (r.w.max(0) as u32).min(total_w.saturating_sub(x));
            let height = (r.h.max(0) as u32).min(total_h.saturating_sub(y));
            (x, y, width, height)
        }
    };

    if width == 0 || height == 0 {
        return Err(AppError::Other(
            "selected region is empty or outside the captured monitors".to_string(),
        ));
    }

    let region_x = bounds.x + x as i32;
    let region_y = bounds.y + y as i32;
    let region_right = region_x + width as i32;
    let region_bottom = region_y + height as i32;
    let mut output = composite_buffer(width, height)?;

    for (monitor, frame) in monitors.iter().zip(frames) {
        if frame.width == 0 || frame.height == 0 {
            return Err(AppError::Screencopy(format!(
                "Monitor '{}' has an empty capture frame",
                monitor.name
            )));
        }

        let expected = rgba_len(frame.width, frame.height)?;
        if frame.pixels.len() < expected {
            return Err(AppError::Screencopy(format!(
                "Monitor '{}' capture buffer is too small ({} < {expected})",
                monitor.name,
                frame.pixels.len()
            )));
        }

        // Intersect the monitor with the requested region in image space.
        let x_start = monitor.rect.x.max(region_x);
        let y_start = monitor.rect.y.max(region_y);
        let x_end = (monitor.rect.x + monitor.rect.w).min(region_right);
        let y_end = (monitor.rect.y + monitor.rect.h).min(region_bottom);
        if x_start >= x_end || y_start >= y_end {
            continue;
        }

        let log_w = monitor.rect.w as usize;
        let log_h = monitor.rect.h as usize;
        let phys_xs: Vec<usize> = (x_start..x_end)
            .map(|gx| {
                let lx = (gx - monitor.rect.x) as usize;
                ((lx as u64 * frame.width as u64 / log_w as u64) as usize)
                    .min(frame.width as usize - 1)
            })
            .collect();

        for gy in y_start..y_end {
            let ly = (gy - monitor.rect.y) as usize;
            let py = ((ly as u64 * frame.height as u64 / log_h as u64) as usize)
                .min(frame.height as usize - 1);
            let src_row = py * frame.width as usize * 4;
            let dst_row = (gy - region_y) as usize * width as usize * 4;

            let dst_start = dst_row + (x_start - region_x) as usize * 4;
            for (x, &px) in phys_xs.iter().enumerate() {
                let src = src_row + px * 4;
                let dst = dst_start + x * 4;
                output[dst..dst + 4].copy_from_slice(&frame.pixels[src..src + 4]);
            }
        }
    }

    RgbaImage::from_raw(width, height, output)
        .ok_or_else(|| AppError::Screencopy("failed to compose selected region".to_string()))
}

/// Compose the requested region from physical frames and save it to `dst`.
///
/// The frames are the same buffers used by the freeze overlay, so the saved
/// image always matches the frozen frame the user selected.
pub fn save_composed_region(
    monitors: &[MonitorInfo],
    frames: &[FrameRef<'_>],
    region: Option<ScreenRect>,
    dst: &std::path::Path,
) -> Result<()> {
    let image = compose_region(monitors, frames, region)?;
    image.save(dst).map_err(AppError::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::types::WorkspaceId;

    fn monitor(name: &str, x: i32, y: i32, w: i32, h: i32) -> MonitorInfo {
        MonitorInfo {
            screencopy_transform: 0,
            rect: ScreenRect { x, y, w, h },
            name: name.to_string(),
            focused: false,
            active_workspace: WorkspaceId::Legacy { id: 1 },
            special_workspace: None,
        }
    }

    fn solid(width: u32, height: u32, color: [u8; 4]) -> Vec<u8> {
        color.repeat(width as usize * height as usize)
    }

    fn frame(width: u32, height: u32, pixels: &[u8]) -> FrameRef<'_> {
        FrameRef {
            width,
            height,
            pixels,
        }
    }

    fn pixel(image: &RgbaImage, x: u32, y: u32) -> [u8; 4] {
        image.get_pixel(x, y).0
    }

    const RED: [u8; 4] = [255, 0, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];

    fn rgba_buffer<'a>(width: u32, height: u32, pixels: &'a [u8]) -> ScreencopyBuffer<'a> {
        ScreencopyBuffer {
            width,
            height,
            stride: width * 4,
            format: WEnum::Value(wl_shm::Format::Abgr8888),
            y_invert: false,
            pixels,
            name: "test",
        }
    }

    #[test]
    fn screencopy_orientation_matches_monitor_composite_and_freeze_preview() {
        let monitors = [monitor("DP-1", 0, 0, 1, 2)];
        let padded_pixels = [RED, [1, 2, 3, 4], BLUE, [5, 6, 7, 8]].concat();
        for (y_invert, top, bottom) in [(false, RED, BLUE), (true, BLUE, RED)] {
            let buffer = ScreencopyBuffer {
                stride: 8,
                y_invert,
                ..rgba_buffer(1, 2, &padded_pixels)
            };
            let direct = buffer.image().unwrap();
            assert_eq!(pixel(&direct, 0, 0), top);
            assert_eq!(pixel(&direct, 0, 1), bottom);

            let preview = buffer.scene_image(&monitors[0]).unwrap();
            assert_eq!(preview, direct);
            let all = compose_from_buffers(std::iter::once(Ok(buffer)), &monitors).unwrap();
            assert_eq!(all, direct);

            let top_row = compose_region(
                &monitors,
                &[frame(preview.width(), preview.height(), preview.as_raw())],
                Some(ScreenRect {
                    x: 0,
                    y: 0,
                    w: 1,
                    h: 1,
                }),
            )
            .unwrap();
            assert_eq!(top_row, imageops::crop_imm(&all, 0, 0, 1, 1).to_image());
            assert_eq!(pixel(&top_row, 0, 0), top);
        }
    }

    #[test]
    fn hyprland_crops_pick_the_next_output_at_the_scaled_boundary() {
        use crate::platform::system::hyprland::parse_scene_monitors;

        // Put the scaled output last so an erroneously oversized logical rect
        // overwrites pixels belonging to the second output.
        let monitors = parse_scene_monitors(serde_json::from_str(r#"[
            {"name":"DP-2","x":1920,"y":0,"width":1920,"height":1080,"scale":1,"focused":false,"activeWorkspace":{"id":2}},
            {"name":"DP-1","x":0,"y":0,"width":3840,"height":2160,"scale":2,"focused":true,"activeWorkspace":{"id":1}}
        ]"#).unwrap(), Some((0, 56, 2)), &Default::default());
        let left = solid(3840, 2160, RED);
        let right = solid(1920, 1080, BLUE);
        let full = compose_from_buffers(
            [
                rgba_buffer(1920, 1080, &right),
                rgba_buffer(3840, 2160, &left),
            ]
            .into_iter()
            .map(Ok),
            &monitors,
        )
        .unwrap();
        let frozen = compose_region(
            &monitors,
            &[frame(1920, 1080, &right), frame(3840, 2160, &left)],
            Some(ScreenRect {
                x: 1919,
                y: 4,
                w: 2,
                h: 1,
            }),
        )
        .unwrap();
        assert_eq!(full.dimensions(), (3840, 1080));
        assert_eq!(pixel(&full, 1919, 4), RED);
        assert_eq!(pixel(&full, 1920, 4), BLUE);
        assert_eq!(frozen, imageops::crop_imm(&full, 1919, 4, 2, 1).to_image());
    }

    #[test]
    fn hyprland_fractional_portrait_matches_immediate_and_frozen_crops() {
        use crate::platform::system::hyprland::parse_scene_monitors;

        let native = RgbaImage::from_fn(6, 4, |x, y| Rgba([x as u8, y as u8, 0, 255]));
        let already_oriented = imageops::rotate90(&native);
        let inverted_native = imageops::flip_vertical(&native);
        let inverted_oriented = imageops::flip_vertical(&already_oriented);
        for (version, buffer, y_invert) in [
            ((0, 56, 2), &native, false),
            ((0, 56, 2), &inverted_native, true),
            ((0, 57, 2), &already_oriented, false),
            ((0, 57, 2), &inverted_oriented, true),
        ] {
            let monitors = parse_scene_monitors(serde_json::from_str(r#"[
                {"name":"DP-1","x":-3,"y":5,"width":6,"height":4,"scale":1.5,"transform":1,"focused":true,"activeWorkspace":{"id":1}}
            ]"#).unwrap(), Some(version), &Default::default());
            assert_eq!(
                monitors[0].rect,
                ScreenRect {
                    x: -3,
                    y: 5,
                    w: 3,
                    h: 4
                }
            );
            let shm = ScreencopyBuffer {
                y_invert,
                ..rgba_buffer(buffer.width(), buffer.height(), buffer.as_raw())
            };
            let scene = shm.scene_image(&monitors[0]).unwrap();
            assert_eq!(scene.dimensions(), (4, 6));
            let immediate = compose_from_buffers(std::iter::once(Ok(shm)), &monitors).unwrap();
            let selected = compose_region(
                &monitors,
                &[frame(scene.width(), scene.height(), scene.as_raw())],
                Some(ScreenRect {
                    x: 1,
                    y: 2,
                    w: 2,
                    h: 2,
                }),
            )
            .unwrap();
            assert_eq!(pixel(&immediate, 0, 0), [0, 3, 0, 255]);
            assert_eq!(pixel(&selected, 0, 0), [3, 2, 0, 255]);
            assert_eq!(pixel(&selected, 1, 1), [4, 1, 0, 255]);
            assert_eq!(
                selected,
                imageops::crop_imm(&immediate, 1, 2, 2, 2).to_image()
            );
        }
    }

    #[test]
    fn native_output_transforms_match_the_scene_axes() {
        let raw = RgbaImage::from_fn(3, 2, |x, y| Rgba([b'A' + (y * 3 + x) as u8, 0, 0, 255]));
        for (transform, expected) in [
            (0, b"ABCDEF"),
            (1, b"DAEBFC"),
            (2, b"FEDCBA"),
            (3, b"CFBEAD"),
            (4, b"CBAFED"),
            (5, b"ADBECF"),
            (6, b"DEFABC"),
            (7, b"FCEBDA"),
        ] {
            let scene = orient_image(raw.clone(), transform);
            let actual: Vec<_> = scene.pixels().map(|p| p[0]).collect();
            assert_eq!(actual.as_slice(), expected);
        }
    }

    #[test]
    fn compose_handles_negative_origins_and_hidpi() {
        let monitors = vec![
            monitor("LEFT", -100, 0, 100, 100),
            monitor("RIGHT", 0, 0, 100, 100),
        ];
        let left = solid(100, 100, RED);
        let right = solid(200, 200, BLUE);
        let frames = [frame(100, 100, &left), frame(200, 200, &right)];

        let image = compose_region(&monitors, &frames, None).unwrap();

        assert_eq!(image.dimensions(), (200, 100));
        assert_eq!(pixel(&image, 0, 0), RED);
        assert_eq!(pixel(&image, 99, 50), RED);
        assert_eq!(pixel(&image, 100, 0), BLUE);
        assert_eq!(pixel(&image, 199, 99), BLUE);
    }

    #[test]
    fn compose_region_can_span_multiple_monitors() {
        let monitors = vec![
            monitor("LEFT", -100, 0, 100, 100),
            monitor("RIGHT", 0, 0, 100, 100),
        ];
        let left = solid(100, 100, RED);
        let right = solid(100, 100, BLUE);
        let frames = [frame(100, 100, &left), frame(100, 100, &right)];

        let region = ScreenRect {
            x: 50,
            y: 0,
            w: 100,
            h: 10,
        };
        let image = compose_region(&monitors, &frames, Some(region)).unwrap();

        assert_eq!(image.dimensions(), (100, 10));
        assert_eq!(pixel(&image, 0, 0), RED);
        assert_eq!(pixel(&image, 49, 0), RED);
        assert_eq!(pixel(&image, 50, 0), BLUE);
        assert_eq!(pixel(&image, 99, 9), BLUE);
    }

    #[test]
    fn compose_region_scales_logical_coordinates_to_physical_pixels() {
        let monitors = vec![monitor("HIDPI", 0, 0, 4, 2)];
        let mut pixels = Vec::with_capacity(8 * 4 * 4);
        for y in 0..4u8 {
            for x in 0..8u8 {
                pixels.extend_from_slice(&[x, y, 0, 255]);
            }
        }
        let frames = [frame(8, 4, &pixels)];

        let image = compose_region(&monitors, &frames, None).unwrap();

        assert_eq!(image.dimensions(), (4, 2));
        for ly in 0..2 {
            for lx in 0..4 {
                assert_eq!(
                    pixel(&image, lx, ly),
                    [(lx * 2) as u8, (ly * 2) as u8, 0, 255],
                    "logical pixel ({lx},{ly})"
                );
            }
        }
    }

    #[test]
    fn compose_region_clamps_and_rejects_invalid_requests() {
        let monitors = vec![monitor("MAIN", 0, 0, 10, 10)];
        let pixels = solid(10, 10, RED);
        let frames = [frame(10, 10, &pixels)];

        let clamped = compose_region(
            &monitors,
            &frames,
            Some(ScreenRect {
                x: -5,
                y: 0,
                w: 20,
                h: 5,
            }),
        )
        .unwrap();
        assert_eq!(clamped.dimensions(), (10, 5));

        assert!(
            compose_region(
                &monitors,
                &frames,
                Some(ScreenRect {
                    x: 20,
                    y: 0,
                    w: 5,
                    h: 5,
                }),
            )
            .is_err()
        );
        assert!(compose_region(&monitors, &[], None).is_err());
    }

    #[test]
    fn compose_region_keeps_uncovered_gaps_transparent() {
        let monitors = vec![
            monitor("LEFT", 0, 0, 10, 10),
            monitor("RIGHT", 20, 0, 10, 10),
        ];
        let left = solid(10, 10, RED);
        let right = solid(10, 10, BLUE);
        let frames = [frame(10, 10, &left), frame(10, 10, &right)];

        let image = compose_region(&monitors, &frames, None).unwrap();

        assert_eq!(image.dimensions(), (30, 10));
        assert_eq!(pixel(&image, 5, 5), RED);
        assert_eq!(pixel(&image, 15, 5), [0, 0, 0, 0]);
        assert_eq!(pixel(&image, 25, 5), BLUE);
    }
}
