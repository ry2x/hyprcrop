//! # ui::freeze
//!
//! Entry point for freeze mode.
//! Captures all monitors, displays the result as a full-screen overlay,
//! waits for the user to select a capture region, then crops the frozen
//! image and saves the final output.
//!
//! The `app` submodule implements the iced state machine (`AppState`).
//! This module orchestrates initialization, execution, and post-processing.

mod app;

pub use app::CaptureMode;

use app::{
    AppState, AppStateConfig, FreezeSelection, Message, app_subscription, app_update, app_view,
};
use iced::Task;
use iced::widget::image as iced_image;
use iced_layershell::{
    reexport::{Anchor, IcedId, KeyboardInteractivity, Layer, NewLayerShellSettings, OutputOption},
    settings::{LayerShellSettings, Settings},
};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
    },
};

use crate::domain::config::Config;
use crate::domain::constants::FREEZE_LAYER_NAMESPACE;
use crate::domain::error::{AppError, Result};
use crate::domain::types::{BorderStyle, LayerSurface, MonitorInfo, ScreenRect, WindowInfo};
use crate::platform::capture::screencopy::{self, CapturedFrame};
use crate::platform::capture::{toplevel_export, wl_shared};
use crate::platform::system::compositor::{self, CompositorBackend, CompositorKind};
use crate::platform::system::hyprland::WorkspaceEvents;

/// The metadata used by Freeze Mode for positioning and Window hit tests.
#[derive(Debug)]
struct SceneSnapshot {
    monitors: Vec<MonitorInfo>,
    windows: Vec<WindowInfo>,
    // A failed layer query stays distinguishable from a successful empty list.
    layers: Option<Vec<LayerSurface>>,
}

impl SceneSnapshot {
    fn same_capture_targets(&self, other: &Self) -> bool {
        self.monitors == other.monitors
            && self.layers == other.layers
            && self.windows.len() == other.windows.len()
            && self.windows.iter().zip(&other.windows).all(|(a, b)| {
                a.rect == b.rect
                    && a.address == b.address
                    && a.class == b.class
                    && a.floating == b.floating
                    && a.pinned == b.pinned
                    && a.fullscreen_layer == b.fullscreen_layer
                    && a.overlay_layer == b.overlay_layer
                    && a.special_workspace_layer == b.special_workspace_layer
                    && a.focus_history_id == b.focus_history_id
            })
    }
}

fn read_scene(backend: compositor::Backend, window_enabled: bool) -> Result<SceneSnapshot> {
    if !window_enabled {
        return Ok(SceneSnapshot {
            monitors: backend.monitors()?,
            windows: Vec::new(),
            layers: None,
        });
    }

    std::thread::scope(|scope| {
        let monitors = scope.spawn(move || backend.monitors());
        let clients = scope.spawn(move || backend.window_snapshot());
        let layers = scope.spawn(move || backend.overlay_layers());
        let monitors = monitors
            .join()
            .map_err(|_| AppError::Other("monitors thread panicked".into()));
        let clients = clients
            .join()
            .map_err(|_| AppError::Other("clients thread panicked".into()));
        let layers = layers
            .join()
            .map_err(|_| AppError::Other("overlay layers thread panicked".into()))
            .and_then(|result| result)
            .map_err(|e| eprintln!("[hyprcrop] warning: failed to read overlay layers: {e}"))
            .ok();
        let monitors = monitors??;
        let windows = clients??.visible_windows(&monitors);

        Ok(SceneSnapshot {
            monitors,
            windows,
            layers,
        })
    })
}

/// Wayland screencopy and compositor IPC sample independently. Read the hit-test
/// scene before requesting any pixels and verify it again once the frames arrive.
/// Wayland discovery overlaps the first set of IPC requests.
fn capture_consistent_scene<C>(
    snapshot: impl Fn() -> Result<SceneSnapshot> + Sync,
    prepare: impl Fn() -> Result<C>,
    mut workspace_changed: impl FnMut() -> Result<bool>,
) -> Result<(SceneSnapshot, Vec<CapturedFrame>)>
where
    C: FnOnce(&[MonitorInfo]) -> Result<Vec<CapturedFrame>>,
{
    const MAX_ATTEMPTS: usize = 3;

    for _ in 0..MAX_ATTEMPTS {
        let (before, capture) = std::thread::scope(|scope| {
            let before = scope.spawn(&snapshot);
            let capture = prepare();
            let before = before
                .join()
                .map_err(|_| AppError::Other("scene thread panicked".into()))??;
            Ok::<_, AppError>((before, capture?))
        })?;

        let captured = capture(&before.monitors);
        let after = snapshot()?;
        // Drain through the marker even when the snapshots differ, so the next
        // attempt observes just the events since this one ended.
        if !workspace_changed()? && before.same_capture_targets(&after) {
            return Ok((before, captured?));
        }
    }

    Err(AppError::Other(
        "Compositor scene kept changing during freeze capture; try again once it is stable".into(),
    ))
}

