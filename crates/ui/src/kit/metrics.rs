//! Sizes per density. `Copy`, built from the settings when needed.

use gh_rustop_state::store::settings::Density;
use gpui::{Pixels, px};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Metrics {
    pub compact: bool,
    pub rail_w: Pixels,
    pub rail_item: Pixels,
    pub panel_header: Pixels,
    pub tabs: Pixels,
    pub diff_header: Pixels,
    /// List and tree rows.
    pub row: Pixels,
    pub diff_row: Pixels,
    pub diff_text: Pixels,
    pub status_bar: Pixels,
    pub notice: Pixels,
    /// Text: body, secondary, caption.
    pub body: Pixels,
    pub small: Pixels,
    pub caption: Pixels,
}

impl Metrics {
    pub fn of(d: Density) -> Self {
        let compact = d == Density::Compact;
        let pick = |c: f32, k: f32| px(if compact { k } else { c });
        Metrics {
            compact,
            rail_w: pick(44., 40.),
            rail_item: pick(40., 36.),
            panel_header: pick(34., 30.),
            tabs: pick(34., 30.),
            diff_header: pick(32., 28.),
            row: pick(24., 22.),
            diff_row: pick(20., 18.),
            diff_text: pick(12.5, 12.),
            status_bar: pick(24., 22.),
            notice: pick(34., 30.),
            body: px(13.),
            small: px(12.),
            caption: px(11.),
        }
    }
}

/// Side panel width: default and resize range.
pub const SIDE_W: f32 = 290.;
pub const SIDE_MIN: f32 = 240.;
pub const SIDE_MAX: f32 = 480.;
