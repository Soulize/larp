param([switch]$IncludeFull)

$ErrorActionPreference = 'Stop'

$version = (Get-Content -LiteralPath 'VERSION' -Raw).Trim()

$runtimeVersion = 'v1.1.12'
$runtimeName = "larp-$runtimeVersion-windows-nvidia-FULL.zip"
$runtimeUrl = "https://github.com/gamingwithhomie/larp/releases/download/$runtimeVersion/$runtimeName"
$runtimeHash = '26EAB6AF6213767B671CA43051541E0BAD38EE9A826B1352A8AA4A9D1E2B02BD'
$name = "oh-my-larp-v$version-windows-nvidia"

$work = Join-Path $env:RUNNER_TEMP 'larp-dualsense-hdr-package'
$dist = Join-Path $env:GITHUB_WORKSPACE 'dist'
$update = Join-Path $work 'update'
$full = Join-Path $work 'Larp'
$extracted = Join-Path $work 'runtime'
$download = Join-Path $work $runtimeName
New-Item -ItemType Directory -Force $work, $dist, "$update/bin" | Out-Null

if ($IncludeFull) {
    New-Item -ItemType Directory -Force $extracted | Out-Null
    & curl.exe --fail --location --retry 3 --output $download $runtimeUrl
    if ($LASTEXITCODE -ne 0) { throw 'Could not download official NVIDIA runtime' }
    if ((Get-FileHash -LiteralPath $download -Algorithm SHA256).Hash -ne $runtimeHash) {
        throw 'Official runtime archive digest does not match'
    }
    Expand-Archive -LiteralPath $download -DestinationPath $extracted
    $runtimeRoot = $extracted
    if (-not (Test-Path -LiteralPath "$runtimeRoot/configure.cmd" -PathType Leaf)) {
        $roots = @(Get-ChildItem -LiteralPath $extracted -Directory |
            Where-Object { Test-Path -LiteralPath (Join-Path $_.FullName 'configure.cmd') -PathType Leaf })
        if ($roots.Count -ne 1) { throw 'Could not locate official Larp runtime root' }
        $runtimeRoot = $roots[0].FullName
    }
    Copy-Item -LiteralPath $runtimeRoot -Destination $full -Recurse
}

# SDL3 is loaded dynamically by the gamepad backend. Use the official x64
# redistributable in both packages so existing installations also gain SDL.
$sdlVersion = '3.4.22'
$sdlName = "SDL3-$sdlVersion-win32-x64.zip"
$sdlUrl = "https://github.com/libsdl-org/SDL/releases/download/release-$sdlVersion/$sdlName"
$sdlHash = '274a51d063f1e66dc4a529af80e52e5f9de382be3f045b84f0560d76b277f417'
$sdlZip = Join-Path $work $sdlName
$sdlDir = Join-Path $work 'sdl'
& curl.exe --fail --location --retry 3 --output $sdlZip $sdlUrl
if ($LASTEXITCODE -ne 0) { throw 'Could not download SDL3' }
if ((Get-FileHash -LiteralPath $sdlZip -Algorithm SHA256).Hash -ne $sdlHash) {
    throw 'SDL3 archive digest does not match'
}
Expand-Archive -LiteralPath $sdlZip -DestinationPath $sdlDir
$dlls = @(Get-ChildItem -LiteralPath $sdlDir -Filter 'SDL3.dll' -File -Recurse)
if ($dlls.Count -ne 1) { throw 'Could not locate SDL3 x64 DLL' }
Copy-Item -LiteralPath $dlls[0].FullName -Destination "$update/bin/SDL3.dll"
$licenses = @(Get-ChildItem -LiteralPath $sdlDir -Filter 'LICENSE.txt' -File -Recurse)
if ($licenses.Count -gt 0) {
    Copy-Item -LiteralPath $licenses[0].FullName -Destination "$update/bin/SDL3-LICENSE.txt"
} else {
    & curl.exe --fail --location --retry 3 --output "$update/bin/SDL3-LICENSE.txt" "https://raw.githubusercontent.com/libsdl-org/SDL/release-$sdlVersion/LICENSE.txt"
    if ($LASTEXITCODE -ne 0) { throw 'Could not download SDL3 license' }
}

Copy-Item -LiteralPath 'target/release/larp.exe' -Destination "$update/bin"
Copy-Item -LiteralPath '.github/scripts/launch.ps1' -Destination "$update/bin/launch.ps1"
Copy-Item -LiteralPath 'docs/environment-variables.md' -Destination "$update/environment-variables.md"
$build = @"
oh-my-larp v$version (Windows NVIDIA)
Commit: $env:GITHUB_SHA
Runtime base: $runtimeUrl
SDL: $sdlUrl
"@
Set-Content -LiteralPath "$update/BUILD.txt" -Value $build -Encoding utf8
Set-Content -LiteralPath "$update/INSTALL-UPDATE.txt" -Encoding utf8 -Value @"
Close Larp and extract into the existing $runtimeVersion NVIDIA Larp folder.
Replace the files when prompted. Existing settings, game-dir.txt, cache, data,
shader replacements, and other runtime SDK files are preserved.
"@

if ($IncludeFull) {
    Copy-Item -LiteralPath "$update/bin/larp.exe", "$update/bin/SDL3.dll", "$update/bin/SDL3-LICENSE.txt", "$update/bin/launch.ps1" -Destination "$full/bin" -Force
    if (Test-Path -LiteralPath "$full/docs" -PathType Container) {
        Copy-Item -LiteralPath 'docs/environment-variables.md' -Destination "$full/docs/environment-variables.md" -Force
    }
    Set-Content -LiteralPath "$full/BUILD.txt" -Value $build -Encoding utf8
}

Add-Type -AssemblyName System.IO.Compression.FileSystem
[System.IO.Compression.ZipFile]::CreateFromDirectory(
    $update, "$dist/$name-UPDATE.zip", [System.IO.Compression.CompressionLevel]::Optimal, $false)

if ($IncludeFull) {
    $required = @(
        'configure.cmd', 'series-s.cmd', 'series-x.cmd',
        'bin/larp.exe', 'bin/SDL3.dll', 'bin/SDL3-LICENSE.txt', 'bin/launch.ps1',
        'bin/D3D12/D3D12Core.dll', 'bin/dlss/nvngx_dlss.dll', 'bin/fsr',
        'bin/shader-replace'
    )
    foreach ($file in $required) {
        if (-not (Test-Path -LiteralPath (Join-Path $full $file))) {
            throw "Missing FULL runtime component: $file"
        }
    }

    [System.IO.Compression.ZipFile]::CreateFromDirectory(
        $full, "$dist/$name-FULL.zip", [System.IO.Compression.CompressionLevel]::Optimal, $true)
}
