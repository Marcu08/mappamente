//! Per-user file association for `.mappa` documents.
//!
//! On Windows the association is written under `HKCU\Software\Classes`, so no
//! administrator rights are needed. The executable path is refreshed every time
//! the GUI starts, which keeps double-click working after the portable app is
//! moved or rebuilt.

use std::io;

/// Registers `.mappa` files with the running executable.
///
/// On non-Windows platforms this is a no-op: file managers there use desktop
/// entries or user configuration instead.
pub fn register_mappa_association() -> io::Result<()> {
    #[cfg(windows)]
    {
        windows::register()
    }
    #[cfg(not(windows))]
    {
        Ok(())
    }
}

#[cfg(windows)]
mod windows {
    use std::io;
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const PROG_ID: &str = "Mappamente.Document";
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    pub(super) fn register() -> io::Result<()> {
        let exe = std::env::current_exe()?;
        let exe = exe.to_string_lossy();
        let command = format!("\"{exe}\" \"%1\"");
        let icon = format!("\"{exe}\",0");

        // Extension -> ProgID.
        reg_add(r"HKCU\Software\Classes\.mappa", None, PROG_ID)?;
        // Friendly type name shown by Explorer.
        reg_add(
            r"HKCU\Software\Classes\Mappamente.Document",
            None,
            "Mappa Mappamente",
        )?;
        reg_add(
            r"HKCU\Software\Classes\Mappamente.Document\DefaultIcon",
            None,
            &icon,
        )?;
        reg_add(
            r"HKCU\Software\Classes\Mappamente.Document\shell\open\command",
            None,
            &command,
        )?;
        Ok(())
    }

    fn reg_add(key: &str, value_name: Option<&str>, data: &str) -> io::Result<()> {
        let mut command = Command::new("reg.exe");
        command.creation_flags(CREATE_NO_WINDOW);
        command.args(["add", key]);
        if let Some(name) = value_name {
            command.args(["/v", name]);
        } else {
            command.arg("/ve");
        }
        command.args(["/t", "REG_SZ", "/d", data, "/f"]);
        let output = command.output()?;
        if output.status.success() {
            Ok(())
        } else {
            let message = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            Err(io::Error::other(if message.is_empty() {
                format!("reg.exe exited with {}", output.status)
            } else {
                message
            }))
        }
    }
}
