use serde::Deserialize;
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::domain::constants::FREEZE_LAYER_NAMESPACE;
use crate::domain::error::{AppError, Result};
use crate::domain::types::{
    BorderStyle, LayerSurface, MonitorInfo, ScreenRect, WindowInfo, WorkspaceId,
};
use crate::platform::capture::screencopy;

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct HyprMonitor {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    #[serde(default = "default_monitor_scale")]
    pub scale: f32,
    #[serde(default)]
    pub transform: u8,
    pub name: String,
    pub focused: bool,
    pub active_workspace: WorkspaceId,
    pub special_workspace: Option<WorkspaceId>,
}

fn default_monitor_scale() -> f32 {
    1.0
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct HyprClient {
    pub hidden: bool,
    pub workspace: WorkspaceId,
    pub at: [i32; 2],
    pub size: [i32; 2],
    pub title: String,
    pub class: String,
    pub floating: bool,
    #[serde(default)]
    pub pinned: bool,
    #[serde(rename = "focusHistoryID")]
    pub focus_history_id: i64,
    /// Hex address string like `"0x..."`, used as the toplevel export handle.
    #[serde(default)]
    pub address: String,
}

#[derive(Deserialize, Debug)]
pub struct HyprActiveWindow {
    pub at: [i32; 2],
    pub size: [i32; 2],
    #[serde(default)]
    pub address: String,
}

impl HyprActiveWindow {
    pub(crate) fn into_window_info(self) -> Result<WindowInfo> {
        if self.size[0] <= 0 || self.size[1] <= 0 {
            return Err(AppError::CompositorProtocol(
                "Hyprland focused window has invalid geometry".to_owned(),
            ));
        }
        Ok(WindowInfo {
            rect: ScreenRect {
                x: self.at[0],
                y: self.at[1],
                w: self.size[0],
                h: self.size[1],
            },
            title: String::new(),
            class: String::new(),
            floating: false,
            pinned: false,
            fullscreen_layer: false,
            overlay_layer: false,
            special_workspace_layer: false,
            focus_history_id: Some(0),
            address: parse_window_address(&self.address).unwrap_or_default(),
        })
    }
}

fn parse_window_address(address: &str) -> Option<u64> {
    u64::from_str_radix(address.trim_start_matches("0x"), 16).ok()
}

fn hyprland_socket_path() -> Result<PathBuf> {
    let sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
        .map_err(|e| AppError::HyprlandEnvVar("HYPRLAND_INSTANCE_SIGNATURE", e))?;
    if let Ok(runtime) = std::env::var("XDG_RUNTIME_DIR") {
        let p = PathBuf::from(runtime)
            .join("hypr")
            .join(&sig)
            .join(".socket.sock");
        if p.exists() {
            return Ok(p);
        }
    }
    Ok(PathBuf::from(format!("/tmp/hypr/{}/.socket.sock", sig)))
}

/// Return whether Hyprland's IPC socket can be reached without issuing a query.
pub fn is_available() -> bool {
    let Ok(path) = hyprland_socket_path() else {
        return false;
    };
    UnixStream::connect(&path).is_ok()
}

/// Tracks workspace and output changes on the Hyprland event socket.
pub(crate) struct WorkspaceEvents {
    stream: BufReader<UnixStream>,
    partial_line: Vec<u8>,
    marker_id: u32,
    sync: WorkspaceEventSync,
}

#[derive(Clone, Copy)]
enum WorkspaceEventSync {
    Lua,
    Legacy,
    // Older Hyprland versions publish events but lack the custom dispatcher.
    Passive,
}

impl WorkspaceEvents {
    pub(crate) fn connect() -> Result<Self> {
        let path = hyprland_socket_path()?.with_file_name(".socket2.sock");
        let stream = UnixStream::connect(path)
            .map_err(|e| AppError::HyprlandIpc("connect to workspace events".into(), e))?;
        stream
            .set_read_timeout(Some(EVENT_MARKER_TIMEOUT))
            .map_err(|e| AppError::HyprlandIpc("set workspace event timeout".into(), e))?;
        let mut events = Self {
            stream: BufReader::new(stream),
            partial_line: Vec::new(),
            marker_id: 0,
            sync: WorkspaceEventSync::Lua,
        };

        // A Unix socket connection may still be queued for accept. Receiving a
        // marker proves Hyprland is broadcasting to us before the first snapshot.
        if let Err(error) = events.changed() {
            match error {
                AppError::HyprlandIpc(_, ref e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    events.changed()?;
                }
                _ => return Err(error),
            }
        }
        Ok(events)
    }

    pub(crate) fn changed(&mut self) -> Result<bool> {
        let marker = self.send_marker()?;
        // A marker fences earlier events, including any whose delivery was
        // pending when the final IPC snapshot returned. Older versions can only
        // supply events already readable here, backed by the same two snapshots.
        read_workspace_events(&mut self.stream, &mut self.partial_line, marker.as_deref())
            .map_err(|e| AppError::HyprlandIpc("read workspace events".into(), e))
    }

    fn send_marker(&mut self) -> Result<Option<Vec<u8>>> {
        if matches!(self.sync, WorkspaceEventSync::Passive) {
            return Ok(None);
        }
        self.marker_id += 1;
        let marker = format!("hyprcrop-freeze-{}-{}", std::process::id(), self.marker_id);
        if matches!(self.sync, WorkspaceEventSync::Lua) {
            let response = hyprland_ipc_raw(&format!("dispatch hl.dsp.event(\"{marker}\")"))?;
            if !matches!(response.as_slice(), b"ok" | b"ok\n") {
                self.sync = WorkspaceEventSync::Legacy;
            }
        }
        if matches!(self.sync, WorkspaceEventSync::Legacy) {
            let response = hyprland_ipc_raw(&format!("dispatch event {marker}"))?;
            match response.as_slice() {
                b"ok" | b"ok\n" => {}
                b"Invalid dispatcher" | b"Invalid dispatcher\n" => {
                    self.stream.get_ref().set_nonblocking(true).map_err(|e| {
                        AppError::HyprlandIpc("set up passive workspace events".into(), e)
                    })?;
                    self.sync = WorkspaceEventSync::Passive;
                    return Ok(None);
                }
                _ => {
                    return Err(AppError::HyprlandProtocol(
                        "Hyprland rejected the Freeze Mode workspace event marker".into(),
                    ));
                }
            }
        }
        Ok(Some(format!("custom>>{marker}").into_bytes()))
    }
}

const EVENT_MARKER_TIMEOUT: Duration = Duration::from_millis(500);

fn read_workspace_events(
    stream: &mut impl BufRead,
    line: &mut Vec<u8>,
    marker: Option<&[u8]>,
) -> io::Result<bool> {
    let deadline = Instant::now() + EVENT_MARKER_TIMEOUT;
    let mut changed = false;
    while Instant::now() < deadline {
        match stream.read_until(b'\n', line) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(_) => {}
            Err(e) if marker.is_none() && e.kind() == io::ErrorKind::WouldBlock => {
                return Ok(changed);
            }
            Err(e) => return Err(e),
        }
        let Some(event) = line.strip_suffix(b"\n") else {
            return Err(io::ErrorKind::UnexpectedEof.into());
        };
        if marker == Some(event) {
            line.clear();
            return Ok(changed);
        }
        changed |= [
            b"workspace>>".as_slice(),
            b"workspacev2>>",
            b"moveworkspace>>",
            b"moveworkspacev2>>",
            b"activespecial>>",
            b"activespecialv2>>",
            b"pin>>",
            b"monitoradded>>",
            b"monitoraddedv2>>",
            b"monitorremoved>>",
            b"monitorremovedv2>>",
        ]
        .iter()
        .any(|prefix| event.starts_with(prefix));
        line.clear();
    }
    Err(io::ErrorKind::TimedOut.into())
}

