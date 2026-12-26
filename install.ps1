# Put Dub in its permanent folder and into the Start menu. Run it again after every new build:
#   cargo build --release --locked
#   powershell -ExecutionPolicy Bypass -File install.ps1
param(
    [string]$Exe = "$PSScriptRoot\target\release\dub.exe",
    [string]$To = "$env:LOCALAPPDATA\Programs\Dub",
    [string]$Menu = [Environment]::GetFolderPath('Programs')
)
$ErrorActionPreference = 'Stop'
try {
    if (-not (Test-Path -LiteralPath $Exe)) { throw "$Exe is missing: run cargo build --release first" }
    # Any running dub.exe from that folder locks its file, and it could be a recording: never end it here.
    $running = Get-Process dub -ErrorAction SilentlyContinue | Where-Object Path -EQ "$To\dub.exe"
    if ($running) { throw "Dub is running. Save your recording, run this, then try again: & `"$To\dub.exe`" panel --stop" }

    New-Item -ItemType Directory -Force $To | Out-Null
    Copy-Item -LiteralPath $Exe "$To\dub.exe" -Force

    $link = (New-Object -ComObject WScript.Shell).CreateShortcut("$Menu\Dub.lnk")
    $link.TargetPath = "$To\dub.exe"
    $link.Arguments = 'panel'
    $link.WorkingDirectory = $To
    $link.WindowStyle = 7 # minimised: the console window must not cover the screen
    $link.Description = 'Record, clip and screenshot games (Ctrl+Alt+D)'
    $link.Save()
    "Dub is installed in $To. Press the Windows key, type Dub, press Enter; then Ctrl+Alt+D opens the panel."
} catch {
    Write-Host "Dub was not installed: $($_.Exception.Message)"
    exit 1
}
