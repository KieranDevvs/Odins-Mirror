<#
Builds the identity server as a single static Linux binary (x86_64, musl),
from Windows, for a small VM. Output:
  target\x86_64-unknown-linux-musl\release\odins-mirror-identity

Needs: rustup target x86_64-unknown-linux-musl (added below) and LLVM
(clang + llvm-ar, for the bits of `ring` written in C). No Linux headers are
needed: ring is built freestanding, and Rust's own linker (rust-lld) links it.
Pass -Arch aarch64 for ARM VMs.
#>
param([ValidateSet('x86_64', 'aarch64')] [string]$Arch = 'x86_64')
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$target = "$Arch-unknown-linux-musl"
$t = $target.Replace('-', '_')
$T = $t.ToUpper()

$candidates = @("$env:ProgramFiles\LLVM\bin")
$onPath = Get-Command clang -ErrorAction SilentlyContinue
if ($onPath) { $candidates += Split-Path $onPath.Source }
$llvm = $candidates | Where-Object { Test-Path "$_\clang.exe" } | Select-Object -First 1
if (-not $llvm) { throw "clang not found: install LLVM (winget install LLVM.LLVM)" }

rustup target add $target | Out-Null
Set-Item "env:CC_$t" "$llvm\clang.exe"
Set-Item "env:AR_$t" "$llvm\llvm-ar.exe"
Set-Item "env:CFLAGS_$t" '-DRING_CORE_NOSTDLIBINC=1 -ffreestanding'
Set-Item "env:CARGO_TARGET_${T}_LINKER" 'rust-lld'
Set-Item "env:CARGO_TARGET_${T}_RUSTFLAGS" '-C target-feature=+crt-static -C strip=symbols'

Push-Location $root
try {
    cargo build --release -p om-identity --bin odins-mirror-identity --target $target
    if ($LASTEXITCODE -ne 0) { throw "build failed" }
} finally { Pop-Location }
$out = "$root\target\$target\release\odins-mirror-identity"
Write-Host ("built {0} ({1:N1} MB)" -f $out, ((Get-Item $out).Length / 1MB))
