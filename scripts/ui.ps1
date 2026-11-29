<#
.SYNOPSIS
Send one command to a running Odin's Mirror app window and print the reply.

.DESCRIPTION
The app must have been started with ODINS_MIRROR_AUTOMATION=1 (and the same
ODINS_MIRROR_CONFIG_DIR, if you use one). PowerShell doesn't wait for GUI
programs, so this waits for `odins-mirror ui` and passes on its output and
exit code. `scripts\ui.ps1 help` lists the commands.

.EXAMPLE
scripts\ui.ps1 list
scripts\ui.ps1 click "This PC"
scripts\ui.ps1 screenshot "$env:TEMP\app.png"
#>
param([Parameter(ValueFromRemainingArguments)] [string[]] $Command)

$exe = if ($env:ODINS_MIRROR_EXE) { $env:ODINS_MIRROR_EXE } else { Join-Path $PSScriptRoot "..\target\release\odins-mirror.exe" }
# Start-Process joins arguments with spaces, so quote each one.
$quoted = @("ui") + ($Command | ForEach-Object { '"' + ($_ -replace '\\(?=\\*"|$)', '$0$0' -replace '"', '\"') + '"' })
$out = New-TemporaryFile
try {
    $p = Start-Process -FilePath $exe -ArgumentList $quoted -NoNewWindow -Wait -PassThru -RedirectStandardOutput $out
    Get-Content $out
    exit $p.ExitCode
} finally {
    Remove-Item $out -ErrorAction SilentlyContinue
}
