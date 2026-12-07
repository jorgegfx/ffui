use std::path::Path;
use std::process::Stdio;
use tokio::process::Command;

/// The ONLY way to start ffmpeg/ffprobe in this project: no shell, piped stdio, killed
/// when dropped.
pub fn ff_command(exe: &Path) -> Command {
    let mut cmd = Command::new(exe);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: no console flash, no console Ctrl+C
    #[cfg(unix)]
    cmd.process_group(0); // terminal Ctrl+C reaches us, not ffmpeg; the runner cancels it
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd
}
