//! Opening things in the OS: the file manager, a file in its default app.

use std::path::Path;
use std::process::Command;

/// Open the OS file manager with `path` selected (Linux: its folder).
pub fn reveal(path: &Path) {
    #[cfg(windows)]
    let result = {
        // explorer.exe does its own command-line parsing: it needs `/select,"C:\a b\c.mp4"`.
        // `Command::arg` would quote the whole argument (`"/select,C:\a b\c.mp4"`) when the
        // path has spaces, and explorer then ignores it and opens Documents.
        use std::os::windows::process::CommandExt;
        let mut arg = std::ffi::OsString::from("/select,\"");
        arg.push(path);
        arg.push("\"");
        Command::new("explorer").raw_arg(arg).spawn()
    };
    #[cfg(target_os = "macos")]
    let result = Command::new("open").arg("-R").arg(path).spawn();
    #[cfg(not(any(windows, target_os = "macos")))]
    let result = Command::new("xdg-open").arg(path.parent().unwrap_or(path)).spawn();
    if let Err(e) = result {
        eprintln!("could not open the file manager: {e}");
    }
}

/// Open a file in its default app, or a folder in the file manager.
pub fn open(path: &Path) {
    #[cfg(windows)]
    let result = Command::new("explorer").arg(path).spawn();
    #[cfg(target_os = "macos")]
    let result = Command::new("open").arg(path).spawn();
    #[cfg(not(any(windows, target_os = "macos")))]
    let result = Command::new("xdg-open").arg(path).spawn();
    if let Err(e) = result {
        eprintln!("could not open {}: {e}", path.display());
    }
}
