//! # platform::capture::wl_shared
//!
//! Utilities shared across Wayland-protocol capture backends.
//!
//! All three public items were previously duplicated between `screencopy` and
//! `toplevel_export`; they live here to keep each backend focused on its own
//! protocol dialect.

use std::{
    os::{fd::AsFd, unix::net::UnixStream},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
    time::{Duration, Instant},
};

use image::Rgba;
use memmap2::MmapMut;
use nix::{
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::{
        memfd,
        socket::{getsockopt, sockopt::PeerCredentials},
    },
};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum,
    globals::{GlobalList, GlobalListContents, registry_queue_init},
    protocol::{wl_buffer, wl_registry, wl_shm, wl_shm_pool},
};

use crate::domain::error::{AppError, Result};

struct RegistryState;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for RegistryState {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // GlobalList updates its own snapshot before forwarding registry events.
    }
}

struct InheritedWayland {
    connection: Connection,
    registry: Option<(GlobalList, EventQueue<RegistryState>)>,
}

pub(crate) struct WaylandSession {
    connection: Connection,
    inherited: Option<MutexGuard<'static, Option<InheritedWayland>>>,
}

impl WaylandSession {
    pub fn is_inherited(&self) -> bool {
        self.inherited.is_some()
    }

    /// Give the overlay a connection and report whether live export can follow it.
    pub fn overlay_connection(&mut self) -> (Connection, bool) {
        let Some(inherited) = &mut self.inherited else {
            return (self.connection.clone(), true);
        };
        if let Some(named) =
            named_display_path().and_then(|path| matching_named_connection(&self.connection, &path))
        {
            return (named, true);
        }

        // Closing the last connection owner releases the overlay surfaces.
        inherited.take();
        (self.connection.clone(), false)
    }

    pub fn discover_globals<S>(&mut self, state: &mut S) -> Result<EventQueue<S>>
    where
        S: Dispatch<wl_registry::WlRegistry, ()> + 'static,
    {
        let mut queue = self.connection.new_event_queue();
        let handle = queue.handle();
        if let Some(inherited) = &mut self.inherited {
            let inherited = inherited
                .as_mut()
                .expect("inherited connection is initialized");
            let (globals, registry_queue) = if let Some(registry) = &mut inherited.registry {
                // Process pending hotplug before taking another globals snapshot.
                self.connection.roundtrip().map_err(roundtrip_error)?;
                registry
            } else {
                inherited.registry.insert(
                    registry_queue_init::<RegistryState>(&self.connection)
                        .map_err(roundtrip_error)?,
                )
            };
            registry_queue
                .dispatch_pending(&mut RegistryState)
                .map_err(roundtrip_error)?;

            for global in globals.contents().clone_list() {
                S::event(
                    state,
                    globals.registry(),
                    wl_registry::Event::Global {
                        name: global.name,
                        interface: global.interface,
                        version: global.version,
                    },
                    &(),
                    &self.connection,
                    &handle,
                );
            }
        } else {
            let _registry = self.connection.display().get_registry(&handle, ());
            queue.roundtrip(state).map_err(roundtrip_error)?;
        }
        Ok(queue)
    }
}

impl Drop for WaylandSession {
    fn drop(&mut self) {
        if self.is_inherited() {
            // Send queued destructor requests before another operation starts.
            let _ = self.connection.flush();
        }
    }
}

fn named_display_path() -> Option<PathBuf> {
    let display = PathBuf::from(std::env::var_os("WAYLAND_DISPLAY")?);
    if display.is_absolute() {
        return Some(display);
    }
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
    runtime.is_absolute().then(|| runtime.join(display))
}

fn matching_named_connection(inherited: &Connection, path: &Path) -> Option<Connection> {
    let stream = UnixStream::connect(path).ok()?;
    if !same_wayland_peer(inherited, &stream) {
        return None;
    }
    Connection::from_socket(stream).ok()
}

fn same_wayland_peer(a: &impl AsFd, b: &impl AsFd) -> bool {
    let Ok(a) = getsockopt(a, PeerCredentials) else {
        return false;
    };
    let Ok(b) = getsockopt(b, PeerCredentials) else {
        return false;
    };
    a.pid() > 0 && a == b
}

