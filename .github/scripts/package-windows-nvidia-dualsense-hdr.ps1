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
New-Item -ItemType Directory -Force $work, $dist, "$update/bin" | Out-Null

function Get-VerifiedArchive {
    param([string]$Url, [string]$Hash, [string]$Destination)

    $archive = Join-Path $work ([System.IO.Path]::GetFileName($Url))
    & curl.exe --fail --location --retry 3 --output $archive $Url
    if ($LASTEXITCODE -ne 0) { throw "Could not download $Url" }
    if ((Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ne $Hash) {
        throw "Archive digest does not match: $Url"
    }
    Expand-Archive -LiteralPath $archive -DestinationPath $Destination
}

Copy-Item -LiteralPath 'target/release/larp.exe' -Destination "$update/bin"
# Both packages must use the replacement shaders produced by this build.
Copy-Item -LiteralPath 'target/shader-replace' -Destination "$update/bin" -Recurse
Copy-Item -LiteralPath 'docs/environment-variables.md' -Destination "$update/environment-variables.md"
$build = @"
oh-my-larp v$version (Windows NVIDIA)
Commit: $env:GITHUB_SHA
Runtime base: $runtimeUrl
"@
Set-Content -LiteralPath "$update/BUILD.txt" -Value $build -Encoding utf8
Set-Content -LiteralPath "$update/INSTALL-UPDATE.txt" -Encoding utf8 -Value @"
Close Larp and extract into an existing compatible oh-my-larp installation.
Replace the files when prompted. Existing settings, launcher, SDL3, Streamline,
MFG Unlocker, game-dir.txt, cache, data and runtime SDKs are retained.
The compiled replacement shaders in bin/shader-replace are updated.
Use the FULL package for first installation or to refresh the runtime dependencies
and launcher (including upgrading from releases without Streamline or MFG).
"@

if ($IncludeFull) {
    $extracted = Join-Path $work 'runtime'
    Get-VerifiedArchive -Url $runtimeUrl -Hash $runtimeHash -Destination $extracted
    $runtimeRoot = $extracted
    if (-not (Test-Path -LiteralPath "$runtimeRoot/configure.cmd" -PathType Leaf)) {
        $roots = @(Get-ChildItem -LiteralPath $extracted -Directory |
            Where-Object { Test-Path -LiteralPath (Join-Path $_.FullName 'configure.cmd') -PathType Leaf })
        if ($roots.Count -ne 1) { throw 'Could not locate official Larp runtime root' }
        $runtimeRoot = $roots[0].FullName
    }
    Copy-Item -LiteralPath $runtimeRoot -Destination $full -Recurse

    # SDL3 is loaded dynamically by the gamepad backend.
    $sdlVersion = '3.4.22'
    $sdlName = "SDL3-$sdlVersion-win32-x64.zip"
    $sdlUrl = "https://github.com/libsdl-org/SDL/releases/download/release-$sdlVersion/$sdlName"
    $sdlHash = '274a51d063f1e66dc4a529af80e52e5f9de382be3f045b84f0560d76b277f417'
    $sdlDir = Join-Path $work 'sdl'
    Get-VerifiedArchive -Url $sdlUrl -Hash $sdlHash -Destination $sdlDir
    $dlls = @(Get-ChildItem -LiteralPath $sdlDir -Filter 'SDL3.dll' -File -Recurse)
    if ($dlls.Count -ne 1) { throw 'Could not locate SDL3 x64 DLL' }
    Copy-Item -LiteralPath $dlls[0].FullName -Destination "$full/bin/SDL3.dll" -Force
    $licenses = @(Get-ChildItem -LiteralPath $sdlDir -Filter 'LICENSE.txt' -File -Recurse)
    if ($licenses.Count -gt 0) {
        Copy-Item -LiteralPath $licenses[0].FullName -Destination "$full/bin/SDL3-LICENSE.txt" -Force
    } else {
        & curl.exe --fail --location --retry 3 --output "$full/bin/SDL3-LICENSE.txt" "https://raw.githubusercontent.com/libsdl-org/SDL/release-$sdlVersion/LICENSE.txt"
        if ($LASTEXITCODE -ne 0) { throw 'Could not download SDL3 license' }
    }

    # Match the Streamline ABI in crates/larp-gpu/src/slfg/abi.rs.
    # The production x64 binaries live directly in bin/x64; development
    # builds are in its development subdirectory and must not be shipped.
    $slVersion = '2.14.16'
    $slUrl = "https://github.com/NVIDIA-RTX/Streamline/releases/download/v$slVersion/streamline-sdk-v$slVersion.zip"
    $slHash = '32041e51db0cab709a271b72a352281b690c2abbd669a827809401a5dd23956b'
    $slExtracted = Join-Path $work 'streamline'
    Get-VerifiedArchive -Url $slUrl -Hash $slHash -Destination $slExtracted
    $interposers = @(Get-ChildItem -LiteralPath $slExtracted -Filter 'sl.interposer.dll' -File -Recurse |
        Where-Object { $_.Directory.Name -eq 'x64' -and $_.Directory.Parent.Name -eq 'bin' })
    if ($interposers.Count -ne 1) { throw 'Could not locate Streamline production x64 runtime' }
    $slBin = $interposers[0].Directory.FullName
    $slRoot = $interposers[0].Directory.Parent.Parent.FullName
    $slDest = Join-Path $full 'bin/streamline'
    New-Item -ItemType Directory -Force $slDest | Out-Null
    $slFiles = @('sl.interposer.dll', 'sl.common.dll', 'sl.dlss_g.dll',
        'sl.reflex.dll', 'sl.pcl.dll', 'nvngx_dlssg.dll',
        'nvngx_dlss.license.txt', 'reflex.license.txt')
    foreach ($file in $slFiles) {
        Copy-Item -LiteralPath (Join-Path $slBin $file) -Destination $slDest -Force
    }
    foreach ($file in @('license.txt', '3rd-party-licenses.md')) {
        Copy-Item -LiteralPath (Join-Path $slRoot $file) -Destination $slDest -Force
    }

    # LARP loads the original MFGUnlocker.dll directly from the root mfg folder.
    $mfgVersion = '1.7.3'
    $mfgUrl = "https://github.com/dashdogy/MFG-Unlocker/releases/download/v$mfgVersion/MFGUnlocker-v$mfgVersion.zip"
    $mfgHash = '004a22747fd00aa0ea906b5d9a6f2f7ef35578631b7f3849da73cba811cd1222'
    $mfgExtracted = Join-Path $work 'mfg'
    Get-VerifiedArchive -Url $mfgUrl -Hash $mfgHash -Destination $mfgExtracted
    $mfgDlls = @(Get-ChildItem -LiteralPath $mfgExtracted -Filter 'MFGUnlocker.dll' -File -Recurse)
    if ($mfgDlls.Count -ne 1) { throw 'Could not locate MFGUnlocker.dll' }
    $mfgDest = Join-Path $full 'mfg'
    New-Item -ItemType Directory -Force $mfgDest | Out-Null
    Copy-Item -LiteralPath $mfgDlls[0].FullName -Destination "$mfgDest/MFGUnlocker.dll" -Force
    foreach ($file in @('LICENSE', 'NOTICE.md')) {
        $noticeUrl = "https://raw.githubusercontent.com/dashdogy/MFG-Unlocker/v$mfgVersion/$file"
        & curl.exe --fail --location --retry 3 --output (Join-Path $mfgDest $file) $noticeUrl
        if ($LASTEXITCODE -ne 0) { throw "Could not download MFG Unlocker $file" }
    }

    Copy-Item -LiteralPath "$update/bin/larp.exe" -Destination "$full/bin" -Force
    $fullShaders = Join-Path $full 'bin/shader-replace'
    if (Test-Path -LiteralPath $fullShaders) {
        Remove-Item -LiteralPath $fullShaders -Recurse -Force
    }
    Copy-Item -LiteralPath "$update/bin/shader-replace" -Destination "$full/bin" -Recurse
    Copy-Item -LiteralPath '.github/scripts/launch.ps1' -Destination "$full/bin/launch.ps1" -Force
    if (Test-Path -LiteralPath "$full/docs" -PathType Container) {
        Copy-Item -LiteralPath 'docs/environment-variables.md' -Destination "$full/docs/environment-variables.md" -Force
    }
    $fullBuild = @"
$build
SDL: $sdlUrl
Streamline: $slUrl
MFG Unlocker: $mfgUrl
"@
    Set-Content -LiteralPath "$full/BUILD.txt" -Value $fullBuild -Encoding utf8
}

Add-Type -AssemblyName System.IO.Compression.FileSystem
[System.IO.Compression.ZipFile]::CreateFromDirectory(
    $update, "$dist/$name-UPDATE.zip", [System.IO.Compression.CompressionLevel]::Optimal, $false)

if ($IncludeFull) {
    $required = @(
        'configure.cmd', 'series-s.cmd', 'series-x.cmd',
        'bin/larp.exe', 'bin/SDL3.dll', 'bin/SDL3-LICENSE.txt', 'bin/launch.ps1',
        'bin/D3D12/D3D12Core.dll', 'bin/dlss/nvngx_dlss.dll', 'bin/fsr',
        'bin/shader-replace', 'bin/streamline/sl.interposer.dll',
        'bin/streamline/sl.common.dll', 'bin/streamline/sl.dlss_g.dll',
        'bin/streamline/sl.reflex.dll', 'bin/streamline/sl.pcl.dll',
        'bin/streamline/nvngx_dlssg.dll', 'mfg/MFGUnlocker.dll'
    )
    foreach ($file in $required) {
        if (-not (Test-Path -LiteralPath (Join-Path $full $file))) {
            throw "Missing FULL runtime component: $file"
        }
    }

    [System.IO.Compression.ZipFile]::CreateFromDirectory(
        $full, "$dist/$name-FULL.zip", [System.IO.Compression.CompressionLevel]::Optimal, $true)
}