pub fn hyprland_ipc_raw(cmd: &str) -> Result<Vec<u8>> {
    let path = hyprland_socket_path()?;
    const MAX_RETRIES: u32 = 5;
    const RETRY_DELAY_MS: u64 = 200;
    let mut last_err: Option<(String, std::io::Error)> = None;

    for attempt in 0..MAX_RETRIES {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(RETRY_DELAY_MS));
        }

        let mut stream = match UnixStream::connect(&path) {
            Ok(s) => s,
            Err(e) => {
                last_err = Some(("connecting to socket".into(), e));
                continue;
            }
        };

        if let Err(e) = write!(stream, "j/{}", cmd) {
            last_err = Some(("writing to socket".into(), e));
            continue;
        }

        let mut buf = Vec::new();
        match stream.read_to_end(&mut buf) {
            Ok(_) => return Ok(buf),
            Err(e) => {
                last_err = Some(("reading from socket".into(), e));
                continue;
            }
        }
    }

    let (ctx, err) = last_err.unwrap_or_else(|| {
        (
            "unknown socket error".into(),
            std::io::Error::other("IPC loop terminated without errors"),
        )
    });
    Err(AppError::HyprlandIpc(format!("{}: {}", cmd, ctx), err))
}

pub fn hyprland_ipc<T: for<'de> Deserialize<'de>>(cmd: &str) -> Result<T> {
    let buf = hyprland_ipc_raw(cmd)?;
    let parsed: T =
        serde_json::from_slice(&buf).map_err(|e| AppError::JsonParse(cmd.to_string(), e))?;
    Ok(parsed)
}

