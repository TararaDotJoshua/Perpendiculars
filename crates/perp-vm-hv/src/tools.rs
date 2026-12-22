//! A disc for Windows with what it does not have itself: the drivers for our graphics card, the agent
//! for the shared clipboard, and a script that installs them, adds the Mac's files as a drive, and has
//! Windows take the time from the Mac.

use crate::agent;
use crate::sharing::{SHARE, USER};
use std::fs;
use std::io;
use std::path::Path;
use std::process::{Command, Stdio};

/// The first parts have to run as the user, because a drive and the agent belong to who adds them. The entries in
/// the registry are what `net use /persistent` makes, but that works only while sharing is on.
///
/// The clock of a guest stands still while the Mac sleeps or the VM is paused. Windows would only
/// look at a time server once a week, and refuse a difference of more than 15 hours. Letting the
/// clock jump instead would make Windows lock its screen, and stand still for a while.
///
/// Hibernation has to go because Windows cannot continue from what it saved. It would not fit anyway
/// after the user has given the VM more memory or processors.
const SCRIPT: &str = r#"@echo off
setlocal
title Perpendiculars Tools
if "%~1"=="system" goto system

echo Adding the Mac's files as drive M: ...
cmdkey /add:{gateway} /user:{user} /pass:{password} >nul
set key=HKCU\Network\M
reg add %key% /v RemotePath /d "\\{gateway}\{share}" /f >nul
reg add %key% /v UserName /d "{user}" /f >nul
reg add %key% /v ProviderName /d "Microsoft Windows Network" /f >nul
reg add %key% /v ProviderType /t REG_DWORD /d 0x20000 /f >nul
reg add %key% /v ConnectionType /t REG_DWORD /d 1 /f >nul
reg add %key% /v DeferFlags /t REG_DWORD /d 4 /f >nul
net use M: "\\{gateway}\{share}" /persistent:yes >nul 2>&1
if errorlevel 1 (
    echo   It appears after you turn on "Mac files" in the Mac's menu bar and sign in again.
) else (
    echo   Done.
)

echo Installing the agent for the shared clipboard ...
set home=%LOCALAPPDATA%\Perpendiculars
set program=%home%\Perpendiculars Agent.exe
set csc=%WINDIR%\Microsoft.NET\FrameworkArm64\v4.0.30319\csc.exe
if not exist "%csc%" set csc=%WINDIR%\Microsoft.NET\Framework64\v4.0.30319\csc.exe
taskkill /f /im "Perpendiculars Agent.exe" >nul 2>&1
if not exist "%home%" mkdir "%home%"
(
    echo {gateway}:{port}
    echo {secret}
) >"%home%\agent.cfg"
"%csc%" /nologo /target:winexe /optimize "/out:%program%" "%~dp0agent.cs"
if errorlevel 1 (
    echo   That did not work. The clipboard is not shared.
) else (
    reg add HKCU\Software\Microsoft\Windows\CurrentVersion\Run /v "Perpendiculars Agent" /d "\"%program%\"" /f >nul
    start "" "%program%"
    echo   Done.
)

echo Setting up the graphics card, the clock and shutting down. Windows asks for permission ...
powershell -NoProfile -Command "Start-Process -FilePath '%~f0' -ArgumentList system -Verb RunAs -Wait"
goto end

:system
echo Taking the time from the Mac ...
set key=HKLM\SYSTEM\CurrentControlSet\Services\W32Time
w32tm /config /syncfromflags:manual /manualpeerlist:"{gateway},0x9 time.windows.com,0xa" >nul
rem It asks every 2^6 seconds.
reg add %key%\TimeProviders\NtpClient /v SpecialPollInterval /t REG_DWORD /d 64 /f >nul
reg add %key%\Config /v MinPollInterval /t REG_DWORD /d 6 /f >nul
reg add %key%\Config /v MaxPosPhaseCorrection /t REG_DWORD /d 0xffffffff /f >nul
reg add %key%\Config /v MaxNegPhaseCorrection /t REG_DWORD /d 0xffffffff /f >nul
rem Otherwise it takes a new time for a mistake for a quarter of an hour.
reg add %key%\Config /v SpikeWatchPeriod /t REG_DWORD /d 1 /f >nul
sc triggerinfo w32time delete >nul
sc config w32time start= auto >nul
net stop w32time >nul 2>&1
net start w32time >nul 2>&1
if errorlevel 1 (echo   That did not work.) else (echo   Done.)

echo Turning hibernation off ...
rem Windows cannot use what it saved, and would lose everything that was open. Fast startup is part of it.
powercfg /hibernate off
if errorlevel 1 (echo   That did not work.) else (echo   Done.)

