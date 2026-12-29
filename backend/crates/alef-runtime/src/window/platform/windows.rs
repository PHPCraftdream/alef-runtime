// SPDX-License-Identifier: MIT OR Apache-2.0
use std::io;

use alef_core::security::manifest::Gpu;
use windows_sys::Win32::Foundation::POINT;
use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, SetWindowPos, SystemParametersInfoW, HWND_BOTTOM, SPI_GETWHEELSCROLLCHARS,
    SPI_GETWHEELSCROLLLINES, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
};
use winit::dpi::PhysicalPosition;
use winit::monitor::MonitorHandle;
use winit::platform::windows::{MonitorHandleExtWindows, WindowAttributesExtWindows};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{Icon, Window, WindowAttributes};

use super::{PhysicalRect, ScrollAxis};

pub(crate) const SUPPORTS_NATIVE_RESIZE: bool = true;

pub(crate) fn send_to_back(window: &Window) {
    let Ok(handle) = window.window_handle() else {
        return;
    };
    if let RawWindowHandle::Win32(handle) = handle.as_raw() {
        // SAFETY: the handle is that of the live window borrowed here; nothing is retained.
        unsafe {
            SetWindowPos(
                handle.hwnd.get(),
                HWND_BOTTOM,
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
            );
        }
    }
}

pub(crate) fn apply_window_icon(attributes: WindowAttributes, icon: Icon) -> WindowAttributes {
    attributes
        .with_taskbar_icon(Some(icon.clone()))
        .with_window_icon(Some(icon))
}

pub(crate) fn wheel_scroll_units(axis: ScrollAxis) -> io::Result<u32> {
    let action = match axis {
        ScrollAxis::Horizontal => SPI_GETWHEELSCROLLCHARS,
        ScrollAxis::Vertical => SPI_GETWHEELSCROLLLINES,
    };
    let mut units = 0u32;
    // SAFETY: these GET actions write one UINT to this aligned, live u32; no pointer is retained.
    let success = unsafe { SystemParametersInfoW(action, 0, (&mut units as *mut u32).cast(), 0) };
    if success == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(units)
}

/// The part of the display that the task bar does not take.
pub(crate) fn work_area(monitor: &MonitorHandle) -> Option<PhysicalRect> {
    // SAFETY: an all-zero MONITORINFO is valid plain data.
    let mut info: MONITORINFO = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    // SAFETY: `info` is live with its size set; the monitor handle comes from winit.
    let found = unsafe { GetMonitorInfoW(monitor.hmonitor(), &mut info) };
    if found == 0 {
        return None;
    }
    let area = info.rcWork;
    Some(PhysicalRect {
        x: area.left,
        y: area.top,
        width: u32::try_from(area.right - area.left).ok()?,
        height: u32::try_from(area.bottom - area.top).ok()?,
    })
}

/// The pointer on the virtual desktop.
pub(crate) fn cursor_position() -> Option<PhysicalPosition<i32>> {
    let mut point = POINT { x: 0, y: 0 };
    // SAFETY: `point` is a live POINT that the call fills.
    let found = unsafe { GetCursorPos(&mut point) };
    (found != 0).then(|| PhysicalPosition::new(point.x, point.y))
}

/// What the NVIDIA driver reads when a process first asks for graphics: the variable behind the
/// "Run with graphics processor" menu of the Explorer. The other way, the exported
/// `NvOptimusEnablement`, would hold for every application of the runtime.
const CARD_VARIABLE: &str = "SHIM_MCCOMPAT";

/// Restores the variable when dropped, so that programs the application starts do not inherit it.
pub(crate) struct CardChoice(Option<std::ffi::OsString>);

impl Drop for CardChoice {
    fn drop(&mut self) {
        match self.0.take() {
            Some(previous) => std::env::set_var(CARD_VARIABLE, previous),
            None => std::env::remove_var(CARD_VARIABLE),
        }
    }
}

/// Asks for a card while the result lives: until both OpenGL and Direct3D have been opened. With
/// the first on one card and the second on the other they cannot share a surface.
pub(crate) fn choose_card(gpu: Gpu) -> Option<CardChoice> {
    let value = match gpu {
        Gpu::Auto => return None,
        Gpu::Performance => "0x800000001",
        Gpu::Economy => "0x800000000",
    };
    let previous = std::env::var_os(CARD_VARIABLE);
    std::env::set_var(CARD_VARIABLE, value);
    Some(CardChoice(previous))
}

#[cfg(test)]
mod card_tests {
    use super::*;

    #[test]
    fn the_choice_of_a_card_does_not_outlive_its_guard() {
        let read = || std::env::var(CARD_VARIABLE).ok();
        let before = read();
        assert!(choose_card(Gpu::Auto).is_none());
        assert_eq!(read(), before);
        for (gpu, value) in [
            (Gpu::Performance, "0x800000001"),
            (Gpu::Economy, "0x800000000"),
        ] {
            let choice = choose_card(gpu);
            assert_eq!(read().as_deref(), Some(value));
            drop(choice);
            assert_eq!(read(), before);
        }
    }
}