#[derive(Deserialize, Debug)]
pub struct HyprOption {
    pub int: i64,
}

/// Fetch `general:border_size` and `decoration:rounding` from Hyprland IPC.
/// Falls back to `BorderStyle::default()` on any error.
pub fn get_border_style() -> BorderStyle {
    let bs = hyprland_ipc::<HyprOption>("getoption general:border_size")
        .map(|o| o.int.max(0) as u32)
        .unwrap_or(0);
    let rd = hyprland_ipc::<HyprOption>("getoption decoration:rounding")
        .map(|o| o.int.max(0) as u32)
        .unwrap_or(0);
    BorderStyle {
        border_size: bs,
        rounding: rd,
    }
}

pub fn get_active_window() -> Result<HyprActiveWindow> {
    hyprland_ipc("activewindow")
}

pub fn get_monitors() -> Result<Vec<HyprMonitor>> {
    hyprland_ipc("monitors")
}

pub(crate) fn get_scene_monitors() -> Result<Vec<MonitorInfo>> {
    Ok(parse_monitors(get_monitors()?))
}

#[derive(Deserialize)]
struct HyprVersion {
    #[serde(default)]
    version: String,
    #[serde(default)]
    tag: String,
}

impl HyprVersion {
    fn release(&self) -> Option<(u32, u32, u32)> {
        [&self.version, &self.tag].into_iter().find_map(|version| {
            let mut parts = version.trim_start_matches('v').split(['.', '-', '+']);
            Some((
                parts.next()?.parse::<u32>().ok()?,
                parts.next()?.parse::<u32>().ok()?,
                parts.next()?.parse::<u32>().ok()?,
            ))
        })
    }
}

pub fn get_clients() -> Result<Vec<HyprClient>> {
    hyprland_ipc("clients")
}

// ── Layer-shell surface types ─────────────────────────────────────────────────

#[derive(Deserialize, Debug)]
struct HyprLayerSurface {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    namespace: String,
}

#[derive(Deserialize, Debug)]
pub(crate) struct HyprLayerMonitor {
    levels: HashMap<String, Vec<HyprLayerSurface>>,
}

/// Hyprland layer level for overlay surfaces (above all windows).
const OVERLAY_LEVEL: &str = "3";

/// Parse overlay-level surfaces from a `hyprctl -j layers` response.
///
/// Surfaces are returned sorted by (x, y, namespace) for deterministic ordering,
/// since `HashMap` iteration order is nondeterministic.
pub(crate) fn parse_overlay_layers(
    monitors: HashMap<String, HyprLayerMonitor>,
) -> Vec<LayerSurface> {
    let mut surfaces: Vec<LayerSurface> = monitors
        .into_values()
        .flat_map(|mon| {
            mon.levels
                .into_iter()
                .filter(|(level, _)| level == OVERLAY_LEVEL)
                .flat_map(|(_, surfaces)| surfaces)
                .filter(|s| s.namespace != FREEZE_LAYER_NAMESPACE)
                .map(|s| LayerSurface {
                    rect: ScreenRect {
                        x: s.x,
                        y: s.y,
                        w: s.w,
                        h: s.h,
                    },
                    namespace: s.namespace,
                })
        })
        .filter(|s| s.rect.w > 0 && s.rect.h > 0)
        .collect();
    surfaces.sort_by(|a, b| {
        a.rect
            .x
            .cmp(&b.rect.x)
            .then(a.rect.y.cmp(&b.rect.y))
            .then(a.namespace.cmp(&b.namespace))
    });
    surfaces
}