if not exist "%~dp0driver\mesadrv.dll" goto driver
echo Adding OpenGL ...
set from=%~dp0driver
set failed=
for %%f in (mesadrv mesadrv-arm64 mesadrv-x64) do copy /y "%from%\%%f.dll" "%WINDIR%\System32\%%f.dll" >nul 2>&1 || set failed=1
set key=HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\OpenGLDrivers\MSOGL
reg add "%key%" /v DLL /d mesadrv.dll /f >nul || set failed=1
reg add "%key%" /v DriverVersion /t REG_DWORD /d 1 /f >nul
reg add "%key%" /v Flags /t REG_DWORD /d 1 /f >nul
reg add "%key%" /v Version /t REG_DWORD /d 2 /f >nul
if defined failed (echo   That did not work. Close the programs that use OpenGL, and run this again.) else (echo   Done.)

:driver
if not exist "%~dp0driver\viogpu3d.inf" goto finish
echo Installing the graphics driver ...
for /d %%d in ("%WINDIR%\System32\DriverStore\FileRepository\viogpu3d.inf_*") do (
    fc /b "%%d\viogpu3d.inf" "%~dp0driver\viogpu3d.inf" >nul 2>&1 && goto known
)
pnputil /add-driver "%~dp0driver\viogpu3d.inf" /install
echo.
echo If the screen looks wrong afterwards, restart Windows.
goto finish
:known
echo   Windows already has it.
:finish
rem Unlike timeout, this does not mind that the clock has just been set.
ping -n 9 127.0.0.1 >nul
exit /b

:end
echo.
pause
"#;

/// Writes the disc to `disc`. `driver` is the folder of the graphics driver, if we have it.
pub fn write_disc(
    disc: &Path,
    driver: Option<&Path>,
    password: &str,
    secret: &str,
) -> io::Result<()> {
    let folder = disc.with_extension("contents");
    let unfinished = disc.with_extension("new.iso");
    remove(&folder)?;
    fs::create_dir(&folder)?;
    let result = fill(&folder, driver, password, secret).and_then(|()| {
        remove(&unfinished)?;
        make_image(&folder, &unfinished)
    });
    remove(&folder)?;
    result?;
    fs::rename(&unfinished, disc)
}

fn fill(folder: &Path, driver: Option<&Path>, password: &str, secret: &str) -> io::Result<()> {
    let script = SCRIPT
        .replace("{gateway}", &perp_net::GATEWAY.to_string())
        .replace("{share}", SHARE)
        .replace("{user}", USER)
        .replace("{password}", password)
        .replace("{port}", &agent::PORT.to_string())
        .replace("{secret}", secret)
        // Windows gets lost in scripts without its own line ends.
        .replace('\n', "\r\n");
    fs::write(folder.join("Set up.cmd"), script)?;
    fs::write(folder.join("agent.cs"), agent::program().content)?;
    if let Some(driver) = driver {
        let target = folder.join("driver");
        fs::create_dir(&target)?;
        for file in fs::read_dir(driver)? {
            let file = file?;
            if file.file_type()?.is_file() {
                fs::copy(file.path(), target.join(file.file_name()))?;
            }
        }
    }
    Ok(())
}

fn make_image(folder: &Path, image: &Path) -> io::Result<()> {
    let output = Command::new("/usr/bin/hdiutil")
        .args(["makehybrid", "-quiet", "-iso", "-joliet"])
        .args(["-default-volume-name", "Perpendiculars Tools", "-o"])
        .arg(image)
        .arg(folder)
        .stdin(Stdio::null())
        .output()?;
    if output.status.success() {
        return Ok(());
    }
    let message = String::from_utf8_lossy(&output.stderr);
    Err(io::Error::other(format!("hdiutil: {}", message.trim())))
}

fn remove(path: &Path) -> io::Result<()> {
    let result = if path.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    match result {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_disc_has_the_script_and_the_driver() {
        let folder = tempfile::tempdir().unwrap();
        let driver = folder.path().join("driver");
        fs::create_dir(&driver).unwrap();
        fs::write(driver.join("viogpu3d.inf"), "[Version]").unwrap();
        fs::write(driver.join("mesadrv.dll"), "OpenGL").unwrap();
        let disc = folder.path().join("tools.iso");
        for _ in 0..2 {
            write_disc(&disc, Some(&driver), "s3cret", "agent5").unwrap();
        }
        let contents = fs::read(&disc).unwrap();
        assert_eq!(contents.len() % 2048, 0);
        assert_eq!(&contents[0x8001..0x8006], b"CD001");
        let has = |text: &[u8]| contents.windows(text.len()).any(|part| part == text);
        assert!(has(b"/user:mac /pass:s3cret >nul\r\n"));
        assert!(has(b"\\\\10.77.0.1\\Mac"));
        assert!(has(b"[Version]"));
        assert!(has(b"    echo 10.77.0.1:7717\r\n    echo agent5\r\n"));
        assert!(has(b"namespace Perpendiculars"));
        assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 2);
    }
}