pub fn run_freeze(cfg: &Config) -> Result<PathBuf> {
    let backend = compositor::detect()?;

    // iced builds its system font database lazily on the first text layout, which
    // scans every installed font. Do it while the screen is being captured instead
    // of on the overlay's critical path; views omit text until this flag flips
    // (see `AppState::text_ready`).
    let fonts = FontWarmup::spawn();

    let mut workspace_events = (cfg.freeze_buttons.window
        && backend.kind() == CompositorKind::Hyprland)
        .then(WorkspaceEvents::connect)
        .transpose()?;
    let (scene, captured) = capture_consistent_scene(
        || read_scene(backend, cfg.freeze_buttons.window),
        screencopy::prepare_physical_capture,
        || {
            workspace_events
                .as_mut()
                .map_or(Ok(false), WorkspaceEvents::changed)
        },
    )?;
    let SceneSnapshot {
        monitors,
        windows,
        layers,
    } = scene;
    let layers = layers.unwrap_or_default();
    let border_style = if cfg.capture_window_border {
        backend.border_style()
    } else {
        BorderStyle::default()
    };

    let initial_mode =
        resolve_initial_mode(&cfg.freeze_buttons, crate::domain::state::load_last_mode());

    // Compute origin before monitors are moved into Arc.
    // The logical composite places (min_x, min_y) at image pixel (0,0); we need this
    // to translate the UI's global logical coordinates into image coordinates later.
    let (min_x, min_y) = crate::domain::geometry::monitor_origin(&monitors);

    // Move the physical RGBA buffers into iced handles. Keep a cheap clone of the
    // handles (the pixel data is shared behind an `Arc`), so the final save can
    // reuse exactly the same frame without duplicating it.
    let monitor_images: Vec<iced_image::Handle> = captured
        .into_iter()
        .map(|frame| iced_image::Handle::from_rgba(frame.width, frame.height, frame.pixels))
        .collect();
    let saved_images = monitor_images.clone();
    let save_monitors = monitors.clone();

    let focused_monitor_idx = monitors.iter().position(|m| m.focused).unwrap_or(0);

    let (fw, fh) = {
        let m = &monitors[focused_monitor_idx];
        (m.rect.w as u32, m.rect.h as u32)
    };

    let result: Arc<Mutex<Option<Option<FreezeSelection>>>> = Arc::new(Mutex::new(None));

    let can_export_live = {
        let result_clone = result.clone();
        let mut window_to_monitor: HashMap<IcedId, usize> = HashMap::new();

        let extra_specs: Vec<(IcedId, NewLayerShellSettings)> = monitors
            .iter()
            .enumerate()
            .filter(|(_, m)| !m.focused)
            .map(|(idx, m)| {
                let id = IcedId::unique();
                window_to_monitor.insert(id, idx);
                let settings = NewLayerShellSettings {
                    size: Some((m.rect.w as u32, m.rect.h as u32)),
                    layer: Layer::Overlay,
                    anchor: Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right,
                    exclusive_zone: Some(-1),
                    keyboard_interactivity: KeyboardInteractivity::Exclusive,
                    output_option: OutputOption::OutputName(m.name.clone()),
                    namespace: Some(FREEZE_LAYER_NAMESPACE.to_owned()),
                    ..Default::default()
                };
                (id, settings)
            })
            .collect();

        let extra_specs = std::sync::Arc::new(extra_specs);

        let wins = Arc::new(windows);
        let mons = Arc::new(monitors);
        let lyrs = Arc::new(layers);
        let glyphs = cfg.freeze_glyphs.clone();
        let toolbar_position = cfg.toolbar_position;
        let colors = cfg.freeze_colors;
        let freeze_buttons = cfg.freeze_buttons;

        let mut session = wl_shared::connect_wayland()?;
        let (overlay_connection, can_export_live) = session.overlay_connection();
        iced_layershell::daemon(
            move || {
                let spawn_tasks: Vec<Task<Message>> = extra_specs
                    .iter()
                    .map(|(id, settings)| {
                        Task::done(Message::NewLayerShell {
                            settings: settings.clone(),
                            id: *id,
                        })
                    })
                    .collect();

                let state = AppState::new(AppStateConfig {
                    monitor_images: monitor_images.clone(),
                    focused_monitor_idx,
                    window_to_monitor: window_to_monitor.clone(),
                    windows: Arc::clone(&wins),
                    monitors: Arc::clone(&mons),
                    layers: Arc::clone(&lyrs),
                    result: result_clone.clone(),
                    glyphs: glyphs.clone(),
                    toolbar_position,
                    border_style,
                    initial_mode,
                    colors,
                    freeze_buttons,
                    fonts: fonts.clone(),
                });
                (state, Task::batch(spawn_tasks))
            },
            FREEZE_LAYER_NAMESPACE,
            app_update,
            app_view,
        )
        .subscription(app_subscription)
        .settings(Settings {
            with_connection: Some(overlay_connection.into()),
            ..Default::default()
        })
        .layer_settings(LayerShellSettings {
            layer: Layer::Overlay,
            anchor: Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right,
            exclusive_zone: -1,
            keyboard_interactivity: KeyboardInteractivity::Exclusive,
            size: Some((fw, fh)),
            ..Default::default()
        })
        .run()
        .map_err(|e| AppError::LayerShell(e.to_string()))?;
        can_export_live
    };

    let selected = result
        .lock()
        .expect("UI thread panicked and poisoned result mutex")
        .take()
        .map(|selection| match selection {
            Some(FreezeSelection::ToplevelWindow(window)) if !can_export_live => Some(
                FreezeSelection::Region(window.rect.expand(border_style.border_size)),
            ),
            selection => selection,
        });

    let out_path = cfg.output_path();

    // Borrow the exact pixels that were shown in the overlay. The composite is
    // built only for the selected region and only after the user has chosen.
    let frames: Vec<screencopy::FrameRef<'_>> =
        saved_images.iter().map(frame_ref).collect::<Result<_>>()?;

    match selected {
        None => Err(AppError::UserCancelled),
        Some(None) => {
            // "All" mode: save the full frozen image.
            screencopy::save_composed_region(&save_monitors, &frames, None, &out_path)?;
            Ok(out_path)
        }
        Some(Some(FreezeSelection::Region(r))) => {
            // Translate global logical coordinates → image coordinates.
            // The image origin is (min_x, min_y) in global logical space.
            let adjusted = ScreenRect {
                x: r.x - min_x,
                y: r.y - min_y,
                w: r.w,
                h: r.h,
            };
            screencopy::save_composed_region(&save_monitors, &frames, Some(adjusted), &out_path)?;
            Ok(out_path)
        }
        Some(Some(FreezeSelection::ToplevelWindow(window))) => {
            let mut captured = false;

            if cfg.window_use_toplevel_export && backend.kind() == CompositorKind::Hyprland {
                // Try toplevel-export first — captures the raw window buffer without
                // overlapping windows.
                if let Err(e) = toplevel_export::capture_toplevel_to_path(&window, &out_path) {
                    eprintln!(
                        "[hyprcrop] toplevel export failed ({}), falling back to screencopy crop",
                        e
                    );
                } else {
                    captured = true;
                }
            }

            if !captured {
                // Fall back to cropping the frozen screenshot.
                let adjusted = ScreenRect {
                    x: window.rect.x - min_x,
                    y: window.rect.y - min_y,
                    w: window.rect.w,
                    h: window.rect.h,
                }
                .expand(border_style.border_size);
                screencopy::save_composed_region(
                    &save_monitors,
                    &frames,
                    Some(adjusted),
                    &out_path,
                )?;
            }
            Ok(out_path)
        }
    }
}

