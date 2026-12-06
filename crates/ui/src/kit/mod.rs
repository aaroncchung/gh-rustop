//! The design system (`docs/ui-redesign.md`). Screens take their colours,
//! sizes, icons and shared pieces from here, never from raw values.

mod components;
mod icons;
mod metrics;
mod palette;

pub use components::*;
pub use icons::{Assets, Ico};
pub use metrics::{Metrics, SIDE_MAX, SIDE_MIN, SIDE_W};
pub use palette::{Palette, apply_theme, palette};