/// Fetch all overlay-level (level 3) layer surfaces from Hyprland IPC.
pub fn get_overlay_layers() -> Result<Vec<LayerSurface>> {
    let monitors: HashMap<String, HyprLayerMonitor> = hyprland_ipc("layers")?;
    Ok(parse_overlay_layers(monitors))
}

/// Resolve monitor geometry and screencopy orientation for the current Hyprland session.
pub fn parse_monitors(monitors: Vec<HyprMonitor>) -> Vec<MonitorInfo> {
    let version = hyprland_ipc::<HyprVersion>("version")
        .ok()
        .and_then(|v| v.release());
    // Until 0.56.2, IPC rounded the reported scale to two decimal places.
    // Even a reported integer can be rounded, so use the compositor's actual
    // logical dimensions for every output on these releases.
    let logical_sizes = if version.is_none_or(|v| v < (0, 56, 2)) {
        screencopy::output_logical_sizes().unwrap_or_default()
    } else {
        HashMap::new()
    };
    parse_scene_monitors(monitors, version, &logical_sizes)
}

/// Parse a monitor snapshot using an explicit Hyprland release and known logical sizes.
///
/// Pass an empty size map to derive dimensions from the IPC mode, transform and scale.
pub fn parse_scene_monitors(
    monitors: Vec<HyprMonitor>,
    version: Option<(u32, u32, u32)>,
    logical_sizes: &HashMap<String, (i32, i32)>,
) -> Vec<MonitorInfo> {
    // Starting with Hyprland 0.57, screencopy returns output-oriented pixels.
    let frames_are_oriented = version.is_some_and(|v| v >= (0, 57, 0));
    monitors
        .into_iter()
        .map(|m| {
            let (width, height) = if m.transform % 2 == 1 {
                (m.height, m.width)
            } else {
                (m.width, m.height)
            };
            // Hyprland rounds transformed mode dimensions divided by its scale.
            let scale = if m.scale.is_finite() && m.scale > 0.0 {
                f64::from(m.scale)
            } else {
                1.0
            };
            let (w, h) = logical_sizes.get(&m.name).copied().unwrap_or_else(|| {
                (
                    (f64::from(width) / scale).round() as i32,
                    (f64::from(height) / scale).round() as i32,
                )
            });
            MonitorInfo {
                rect: ScreenRect {
                    x: m.x,
                    y: m.y,
                    w,
                    h,
                },
                screencopy_transform: if frames_are_oriented { 0 } else { m.transform },
                name: m.name,
                focused: m.focused,
                active_workspace: m.active_workspace,
                // Hyprland uses an empty address (or legacy ID 0) for a closed special workspace.
                special_workspace: m.special_workspace.filter(|workspace| match workspace {
                    WorkspaceId::Address { address } => !address.is_empty(),
                    WorkspaceId::Legacy { id } => *id != 0,
                }),
            }
        })
        .collect()
}

