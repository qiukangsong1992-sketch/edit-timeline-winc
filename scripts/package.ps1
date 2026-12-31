# 在 GitHub Actions 中生成两个架构的可执行程序和可直接用于注册的清单。
$ErrorActionPreference = 'Stop'
$manifest = Get-Content -LiteralPath plugins/timeline/plugin.json -Raw -Encoding UTF8 | ConvertFrom-Json -AsHashtable
$version = $manifest.version
$programs = @{
    'windows-x64' = 'target/release/edit-timeline-winc.exe'
    'windows-arm64' = 'target/aarch64-pc-windows-msvc/release/edit-timeline-winc.exe'
}
# 直接检查两个成品的 DLL 依赖，避免构建参数被覆盖后发布仍需 VC 运行库的版本。
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$dumpbin = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -find 'VC\Tools\MSVC\*\bin\Hostx64\x64\dumpbin.exe' |
    Select-Object -First 1
if (-not $dumpbin) { throw '未找到 MSVC dumpbin' }

New-Item release -ItemType Directory -Force | Out-Null
$manifest.main.binaries = [ordered]@{}
foreach ($platform in ($programs.Keys | Sort-Object)) {
    $imports = & $dumpbin /nologo /dependents $programs[$platform]
    if ($LASTEXITCODE -ne 0 -or -not ($imports -match 'KERNEL32\.dll')) {
        throw "无法检查 $platform 的 DLL 依赖"
    }
    if ($imports -match '(VCRUNTIME|MSVCP|CONCRT)\d+.*\.dll|api-ms-win-crt-|ucrtbase\.dll') {
        throw "$platform 仍然依赖动态 VC 运行库"
    }
    Write-Output "$platform CRT check passed"
    $file = "timeline-$platform.zip"
    Compress-Archive -LiteralPath $programs[$platform] -DestinationPath "release/$file" -Force
    $manifest.main.binaries[$platform] = [ordered]@{
        url = "https://github.com/$env:GITHUB_REPOSITORY/releases/download/v$version/$file"
        sha256 = (Get-FileHash "release/$file" -Algorithm SHA256).Hash.ToLowerInvariant()
        size = (Get-Item "release/$file").Length
    }
}
$manifest | ConvertTo-Json -Depth 15 | Set-Content release/plugin.json -Encoding utf8NoBOM
if ($version -notlike '*-beta.*') {
    Copy-Item release/plugin.json plugins/timeline/plugin.json
}
$uri = 'https://github.com/DEEIX-AI/Winc/releases/download/v0.4.0/Winc-0.4.0-windows-x64-portable.zip'
Invoke-WebRequest $uri -OutFile target/winc.zip
if ((Get-FileHash target/winc.zip).Hash -ne '04b994681547079e4b1af0cb527ea6e828e75900c58a777a395e724e471e2ada') {
    throw 'Winc 校验工具摘要不匹配'
}
Expand-Archive target/winc.zip target/winc -Force
$winc = (Get-ChildItem target/winc -Recurse -File -Filter winc.exe | Select-Object -First 1).FullName
if ($version -like '*-beta.*') {
    # 测试包直接内置程序，无需推送 Release 或修改市场注册表。
    New-Item plugins/timeline/bin -ItemType Directory -Force | Out-Null
    foreach ($platform in $programs.Keys) {
        Copy-Item -LiteralPath $programs[$platform] -Destination plugins/timeline/bin -Force
        & $winc plugin check plugins/timeline | Out-Host
        if ($LASTEXITCODE) { throw '测试包校验失败' }
        & $winc plugin pack plugins/timeline -o "release/edit-timeline-codex-$version-$platform.zip" | Out-Host
        if ($LASTEXITCODE) { throw '测试包打包失败' }
    }
    return
}
& $winc plugin check plugins/timeline | Out-Host
if ($LASTEXITCODE) { throw 'Winc 校验失败' }
& $winc plugin pack plugins/timeline -o "release/edit-timeline-winc-$version.zip" | Out-Host
if ($LASTEXITCODE) { throw 'Winc 打包失败' }
