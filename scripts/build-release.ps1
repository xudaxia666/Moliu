#requires -Version 7.2
# 只构建签名后的单文件程序，不安装、不改计划任务、不发布。
[CmdletBinding()]
param([switch]$InitializeKey)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$root = Split-Path -Parent $PSScriptRoot
$keyName = 'Moliu.Release.P256.v1'
$provider = [System.Security.Cryptography.CngProvider]::MicrosoftSoftwareKeyStorageProvider

function Get-MoliuCollectorInfo([string]$Path) {
    $line = (& $Path --collector-info | Out-String).Trim()
    if ($LASTEXITCODE -ne 0 -or $line -cnotmatch '^core=([0-9a-f]{64}) installed=([0-9a-f]{64}) signed=(true|false)$') {
        throw '墨流采集组件校验失败'
    }
    return [pscustomobject]@{ Core=$Matches[1]; Installed=$Matches[2]; Signed=($Matches[3] -eq 'true') }
}

Push-Location -LiteralPath $root
$key = $null
$signer = $null
$temp = $null
try {
    # 丢失原发布密钥时不能悄悄换签名，否则用户升级后原授权将失效。
    if ([System.Security.Cryptography.CngKey]::Exists($keyName, $provider)) {
        $key = [System.Security.Cryptography.CngKey]::Open($keyName, $provider)
    } elseif ($InitializeKey) {
        $params = [System.Security.Cryptography.CngKeyCreationParameters]::new()
        $params.Provider = $provider
        $params.ExportPolicy = [System.Security.Cryptography.CngExportPolicies]::None
        $params.KeyUsage = [System.Security.Cryptography.CngKeyUsages]::Signing
        $key = [System.Security.Cryptography.CngKey]::Create(
            [System.Security.Cryptography.CngAlgorithm]::ECDsaP256, $keyName, $params)
    } else {
        throw '找不到发布密钥。请使用原发布账户。只有首次建立发布身份才使用 -InitializeKey。'
    }
    if ($key.IsMachineKey -or $key.IsEphemeral -or $key.KeySize -ne 256 -or
        $key.AlgorithmGroup -ne [System.Security.Cryptography.CngAlgorithmGroup]::ECDsa -or
        $key.ExportPolicy -ne [System.Security.Cryptography.CngExportPolicies]::None -or
        $key.KeyUsage -ne [System.Security.Cryptography.CngKeyUsages]::Signing) {
        throw '当前用户的墨流签名密钥类型或权限不符'
    }

    $meta = cargo metadata --locked --no-deps --format-version 1 | ConvertFrom-Json
    if ($LASTEXITCODE -ne 0) { throw '读取 Cargo 元数据失败' }
    $version = ($meta.packages | Where-Object Name -CEQ 'moliu').version
    if ($version -cnotmatch '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$') {
        throw '墨流在线更新只支持三段正式版本号'
    }
    cargo build --release --locked --bin Moliu
    if ($LASTEXITCODE -ne 0) { throw '构建失败，未签名' }
    $raw = Join-Path $meta.target_directory 'release\Moliu.exe'
    $buildInfo = (& $raw --update-info | Out-String).Trim()
    if ($LASTEXITCODE -ne 0 -or $buildInfo -cne "version=$version arch=x86_64 official=false") {
        throw '待签名程序与当前墨流版本或 Windows x64 平台不符'
    }
    $info = Get-MoliuCollectorInfo $raw
    if ($info.Signed) { throw '构建目录中的程序已有签名，拒绝重复签名' }

    # 与 collector/src/package.rs 的格式一致。签名覆盖程序和配套采集端摘要，只导出公钥。
    $signer = [System.Security.Cryptography.ECDsaCng]::new($key)
    $point = $signer.ExportParameters($false).Q
    # 版本和平台放在既有签名字段之前，纳入同一次签名，不改变采集端读取的尾部布局。
    $marker = [Text.Encoding]::ASCII.GetBytes("`0Moliu.Update.v1`0windows-x64`0v$version`0")
    $tail = [byte[]]($marker + [Convert]::FromHexString($info.Core) + 4 + $point.X + $point.Y +
        [Text.Encoding]::ASCII.GetBytes('Moliu.Release.v1'))
    $dir = Join-Path $meta.target_directory 'dist'
    [void][IO.Directory]::CreateDirectory($dir)
    $output = Join-Path $dir 'Moliu.exe'
    $temp = Join-Path $dir ("Moliu-" + [guid]::NewGuid().ToString('N') + '.exe')
    [IO.File]::Copy($raw, $temp, $false)
    $stream = [IO.File]::Open($temp, 'Open', 'ReadWrite', 'None')
    try {
        $stream.Position = $stream.Length
        $stream.Write($tail, 0, $tail.Length)
        $stream.Position = 0
        $sig = $signer.SignData($stream, [System.Security.Cryptography.HashAlgorithmName]::SHA256,
            [System.Security.Cryptography.DSASignatureFormat]::IeeeP1363FixedFieldConcatenation)
        $stream.Position = $stream.Length
        $stream.Write($sig, 0, $sig.Length)
    } finally {
        $stream.Dispose()
    }
    $actual = Get-MoliuCollectorInfo $temp
    if (-not $actual.Signed -or $actual.Core -ne $info.Core) { throw '未通过发布签名回读' }
    $updateInfo = (& $temp --update-info | Out-String).Trim()
    if ($LASTEXITCODE -ne 0 -or $updateInfo -cne "version=$version arch=x86_64 official=true") {
        # 自行创建的发布身份仍可用于自己的采集授权，但不应接收上游自动更新。
        if ($updateInfo -cne $buildInfo -or $LASTEXITCODE -ne 0) { throw '在线更新身份回读失败' }
        Write-Warning '未通过墨流官方更新身份校验。此包只支持手动检查，请勿上传为官方更新。'
    }
    [IO.File]::Move($temp, $output, $true)
    $temp = $null
    Write-Output "已签名 $output"
    Write-Output "在线更新 $updateInfo"
    Write-Output "Collector SHA256 $($actual.Core)"
    Write-Output "授权副本 SHA256 $($actual.Installed)"
    Get-FileHash -LiteralPath $output -Algorithm SHA256
} finally {
    if ($null -ne $temp -and [IO.File]::Exists($temp)) { [IO.File]::Delete($temp) }
    if ($null -ne $signer) { $signer.Dispose() }
    if ($null -ne $key) { $key.Dispose() }
    Pop-Location
}
