// SPDX-License-Identifier: MIT OR Apache-2.0
//! The generic Alef runtime: `alef --app <directory> [--dev-url <url>]`.
use std::{ffi::OsString, process::ExitCode};

mod cli;

use alef_launch::relaunch;
use alef_runtime::mark;
use cli::{dispatch, failure::Failure};

/// The first argument of a launch the system made for the user (a double click on a file): the
/// console opened for this console program is let go, and a failure is shown in a window.
const FROM_SHELL: &str = "--from-shell";

surfman::declare_surfman!();

fn main() -> ExitCode {
    mark("main");
    // Before any thread exists: the relaunch marker never reaches the applications' children.
    relaunch::runtime::take_marker();
    // The predecessor pid is consumed once and never reaches the applications' children.
    relaunch::take_replaces_pid();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("the async runtime starts");
    runtime.block_on(launch_main())
}

async fn launch_main() -> ExitCode {
    dispatch::warn_end_to_end_build();
    let mut arguments: Vec<OsString> = std::env::args_os().skip(1).collect();
    let from_shell = arguments.first().is_some_and(|first| first == FROM_SHELL);
    if from_shell {
        arguments.remove(0);
        shell::release_console();
    } else if alef_launch::args::is_broker_autostart(&arguments) {
        shell::release_console();
    }
    let (code, message) = match dispatch::launch(arguments).await {
        Ok(code) => return ExitCode::from(code),
        Err(Failure::Usage(message)) => (2, message),
        Err(Failure::Declined(message)) => (3, message),
        Err(Failure::Runtime(message)) => (1, message),
    };
    eprintln!("alef: {message}");
    if from_shell {
        shell::show(&message);
    }
    ExitCode::from(code)
}

/// What a launch from the desktop needs and a launch from a terminal does not.
mod shell {
    /// Closes the console that was opened for this process alone; a terminal it shares stays.
    pub(super) fn release_console() {
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
            let mut processes = [0_u32; 2];
            // SAFETY: a writable array given with its length.
            if unsafe { GetConsoleProcessList(processes.as_mut_ptr(), 2) } == 1 {
                // SAFETY: no arguments; the standard handles become invalid, which std tolerates.
                unsafe { FreeConsole() };
            }
        }
    }

    /// Shows why the application did not start: nobody sees the standard error of this launch.
    pub(super) fn show(message: &str) {
        #[cfg(windows)]
        {
            use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
            let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain(Some(0)).collect() };
            let (text, title) = (wide(message), wide("Alef"));
            // SAFETY: both strings are NUL terminated and live through the call; no owner window.
            unsafe {
                MessageBoxW(
                    std::ptr::null_mut(),
                    text.as_ptr(),
                    title.as_ptr(),
                    MB_OK | MB_ICONERROR,
                )
            };
        }
        #[cfg(not(windows))]
        let _ = message;
    }
}
