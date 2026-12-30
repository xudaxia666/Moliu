#Requires -Version 7.0
# 只编译独立测试入口。每个进程在一次性空目录内使用合成连接和订阅，不启动墨流或采集端。
[CmdletBinding()]
param([ValidateSet('all','compare','steady','live','report','repeat','short','hidden','visible','past','restart','large','mixed','idle')][string] $Case = 'all')
$ErrorActionPreference = 'Stop'
$baseline = 'cc4bdfc28e7b0db97cbe9b2831a27820c30dc247'
$legacy = '91e97537ffac2e29b52abac312d4e67eb9a64407'
$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$qa = [IO.Directory]::CreateDirectory((Join-Path $root '.qa')).FullName
$work = Join-Path $qa ('write-test-' + [guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $work
$prior = $env:MOLIU_REFERENCE
Push-Location $root
try {
    # 逐字段查询对照仍保留 0.5.1 的独立 SQL 实现。
    $data = (git show ($legacy + ':src/data.rs')) -join [char]10
    if ($LASTEXITCODE -ne 0) { throw '本地缺少基线提交' }
    $plans = (git show ($legacy + ':src/subscription.rs')) -join [char]10
    if ($LASTEXITCODE -ne 0) { throw '本地缺少基线订阅源码' }
    $open = $data.IndexOf('pub fn directory()')
    $save = $data.IndexOf('impl Settings {')
    $record = $data.IndexOf('pub fn record(')
    $env:MOLIU_REFERENCE = $work
    $data.Substring($open,$save-$open) + $data.Substring($record,$data.IndexOf('#[cfg(test)]')-$record) |
        Set-Content -LiteralPath (Join-Path $work 'old.rs') -Encoding utf8NoBOM
    $plans.Substring(0,$plans.IndexOf('#[cfg(test)]')) |
        Set-Content -LiteralPath (Join-Path $work 'plans.rs') -Encoding utf8NoBOM
    # 在测试模块中编译 0.6.0 真实的写入、恢复、订阅与异步报表入口，只改模块引用。
    foreach ($source in 'data/ledger','data/reports','subscription','engine/review','data') {
        $code = (git show ($baseline + ':src/' + $source + '.rs')) -join [char]10
        if ($LASTEXITCODE -ne 0) { throw "本地缺少 v0.6.0 基线 $source" }
        switch ($source) {
            'subscription' { $code = $code.Substring(0,$code.IndexOf("#[cfg(test)]`nmod tests {")) }
            'data/ledger' { $code = $code.Replace('use crate::{model::*, subscription::Subscriptions};', 'use crate::model::*; use super::Subscriptions;') }
            'engine/review' { $code = $code.Replace('use crate::data::{Query, Report, ReportCache, ReportRequest, Store};', 'use super::{Query, Report, ReportCache, ReportRequest, Store};') }
            'data' {
                $start = $code.IndexOf('pub fn directory()')
                $cutoff = $code.IndexOf('fn cutoff(')
                $code = $code.Substring($start,$code.IndexOf('impl Settings {')-$start) +
                    $code.Substring($cutoff,$code.IndexOf('mod ledger;')-$cutoff)
            }
        }
        $file = 'v060-' + [IO.Path]::GetFileName($source) + '.rs'
        Set-Content -LiteralPath (Join-Path $work $file) -Value $code -Encoding utf8NoBOM
    }
    $build = cargo rustc --release --locked --offline --tests --message-format=json-render-diagnostics -- --cfg moliu_measure
    if ($LASTEXITCODE -ne 0) { throw '编译对照测试失败' }
    $test = $build | ForEach-Object { ConvertFrom-Json -InputObject $_ -Depth 10 } |
        Where-Object { $_.reason -eq 'compiler-artifact' -and $_.target.name -eq 'Moliu' -and $_.executable } |
        Select-Object -Last 1 -ExpandProperty executable
    if (!$test) { throw '未找到测试入口' }
    $cases = if ($Case -eq 'all') { 'compare','steady','live','report','repeat','short','hidden','visible','past','restart','mixed','idle','large' } else { $Case }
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
