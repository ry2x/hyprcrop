//! # domain::types
//!
//! Shared data structures used across multiple modules.
//! External dependencies are minimal — `serde` only.
//!
//! | Type | Purpose |
//! |---|---|
//! | `ScreenRect` | Rectangular region in logical pixel coordinates |
//! | `WindowInfo` | Compositor window metadata |
//! | `MonitorInfo` | Compositor monitor metadata |
//! | `BorderStyle` | Compositor border and rounding values |
//! | `LayerSurface` | Wayland layer-shell surface descriptor |

use serde::Deserialize;

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
pub struct ScreenRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl ScreenRect {
    pub(crate) fn intersection(self, other: Self) -> Option<Self> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let right =
            (i64::from(self.x) + i64::from(self.w)).min(i64::from(other.x) + i64::from(other.w));
        let bottom =
            (i64::from(self.y) + i64::from(self.h)).min(i64::from(other.y) + i64::from(other.h));
        let w = right - i64::from(x);
        let h = bottom - i64::from(y);
        if w <= 0 || h <= 0 {
            return None;
        }

        Some(Self {
            x,
            y,
            w: w as i32,
            h: h as i32,
        })
    }

    /// Expand the rect outward by `border_size` on every side (in logical pixels).
    pub fn expand(self, border_size: u32) -> Self {
        let b = border_size as i32;
        Self {
            x: self.x - b,
            y: self.y - b,
            w: self.w + 2 * b,
            h: self.h + 2 * b,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WindowInfo {
    pub rect: ScreenRect,
    pub title: String,
    /// Window class (application ID), e.g. `"kitty"`, `"firefox"`.
    /// Used to match `zwlr_foreign_toplevel_handle_v1` when capturing via v2 protocol.
    pub class: String,
    pub floating: bool,
    /// Pinned floating windows are drawn above special workspaces.
    pub pinned: bool,
    /// Whether to rank this window in a fullscreen layer above floating windows.
    pub fullscreen_layer: bool,
    /// Whether to rank this window in an overlay layer above fullscreen windows.
    pub overlay_layer: bool,
    /// Whether to rank this window above normal workspace layers.
    pub special_workspace_layer: bool,
    /// Lower = more recently focused (0 = topmost floating window). `None`
    /// means the compositor did not provide a focus/stack order.
    pub focus_history_id: Option<i64>,
    /// Stable compositor-specific window identifier. `0` when unavailable.
    pub address: u64,
}

impl WindowInfo {
    pub(crate) fn find_matching_window<'a>(&self, windows: &'a [Self]) -> Option<&'a Self> {
        windows.iter().find(|window| {
            if self.address == 0 {
                window.rect == self.rect
            } else {
                window.address == self.address
            }
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorInfo {
    pub rect: ScreenRect,
    /// Wayland output transform to apply to screencopy pixels for scene sampling.
    pub screencopy_transform: u8,
    pub name: String,
    pub focused: bool,
    pub active_workspace: WorkspaceId,
    /// The special workspace currently shown over this monitor, if any.
    pub special_workspace: Option<WorkspaceId>,
}

/// A workspace address or a numeric ID used by legacy Hyprland and MangoWM.
/// The address takes precedence when both fields are present.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum WorkspaceId {
    Address { address: String },
    Legacy { id: i64 },
}

#[derive(Debug, Clone, Copy, Default)]
pub struct BorderStyle {
    /// Compositor border size in logical pixels.
    pub border_size: u32,
    /// Compositor corner rounding in logical pixels.
    pub rounding: u32,
}

/// A Wayland layer-shell surface at overlay level (level 3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerSurface {
    pub rect: ScreenRect,
    pub namespace: String,
}
