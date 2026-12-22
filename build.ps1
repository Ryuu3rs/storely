<#
Builds Storely and its installer: tests -> release build -> smoke test -> dist\Storely-Setup-<version>-<arch>.exe
  pwsh -File build.ps1                 full build for x64
  pwsh -File build.ps1 -Arch arm64     cross-build (needs the ARM64 C++ build tools); skips running the result on x64
  pwsh -File build.ps1 -NoTests        skip the tests
#>
param([switch]$NoTests, [ValidateSet('x64', 'arm64')][string]$Arch = 'x64')
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot

$target = if ($Arch -eq 'arm64') { 'aarch64-pc-windows-msvc' } else { 'x86_64-pc-windows-msvc' }
$canRun = $Arch -eq 'x64' -or $env:PROCESSOR_ARCHITECTURE -eq 'ARM64'

if (-not $NoTests) {
    cargo test --locked --lib --bins
    if ($LASTEXITCODE) { throw 'tests failed' }
}
$out = if ($Arch -eq 'arm64') { "target\$target\release" } else { 'target\release' }
$extra = if ($Arch -eq 'arm64') { @('--target', $target) } else { @() }
# keep this PC's folder names (and so the user name) out of the programs
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$hide = "target.'cfg(all(windows, target_env = `"msvc`"))'.rustflags = ['--remap-path-prefix=$cargoHome=cargo', '--remap-path-prefix=$PSScriptRoot=storely']"
cargo --config $hide build --locked --release --bins @extra
if ($LASTEXITCODE) { throw 'build failed' }

New-Item -ItemType Directory -Force dist\Storely | Out-Null
Copy-Item "$out\Storely.exe", "$out\storely-cli.exe", LICENSE dist\Storely -Force
& (Join-Path $PSScriptRoot 'tools\notices.ps1') -Target $target -Out dist\Storely\THIRD-PARTY-NOTICES.txt

foreach ($exe in 'Storely.exe', 'storely-cli.exe') {
    $text = [Text.Encoding]::Latin1.GetString([IO.File]::ReadAllBytes((Join-Path $PSScriptRoot "dist\Storely\$exe")))
    if ($text -match [regex]::Escape($env:USERPROFILE)) { throw "$exe contains this PC's folder names" }
}

if ($canRun) {
    $v = & dist\Storely\storely-cli.exe --version
    if ($LASTEXITCODE -or -not $v) { throw 'smoke test failed: storely-cli.exe --version' }
    $p = Start-Process dist\Storely\Storely.exe -ArgumentList '--import-check' -Wait -PassThru
    if ($p.ExitCode) { throw 'smoke test failed: Storely.exe --import-check' }
    Write-Host "built $v ($Arch)"
}

$iscc = "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe"
if (-not (Test-Path $iscc)) { $iscc = (Get-Command iscc -ErrorAction SilentlyContinue).Source }
if (-not $iscc) { throw 'Inno Setup 6 not found (winget install JRSoftware.InnoSetup)' }
& $iscc /Q "/DArch=$Arch" installer\Storely.iss
if ($LASTEXITCODE) { throw 'Inno Setup failed' }
Get-ChildItem "dist\Storely-Setup-*-$Arch.exe" | Sort-Object LastWriteTime | Select-Object -Last 1 |
    ForEach-Object { Write-Host "installer: $($_.FullName) ($([math]::Round($_.Length / 1MB, 1)) MB)" }
