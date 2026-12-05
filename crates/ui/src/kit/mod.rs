//! The design system (`docs/ui-redesign.md`). Screens take their colours
//! from here, never from raw values. Sizes, icons and shared components
//! join this module with the redesign phase that first uses them.

mod palette;

pub use palette::{apply_theme, palette};