fn roundtrip_error(error: impl std::fmt::Display) -> AppError {
    AppError::Wayland(format!("Wayland roundtrip failed: {error}"))
}

/// Connect to Wayland and take exclusive use of the backend for inherited sockets.
pub(crate) fn connect_wayland() -> Result<WaylandSession> {
    // connect_to_env takes ownership of the inherited descriptor and removes
    // WAYLAND_SOCKET. Keep that connection and serialize its event readers.
    static INHERITED: Mutex<Option<InheritedWayland>> = Mutex::new(None);
    let mut inherited = INHERITED
        .lock()
        .map_err(|_| AppError::Wayland("Wayland connection lock poisoned".to_string()))?;
    if let Some(existing) = inherited.as_ref() {
        return Ok(WaylandSession {
            connection: existing.connection.clone(),
            inherited: Some(inherited),
        });
    }

    let uses_inherited_socket = std::env::var_os("WAYLAND_SOCKET").is_some();
    let connection = Connection::connect_to_env()
        .map_err(|_| AppError::Wayland("Failed to connect to Wayland".to_string()))?;
    if uses_inherited_socket {
        *inherited = Some(InheritedWayland {
            connection: connection.clone(),
            registry: None,
        });
    }
    Ok(WaylandSession {
        connection,
        inherited: uses_inherited_socket.then_some(inherited),
    })
}

// ── dispatch_until ─────────────────────────────────────────────────────────────

/// Drive a Wayland event queue until `done` returns `true` or `timeout` elapses.
///
/// Uses `prepare_read` + `poll` so the thread yields to the OS rather than
/// spinning, and returns a timeout error if the compositor stops responding.
pub fn dispatch_until<S>(
    event_queue: &mut EventQueue<S>,
    state: &mut S,
    timeout: Duration,
    mut done: impl FnMut(&S) -> bool,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        event_queue
            .dispatch_pending(state)
            .map_err(|e| AppError::Wayland(format!("Wayland dispatch failed: {e}")))?;

        if done(state) {
            return Ok(());
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(AppError::Wayland(
                "Wayland capture timed out: compositor did not respond in time".to_string(),
            ));
        }

        event_queue
            .flush()
            .map_err(|e| AppError::Wayland(format!("Wayland flush failed: {e}")))?;

        // Prepare a socket read. Guard and fd are both immutable borrows of
        // event_queue; they coexist safely since Rust allows multiple &self
        // borrows simultaneously. Drop pollfds (and its BorrowedFd) before
        // consuming the guard — the borrow checker requires both immutable
        // borrows to end before the next dispatch_pending(&mut self).
        let timeout_ms = remaining.as_millis().min(u16::MAX as u128) as u16;
        let guard = event_queue.prepare_read();
        {
            let fd = event_queue.as_fd();
            let mut pollfds = [PollFd::new(fd, PollFlags::POLLIN)];
            poll(&mut pollfds, PollTimeout::from(timeout_ms))
                .map_err(|e| AppError::Wayland(format!("poll failed: {e}")))?;
            // pollfds (and BorrowedFd) dropped here
        }
        if let Some(g) = guard {
            g.read()
                .map_err(|e| AppError::Wayland(format!("Wayland read failed: {e}")))?;
        }
    }
}

// ── read_pixel_rgba ────────────────────────────────────────────────────────────

/// Return the number of bytes occupied by one pixel in a wl_shm format.
#[inline]
pub fn bytes_per_pixel(format: WEnum<wl_shm::Format>) -> usize {
    match format {
        WEnum::Value(
            wl_shm::Format::Argb8888
            | wl_shm::Format::Xrgb8888
            | wl_shm::Format::Abgr8888
            | wl_shm::Format::Xbgr8888,
        ) => 4,
        WEnum::Value(wl_shm::Format::Rgb888 | wl_shm::Format::Bgr888) => 3,
        _ => 0,
    }
}

