//! Desktop capture backends for the standalone `waydeck-desktop` streaming app.
//!
//! Unlike the headless Smithay compositor used by `waydeck-core`, the desktop app captures the
//! user's *existing* graphical session through `xdg-desktop-portal` ScreenCast + PipeWire.

pub mod desktop;

pub use desktop::{DesktopCaptureConfig, DesktopCaptureHandle, default_desktop_config_dir};
