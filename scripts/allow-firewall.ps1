# Allow the PencilBridge release app through Windows Defender Firewall on Private networks.
# Run from an elevated PowerShell (or: gsudo powershell -NoProfile -ExecutionPolicy Bypass -File scripts\allow-firewall.ps1).
# This removes "Block" rules Windows created for the release exe when a first-run prompt was dismissed,
# then adds explicit inbound TCP 8770 (HTTP) and 8771 (optional HTTPS) allow rules for the release exe
# on the Private profile.

$ErrorActionPreference = 'Stop'
$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'This script must run elevated (Administrator). Use gsudo or an elevated PowerShell.'
}

$exe = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\target\release\pencilbridge.exe'))
if (-not (Test-Path -LiteralPath $exe)) {
    throw "Release binary not found: $exe. Build it first with: cargo build --release"
}

# Windows Firewall block rules override allow rules, so remove the per-user query Block rules for this exe.
$appFilters = @(Get-NetFirewallApplicationFilter -ErrorAction SilentlyContinue | Where-Object {
    $_.Program -and ([System.IO.Path]::GetFullPath($_.Program) -ieq $exe)
})
$removed = 0
foreach ($filter in $appFilters) {
    $rule = $filter | Get-NetFirewallRule -ErrorAction SilentlyContinue
    if ($rule -and [string]$rule.Action -eq 'Block') {
        Remove-NetFirewallRule -Name $rule.Name -ErrorAction SilentlyContinue
        $removed++
    }
}
Write-Output "Removed $removed blocking rule(s) for $exe"

foreach ($port in 8770, 8771) {
    $ruleName = "PencilBridge-LAN-TCP-$port"
    $existing = Get-NetFirewallRule -Name $ruleName -ErrorAction SilentlyContinue
    if ($existing) { Remove-NetFirewallRule -Name $ruleName -ErrorAction SilentlyContinue }
    New-NetFirewallRule -Name $ruleName -DisplayName "PencilBridge LAN (TCP $port)" -Description 'Allow PencilBridge iPad tablet web server on private LANs' -Direction Inbound -Action Allow -Protocol TCP -LocalPort $port -Program $exe -Profile Private -Enabled True | Out-Null
    Write-Output "Added inbound allow rule '$ruleName' (TCP $port, Private profile) for $exe"
}

# Report the remaining rules for this exe.
$remaining = @(Get-NetFirewallApplicationFilter -ErrorAction SilentlyContinue | Where-Object {
    $_.Program -and ([System.IO.Path]::GetFullPath($_.Program) -ieq $exe)
} | ForEach-Object {
    $r = $_ | Get-NetFirewallRule -ErrorAction SilentlyContinue
    if ($r) { [pscustomobject]@{ Rule = $r.DisplayName; Action = [string]$r.Action; Direction = [string]$r.Direction; Profile = [string]$r.Profile; Enabled = [string]$r.Enabled } }
})
$remaining | Format-Table -AutoSize | Out-String | Write-Output
