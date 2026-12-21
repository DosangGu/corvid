//! Persisted Desktop window placement, stored separately from workspace navigation.

use std::path::Path;
use std::time::Duration;

use anyhow::{Result, ensure};
#[cfg(unix)]
use corvid_protocol::unix::RuntimeDir as Directory;
#[cfg(windows)]
use corvid_protocol::windows::StateDirectory as Directory;
use gpui::{App, Bounds, DisplayId, Pixels, Size, Window, WindowBounds, point, px, size};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub(crate) const PLACEMENT_FILE: &str = "placement.json";
pub(crate) const LAST_PLACEMENT_FILE: &str = "last-placement.json";

pub(crate) const DEFAULT_WINDOW_WIDTH: f32 = 1080.0;
pub(crate) const DEFAULT_WINDOW_HEIGHT: f32 = 680.0;
pub(crate) const MIN_WINDOW_WIDTH: f32 = 900.0;
pub(crate) const MIN_WINDOW_HEIGHT: f32 = 620.0;

pub(crate) const SAVE_DEBOUNCE: Duration = Duration::from_millis(400);

const SCHEMA_VERSION: u32 = 1;
const MAX_BYTES: u64 = 4096;
const MIN_SAVED_DIMENSION: f32 = 100.0;
const MAX_SAVED_DIMENSION: f32 = 32_768.0;
const MAX_ABS_COORDINATE: f32 = 65_536.0;
const APPROX_TOLERANCE_PX: f32 = 0.5;
const CASCADE_OFFSET_PX: f32 = 28.0;
const CASCADE_MATCH_TOLERANCE_PX: f32 = 8.0;
const MAX_CASCADE_STEPS: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SavedWindowMode {
    Windowed,
    Maximized,
    Fullscreen,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct SavedRect {
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) width: f32,
    pub(crate) height: f32,
}

impl SavedRect {
    pub(crate) fn from_gpui(bounds: Bounds<Pixels>) -> Self {
        Self {
            x: f32::from(bounds.origin.x),
            y: f32::from(bounds.origin.y),
            width: f32::from(bounds.size.width),
            height: f32::from(bounds.size.height),
        }
    }

    pub(crate) fn to_gpui(self) -> Bounds<Pixels> {
        Bounds {
            origin: point(px(self.x), px(self.y)),
            size: size(px(self.width), px(self.height)),
        }
    }

    pub(crate) fn is_valid_window_bounds(&self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.x.abs() <= MAX_ABS_COORDINATE
            && self.y.abs() <= MAX_ABS_COORDINATE
            && (MIN_SAVED_DIMENSION..=MAX_SAVED_DIMENSION).contains(&self.width)
            && (MIN_SAVED_DIMENSION..=MAX_SAVED_DIMENSION).contains(&self.height)
    }

    pub(crate) fn is_valid_display_bounds(&self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.x.abs() <= MAX_ABS_COORDINATE
            && self.y.abs() <= MAX_ABS_COORDINATE
            && self.width > 0.0
            && self.width <= MAX_SAVED_DIMENSION
            && self.height > 0.0
            && self.height <= MAX_SAVED_DIMENSION
    }

    fn intersection_area(&self, other: &Self) -> f32 {
        let left = self.x.max(other.x);
        let top = self.y.max(other.y);
        let right = (self.x + self.width).min(other.x + other.width);
        let bottom = (self.y + self.height).min(other.y + other.height);
        (right - left).max(0.0) * (bottom - top).max(0.0)
    }

    pub(crate) fn approx_eq(&self, other: &Self) -> bool {
        (self.x - other.x).abs() <= APPROX_TOLERANCE_PX
            && (self.y - other.y).abs() <= APPROX_TOLERANCE_PX
            && (self.width - other.width).abs() <= APPROX_TOLERANCE_PX
            && (self.height - other.height).abs() <= APPROX_TOLERANCE_PX
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct SavedWindowPlacement {
    pub(crate) schema_version: u32,
    pub(crate) mode: SavedWindowMode,
    pub(crate) bounds: SavedRect,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) display_uuid: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) display_visible_bounds: Option<SavedRect>,
}

