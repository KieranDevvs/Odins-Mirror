<#
.SYNOPSIS
Build the Windows release of Odin's Mirror and put it on GitHub Releases.

.DESCRIPTION
1. Sets the workspace version to -Version, builds the app and runs its tests.
2. Writes dist\Odins-Mirror-Setup-windows-x86_64.exe and its .sha256 (the
   installer, and the file the app's updater downloads and checks).
3. Commits the version bump, pushes, and creates release v<Version> with
   those files: a draft to review, unless -Publish is given.

Publishing the release (here with -Publish, or later on GitHub) makes it the
"latest release": installed apps offer it within a few hours, and the
"Release builds" workflow adds the Linux and macOS files to it.

Needs a clean working tree, gh signed in with push access, and the release
signing key: ODINS_MIRROR_SIGNING_KEY, or the file
%USERPROFILE%\.odins-mirror-release\signing-key.txt (64 hex characters; the
same key is the repo's ODINS_MIRROR_SIGNING_KEY secret). Also refuses
when code changed since the last release but README.md didn't, or the UI
changed but docs/screenshots didn't (see CLAUDE.md); -SkipDocsCheck skips that
for releases with nothing visible to document.

.EXAMPLE
scripts\release.ps1 -Version 0.2.0
scripts\release.ps1 -Version 0.2.0 -Publish -Notes "Faster startup, new font."
#>
param(
    [Parameter(Mandatory)] [string] $Version,
    [switch] $Publish,
    [switch] $SkipDocsCheck,
    [string] $Notes = ""
)
$ErrorActionPreference = "Stop"
Set-Location (Split-Path $PSScriptRoot -Parent)

if ($Version -notmatch '^\d+\.\d+\.\d+$') { throw "Version must look like 1.2.3 (got '$Version')." }
if (git status --porcelain) { throw "Commit or stash your changes first." }
if (git tag --list "v$Version") { throw "Tag v$Version already exists." }

# The release signing key (see the description).
if (-not $env:ODINS_MIRROR_SIGNING_KEY) {
    $keyFile = Join-Path $env:USERPROFILE ".odins-mirror-release\signing-key.txt"
    if (-not (Test-Path $keyFile)) { throw "No signing key: set ODINS_MIRROR_SIGNING_KEY or create $keyFile." }
    $env:ODINS_MIRROR_SIGNING_KEY = (Get-Content $keyFile -Raw).Trim()
}

# Every feature updates the README and screenshots (CLAUDE.md).
git fetch --tags --quiet
$last = git describe --tags --abbrev=0 2>$null
if ($last -and -not $SkipDocsCheck) {
    $changed = git diff --name-only $last HEAD
    $code = $changed | Where-Object { $_ -match '^(apps|crates)/' }
    $ui = $changed | Where-Object { $_ -match '^apps/odins-mirror/src/(app|ui_theme|approval_popup|setup|tray)\.rs$' }
    if ($code -and -not ($changed -contains "README.md")) {
        throw "Code changed since $last but README.md didn't. Document the new features first (or -SkipDocsCheck)."
    }
    if ($ui -and -not ($changed | Where-Object { $_ -like "docs/screenshots/*" })) {
        throw "The UI changed since $last but docs/screenshots didn't. Retake the affected screenshots first (or -SkipDocsCheck)."
    }
}

# 1. Version: the only line starting with "version =" is [workspace.package]'s.
$toml = Get-Content Cargo.toml -Raw
$bumped = $toml -replace '(?m)^version\s*=\s*"[^"]*"', "version = `"$Version`""
[IO.File]::WriteAllText((Resolve-Path Cargo.toml), $bumped)

Write-Host "Building $Version..."
cargo build --release -p odins-mirror
if ($LASTEXITCODE -ne 0) { throw "Build failed." }
cargo test --release -p odins-mirror -q
if ($LASTEXITCODE -ne 0) { throw "Tests failed." }

# 2. Release files.
$dist = Join-Path (Get-Location) "dist"
Remove-Item $dist -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory $dist | Out-Null
$name = "Odins-Mirror-Setup-windows-x86_64.exe"
$file = Join-Path $dist $name
Copy-Item target\release\odins-mirror.exe $file
# Sign it (the system helper and the updater trust signed releases). A GUI
# program: Start-Process -Wait to get its exit code.
$sign = Start-Process target\release\odins-mirror.exe -ArgumentList "release sign `"$file`"" -Wait -PassThru -NoNewWindow
if ($sign.ExitCode -ne 0) { throw "Signing failed (is the key the right one?)." }
$hash = (Get-FileHash $file -Algorithm SHA256).Hash.ToLower()
[IO.File]::WriteAllText("$file.sha256", "$hash  $name`n")
Write-Host "  $name  $hash"

# 3. Commit, push, release.
git add Cargo.toml Cargo.lock
git commit -m "Release $Version"
git push
$gh = @("release", "create", "v$Version", $file, "$file.sha256", "--target", (git rev-parse HEAD), "--title", "Odin's Mirror $Version")
if ($Notes) { $gh += @("--notes", $Notes) } else { $gh += "--generate-notes" }
if (-not $Publish) { $gh += "--draft" }
gh @gh
if ($LASTEXITCODE -ne 0) { throw "Creating the release failed." }
if ($Publish) {
    Write-Host "Published v$Version. Installed apps will offer it; the workflow adds the Linux and macOS files."
} else {
    Write-Host "Draft v$Version created: review it on GitHub and press Publish when it's ready."
}
