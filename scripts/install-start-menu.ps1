# Add PencilBridge to the current user's Start Menu (All apps and search).
# Re-run after rebuilding/moving the project so the shortcut points at the release exe.
$ErrorActionPreference = 'Stop'
$project = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$exe = Join-Path $project 'target\release\pencilbridge.exe'
if (-not (Test-Path -LiteralPath $exe)) {
    throw "Release binary not found: $exe. Build it first with: cargo build --release"
}
$programs = [Environment]::GetFolderPath('Programs')
$lnk = Join-Path $programs 'PencilBridge.lnk'
$shell = New-Object -ComObject WScript.Shell
$sc = $shell.CreateShortcut($lnk)
$sc.TargetPath = $exe
$sc.WorkingDirectory = $project
$sc.Description = 'PencilBridge — use iPad + Apple Pencil as a drawing tablet for your PC'
$sc.IconLocation = "$exe,0"
$sc.WindowStyle = 1
$sc.Save()
Write-Output "Start Menu shortcut installed: $lnk -> $exe"