impl SavedWindowPlacement {
    pub(crate) fn capture(window: &Window, cx: &App) -> Option<Self> {
        let (mode, bounds) = match window.inner_window_bounds() {
            WindowBounds::Windowed(rect) => (SavedWindowMode::Windowed, SavedRect::from_gpui(rect)),
            WindowBounds::Maximized(rect) => {
                (SavedWindowMode::Maximized, SavedRect::from_gpui(rect))
            }
            WindowBounds::Fullscreen(rect) => {
                (SavedWindowMode::Fullscreen, SavedRect::from_gpui(rect))
            }
        };
        if !bounds.is_valid_window_bounds() {
            return None;
        }
        let display = window.display(cx);
        let display_uuid = display.as_ref().and_then(|display| display.uuid().ok());
        let display_visible_bounds = display
            .as_ref()
            .map(|display| SavedRect::from_gpui(display.visible_bounds()))
            .filter(SavedRect::is_valid_display_bounds);
        Some(Self {
            schema_version: SCHEMA_VERSION,
            mode,
            bounds,
            display_uuid,
            display_visible_bounds,
        })
    }

    pub(crate) fn approx_eq(&self, other: &Self) -> bool {
        self.schema_version == other.schema_version
            && self.mode == other.mode
            && self.display_uuid == other.display_uuid
            && self.bounds.approx_eq(&other.bounds)
            && match (&self.display_visible_bounds, &other.display_visible_bounds) {
                (Some(left), Some(right)) => left.approx_eq(right),
                (None, None) => true,
                _ => false,
            }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum LoadOutcome {
    Loaded(SavedWindowPlacement),
    Missing,
    UnsupportedSchema(u32),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum InitialPlacement {
    /// Restore a saved window placement verbatim (windowed, maximized, or fullscreen).
    Exact {
        placement: SavedWindowPlacement,
        /// `true` when loaded from this window's own `placement.json` (not `last-placement.json`).
        from_window_file: bool,
    },
    /// Inherit monitor and size for a newly created window alongside existing open windows.
    NewWindowFrom(SavedWindowPlacement),
    /// Fall back to default centered geometry.
    Default,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DisplayGeometry<Id> {
    pub(crate) id: Id,
    pub(crate) uuid: Option<Uuid>,
    pub(crate) visible_bounds: SavedRect,
    pub(crate) is_primary: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ResolvedPlacement<Id> {
    pub(crate) display_id: Option<Id>,
    pub(crate) mode: SavedWindowMode,
    pub(crate) bounds: SavedRect,
}

impl ResolvedPlacement<DisplayId> {
    pub(crate) fn into_window_bounds(self) -> (Option<DisplayId>, WindowBounds) {
        let rect = self.bounds.to_gpui();
        let window_bounds = match self.mode {
            SavedWindowMode::Windowed => WindowBounds::Windowed(rect),
            SavedWindowMode::Maximized => WindowBounds::Maximized(rect),
            SavedWindowMode::Fullscreen => WindowBounds::Fullscreen(rect),
        };
        (self.display_id, window_bounds)
    }
}

pub(crate) fn default_window_size() -> Size<Pixels> {
    size(px(DEFAULT_WINDOW_WIDTH), px(DEFAULT_WINDOW_HEIGHT))
}

pub(crate) fn min_window_size() -> Size<Pixels> {
    size(px(MIN_WINDOW_WIDTH), px(MIN_WINDOW_HEIGHT))
}

#[derive(Deserialize)]
struct SchemaProbe {
    schema_version: u32,
}

pub(crate) fn load_placement(dir: &Path, file: &str) -> LoadOutcome {
    let exists = match dir.try_exists() {
        Ok(exists) => exists,
        Err(error) => {
            eprintln!("Could not check Desktop window placement directory: {error:#}");
            return LoadOutcome::Missing;
        }
    };
    if !exists {
        return LoadOutcome::Missing;
    }
    let bytes = match Directory::open(dir)
        .and_then(|directory| directory.read_private_file(file, MAX_BYTES))
    {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return LoadOutcome::Missing,
        Err(error) => {
            eprintln!("Could not read Desktop window placement ({file}): {error:#}");
            return LoadOutcome::Missing;
        }
    };
    if let Ok(probe) = serde_json::from_slice::<SchemaProbe>(&bytes)
        && probe.schema_version > SCHEMA_VERSION
    {
        return LoadOutcome::UnsupportedSchema(probe.schema_version);
    }
    match decode_placement(&bytes) {
        Ok(placement) => LoadOutcome::Loaded(placement),
        Err(error) => {
            eprintln!("Ignoring invalid Desktop window placement ({file}): {error:#}");
            LoadOutcome::Missing
        }
    }
}

pub(crate) fn save_placement(
    dir: &Path,
    file: &str,
    placement: &SavedWindowPlacement,
) -> Result<()> {
    ensure!(
        placement.schema_version == SCHEMA_VERSION,
        "unsupported Desktop window placement schema"
    );
    ensure!(
        placement.bounds.is_valid_window_bounds(),
        "invalid Desktop window placement bounds"
    );
    let directory = Directory::create_all(dir)?;
    if let Ok(Some(existing)) = directory.read_private_file(file, MAX_BYTES)
        && let Ok(probe) = serde_json::from_slice::<SchemaProbe>(&existing)
        && probe.schema_version > SCHEMA_VERSION
    {
        return Ok(());
    }
    let encoded = serde_json::to_vec(placement)?;
    directory.replace_private_file(file, &encoded)
}

fn decode_placement(bytes: &[u8]) -> Result<SavedWindowPlacement> {
    let mut placement: SavedWindowPlacement = serde_json::from_slice(bytes)?;
    ensure!(
        placement.schema_version == SCHEMA_VERSION,
        "unsupported Desktop window placement schema version {}",
        placement.schema_version
    );
    ensure!(
        placement.bounds.is_valid_window_bounds(),
        "Desktop window placement bounds are out of range"
    );
    if placement
        .display_visible_bounds
        .is_some_and(|rect| !rect.is_valid_display_bounds())
    {
        placement.display_visible_bounds = None;
    }
    Ok(placement)
}

pub(crate) fn resolve_for_app(
    initial: InitialPlacement,
    existing_origins: &[(Option<DisplayId>, SavedRect)],
    cx: &App,
) -> (Option<DisplayId>, WindowBounds) {
    let primary_id = cx.primary_display().map(|display| display.id());
    let displays: Vec<DisplayGeometry<DisplayId>> = cx
        .displays()
        .into_iter()
        .filter_map(|display| {
            let visible = SavedRect::from_gpui(display.visible_bounds());
            let bounds = if visible.is_valid_display_bounds() {
                visible
            } else {
                let fallback = SavedRect::from_gpui(display.bounds());
                if !fallback.is_valid_display_bounds() {
                    return None;
                }
                fallback
            };
            let id = display.id();
            Some(DisplayGeometry {
                id,
                uuid: display.uuid().ok(),
                visible_bounds: bounds,
                is_primary: primary_id == Some(id),
            })
        })
        .collect();

    match initial {
        InitialPlacement::Exact { placement, .. } => {
            if let Some(resolved) = resolve_saved_placement(
                &placement,
                &displays,
                (MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT),
            ) {
                return resolved.into_window_bounds();
            }
        }
        InitialPlacement::NewWindowFrom(saved) => {
            if let Some(resolved) = resolve_new_window_placement(
                &saved,
                &displays,
                existing_origins,
                (MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT),
            ) {
                return resolved.into_window_bounds();
            }
        }
        InitialPlacement::Default => {}
    }

    (
        None,
        WindowBounds::Windowed(Bounds::centered(None, default_window_size(), cx)),
    )
}

pub(crate) fn resolve_saved_placement<Id: Copy + Eq>(
    saved: &SavedWindowPlacement,
    displays: &[DisplayGeometry<Id>],
    min_size: (f32, f32),
) -> Option<ResolvedPlacement<Id>> {
    if !saved.bounds.is_valid_window_bounds() || displays.is_empty() {
        return None;
    }

    let (target, matched_same_display) = select_target_display(saved, displays)?;
    let work = target.visible_bounds;
    let (width, height) = clamp_dimensions(saved.bounds, work, min_size);

    let (x, y) = if matched_same_display {
        let candidate = translate_if_display_moved(saved, work);
        clamp_origin(candidate.x, candidate.y, width, height, work)
    } else {
        center_origin(width, height, work)
    };

    Some(ResolvedPlacement {
        display_id: Some(target.id),
        mode: saved.mode,
        bounds: SavedRect {
            x,
            y,
            width,
            height,
        },
    })
}

pub(crate) fn resolve_new_window_placement<Id: Copy + Eq>(
    saved: &SavedWindowPlacement,
    displays: &[DisplayGeometry<Id>],
    existing_windows: &[(Option<Id>, SavedRect)],
    min_size: (f32, f32),
) -> Option<ResolvedPlacement<Id>> {
    let mut resolved = resolve_saved_placement(saved, displays, min_size)?;
    // Newly created windows alongside existing ones stay windowed so they do not
    // hijack fullscreen spaces over the active workspace.
    resolved.mode = SavedWindowMode::Windowed;

    let target_id = resolved.display_id?;
    let work = displays
        .iter()
        .find(|display| display.id == target_id)?
        .visible_bounds;

    let mut x = resolved.bounds.x;
    let mut y = resolved.bounds.y;
    let width = resolved.bounds.width;
    let height = resolved.bounds.height;

    for _ in 0..MAX_CASCADE_STEPS {
        let collides = existing_windows.iter().any(|(existing_display, rect)| {
            existing_display.is_none_or(|id| id == target_id)
                && (rect.x - x).abs() <= CASCADE_MATCH_TOLERANCE_PX
                && (rect.y - y).abs() <= CASCADE_MATCH_TOLERANCE_PX
        });
        if !collides {
            break;
        }
        let next = clamp_origin(
            x + CASCADE_OFFSET_PX,
            y + CASCADE_OFFSET_PX,
            width,
            height,
            work,
        );
        if (next.0 - x).abs() < 1.0 && (next.1 - y).abs() < 1.0 {
            // Reached the bottom-right clamp corner; wrap near the top-left of the work area.
            let wrapped = clamp_origin(
                work.x + CASCADE_OFFSET_PX,
                work.y + CASCADE_OFFSET_PX,
                width,
                height,
                work,
            );
            x = wrapped.0;
            y = wrapped.1;
            break;
        }
        x = next.0;
        y = next.1;
    }

    resolved.bounds.x = x;
    resolved.bounds.y = y;
    Some(resolved)
}

fn select_target_display<'a, Id: Copy>(
    saved: &SavedWindowPlacement,
    displays: &'a [DisplayGeometry<Id>],
) -> Option<(&'a DisplayGeometry<Id>, bool)> {
    if let Some(saved_uuid) = saved.display_uuid
        && let Some(matched) = displays
            .iter()
            .find(|display| display.uuid == Some(saved_uuid))
    {
        return Some((matched, true));
    }

    if let Some((best, area)) = displays
        .iter()
        .map(|display| {
            (
                display,
                saved.bounds.intersection_area(&display.visible_bounds),
            )
        })
        .max_by(|left, right| left.1.total_cmp(&right.1))
        && area > 0.0
    {
        // Only treat an overlap match as the same logical monitor when we did not have
        // an explicit display UUID that disappeared (otherwise center on the fallback display).
        let same_display = saved.display_uuid.is_none();
        return Some((best, same_display));
    }

    let primary = displays
        .iter()
        .find(|display| display.is_primary)
        .or_else(|| displays.first())?;
    Some((primary, false))
}

fn translate_if_display_moved(saved: &SavedWindowPlacement, current_work: SavedRect) -> SavedRect {
    if saved.bounds.intersection_area(&current_work) > 0.0 {
        return saved.bounds;
    }
    let Some(old_work) = saved.display_visible_bounds else {
        return saved.bounds;
    };
    SavedRect {
        x: current_work.x + (saved.bounds.x - old_work.x),
        y: current_work.y + (saved.bounds.y - old_work.y),
        width: saved.bounds.width,
        height: saved.bounds.height,
    }
}

fn clamp_dimensions(saved: SavedRect, work: SavedRect, min_size: (f32, f32)) -> (f32, f32) {
    let min_width = min_size.0.min(work.width);
    let min_height = min_size.1.min(work.height);
    let width = saved.width.clamp(min_width, work.width);
    let height = saved.height.clamp(min_height, work.height);
    (width, height)
}

fn clamp_origin(x: f32, y: f32, width: f32, height: f32, work: SavedRect) -> (f32, f32) {
    let max_x = (work.x + work.width - width).max(work.x);
    let max_y = (work.y + work.height - height).max(work.y);
    (x.clamp(work.x, max_x), y.clamp(work.y, max_y))
}

fn center_origin(width: f32, height: f32, work: SavedRect) -> (f32, f32) {
    let x = work.x + ((work.width - width) / 2.0).max(0.0);
    let y = work.y + ((work.height - height) / 2.0).max(0.0);
    clamp_origin(x, y, width, height, work)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f32, y: f32, width: f32, height: f32) -> SavedRect {
        SavedRect {
            x,
            y,
            width,
            height,
        }
    }

    fn display(
        id: u32,
        uuid: Option<Uuid>,
        visible_bounds: SavedRect,
        is_primary: bool,
    ) -> DisplayGeometry<u32> {
        DisplayGeometry {
            id,
            uuid,
            visible_bounds,
            is_primary,
        }
    }

    fn saved(
        mode: SavedWindowMode,
        bounds: SavedRect,
        display_uuid: Option<Uuid>,
        display_visible_bounds: Option<SavedRect>,
    ) -> SavedWindowPlacement {
        SavedWindowPlacement {
            schema_version: SCHEMA_VERSION,
            mode,
            bounds,
            display_uuid,
            display_visible_bounds,
        }
    }

    #[test]
    fn restores_exact_bounds_on_matching_primary_display() {
        let primary_uuid = Uuid::new_v4();
        let displays = [display(
            1,
            Some(primary_uuid),
            rect(0.0, 0.0, 1920.0, 1040.0),
            true,
        )];
        let stored = saved(
            SavedWindowMode::Windowed,
            rect(140.0, 90.0, 1280.0, 780.0),
            Some(primary_uuid),
            Some(rect(0.0, 0.0, 1920.0, 1040.0)),
        );

        let resolved = resolve_saved_placement(&stored, &displays, (900.0, 620.0)).unwrap();

        assert_eq!(resolved.display_id, Some(1));
        assert_eq!(resolved.mode, SavedWindowMode::Windowed);
        assert_eq!(resolved.bounds, rect(140.0, 90.0, 1280.0, 780.0));
    }

    #[test]
    fn restores_window_on_secondary_display_with_matching_display_id() {
        let primary_uuid = Uuid::new_v4();
        let secondary_uuid = Uuid::new_v4();
        let displays = [
            display(1, Some(primary_uuid), rect(0.0, 0.0, 1920.0, 1040.0), true),
            display(
                2,
                Some(secondary_uuid),
                rect(1920.0, 0.0, 2560.0, 1400.0),
                false,
            ),
        ];
        let stored = saved(
            SavedWindowMode::Maximized,
            rect(2100.0, 120.0, 1400.0, 900.0),
            Some(secondary_uuid),
            Some(rect(1920.0, 0.0, 2560.0, 1400.0)),
        );

        let resolved = resolve_saved_placement(&stored, &displays, (900.0, 620.0)).unwrap();

        assert_eq!(resolved.display_id, Some(2));
        assert_eq!(resolved.mode, SavedWindowMode::Maximized);
        assert_eq!(resolved.bounds, rect(2100.0, 120.0, 1400.0, 900.0));
    }

    #[test]
    fn centers_and_clamps_on_primary_when_saved_monitor_is_disconnected() {
        let primary_uuid = Uuid::new_v4();
        let unplugged_uuid = Uuid::new_v4();
        let displays = [display(
            1,
            Some(primary_uuid),
            rect(0.0, 0.0, 1440.0, 860.0),
            true,
        )];
        let stored = saved(
            SavedWindowMode::Fullscreen,
            rect(2200.0, 100.0, 1800.0, 1100.0),
            Some(unplugged_uuid),
            Some(rect(1920.0, 0.0, 2560.0, 1400.0)),
        );

        let resolved = resolve_saved_placement(&stored, &displays, (900.0, 620.0)).unwrap();

        assert_eq!(resolved.display_id, Some(1));
        assert_eq!(resolved.mode, SavedWindowMode::Fullscreen);
        assert_eq!(resolved.bounds, rect(0.0, 0.0, 1440.0, 860.0));
    }

    #[test]
    fn preserves_size_and_centers_on_primary_when_disconnected_window_fits() {
        let primary_uuid = Uuid::new_v4();
        let unplugged_uuid = Uuid::new_v4();
        let displays = [display(
            1,
            Some(primary_uuid),
            rect(0.0, 0.0, 1920.0, 1040.0),
            true,
        )];
        let stored = saved(
            SavedWindowMode::Windowed,
            rect(2100.0, 120.0, 1200.0, 740.0),
            Some(unplugged_uuid),
            Some(rect(1920.0, 0.0, 2560.0, 1400.0)),
        );

        let resolved = resolve_saved_placement(&stored, &displays, (900.0, 620.0)).unwrap();

        assert_eq!(resolved.display_id, Some(1));
        assert_eq!(resolved.bounds, rect(360.0, 150.0, 1200.0, 740.0));
    }

    #[test]
    fn translates_relative_offset_when_matched_monitor_moves_sides() {
        let primary_uuid = Uuid::new_v4();
        let secondary_uuid = Uuid::new_v4();
        // Secondary moved from right (+1920) to left (-2560).
        let displays = [
            display(1, Some(primary_uuid), rect(0.0, 0.0, 1920.0, 1040.0), true),
            display(
                2,
                Some(secondary_uuid),
                rect(-2560.0, 0.0, 2560.0, 1400.0),
                false,
            ),
        ];
        let stored = saved(
            SavedWindowMode::Windowed,
            rect(2020.0, 150.0, 1200.0, 800.0),
            Some(secondary_uuid),
            Some(rect(1920.0, 0.0, 2560.0, 1400.0)),
        );

        let resolved = resolve_saved_placement(&stored, &displays, (900.0, 620.0)).unwrap();

        assert_eq!(resolved.display_id, Some(2));
        // Relative offset was (+100, +150) from old work origin.
        assert_eq!(resolved.bounds, rect(-2460.0, 150.0, 1200.0, 800.0));
    }

    #[test]
    fn clamps_partially_offscreen_window_back_into_visible_work_area() {
        let primary_uuid = Uuid::new_v4();
        let displays = [display(
            1,
            Some(primary_uuid),
            rect(0.0, 32.0, 1280.0, 768.0),
            true,
        )];
        let stored = saved(
            SavedWindowMode::Windowed,
            rect(900.0, 0.0, 1000.0, 700.0),
            Some(primary_uuid),
            Some(rect(0.0, 32.0, 1280.0, 768.0)),
        );

        let resolved = resolve_saved_placement(&stored, &displays, (900.0, 620.0)).unwrap();

        assert_eq!(resolved.bounds, rect(280.0, 32.0, 1000.0, 700.0));
    }

    #[test]
    fn clamps_below_min_size_up_to_min_size_or_work_area() {
        let primary_uuid = Uuid::new_v4();
        let normal_display = [display(
            1,
            Some(primary_uuid),
            rect(0.0, 0.0, 1920.0, 1080.0),
            true,
        )];
        let tiny_display = [display(
            1,
            Some(primary_uuid),
            rect(0.0, 0.0, 800.0, 500.0),
            true,
        )];
        let stored = saved(
            SavedWindowMode::Windowed,
            rect(50.0, 50.0, 400.0, 300.0),
            Some(primary_uuid),
            None,
        );

        let on_normal = resolve_saved_placement(&stored, &normal_display, (900.0, 620.0)).unwrap();
        assert_eq!(on_normal.bounds.width, 900.0);
        assert_eq!(on_normal.bounds.height, 620.0);

        let on_tiny = resolve_saved_placement(&stored, &tiny_display, (900.0, 620.0)).unwrap();
        assert_eq!(on_tiny.bounds, rect(0.0, 0.0, 800.0, 500.0));
    }

    #[test]
    fn cascades_new_window_and_downgrades_fullscreen_when_sibling_exists() {
        let primary_uuid = Uuid::new_v4();
        let displays = [display(
            1,
            Some(primary_uuid),
            rect(0.0, 0.0, 1920.0, 1040.0),
            true,
        )];
        let stored = saved(
            SavedWindowMode::Fullscreen,
            rect(100.0, 100.0, 1200.0, 760.0),
            Some(primary_uuid),
            Some(rect(0.0, 0.0, 1920.0, 1040.0)),
        );
        let existing = [(Some(1u32), rect(100.0, 100.0, 1200.0, 760.0))];

        let resolved =
            resolve_new_window_placement(&stored, &displays, &existing, (900.0, 620.0)).unwrap();

        assert_eq!(resolved.display_id, Some(1));
        assert_eq!(resolved.mode, SavedWindowMode::Windowed);
        assert_eq!(resolved.bounds, rect(128.0, 128.0, 1200.0, 760.0));
    }

    #[test]
    fn saves_and_loads_placement_round_trip_and_preserves_future_schema() {
        let temp = tempfile::tempdir().unwrap();
        let window_dir = temp.path().join("window");
        let placement = saved(
            SavedWindowMode::Maximized,
            rect(120.0, 80.0, 1280.0, 820.0),
            Some(Uuid::new_v4()),
            Some(rect(0.0, 0.0, 1920.0, 1040.0)),
        );

        save_placement(&window_dir, PLACEMENT_FILE, &placement).unwrap();
        assert_eq!(
            load_placement(&window_dir, PLACEMENT_FILE),
            LoadOutcome::Loaded(placement.clone())
        );

        // Future schema version must be reported as unsupported and must not be overwritten.
        let future_bytes = br#"{"schema_version":99,"mode":"windowed","bounds":{"x":0,"y":0,"width":1000,"height":700}}"#;
        Directory::open(&window_dir)
            .unwrap()
            .replace_private_file(PLACEMENT_FILE, future_bytes)
            .unwrap();
        assert_eq!(
            load_placement(&window_dir, PLACEMENT_FILE),
            LoadOutcome::UnsupportedSchema(99)
        );
        save_placement(&window_dir, PLACEMENT_FILE, &placement).unwrap();
        assert_eq!(
            load_placement(&window_dir, PLACEMENT_FILE),
            LoadOutcome::UnsupportedSchema(99)
        );
    }

    #[test]
    fn rejects_corrupt_or_out_of_range_placement_files_gracefully() {
        let temp = tempfile::tempdir().unwrap();
        let window_dir = temp.path().join("window");
        let dir = Directory::create_all(&window_dir).unwrap();

        dir.replace_private_file(PLACEMENT_FILE, b"{not valid json")
            .unwrap();
        assert_eq!(
            load_placement(&window_dir, PLACEMENT_FILE),
            LoadOutcome::Missing
        );

        let degenerate = br#"{"schema_version":1,"mode":"windowed","bounds":{"x":0,"y":0,"width":10,"height":10}}"#;
        dir.replace_private_file(PLACEMENT_FILE, degenerate)
            .unwrap();
        assert_eq!(
            load_placement(&window_dir, PLACEMENT_FILE),
            LoadOutcome::Missing
        );
    }
}