/// Borrow raw RGBA pixels from an iced image handle.
///
/// `Handle::Rgba` stores the same `Bytes` buffer that the renderer uploads, so
/// the save path can reuse it without copying.
fn frame_ref(handle: &iced_image::Handle) -> Result<screencopy::FrameRef<'_>> {
    match handle {
        iced_image::Handle::Rgba {
            width,
            height,
            pixels,
            ..
        } => Ok(screencopy::FrameRef {
            width: *width,
            height: *height,
            pixels: pixels.as_ref(),
        }),
        _ => Err(AppError::Other(
            "freeze capture produced a non-RGBA image handle".to_string(),
        )),
    }
}

/// Lifecycle of iced's lazily-built system font database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FontStatus {
    /// The scan is still running; text must not be shaped yet.
    Pending,
    /// The database is usable.
    Ready,
    /// The scan panicked. Text shaping is unsafe, so text widgets stay disabled
    /// for the rest of the session instead of retrying in a possibly poisoned
    /// state.
    Failed,
}

impl FontStatus {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Ready,
            2 => Self::Failed,
            _ => Self::Pending,
        }
    }
}

/// Background warm-up of iced's system font database.
///
/// `iced_graphics` builds cosmic-text's font database lazily on the first call to
/// `font_system()`, which scans every installed font. That scan is usually around
/// 100 ms and can take seconds on a cold page cache with large font collections.
/// Starting it on a background thread lets it overlap screenshot capture, while
/// `AppState::text_ready` keeps views from shaping text until it completes.
#[derive(Debug, Clone)]
pub(crate) struct FontWarmup {
    state: Arc<AtomicU8>,
}