pub(crate) fn parse_windows(clients: Vec<HyprClient>, monitors: &[MonitorInfo]) -> Vec<WindowInfo> {
    clients
        .into_iter()
        .filter_map(|c| {
            if c.hidden {
                return None;
            }
            let on_special_workspace = monitors
                .iter()
                .any(|m| m.special_workspace.as_ref() == Some(&c.workspace));
            // A pinned floating window can stay visible after its special workspace closes.
            let pinned = c.pinned && c.floating;
            if !pinned
                && !on_special_workspace
                && !monitors.iter().any(|m| m.active_workspace == c.workspace)
            {
                return None;
            }
            let w = c.size[0];
            let h = c.size[1];
            if w <= 0 || h <= 0 {
                return None;
            }
            let address = if c.address.is_empty() {
                0
            } else {
                parse_window_address(&c.address).unwrap_or_else(|| {
                    eprintln!(
                        "[hyprcrop] warning: failed to parse window address '{}' for '{}', defaulting to 0",
                        c.address, c.title
                    );
                    0
                })
            };
            Some(WindowInfo {
                rect: ScreenRect {
                    x: c.at[0],
                    y: c.at[1],
                    w,
                    h,
                },
                title: c.title,
                class: c.class,
                floating: c.floating,
                pinned,
                fullscreen_layer: false,
                overlay_layer: false,
                special_workspace_layer: on_special_workspace,
                focus_history_id: Some(c.focus_history_id),
                address,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy_monitor() -> HyprMonitor {
        serde_json::from_str(
            r#"{
                "x": 0, "y": 0, "width": 1920, "height": 1080,
                "name": "DP-1", "focused": true,
                "activeWorkspace": {"id": 1, "name": "1"}
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn workspace_event_markers_cover_round_trips_and_retain_later_events() {
        let data = b"windowtitle>>a,title\nworkspacev2>>2,2\nworkspacev2>>1,1\ncustom>>first\nscreencast>>0,monitor\ncustom>>second\nmonitoraddedv2>>3,DP-2,display\ncustom>>third\npin>>a,1\npin>>a,0\ncustom>>fourth\n";
        let stream = &mut &data[..];
        let mut line = Vec::new();
        assert!(read_workspace_events(stream, &mut line, Some(b"custom>>first")).unwrap());
        assert!(!read_workspace_events(stream, &mut line, Some(b"custom>>second")).unwrap());
        assert!(read_workspace_events(stream, &mut line, Some(b"custom>>third")).unwrap());
        assert!(read_workspace_events(stream, &mut line, Some(b"custom>>fourth")).unwrap());
        assert_eq!(
            read_workspace_events(stream, &mut line, Some(b"custom>>missing"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn passive_workspace_reader_keeps_partial_events() {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let mut stream = BufReader::new(reader);
        let mut line = Vec::new();
        writer.write_all(b"workspa").unwrap();
        assert!(!read_workspace_events(&mut stream, &mut line, None).unwrap());
        writer.write_all(b"cev2>>2,2\nworkspacev2>>1,1\n").unwrap();
        assert!(read_workspace_events(&mut stream, &mut line, None).unwrap());
        assert!(!read_workspace_events(&mut stream, &mut line, None).unwrap());
    }

    #[test]
    fn test_monitor_parsing() {
        let parsed = parse_scene_monitors(vec![legacy_monitor()], None, &HashMap::new());
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "DP-1");
        assert_eq!(parsed[0].rect.w, 1920);
        assert!(parsed[0].focused);
        assert_eq!(parsed[0].active_workspace, WorkspaceId::Legacy { id: 1 });
    }

    #[test]
    fn monitor_geometry_uses_advertised_logical_size_for_rounded_ipc_scale() {
        let monitors = || {
            serde_json::from_str(r#"[
            {"name":"DP-1","x":-1620,"y":40,"width":3840,"height":2160,"scale":1.33,"transform":1,"focused":true,"activeWorkspace":{"id":1}}
        ]"#).unwrap()
        };
        let logical_sizes = HashMap::from([("DP-1".to_owned(), (1620, 2880))]);
        assert_eq!(
            parse_scene_monitors(monitors(), Some((0, 56, 1)), &logical_sizes)[0].rect,
            ScreenRect {
                x: -1620,
                y: 40,
                w: 1620,
                h: 2880
            },
        );
        assert_eq!(
            parse_scene_monitors(monitors(), None, &HashMap::new())[0].rect,
            ScreenRect {
                x: -1620,
                y: 40,
                w: 1624,
                h: 2887
            },
        );
    }

    #[test]
    fn legacy_logical_size_overrides_a_scale_rounded_to_an_integer() {
        let monitors = serde_json::from_str(r#"[
            {"name":"DP-1","x":0,"y":0,"width":3840,"height":2160,"scale":2.00,"focused":true,"activeWorkspace":{"id":1}}
        ]"#).unwrap();
        let logical_sizes = HashMap::from([("DP-1".to_owned(), (1924, 1082))]);
        let parsed = parse_scene_monitors(monitors, Some((0, 56, 1)), &logical_sizes);
        assert_eq!(
            parsed[0].rect,
            ScreenRect {
                x: 0,
                y: 0,
                w: 1924,
                h: 1082
            }
        );
    }

    #[test]
    fn screencopy_orientation_uses_the_reported_release() {
        let old: HyprVersion = serde_json::from_str(r#"{"tag":"v0.55.2"}"#).unwrap();
        let new: HyprVersion =
            serde_json::from_str(r#"{"version":"0.57.2","tag":"v0.56.2"}"#).unwrap();
        assert_eq!(old.release(), Some((0, 55, 2)));
        assert_eq!(new.release(), Some((0, 57, 2)));
    }

    #[test]
    fn public_monitor_parser_uses_modern_screencopy_orientation() {
        const CHILD: &str = "HYPRCROP_TEST_MODERN_MONITOR_PARSER";
        if std::env::var_os(CHILD).is_some() {
            let parsed = parse_monitors(get_monitors().unwrap());
            assert_eq!(parsed[0].screencopy_transform, 0);
            assert_eq!((parsed[0].rect.w, parsed[0].rect.h), (1280, 720));
            return;
        }

        use std::os::unix::net::UnixListener;
        use std::process::Command;

        let runtime = tempfile::tempdir().unwrap();
        let session = runtime.path().join("hypr/parser-test");
        std::fs::create_dir_all(&session).unwrap();
        let listener = UnixListener::bind(session.join(".socket.sock")).unwrap();
        let server = std::thread::spawn(move || {
            for (request, response) in [
                (
                    "j/monitors",
                    r#"[{"name":"DP-1","x":0,"y":0,"width":1920,"height":1080,"scale":1.5,"transform":2,"focused":true,"activeWorkspace":{"id":1}}]"#,
                ),
                ("j/version", r#"{"version":"0.57.2"}"#),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut actual = vec![0; request.len()];
                stream.read_exact(&mut actual).unwrap();
                assert_eq!(actual, request.as_bytes());
                stream.write_all(response.as_bytes()).unwrap();
            }
        });

        let status = Command::new(std::env::current_exe().unwrap())
            .args(["public_monitor_parser_uses_modern_screencopy_orientation"])
            .env(CHILD, "1")
            .env("HYPRLAND_INSTANCE_SIGNATURE", "parser-test")
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("WAYLAND_SOCKET")
            .status()
            .unwrap();
        assert!(status.success());
        server.join().unwrap();
    }

    #[test]
    fn test_named_workspace_without_id() {
        let monitors = serde_json::from_str(
            r#"[{
                "x": 0, "y": 0, "width": 1920, "height": 1080,
                "name": "DP-1", "focused": true,
                "activeWorkspace": {"address": "game", "type": "normal", "name": "game"}
            }]"#,
        )
        .unwrap();
        let clients = serde_json::from_str(
            r#"[
                {
                    "hidden": false, "at": [0, 0], "size": [800, 600],
                    "title": "Steam", "class": "steam", "floating": false, "focusHistoryID": 0,
                    "workspace": {"address": "game", "type": "normal", "name": "game"}
                },
                {
                    "hidden": false, "at": [0, 0], "size": [800, 600],
                    "title": "Other", "class": "app", "floating": false, "focusHistoryID": 1,
                    "workspace": {"address": "2", "id": 2, "type": "normal", "name": "game"}
                }
            ]"#,
        )
        .unwrap();

        let windows = parse_windows(
            clients,
            &parse_scene_monitors(monitors, None, &HashMap::new()),
        );
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].class, "steam");
    }

    #[test]
    fn test_windows_on_special_workspaces() {
        use serde_json::json;

        let modern_special =
            json!({"address": "special:tools", "type": "special", "name": "special:tools"});
        let legacy_special = json!({"id": -98, "name": "special:tools"});
        for (active, shown, closed) in [
            (
                json!({"address": "1", "id": 1, "type": "normal", "name": "1"}),
                modern_special,
                json!({"address": "", "type": "", "name": ""}),
            ),
            (
                json!({"id": 1, "name": "1"}),
                legacy_special,
                json!({"id": 0, "name": ""}),
            ),
        ] {
            let client_payload: Vec<_> = [&active, &shown, &closed]
                .into_iter()
                .enumerate()
                .map(|(i, workspace)| {
                    json!({
                        "hidden": false, "at": [0, 0], "size": [800, 600],
                        "title": i.to_string(), "class": "app", "floating": false,
                        "focusHistoryID": i, "workspace": workspace,
                        "address": format!("0x{:x}", i + 1),
                    })
                })
                .collect();

            for (special, expected) in [(shown, vec![false, true]), (closed, vec![false])] {
                let monitor = serde_json::from_value(json!({
                    "x": 0, "y": 0, "width": 1920, "height": 1080,
                    "name": "DP-1", "focused": true,
                    "activeWorkspace": active, "specialWorkspace": special,
                }))
                .unwrap();
                let clients = serde_json::from_value(json!(client_payload)).unwrap();
                let windows = parse_windows(
                    clients,
                    &parse_scene_monitors(vec![monitor], None, &HashMap::new()),
                );
                let on_special: Vec<_> =
                    windows.iter().map(|w| w.special_workspace_layer).collect();
                assert_eq!(on_special, expected);

                // The regular and special windows have identical geometry.
                let active: HyprActiveWindow = serde_json::from_value(json!({
                    "at": [0, 0], "size": [800, 600], "address": "0x2",
                }))
                .unwrap();
                let active = active.into_window_info().unwrap();
                let address = active
                    .find_matching_window(&windows)
                    .map(|window| window.address);
                assert_eq!(address, expected.contains(&true).then_some(2));

                let legacy_active: HyprActiveWindow = serde_json::from_value(json!({
                    "at": [0, 0], "size": [800, 600],
                }))
                .unwrap();
                assert_eq!(
                    legacy_active
                        .into_window_info()
                        .unwrap()
                        .find_matching_window(&windows)
                        .map(|window| window.address),
                    Some(1)
                );
            }
        }
    }

    #[test]
    fn pinned_window_remains_visible_after_its_special_workspace_closes() {
        let monitors = serde_json::from_str(
            r#"[{
                "x": 0, "y": 0, "width": 1920, "height": 1080,
                "name": "DP-1", "focused": true,
                "activeWorkspace": {"address": "1", "id": 1},
                "specialWorkspace": {"address": "", "type": "", "name": ""}
            }]"#,
        )
        .unwrap();
        let clients = serde_json::from_str(
            r#"[
                {
                    "hidden": false, "at": [0, 0], "size": [800, 600],
                    "title": "Pinned", "class": "app", "floating": true,
                    "pinned": true, "focusHistoryID": 0, "address": "0x1",
                    "workspace": {"address": "special:tools"}
                },
                {
                    "hidden": false, "at": [0, 0], "size": [800, 600],
                    "title": "Unpinned", "class": "app", "floating": true,
                    "pinned": false, "focusHistoryID": 1, "address": "0x2",
                    "workspace": {"address": "special:tools"}
                }
            ]"#,
        )
        .unwrap();

        let windows = parse_windows(
            clients,
            &parse_scene_monitors(monitors, None, &HashMap::new()),
        );

        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].address, 1);
        assert!(windows[0].pinned);
        assert!(!windows[0].special_workspace_layer);
    }

    #[test]
    fn test_overlay_layer_parsing() {
        // Representative `hyprctl -j layers` payload with multiple monitors and levels.
        let json = r#"{
            "DP-2": {
                "levels": {
                    "0": [{"x":0,"y":1050,"w":1920,"h":30,"namespace":"waybar-bottom"}],
                    "3": [
                        {"x":0,"y":0,"w":1920,"h":30,"namespace":"waybar"}
                    ]
                }
            },
            "DP-1": {
                "levels": {
                    "3": [
                        {"x":1920,"y":0,"w":2560,"h":40,"namespace":"waybar"},
                        {"x":0,"y":0,"w":0,"h":0,"namespace":"zero-size"}
                    ]
                }
            }
        }"#;
        let monitors: HashMap<String, HyprLayerMonitor> = serde_json::from_str(json).unwrap();
        let surfaces = parse_overlay_layers(monitors);

        // zero-size surface and level-0 surface must be filtered out
        assert_eq!(surfaces.len(), 2);
        // sorted by (x, y, namespace): x=0 first, then x=1920
        assert_eq!(surfaces[0].namespace, "waybar");
        assert_eq!(surfaces[0].rect.x, 0);
        assert_eq!(surfaces[0].rect.w, 1920);
        assert_eq!(surfaces[1].namespace, "waybar");
        assert_eq!(surfaces[1].rect.x, 1920);
        assert_eq!(surfaces[1].rect.w, 2560);
    }

    #[test]
    fn test_overlay_layer_parsing_with_freeze_layer() {
        let json = format!(
            r#"{{
            "DP-1": {{
                "levels": {{
                    "3": [
                        {{"x":0,"y":0,"w":1920,"h":40,"namespace":"waybar"}},
                        {{"x":0,"y":40,"w":1920,"h":40,"namespace":"{}"}}
                    ]
                }}
            }}
        }}"#,
            FREEZE_LAYER_NAMESPACE
        );
        let monitors: HashMap<String, HyprLayerMonitor> = serde_json::from_str(&json).unwrap();
        let surfaces = parse_overlay_layers(monitors);

        // hyprcrop-freeze surface must be filtered out
        assert_eq!(surfaces.len(), 1);
        assert_eq!(surfaces[0].namespace, "waybar");
        assert_eq!(surfaces[0].rect.x, 0);
        assert_eq!(surfaces[0].rect.w, 1920);
    }

    #[test]
    fn test_window_parsing() {
        let clients = vec![
            HyprClient {
                hidden: false,
                workspace: WorkspaceId::Legacy { id: 1 },
                at: [100, 100],
                size: [800, 600],
                title: "Visible Window".to_string(),
                class: "kitty".to_string(),
                floating: false,
                pinned: false,
                focus_history_id: 1,
                address: "0xd161e7b0".to_string(),
            },
            HyprClient {
                hidden: true,
                workspace: WorkspaceId::Legacy { id: 1 },
                at: [200, 200],
                size: [800, 600],
                title: "Hidden Window".to_string(),
                class: "kitty".to_string(),
                floating: false,
                pinned: false,
                focus_history_id: 2,
                address: "0xd161e7c0".to_string(),
            },
            HyprClient {
                hidden: false,
                workspace: WorkspaceId::Legacy { id: 2 },
                at: [300, 300],
                size: [800, 600],
                title: "Other Workspace Window".to_string(),
                class: "firefox".to_string(),
                floating: false,
                pinned: false,
                focus_history_id: 3,
                address: "0xd161e7d0".to_string(),
            },
        ];

        let parsed = parse_windows(
            clients,
            &parse_scene_monitors(vec![legacy_monitor()], None, &HashMap::new()),
        );

        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].title, "Visible Window");
        assert_eq!(parsed[0].class, "kitty");
        assert_eq!(parsed[0].rect.x, 100);
        assert_eq!(parsed[0].rect.w, 800);
        assert_eq!(parsed[0].address, 0xd161e7b0_u64);
    }

    #[test]
    fn test_window_address_parsing() {
        let clients = vec![
            HyprClient {
                hidden: false,
                workspace: WorkspaceId::Legacy { id: 1 },
                at: [0, 0],
                size: [100, 100],
                title: "Win".to_string(),
                class: "app".to_string(),
                floating: false,
                pinned: false,
                focus_history_id: 0,
                address: "0xdeadbeef".to_string(),
            },
            HyprClient {
                hidden: false,
                workspace: WorkspaceId::Legacy { id: 1 },
                at: [0, 0],
                size: [100, 100],
                title: "BadAddr".to_string(),
                class: "app".to_string(),
                floating: false,
                pinned: false,
                focus_history_id: 1,
                address: "not_a_hex".to_string(),
            },
        ];
        let parsed = parse_windows(
            clients,
            &parse_scene_monitors(vec![legacy_monitor()], None, &HashMap::new()),
        );
        // Valid address is parsed correctly.
        assert_eq!(parsed[0].address, 0xdeadbeef_u64);
        // Unparseable address falls back to 0; window is still included (not dropped).
        // capture_toplevel_to_path will reject address=0 with HyprlandProtocol error
        // if the toplevel-export path is actually invoked.
        assert_eq!(parsed[1].address, 0_u64);
    }
}
