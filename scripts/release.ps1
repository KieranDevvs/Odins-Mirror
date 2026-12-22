<#
.SYNOPSIS
Build the Windows release of Odin's Mirror and put it on GitHub Releases.

.DESCRIPTION
1. Sets the workspace version to -Version, builds the app and runs its tests.
2. Writes dist\Odins-Mirror-Setup-windows-x86_64.exe (the installer, and the
   file the app's updater downloads).
3. Commits the version bump, pushes, and creates draft release v<Version>
   with that file.
4. Runs the "Sign release" workflow, which signs the file with the release
   key (a GitHub secret only) and adds its .sha256, then checks the signed
   file here.
5. With -Publish, publishes the release; otherwise it stays a draft to
   review and publish on GitHub.

Publishing makes it the "latest release": installed apps offer it within a
few hours, and the "Release builds" workflow adds the Linux, macOS and Android
files.

Needs a clean working tree and gh signed in with push access. Refuses when
code changed since the last release but README.md didn't, or the UI changed
but docs/screenshots didn't (see CLAUDE.md); -SkipDocsCheck skips that for
releases with nothing visible to document.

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

# Every feature updates the README and screenshots (CLAUDE.md).
git fetch --tags --quiet
$last = git describe --tags --abbrev=0 2>$null
if ($last -and -not $SkipDocsCheck) {
    $changed = git diff --name-only $last HEAD
    $code = $changed | Where-Object { $_ -match '^(apps|crates)/' }
    $ui = $changed | Where-Object { $_ -match '^(apps/odins-mirror/src/(app|app/computers|approval_popup|controls|setup|tray)\.rs|apps/odins-mirror-android/src/(ui|watch|share|friends)\.rs|crates/om-ui/src/(lib|menu|modal|computer|account|edit)\.rs)$' }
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
cargo build --release -p odins-mirror -p om-sign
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

# 3. Commit, push, draft release.
git add Cargo.toml Cargo.lock
git commit -m "Release $Version"
git push
$sha = git rev-parse HEAD
$gh = @("release", "create", "v$Version", $file, "--draft", "--target", $sha, "--title", "Odin's Mirror $Version")
if ($Notes) { $gh += @("--notes", $Notes) } else { $gh += "--generate-notes" }
gh @gh
if ($LASTEXITCODE -ne 0) { throw "Creating the release failed." }

# 4. Sign on GitHub (the key never leaves it), then check the result here.
Write-Host "Signing on GitHub..."
$before = gh run list --workflow sign-release.yml -L 1 --json databaseId -q '.[0].databaseId'
gh workflow run sign-release.yml -f tag="v$Version" -f ref=$sha
if ($LASTEXITCODE -ne 0) { throw "Starting the signing workflow failed." }
$run = $null
for ($i = 0; $i -lt 30 -and -not $run; $i++) {
    Start-Sleep 2
    $id = gh run list --workflow sign-release.yml -L 1 --json databaseId -q '.[0].databaseId'
    if ($id -and $id -ne $before) { $run = $id }
}
if (-not $run) { throw "The signing workflow didn't start." }
gh run watch $run --exit-status | Out-Null
if ($LASTEXITCODE -ne 0) { throw "Signing failed: see gh run view $run --log." }
$check = Join-Path $dist "signed"
New-Item -ItemType Directory $check | Out-Null
gh release download "v$Version" -p "$name*" -D $check
$signed = Join-Path $check $name
& target\release\om-sign.exe verify $signed
if ($LASTEXITCODE -ne 0) { throw "The release file isn't signed with the release key." }
$hash = (Get-FileHash $signed -Algorithm SHA256).Hash.ToLower()
if ((Get-Content "$signed.sha256" -Raw) -notmatch "^$hash\s") { throw "The release's .sha256 doesn't match its file." }
Write-Host "  $name  $hash (signed)"

# 5. Publish.
if ($Publish) {
    gh release edit "v$Version" --draft=false
    if ($LASTEXITCODE -ne 0) { throw "Publishing failed; the release is still a draft." }
    Write-Host "Published v$Version. Installed apps will offer it; the workflow adds the Linux, macOS and Android files."
} else {
    Write-Host "Draft v$Version is signed: review it on GitHub and press Publish when it's ready."
}