impl FontWarmup {
    /// Start the scan on a background thread.
    fn spawn() -> Self {
        Self::spawn_with(|| {
            let _ = iced::advanced::graphics::text::font_system();
        })
    }

    /// Run `init` on a background thread and publish the resulting status.
    ///
    /// Kept generic so orchestration can be tested without paying for a real font
    /// scan in the unit test suite.
    fn spawn_with(init: impl FnOnce() + Send + 'static) -> Self {
        let state = Arc::new(AtomicU8::new(FontStatus::Pending as u8));
        let shared = Arc::clone(&state);
        std::thread::spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(init));
            let next = match outcome {
                Ok(()) => FontStatus::Ready,
                Err(_) => {
                    eprintln!(
                        "[hyprcrop] warning: font warm-up failed; freeze overlay text stays disabled"
                    );
                    FontStatus::Failed
                }
            };
            shared.store(next as u8, Ordering::Release);
        });
        Self { state }
    }

    fn status(&self) -> FontStatus {
        FontStatus::from_u8(self.state.load(Ordering::Acquire))
    }

    fn is_ready(&self) -> bool {
        self.status() == FontStatus::Ready
    }

    #[cfg(test)]
    fn with_status(status: FontStatus) -> Self {
        Self {
            state: Arc::new(AtomicU8::new(status as u8)),
        }
    }

    #[cfg(test)]
    fn set_status(&self, status: FontStatus) {
        self.state.store(status as u8, Ordering::Release);
    }
}

