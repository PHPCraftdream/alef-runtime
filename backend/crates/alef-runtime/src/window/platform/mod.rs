// SPDX-License-Identifier: MIT OR Apache-2.0
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
mod portable;
#[cfg(target_os = "windows")]
mod windows;

#[derive(Clone, Copy)]
pub(crate) enum ScrollAxis {
    Horizontal,
    Vertical,
}
pub(crate) const DEFAULT_SCROLL_UNITS: u32 = 3;

/// A rectangle in physical pixels of the virtual desktop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PhysicalRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Whether the application was asked to open behind everything else and leave the focus where it
/// is (`ALEF_BACKGROUND=1`, for launches made by a script while someone works at the machine).
pub(crate) fn in_background() -> bool {
    std::env::var_os("ALEF_BACKGROUND").is_some_and(|value| value == "1")
}

/// Puts a window behind the others without activating it; only Windows needs telling.
pub(crate) fn send_to_back(window: &winit::window::Window) {
    #[cfg(target_os = "windows")]
    windows::send_to_back(window);
    #[cfg(not(target_os = "windows"))]
    let _ = window;
}

/// Puts the icon on a window that already exists. Windows keeps a second, large one that the task
/// bar draws, and `set_window_icon` does not touch it.
pub(crate) fn set_window_icons(window: &winit::window::Window, icon: Option<winit::window::Icon>) {
    #[cfg(target_os = "windows")]
    winit::platform::windows::WindowExtWindows::set_taskbar_icon(window, icon.clone());
    window.set_window_icon(icon);
}

/// What every window of the runtime starts from. On Windows a window without decorations keeps the
/// drop shadow of the system, so its edge shows against what is behind it.
pub(crate) fn window_attributes() -> winit::window::WindowAttributes {
    let attributes = winit::window::Window::default_attributes().with_active(!in_background());
    #[cfg(target_os = "windows")]
    let attributes = winit::platform::windows::WindowAttributesExtWindows::with_undecorated_shadow(
        attributes, true,
    );
    attributes
}

#[cfg(target_os = "windows")]
pub(crate) use windows::choose_card;

/// The system decides which card draws (see the Windows one).
#[cfg(not(target_os = "windows"))]
pub(crate) fn choose_card(_: alef_core::security::manifest::Gpu) {}

#[cfg(target_os = "linux")]
pub(crate) use linux::{
    apply_window_icon, cursor_position, wheel_scroll_units, work_area, SUPPORTS_NATIVE_RESIZE,
};
#[cfg(target_os = "macos")]
pub(crate) use macos::{
    apply_window_icon, cursor_position, wheel_scroll_units, work_area, SUPPORTS_NATIVE_RESIZE,
};
#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
pub(crate) use portable::{
    apply_window_icon, cursor_position, wheel_scroll_units, work_area, SUPPORTS_NATIVE_RESIZE,
};
#[cfg(target_os = "windows")]
pub(crate) use windows::{
    apply_window_icon, cursor_position, wheel_scroll_units, work_area, SUPPORTS_NATIVE_RESIZE,
};
