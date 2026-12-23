# Builds Better Downloader and puts it in dist\.
# Needs Rust (rustup, the msvc toolchain) and the Visual Studio C++ build tools.
$ErrorActionPreference = "Stop"
$root = $PSScriptRoot
$env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"
# Build files are large and change constantly, so they stay out of a folder
# that OneDrive may be syncing.
if (-not $env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR = "$env:USERPROFILE\.cargo-target\better-downloader" }

# Runs on a PC without the Visual C++ runtime, and doesn't carry the paths of
# the PC it was built on (they contain the user's name).
$flags = @(
    "-Ctarget-feature=+crt-static",
    "--remap-path-prefix=$env:USERPROFILE=~",
    "--remap-path-prefix=$root=better-downloader"
)
$env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]0x1f

Push-Location "$root\src-tauri"
try {
    # custom-protocol: use the pages built into the program, not a dev server.
    cargo build --release --locked --features tauri/custom-protocol
    if ($LASTEXITCODE -ne 0) { throw "The build failed." }
} finally { Pop-Location }

$dist = "$root\dist"
New-Item -ItemType Directory -Force $dist | Out-Null
$exe = "$dist\Better Downloader.exe"
$old = "$dist\Better Downloader (previous).exe"
# Windows can't overwrite a program that is running, but it can rename it.
Remove-Item $old -ErrorAction SilentlyContinue
if (Test-Path $exe) { Move-Item $exe $old -Force }
Copy-Item "$env:CARGO_TARGET_DIR\release\better-downloader.exe" $exe
Remove-Item $old -ErrorAction SilentlyContinue
Copy-Item "$root\licenses" $dist -Recurse -Force
Write-Host "Done: $dist\Better Downloader.exe"