fn resolve_initial_mode(
    buttons: &crate::domain::config::FreezeButtons,
    saved: CaptureMode,
) -> CaptureMode {
    // Saved mode may reference a button that has since been disabled.
    // Fall back to the first enabled mode so the UI starts in a valid state.
    let saved_enabled = match saved {
        CaptureMode::Crop => buttons.crop,
        CaptureMode::Window => buttons.window,
        CaptureMode::Monitor => buttons.monitor,
        CaptureMode::All => buttons.all,
    };
    if saved_enabled {
        saved
    } else if buttons.crop {
        CaptureMode::Crop
    } else if buttons.window {
        CaptureMode::Window
    } else if buttons.monitor {
        CaptureMode::Monitor
    } else if buttons.all {
        CaptureMode::All
    } else {
        // All capture-mode buttons are disabled; default to Crop so canvas
        // interactions (drag-to-select region) remain available even when the
        // toolbar is hidden or cancel-only.
        CaptureMode::Crop
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::types::WorkspaceId;
    use std::sync::{atomic::AtomicUsize, mpsc};
    use std::time::{Duration, Instant};

    fn monitor(name: &str) -> MonitorInfo {
        MonitorInfo {
            screencopy_transform: 0,
            rect: ScreenRect {
                x: 0,
                y: 0,
                w: 100,
                h: 100,
            },
            name: name.to_string(),
            focused: true,
            active_workspace: WorkspaceId::Legacy { id: 1 },
            special_workspace: None,
        }
    }

    fn captured_frame() -> CapturedFrame {
        CapturedFrame {
            width: 1,
            height: 1,
            pixels: vec![0, 0, 0, 255],
        }
    }

    fn wait_for_status(warmup: &FontWarmup, expected: FontStatus) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while warmup.status() == FontStatus::Pending {
            assert!(
                Instant::now() < deadline,
                "warm-up status never left Pending"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(warmup.status(), expected);
    }

    fn snapshot(workspace: i64) -> SceneSnapshot {
        let mut monitor = monitor("eDP-1");
        monitor.active_workspace = WorkspaceId::Legacy { id: workspace };
        let window = WindowInfo {
            rect: monitor.rect,
            title: format!("workspace {workspace}"),
            class: "test".into(),
            floating: false,
            pinned: false,
            fullscreen_layer: false,
            overlay_layer: false,
            special_workspace_layer: false,
            focus_history_id: Some(0),
            address: workspace as u64,
        };
        SceneSnapshot {
            monitors: vec![monitor],
            windows: vec![window],
            layers: Some(Vec::new()),
        }
    }

    #[test]
    fn wayland_discovery_overlaps_metadata_but_pixels_follow_it() {
        let (discovery_tx, discovery_rx) = mpsc::channel();
        let discovery_rx = Mutex::new(discovery_rx);
        let reads = AtomicUsize::new(0);

        let (scene, frames) = capture_consistent_scene(
            || {
                if reads.fetch_add(1, Ordering::Relaxed) == 0 {
                    discovery_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5))
                        .expect("Wayland discovery must overlap the first IPC snapshot");
                }
                Ok(snapshot(2))
            },
            || {
                discovery_tx.send(()).unwrap();
                Ok(|monitors: &[MonitorInfo]| {
                    assert_eq!(reads.load(Ordering::Relaxed), 1);
                    assert_eq!(monitors[0].active_workspace, WorkspaceId::Legacy { id: 2 });
                    Ok(vec![captured_frame()])
                })
            },
            || Ok(false),
        )
        .unwrap();

        assert_eq!(reads.load(Ordering::Relaxed), 2);
        assert_eq!(scene.windows[0].title, "workspace 2");
        assert_eq!(frames.len(), 1);
    }

    #[test]
    fn workspace_switch_discards_the_first_frame() {
        let reads = AtomicUsize::new(0);
        let captures = AtomicUsize::new(0);
        let (scene, frames) = capture_consistent_scene(
            || {
                let workspace = if reads.fetch_add(1, Ordering::Relaxed) == 0 {
                    1
                } else {
                    2
                };
                Ok(snapshot(workspace))
            },
            || {
                Ok(|monitors: &[MonitorInfo]| {
                    captures.fetch_add(1, Ordering::Relaxed);
                    let mut frame = captured_frame();
                    let WorkspaceId::Legacy { id } = monitors[0].active_workspace else {
                        panic!("expected a numeric workspace ID");
                    };
                    frame.pixels[0] = id as u8;
                    Ok(vec![frame])
                })
            },
            || Ok(false),
        )
        .unwrap();

        assert_eq!(captures.load(Ordering::Relaxed), 2);
        assert_eq!(
            scene.monitors[0].active_workspace,
            WorkspaceId::Legacy { id: 2 }
        );
        assert_eq!(scene.windows[0].title, "workspace 2");
        assert_eq!(frames[0].pixels[0], 2);
    }

    #[test]
    fn named_workspace_switch_discards_the_first_frame() {
        let reads = AtomicUsize::new(0);
        let captures = AtomicUsize::new(0);
        let (scene, frames) = capture_consistent_scene(
            || {
                let mut scene = snapshot(1);
                let address = if reads.fetch_add(1, Ordering::Relaxed) == 0 {
                    "work"
                } else {
                    "game"
                };
                scene.monitors[0].active_workspace = WorkspaceId::Address {
                    address: address.into(),
                };
                Ok(scene)
            },
            || {
                Ok(|_: &[MonitorInfo]| {
                    let count = captures.fetch_add(1, Ordering::Relaxed) + 1;
                    let mut frame = captured_frame();
                    frame.pixels[0] = count as u8;
                    Ok(vec![frame])
                })
            },
            || Ok(false),
        )
        .unwrap();

        assert_eq!(captures.load(Ordering::Relaxed), 2);
        assert_eq!(
            scene.monitors[0].active_workspace,
            WorkspaceId::Address {
                address: "game".into()
            }
        );
        assert_eq!(frames[0].pixels[0], 2);
    }

    #[test]
    fn pinning_a_window_invalidates_the_scene_snapshot() {
        let before = snapshot(1);
        let mut after = snapshot(1);
        after.windows[0].pinned = true;
        assert!(!before.same_capture_targets(&after));
    }

    #[test]
    fn new_window_or_layer_after_capture_discards_the_first_frame() {
        for changing_layer in [false, true] {
            let reads = AtomicUsize::new(0);
            let captures = AtomicUsize::new(0);
            let (scene, frames) = capture_consistent_scene(
                || {
                    let mut scene = snapshot(1);
                    if reads.fetch_add(1, Ordering::Relaxed) > 0 {
                        if changing_layer {
                            scene.layers.as_mut().unwrap().push(LayerSurface {
                                namespace: "notification".into(),
                                rect: scene.monitors[0].rect,
                            });
                        } else {
                            let mut new_window = scene.windows[0].clone();
                            new_window.title = "new window".into();
                            new_window.address = 2;
                            scene.windows.push(new_window);
                        }
                    }
                    Ok(scene)
                },
                || {
                    Ok(|_: &[MonitorInfo]| {
                        let count = captures.fetch_add(1, Ordering::Relaxed) + 1;
                        let mut frame = captured_frame();
                        frame.pixels[0] = count as u8;
                        Ok(vec![frame])
                    })
                },
                || Ok(false),
            )
            .unwrap();

            assert_eq!(captures.load(Ordering::Relaxed), 2);
            assert_eq!(frames[0].pixels[0], 2);
            assert_eq!(scene.windows.len(), if changing_layer { 1 } else { 2 });
            assert_eq!(scene.layers.unwrap().len(), usize::from(changing_layer));
        }
    }

    #[test]
    fn identical_snapshots_reject_a_workspace_round_trip() {
        let mut attempts = 0;
        let (_, frames) = capture_consistent_scene(
            || Ok(snapshot(1)),
            || Ok(|_: &[MonitorInfo]| Ok(vec![captured_frame()])),
            || {
                attempts += 1;
                Ok(attempts == 1)
            },
        )
        .unwrap();
        assert_eq!(attempts, 2);
        assert_eq!(frames.len(), 1);
    }

    #[test]
    fn changing_window_titles_keep_the_original_frame() {
        let reads = AtomicUsize::new(0);
        let (scene, _) = capture_consistent_scene(
            || {
                let mut scene = snapshot(1);
                scene.windows[0].title = reads.fetch_add(1, Ordering::Relaxed).to_string();
                Ok(scene)
            },
            || Ok(|_: &[MonitorInfo]| Ok(vec![captured_frame()])),
            || Ok(false),
        )
        .unwrap();
        assert_eq!(reads.load(Ordering::Relaxed), 2);
        assert_eq!(scene.windows[0].title, "0");
    }

    #[test]
    fn persistent_changes_fail_without_showing_mismatched_frames() {
        let reads = AtomicUsize::new(0);
        let captures = AtomicUsize::new(0);
        let err = capture_consistent_scene(
            || Ok(snapshot(reads.fetch_add(1, Ordering::Relaxed) as i64)),
            || {
                Ok(|_: &[MonitorInfo]| {
                    captures.fetch_add(1, Ordering::Relaxed);
                    Ok(vec![captured_frame()])
                })
            },
            || Ok(false),
        )
        .unwrap_err();

        assert_eq!(captures.load(Ordering::Relaxed), 3);
        assert!(err.to_string().contains("kept changing"));
    }

    #[test]
    fn initial_metadata_failure_prevents_frame_requests() {
        let err = capture_consistent_scene(
            || Err(AppError::Other("no monitors".into())),
            || {
                Ok(|_: &[MonitorInfo]| -> Result<Vec<CapturedFrame>> {
                    panic!("pixels must not be requested without monitor data");
                })
            },
            || Ok(false),
        )
        .unwrap_err();

        assert!(err.to_string().contains("no monitors"));
    }

    #[test]
    fn warmup_becomes_ready_only_after_init_finishes() {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();

        let warmup = FontWarmup::spawn_with(move || {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });

        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("warm-up thread must start");
        assert_eq!(
            warmup.status(),
            FontStatus::Pending,
            "status must stay Pending while init runs"
        );

        release_tx.send(()).unwrap();
        wait_for_status(&warmup, FontStatus::Ready);
    }

    #[test]
    fn warmup_reports_failure_instead_of_ready() {
        let warmup = FontWarmup::spawn_with(|| panic!("simulated font scan failure"));

        wait_for_status(&warmup, FontStatus::Failed);
        assert!(
            !warmup.is_ready(),
            "a failed font scan must never be reported as ready"
        );
    }
}
