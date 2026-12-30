#Requires -Version 7.0
# 只编译独立测试入口。每个进程在一次性空目录内使用合成连接和订阅，不启动墨流或采集端。
[CmdletBinding()]
param([ValidateSet('all','compare','steady','repeat','short','hidden','visible','past','restart','large')][string] $Case = 'all')
$ErrorActionPreference = 'Stop'
$baseline = '91e97537ffac2e29b52abac312d4e67eb9a64407'
$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$qa = [IO.Directory]::CreateDirectory((Join-Path $root '.qa')).FullName
$work = Join-Path $qa ('write-test-' + [guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $work
$prior = $env:MOLIU_REFERENCE
Push-Location $root
try {
    # 取原始函数体，保留旧 SQL、WAL 配置和订阅逻辑。仅共享输入和结果类型以便逐字段断言。
    $data = (git show ($baseline + ':src/data.rs')) -join [char]10
    if ($LASTEXITCODE -ne 0) { throw '本地缺少基线提交' }
    $plans = (git show ($baseline + ':src/subscription.rs')) -join [char]10
    if ($LASTEXITCODE -ne 0) { throw '本地缺少基线订阅源码' }
    $open = $data.IndexOf('pub fn directory()')
    $save = $data.IndexOf('impl Settings {')
    $record = $data.IndexOf('pub fn record(')
    $env:MOLIU_REFERENCE = $work
    $data.Substring($open,$save-$open) + $data.Substring($record,$data.IndexOf('#[cfg(test)]')-$record) |
        Set-Content -LiteralPath (Join-Path $work 'old.rs') -Encoding utf8NoBOM
    $plans.Substring(0,$plans.IndexOf('#[cfg(test)]')) |
        Set-Content -LiteralPath (Join-Path $work 'plans.rs') -Encoding utf8NoBOM
    $build = cargo rustc --release --locked --offline --tests --message-format=json-render-diagnostics -- --cfg moliu_measure
    if ($LASTEXITCODE -ne 0) { throw '编译对照测试失败' }
    $test = $build | ForEach-Object { ConvertFrom-Json -InputObject $_ -Depth 10 } |
        Where-Object { $_.reason -eq 'compiler-artifact' -and $_.target.name -eq 'Moliu' -and $_.executable } |
        Select-Object -Last 1 -ExpandProperty executable
    if (!$test) { throw '未找到测试入口' }
    $cases = if ($Case -eq 'all') { 'compare','steady','repeat','short','hidden','visible','past','restart','large' } else { $Case }
    foreach ($name in $cases) {
        $dir = [IO.Directory]::CreateDirectory((Join-Path $work $name)).FullName
        $start = [Diagnostics.ProcessStartInfo]::new($test)
        $start.UseShellExecute = $false
        $start.WorkingDirectory = $dir
        foreach ($key in 'TMP','TEMP','LOCALAPPDATA','MOLIU_TEST_ROOT') { $start.Environment[$key] = $dir }
        $start.Environment['MOLIU_CASE'] = $name
        $start.Arguments = '--exact data::measure::measure_writes --ignored --nocapture --test-threads=1'
        $start.RedirectStandardOutput = $true
        $start.RedirectStandardError = $true
        $proc = [Diagnostics.Process]::Start($start)
        $errors = $proc.StandardError.ReadToEndAsync()
        $output = $proc.StandardOutput.ReadToEnd()
        $proc.WaitForExit()
        Write-Output $output
        if ($errors.Result) { Write-Output $errors.Result }
        if ($proc.ExitCode -ne 0 -or $output -notmatch '1 passed') { throw "验证失败 $name, exit=$($proc.ExitCode)" }
    }
} finally {
    $env:MOLIU_REFERENCE = $prior
    Pop-Location
    $created = (Resolve-Path -LiteralPath $work).Path
    if ([IO.Path]::GetDirectoryName($created) -eq $qa -and [IO.Path]::GetFileName($created) -match '^write-test-[0-9a-f]{32}$') {
        Remove-Item -LiteralPath $created -Recurse -Force
    }
}
