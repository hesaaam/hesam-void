//! "Start with Windows". The app needs administrator rights, so this is a
//! scheduled task. The task runs a copy in Program Files: other programs
//! cannot replace that file and gain administrator rights with it.

use super::storage::sha256;
use std::{
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

const TASK: &str = "Hesam Void SSH";
const PROGRAM: &str = "hesam-void-ssh.exe";

fn schtasks(args: &[&str]) -> Result<String, String> {
    let system = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let output = Command::new(Path::new(&system).join(r"System32\schtasks.exe"))
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

fn installed() -> Result<PathBuf, String> {
    let base = std::env::var_os("ProgramFiles").ok_or("The Program Files folder was not found.")?;
    Ok(PathBuf::from(base).join("Hesam Void SSH"))
}

pub fn is_on() -> bool {
    schtasks(&["/Query", "/TN", TASK]).is_ok()
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn task(program: &str, user: &str) -> String {
    let (program, user) = (escape(program), escape(user));
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId></LogonTrigger></Triggers>
  <Principals><Principal id="Author">
    <UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>HighestAvailable</RunLevel>
  </Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>5</Priority>
  </Settings>
  <Actions Context="Author"><Exec>
    <Command>"{program}"</Command><Arguments>--tray</Arguments>
  </Exec></Actions>
</Task>"#
    )
}

fn copy_program() -> Result<PathBuf, String> {
    let source = std::env::current_exe().map_err(|e| e.to_string())?;
    let folder = installed()?;
    let target = folder.join(PROGRAM);
    if source == target {
        return Ok(target);
    }
    let error = |e: std::io::Error| format!("The app cannot be copied to Program Files: {e}");
    std::fs::create_dir_all(&folder).map_err(error)?;
    std::fs::copy(&source, &target).map_err(error)?;
    let library = source.parent().unwrap_or(Path::new(".")).join("wintun.dll");
    std::fs::copy(library, folder.join("wintun.dll")).map_err(error)?;
    Ok(target)
}

pub fn turn_on() -> Result<(), String> {
    let program = copy_program()?;
    let name = |key: &str| std::env::var(key).unwrap_or_default();
    let user = format!(r"{}\{}", name("USERDOMAIN"), name("USERNAME"));
    let text = format!("\u{feff}{}", task(&program.to_string_lossy(), &user));
    let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    // Next to the program, where only administrators can change it.
    let file = program.with_file_name("task.xml");
    std::fs::write(&file, bytes).map_err(|e| e.to_string())?;
    let result = schtasks(&["/Create", "/F", "/TN", TASK, "/XML", &file.to_string_lossy()]);
    let _ = std::fs::remove_file(&file);
    result.map(drop)
}

pub fn turn_off() -> Result<(), String> {
    schtasks(&["/Delete", "/F", "/TN", TASK]).map(drop)
}

/// After an update, brings the copy that starts with Windows up to date.
pub fn refresh() -> Result<(), String> {
    let target = installed()?.join(PROGRAM);
    let Ok(old) = std::fs::read(&target) else {
        return Ok(());
    };
    let source = std::env::current_exe().map_err(|e| e.to_string())?;
    let new = std::fs::read(&source).map_err(|e| e.to_string())?;
    if sha256(&old)? != sha256(&new)? && is_on() {
        copy_program()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn task_text_is_escaped() {
        let text = super::task(r"C:\A & B\x.exe", "PC\\<me>");
        assert!(text.contains(r"C:\A &amp; B\x.exe") && text.contains("PC\\&lt;me&gt;"));
    }
}