/// Convert a pixel at byte `offset` in `data` to RGBA based on the wl_shm format.
///
/// Wayland shm format memory layout (little-endian):
/// - ARGB8888: bytes = [Blue, Green, Red, Alpha]  → real alpha
/// - XRGB8888: bytes = [Blue, Green, Red, X]      → alpha forced to 255
/// - ABGR8888: bytes = [Red, Green, Blue, Alpha]  → real alpha
/// - XBGR8888: bytes = [Red, Green, Blue, X]      → alpha forced to 255
/// - RGB888: bytes = [Blue, Green, Red]            → alpha forced to 255
/// - BGR888: bytes = [Red, Green, Blue]            → alpha forced to 255
///
/// Non-panicking: if the buffer is too small, logs a warning and returns
/// transparent black.
#[inline]
pub fn read_pixel_rgba(data: &[u8], offset: usize, format: WEnum<wl_shm::Format>) -> Rgba<u8> {
    let pixel_size = bytes_per_pixel(format);
    let Some(end) = offset.checked_add(pixel_size) else {
        eprintln!("read_pixel_rgba: offset {offset} overflows for format {format:?}");
        return Rgba([0, 0, 0, 0]);
    };
    if pixel_size == 0 || end > data.len() {
        eprintln!(
            "read_pixel_rgba: offset {offset} out of bounds for buffer length {} (format: {format:?})",
            data.len()
        );
        return Rgba([0, 0, 0, 0]);
    }
    let b0 = data[offset];
    let b1 = data[offset + 1];
    let b2 = data[offset + 2];
    match format {
        // ARGB8888: [B, G, R, A] → real alpha
        WEnum::Value(wl_shm::Format::Argb8888) => Rgba([b2, b1, b0, data[offset + 3]]),
        // XRGB8888: [B, G, R, X] → alpha forced 255
        WEnum::Value(wl_shm::Format::Xrgb8888) => Rgba([b2, b1, b0, 255]),
        // ABGR8888: [R, G, B, A] → real alpha
        WEnum::Value(wl_shm::Format::Abgr8888) => Rgba([b0, b1, b2, data[offset + 3]]),
        // XBGR8888: [R, G, B, X] → alpha forced 255
        WEnum::Value(wl_shm::Format::Xbgr8888) => Rgba([b0, b1, b2, 255]),
        // RGB888: [B, G, R] → alpha forced to 255
        WEnum::Value(wl_shm::Format::Rgb888) => Rgba([b2, b1, b0, 255]),
        // BGR888: [R, G, B] → alpha forced to 255
        WEnum::Value(wl_shm::Format::Bgr888) => Rgba([b0, b1, b2, 255]),
        // Defensive fallback: the Buffer event handler whitelists supported
        // formats, so this branch should never be reached in practice.
        _ => Rgba([0, 0, 0, 0]),
    }
}

// ── Row-wise RGBA conversion ──────────────────────────────────────────────────

