//! Stable desktop entry.
//!
//! Installed once by Setup as `LocalReel.exe`. It never starts a release
//! guessed by directory name: it asks the lifecycle library to recover any
//! unfinished transaction, verify the committed active pointer and return the
//! entry point, then starts that payload. A broken install shows a diagnostic
//! instead of launching an unverified program.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::env;
use std::path::PathBuf;
use std::process::Command;

use localreel_lifecycle::Installation;

fn show_error(message: &str) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};

        let title: Vec<u16> = "LocalReel"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let body: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: both strings are NUL-terminated UTF-16 buffers alive for the
        // call; no owner window is used.
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                body.as_ptr(),
                title.as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
    }
    eprintln!("LocalReel: {message}");
}

fn root() -> Result<PathBuf, String> {
    let exe =
        env::current_exe().map_err(|error| format!("cannot locate LocalReel.exe: {error}"))?;
    exe.parent()
        .map(PathBuf::from)
        .ok_or_else(|| "LocalReel.exe has no installation directory".to_string())
}

fn launch() -> Result<(), String> {
    let install_root = root()?;
    let installation = Installation::open(&install_root).map_err(|error| error.to_string())?;
    let entry = installation
        .resolve_active_entry()
        .map_err(|error| format!("{error} ({})", error.code()))?;
    let mut command = Command::new(&entry);
    command.args(env::args().skip(1));
    // An inherited Electron/Node helper variable would start the desktop
    // shell as plain Node instead of its GUI process.
    command.env_remove("ELECTRON_RUN_AS_NODE");
    // The desktop update service needs the stable install root (the parent of
    // releases/), never the payload directory it was launched from.
    command.env("LOCALREEL_INSTALL_ROOT", &install_root);
    if let Some(directory) = entry.parent() {
        command.current_dir(directory);
    }
    command
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("cannot start {}: {error}", entry.display()))
}

fn main() {
    if let Err(error) = launch() {
        show_error(&error);
        std::process::exit(1);
    }
}