/// Convert one tightly-packed source row to RGBA in `out`.
///
/// `out` receives exactly `width * 4` bytes and is cleared first. The caller is
/// responsible for slicing away stride padding; only `width * bytes_per_pixel`
/// bytes are read from `data`.
///
/// The channel layout is selected once per row, so the inner loop has no
/// per-pixel format branch (unlike [`read_pixel_rgba`]).
pub fn rgba_row(
    data: &[u8],
    width: u32,
    format: WEnum<wl_shm::Format>,
    out: &mut Vec<u8>,
) -> Result<()> {
    let pixel_size = bytes_per_pixel(format);
    if pixel_size == 0 {
        return Err(AppError::Wayland(format!(
            "unsupported wl_shm format for RGBA conversion: {format:?}"
        )));
    }

    let needed = (width as usize)
        .checked_mul(pixel_size)
        .ok_or_else(|| AppError::Wayland(format!("row width overflow: {width} px")))?;
    if data.len() < needed {
        return Err(AppError::Wayland(format!(
            "row buffer too small: {} bytes for {width} px at {pixel_size} bpp",
            data.len()
        )));
    }

    let data = &data[..needed];
    out.clear();
    let rgba_bytes = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| AppError::Wayland(format!("RGBA row width overflow: {width} px")))?;
    out.reserve(rgba_bytes);

    match format {
        // ARGB8888: [B, G, R, A]
        WEnum::Value(wl_shm::Format::Argb8888) => {
            for px in data.as_chunks::<4>().0 {
                out.push(px[2]);
                out.push(px[1]);
                out.push(px[0]);
                out.push(px[3]);
            }
        }
        // XRGB8888: [B, G, R, X] → opaque
        WEnum::Value(wl_shm::Format::Xrgb8888) => {
            for px in data.as_chunks::<4>().0 {
                out.push(px[2]);
                out.push(px[1]);
                out.push(px[0]);
                out.push(255);
            }
        }
        // ABGR8888: [R, G, B, A]
        WEnum::Value(wl_shm::Format::Abgr8888) => {
            for px in data.as_chunks::<4>().0 {
                out.push(px[0]);
                out.push(px[1]);
                out.push(px[2]);
                out.push(px[3]);
            }
        }
        // XBGR8888: [R, G, B, X] → opaque
        WEnum::Value(wl_shm::Format::Xbgr8888) => {
            for px in data.as_chunks::<4>().0 {
                out.push(px[0]);
                out.push(px[1]);
                out.push(px[2]);
                out.push(255);
            }
        }
        // RGB888: [B, G, R] → opaque
        WEnum::Value(wl_shm::Format::Rgb888) => {
            for px in data.as_chunks::<3>().0 {
                out.extend_from_slice(&[px[2], px[1], px[0], 255]);
            }
        }
        // BGR888: [R, G, B] → opaque
        WEnum::Value(wl_shm::Format::Bgr888) => {
            for px in data.as_chunks::<3>().0 {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }
        _ => unreachable!("bytes_per_pixel rejected unsupported formats"),
    }

    debug_assert_eq!(out.len(), rgba_bytes);
    Ok(())
}

/// Map a top-down row index to its position in the shared-memory buffer.
pub(super) fn shm_row_index(y: usize, height: usize, y_invert: bool) -> usize {
    if y_invert { height - 1 - y } else { y }
}

/// Convert a whole wl_shm buffer to tightly-packed, top-down RGBA.
///
/// Returns `width * height * 4` bytes. This is the fast path used by freeze mode
/// to produce the overlay's physical-resolution image in one row-wise pass.
pub fn rgba_pixels(
    data: &[u8],
    width: u32,
    height: u32,
    stride: u32,
    format: WEnum<wl_shm::Format>,
    y_invert: bool,
) -> Result<Vec<u8>> {
    if width == 0 || height == 0 {
        return Err(AppError::Wayland(format!(
            "empty wl_shm buffer: {width} × {height}"
        )));
    }
    let pixel_size = bytes_per_pixel(format);
    if pixel_size == 0 {
        return Err(AppError::Wayland(format!(
            "unsupported wl_shm format for RGBA conversion: {format:?}"
        )));
    }

    let row_bytes = (width as usize)
        .checked_mul(pixel_size)
        .ok_or_else(|| AppError::Wayland(format!("row width overflow: {width} px")))?;
    let stride = stride as usize;
    if stride < row_bytes {
        return Err(AppError::Wayland(format!(
            "invalid stride: stride={stride} width={width} (expected ≥{row_bytes})"
        )));
    }
    let total = stride
        .checked_mul(height as usize)
        .ok_or_else(|| AppError::Wayland(format!("buffer size overflow: {stride} × {height}")))?;
    if data.len() < total {
        return Err(AppError::Wayland(format!(
            "buffer too small: {} bytes, need {total}",
            data.len()
        )));
    }

    let rgba_size = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| {
            AppError::Wayland(format!("RGBA buffer size overflow: {width} × {height}"))
        })?;
    let mut out = Vec::new();
    out.try_reserve_exact(rgba_size)
        .map_err(|e| AppError::Wayland(format!("could not allocate RGBA buffer: {e}")))?;
    let mut row = Vec::new();
    for y in 0..height as usize {
        let start = shm_row_index(y, height as usize, y_invert) * stride;
        rgba_row(&data[start..start + row_bytes], width, format, &mut row)?;
        out.extend_from_slice(&row);
    }
    Ok(out)
}

// ── alloc_shm_buffer ──────────────────────────────────────────────────────────

/// Allocate a shared-memory buffer for a Wayland screencopy or toplevel-export frame.
///
/// Performs: stride validation → size computation → `memfd_create` →
/// `ftruncate` → `mmap` → `wl_shm.create_pool` → `pool.create_buffer` →
/// `pool.destroy`.
///
/// # Errors
/// Returns `AppError::Wayland` if any step fails (invalid dimensions, kernel
/// allocation failure, etc.).
pub fn alloc_shm_buffer<S>(
    shm: &wl_shm::WlShm,
    width: u32,
    height: u32,
    stride: u32,
    format: wl_shm::Format,
    qh: &QueueHandle<S>,
) -> Result<(MmapMut, wl_buffer::WlBuffer)>
where
    S: Dispatch<wl_shm_pool::WlShmPool, ()> + Dispatch<wl_buffer::WlBuffer, ()> + 'static,
{
    let stride_usize = stride as usize;
    let width_usize = width as usize;
    let height_usize = height as usize;

    let pixel_size = bytes_per_pixel(WEnum::Value(format));
    if pixel_size == 0 {
        return Err(AppError::Wayland(format!(
            "unsupported wl_shm format for buffer allocation: {format:?}"
        )));
    }
    let bytes_per_row = width_usize.checked_mul(pixel_size).ok_or_else(|| {
        AppError::Wayland(format!(
            "invalid buffer dimensions: width {width} * {pixel_size} overflows usize"
        ))
    })?;
    if stride_usize < bytes_per_row {
        return Err(AppError::Wayland(format!(
            "invalid stride: stride={stride} width={width} (expected ≥{bytes_per_row})"
        )));
    }

    let size = stride_usize.checked_mul(height_usize).ok_or_else(|| {
        AppError::Wayland(format!(
            "buffer size overflow: stride={stride} * height={height}"
        ))
    })?;
    let pool_size_i32 = i32::try_from(size).map_err(|_| {
        AppError::Wayland(format!(
            "shm pool size too large: {size} bytes (max {})",
            i32::MAX
        ))
    })?;

    let fd = memfd::memfd_create(c"wl_shm_buffer", memfd::MFdFlags::MFD_CLOEXEC)
        .map_err(|e| AppError::Wayland(format!("memfd_create failed: {e}")))?;
    nix::unistd::ftruncate(&fd, size as i64)
        .map_err(|e| AppError::Wayland(format!("ftruncate failed: {e}")))?;

    let file = std::fs::File::from(fd);
    let mmap = unsafe { MmapMut::map_mut(&file) }
        .map_err(|e| AppError::Wayland(format!("mmap failed: {e}")))?;

    let pool = shm.create_pool(file.as_fd(), pool_size_i32, qh, ());
    let buffer = pool.create_buffer(
        0,
        width as i32,
        height as i32,
        stride as i32,
        format,
        qh,
        (),
    );
    pool.destroy();

    Ok((mmap, buffer))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_named_connection_requires_matching_peer() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::os::unix::net::UnixListener;
        use std::process::{Command, Stdio};

        const CHILD: &str = "HYPRCROP_TEST_WAYLAND_NAMED_SOCKET";
        if let Some(path) = std::env::var_os(CHILD) {
            let _listener = UnixListener::bind(path).unwrap();
            println!("listener ready");
            std::io::stdout().flush().unwrap();
            std::io::stdin().read_to_end(&mut Vec::new()).unwrap();
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let same_peer = dir.path().join("same-peer");
        let different_peer = dir.path().join("different-peer");
        let _listener = UnixListener::bind(&same_peer).unwrap();
        let (socket, _other_end) = UnixStream::pair().unwrap();
        let inherited = Connection::from_socket(socket).unwrap();
        assert!(matching_named_connection(&inherited, &same_peer).is_some());

        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "overlay_named_connection_requires_matching_peer",
                "--nocapture",
            ])
            .env(CHILD, &different_peer)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        assert!(
            stdout
                .by_ref()
                .lines()
                .any(|line| line.unwrap() == "listener ready")
        );
        let matched = matching_named_connection(&inherited, &different_peer);
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
        assert!(matched.is_none());
    }

    #[test]
    fn inherited_socket_is_reused_after_output_discovery() {
        const CHILD: &str = "HYPRCROP_TEST_INHERITED_WAYLAND";
        const MISSING_XDG_OUTPUT: &str = "zxdg_output_manager_v1 not available";
        if std::env::var_os(CHILD).is_some() {
            use crate::platform::capture::screencopy;

            let discovery_error = screencopy::output_logical_sizes().unwrap_err();
            assert!(discovery_error.to_string().contains(MISSING_XDG_OUTPUT));
            assert!(std::env::var_os("WAYLAND_SOCKET").is_none());
            let capture = || {
                let capture_error = screencopy::capture_monitor("DP-1").unwrap_err();
                assert!(capture_error.to_string().contains(MISSING_XDG_OUTPUT));
            };
            std::thread::scope(|scope| {
                scope.spawn(capture);
                scope.spawn(capture);
            });
            return;
        }

        use std::io::{Read, Write};
        use std::os::fd::AsRawFd;
        use std::os::unix::{net::UnixStream, process::CommandExt};
        use std::process::Command;

        let (client, mut server) = UnixStream::pair().unwrap();
        let fd = client.as_raw_fd();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .arg("inherited_socket_is_reused_after_output_discovery")
            .env(CHILD, "1")
            .env("WAYLAND_SOCKET", fd.to_string())
            .env_remove("WAYLAND_DISPLAY");
        // SAFETY: The socket is alive when we spawn. Only the async-signal-safe
        // fcntl call runs in the child to let the socket survive exec.
        unsafe {
            command.pre_exec(move || {
                if nix::libc::fcntl(fd, nix::libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        drop(client);

        let mut serve = || -> std::io::Result<()> {
            server.set_read_timeout(Some(Duration::from_secs(3)))?;
            for request_size in [24, 12, 12] {
                // The first operation creates the registry. Later callers
                // synchronize the same registry without creating another one.
                let mut requests = [0; 24];
                server.read_exact(&mut requests[..request_size])?;
                let sync = &requests[request_size - 12..request_size];
                assert_eq!(u32::from_ne_bytes(sync[4..8].try_into().unwrap()), 12 << 16);
                let callback = u32::from_ne_bytes(sync[8..12].try_into().unwrap());
                let reply = [callback, 12 << 16, 0, 1, (12 << 16) | 1, callback];
                server.write_all(&reply.map(u32::to_ne_bytes).concat())?;
            }
            Ok(())
        };
        let outcome = serve();
        if outcome.is_err() {
            let _ = child.kill();
        }
        assert!(child.wait().unwrap().success(), "{outcome:?}");
        outcome.unwrap();
    }

    #[test]
    fn reports_shm_pixel_sizes() {
        assert_eq!(bytes_per_pixel(WEnum::Value(wl_shm::Format::Xrgb8888)), 4);
        assert_eq!(bytes_per_pixel(WEnum::Value(wl_shm::Format::Rgb888)), 3);
        assert_eq!(bytes_per_pixel(WEnum::Value(wl_shm::Format::Bgr888)), 3);
    }

    #[test]
    fn decodes_rgb888() {
        let pixel = read_pixel_rgba(&[0x10, 0x20, 0x30], 0, WEnum::Value(wl_shm::Format::Rgb888));
        assert_eq!(pixel, Rgba([0x30, 0x20, 0x10, 255]));
    }

    #[test]
    fn decodes_bgr888() {
        // wl_shm BGR888 is stored as [R, G, B].
        let pixel = read_pixel_rgba(&[0x30, 0x20, 0x10], 0, WEnum::Value(wl_shm::Format::Bgr888));
        assert_eq!(pixel, Rgba([0x30, 0x20, 0x10, 255]));
    }

    #[test]
    fn decodes_red_and_blue_for_24_bit_formats() {
        let red_rgb = read_pixel_rgba(&[0, 0, 255], 0, WEnum::Value(wl_shm::Format::Rgb888));
        let blue_rgb = read_pixel_rgba(&[255, 0, 0], 0, WEnum::Value(wl_shm::Format::Rgb888));
        let red_bgr = read_pixel_rgba(&[255, 0, 0], 0, WEnum::Value(wl_shm::Format::Bgr888));
        let blue_bgr = read_pixel_rgba(&[0, 0, 255], 0, WEnum::Value(wl_shm::Format::Bgr888));

        assert_eq!(red_rgb, Rgba([255, 0, 0, 255]));
        assert_eq!(blue_rgb, Rgba([0, 0, 255, 255]));
        assert_eq!(red_bgr, Rgba([255, 0, 0, 255]));
        assert_eq!(blue_bgr, Rgba([0, 0, 255, 255]));
    }

    #[test]
    fn decodes_24_bit_pixel_after_row_padding() {
        let data = [0xff, 0xff, 0xff, 0x10, 0x20, 0x30, 0xaa];
        let pixel = read_pixel_rgba(&data, 3, WEnum::Value(wl_shm::Format::Bgr888));
        assert_eq!(pixel, Rgba([0x10, 0x20, 0x30, 255]));
    }

    #[test]
    fn converts_padded_rows_for_24_bit_formats() {
        let data = [0, 0, 255, 0xaa, 255, 0, 0, 0xbb];
        let rgb = rgba_pixels(&data, 1, 2, 4, WEnum::Value(wl_shm::Format::Rgb888), false).unwrap();
        let bgr = rgba_pixels(&data, 1, 2, 4, WEnum::Value(wl_shm::Format::Bgr888), false).unwrap();
        assert_eq!(rgb, [255, 0, 0, 255, 0, 0, 255, 255]);
        assert_eq!(bgr, [0, 0, 255, 255, 255, 0, 0, 255]);
    }

    #[test]
    fn rgba_row_matches_pixel_decoder_for_all_formats() {
        let cases: &[(wl_shm::Format, [u8; 4], Rgba<u8>)] = &[
            (
                wl_shm::Format::Argb8888,
                [0x10, 0x20, 0x30, 0x40],
                Rgba([0x30, 0x20, 0x10, 0x40]),
            ),
            (
                wl_shm::Format::Xrgb8888,
                [0x10, 0x20, 0x30, 0x40],
                Rgba([0x30, 0x20, 0x10, 255]),
            ),
            (
                wl_shm::Format::Abgr8888,
                [0x10, 0x20, 0x30, 0x40],
                Rgba([0x10, 0x20, 0x30, 0x40]),
            ),
            (
                wl_shm::Format::Xbgr8888,
                [0x10, 0x20, 0x30, 0x40],
                Rgba([0x10, 0x20, 0x30, 255]),
            ),
        ];

        for (format, bytes, expected) in cases {
            let format = WEnum::Value(*format);
            let mut out = vec![0xaa; 8];
            rgba_row(bytes, 1, format, &mut out).unwrap();
            assert_eq!(out, expected.0.to_vec(), "row conversion for {format:?}");

            let pixels = rgba_pixels(bytes, 1, 1, 4, format, false).unwrap();
            assert_eq!(
                pixels,
                expected.0.to_vec(),
                "buffer conversion for {format:?}"
            );
        }
    }

    #[test]
    fn rgba_pixels_ignores_stride_padding() {
        // Two pixels per row, stride padded to 12 bytes, two rows.
        let data = [
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0xff, 0xff, 0xff, 0xff, 0x09, 0x0a,
            0x0b, 0x0c, 0x0d, 0x0e, 0x0f, 0x10, 0xff, 0xff, 0xff, 0xff,
        ];
        let pixels = rgba_pixels(
            &data,
            2,
            2,
            12,
            WEnum::Value(wl_shm::Format::Xbgr8888),
            false,
        )
        .unwrap();
        assert_eq!(
            pixels,
            vec![1, 2, 3, 255, 5, 6, 7, 255, 9, 10, 11, 255, 13, 14, 15, 255,]
        );
    }

    #[test]
    fn rgba_conversion_rejects_invalid_buffers() {
        let format = WEnum::Value(wl_shm::Format::Xrgb8888);
        assert!(rgba_row(&[0, 0, 0], 1, format, &mut Vec::new()).is_err());
        assert!(rgba_pixels(&[0; 8], 2, 2, 4, format, false).is_err());
        assert!(rgba_pixels(&[0; 8], 1, 1, 3, format, false).is_err());
    }
}
