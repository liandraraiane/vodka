<#
.SYNOPSIS
  Samples system / GPU / per-thread metrics while vodka.exe runs, into CSV files.

.DESCRIPTION
  Read-only: installs nothing, changes no setting, does not touch the game or vodka.exe.
  Every -IntervalS seconds it writes one row to <OutDir>\system.csv with:
    - nvidia-smi: GPU util, memory-controller util, SM/mem clocks, board power, temperature,
      VRAM used, PCIe gen/width now, and the active clock-throttle reasons bitmask
    - Windows counters: GPU engine utilization of vodka.exe split by engine type (3D, Compute,
      Copy) - Task Manager's "GPU %" shows only the busiest single engine - committed bytes,
      commit limit, available RAM, hard page faults (Pages Input/sec), paging-file usage,
      and per-logical-core CPU %
  and one row per busy thread to <OutDir>\threads.csv (CPU % of ONE core per thread, so a
  value near 100 means that thread alone is saturated - the usual reason a "24% CPU"
  process can still be CPU-bound). Each thread row carries the thread's name (larp-list-3,
  nv.sl.dlss_g.thread.dlssg ...) and the module+offset of its start address. At the end,
  <OutDir>\thread-groups.csv sums CPU over the whole capture by thread group (the name
  without its trailing number, else the start address), every thread counted.
  nvidia-smi reads only the card -GpuIndex (default 0), so a second adapter cannot shift the
  columns. If a PresentMon 2.x console build is given with -PresentMon, or PresentMon.exe is
  on PATH, it is started alongside, writing <OutDir>\presentmon.csv; it is not downloaded.

.EXAMPLE
  # start the game, get into the world, then:
  powershell -NoProfile -ExecutionPolicy Bypass -File scripts\perf\capture-metrics.ps1 -DurationS 90 -OutDir .\vodka-capture\baseline
#>
param(
    [int]$DurationS = 90,
    [double]$IntervalS = 1,
    [string]$OutDir = (Join-Path (Get-Location) ("vodka-capture-" + (Get-Date -Format 'yyyyMMdd-HHmmss'))),
    [string]$ProcessName = 'vodka',
    # The process to watch when several match -ProcessName. Default: the largest working set.
    [int]$ProcessId = 0,
    [int]$TopThreads = 12,
    # nvidia-smi index of the card the game runs on (`nvidia-smi -L` lists them).
    [int]$GpuIndex = 0,
    # A PresentMon 2.x console executable; default: PresentMon.exe if it is on PATH.
    [string]$PresentMon = ''
)

$ErrorActionPreference = 'Stop'
New-Item -ItemType Directory -Force $OutDir | Out-Null
$proc = if ($ProcessId) { Get-Process -Id $ProcessId -ErrorAction SilentlyContinue }
        else { Get-Process $ProcessName -ErrorAction SilentlyContinue | Sort-Object WorkingSet64 -Descending | Select-Object -First 1 }
if (-not $proc) { throw "no process to watch (-ProcessId $ProcessId, -ProcessName '$ProcessName'): start the game first" }
$gamePid = $proc.Id
$cores = [Environment]::ProcessorCount
"capturing pid $gamePid for $DurationS s every $IntervalS s into $OutDir"

# Thread labels: the name a thread gave itself (GetThreadDescription; Rust's std names its
# threads this way, for example larp-list-3) and the module of its start address, which tells
# unnamed threads apart (the title's own threads, the driver's, Streamline's).
Add-Type -Namespace VodkaPerf -Name Thread -MemberDefinition @'
[DllImport("kernel32.dll")] public static extern IntPtr OpenThread(uint access, bool inherit, uint id);
[DllImport("kernel32.dll")] public static extern bool CloseHandle(IntPtr h);
[DllImport("kernel32.dll")] public static extern int GetThreadDescription(IntPtr h, out IntPtr text);
[DllImport("kernel32.dll")] public static extern IntPtr LocalFree(IntPtr p);
[DllImport("ntdll.dll")] public static extern int NtQueryInformationThread(IntPtr h, int cls, out IntPtr value, int length, IntPtr returned);
'@
$modules = @($proc.Modules | ForEach-Object { [pscustomobject]@{ Base = $_.BaseAddress.ToInt64(); End = $_.BaseAddress.ToInt64() + $_.ModuleMemorySize; Name = $_.ModuleName } })
$labels = @{}
function Get-ThreadLabel([int]$Tid) {
    if ($labels.ContainsKey($Tid)) { return $labels[$Tid] }
    $name = ''; $start = ''
    # THREAD_QUERY_LIMITED_INFORMATION | THREAD_QUERY_INFORMATION (the start address needs the latter).
    $h = [VodkaPerf.Thread]::OpenThread(0x0840, $false, [uint32]$Tid)
    if ($h -ne [IntPtr]::Zero) {
        try {
            $text = [IntPtr]::Zero
            if ([VodkaPerf.Thread]::GetThreadDescription($h, [ref]$text) -ge 0 -and $text -ne [IntPtr]::Zero) {
                $name = [Runtime.InteropServices.Marshal]::PtrToStringUni($text)
                [void][VodkaPerf.Thread]::LocalFree($text)
            }
            $address = [IntPtr]::Zero
            # 9 = ThreadQuerySetWin32StartAddress
            if ([VodkaPerf.Thread]::NtQueryInformationThread($h, 9, [ref]$address, [IntPtr]::Size, [IntPtr]::Zero) -eq 0) {
                $a = $address.ToInt64()
                $m = $modules | Where-Object { $a -ge $_.Base -and $a -lt $_.End } | Select-Object -First 1
                $start = if ($m) { '{0}+0x{1:x}' -f $m.Name, ($a - $m.Base) } else { '0x{0:x}' -f $a }
            }
        } finally { [void][VodkaPerf.Thread]::CloseHandle($h) }
    }
    # The group sums threads of one kind: the name without its trailing number, else the
    # start address (the title's unnamed threads all start at the same function).
    $group = if ($name) { $name -replace '[-_ #]?\d+$', '' } elseif ($start) { "($start)" } else { '(unknown)' }
    $labels[$Tid] = [pscustomobject]@{ Name = $name; Start = $start; Group = $group }
    $labels[$Tid]
}
# CPU milliseconds per thread group over the whole capture, every thread counted.
$groupMs = @{}

$smi = (Get-Command nvidia-smi -ErrorAction SilentlyContinue).Source
$smiFields = 'utilization.gpu,utilization.memory,clocks.sm,clocks.mem,power.draw,temperature.gpu,memory.used,pcie.link.gen.current,pcie.link.width.current,clocks_event_reasons.active'

$pm = $null
$pmExe = if ($PresentMon) { (Resolve-Path -LiteralPath $PresentMon).ProviderPath } else { (Get-Command PresentMon.exe -ErrorAction SilentlyContinue).Source }
if ($pmExe) {
    $pm = Start-Process -FilePath $pmExe -PassThru -WindowStyle Hidden -ArgumentList @(
        '--process_id', $gamePid, '--output_file', (Join-Path $OutDir 'presentmon.csv'), '--timed', $DurationS, '--terminate_after_timed', '--no_console_stats')
    "PresentMon started: $pmExe"
} else { "PresentMon.exe not given and not on PATH: skipped (frame times are still in the game log's host lines)" }

# The "\GPU Engine(*)\Utilization Percentage" counter path is localized (it fails on a
# German or Portuguese Windows); its WMI class has the same instances under fixed names.
$gpuFilter = "Name LIKE 'pid_$($gamePid)_%'"

$sysCsv = Join-Path $OutDir 'system.csv'
$thrCsv = Join-Path $OutDir 'threads.csv'
$prevThreads = @{}
# Every system.csv row so far, and the union of their columns in first-seen order.
$rows = [System.Collections.Generic.List[object]]::new()
$columns = [System.Collections.Generic.List[string]]::new()
$prevAt = Get-Date
$captureStart = $prevAt
foreach ($t in (Get-Process -Id $gamePid).Threads) { try { $prevThreads[$t.Id] = $t.TotalProcessorTime.TotalMilliseconds } catch {} }

$end = (Get-Date).AddSeconds($DurationS)
while ((Get-Date) -lt $end) {
    Start-Sleep -Milliseconds ([int]($IntervalS * 1000))
    $now = Get-Date
    $row = [ordered]@{ time = $now.ToString('o') }

    if ($smi) {
        # Read all of it before taking the first line: cutting the pipeline short would stop
        # nvidia-smi early and leave a failing exit code.
        $smiOut = @(& $smi -i $GpuIndex --query-gpu=$smiFields --format=csv,noheader,nounits 2>&1)
        $line = $smiOut | Select-Object -First 1
        if ($LASTEXITCODE -ne 0) {
            # A driver reset, a wrong -GpuIndex or a field this driver lacks: say it once and
            # leave the smi_ columns out instead of writing its error text into them.
            "nvidia-smi failed (exit $LASTEXITCODE): $line; GPU columns from nvidia-smi are left out"
            $smi = $null
        } else {
            $v = "$line" -split ',\s*'
            $names = $smiFields -split ','
            for ($i = 0; $i -lt $names.Count; $i++) { $row["smi_" + ($names[$i] -replace '\.', '_')] = $v[$i] }
        }
    }

    # Performance-counter paths are localized (a pt-BR Windows names them in Portuguese),
    # so memory and CPU come from the locale-independent WMI perf classes instead.
    $mem = Get-CimInstance Win32_PerfFormattedData_PerfOS_Memory -ErrorAction SilentlyContinue
    if ($mem) {
        $row.commit_used_mb = [int]($mem.CommittedBytes / 1MB)
        $row.commit_limit_mb = [int]($mem.CommitLimit / 1MB)
        $row.ram_available_mb = [int]$mem.AvailableMBytes
        $row.hard_faults_pages_s = [int]$mem.PagesInputPersec
        $row.all_faults_s = [int]$mem.PageFaultsPersec
    }
    foreach ($cpu in (Get-CimInstance Win32_PerfFormattedData_PerfOS_Processor -ErrorAction SilentlyContinue)) {
        $row["cpu_" + $cpu.Name] = [int]$cpu.PercentProcessorTime
    }
    $eng = @{}
    foreach ($s in (Get-CimInstance Win32_PerfFormattedData_GPUPerformanceCounters_GPUEngine -Filter $gpuFilter -ErrorAction SilentlyContinue)) {
        if ($s.Name -match 'engtype_(\w+)') { $eng[$Matches[1]] = [math]::Max([double]$eng[$Matches[1]], [double]$s.UtilizationPercentage) }
    }
    foreach ($k in $eng.Keys) { $row["gpu_engine_$k"] = [math]::Round($eng[$k], 1) }

    $p = Get-Process -Id $gamePid -ErrorAction SilentlyContinue
    if (-not $p) { "vodka.exe exited"; break }
    $row.vodka_private_mb = [int]($p.PrivateMemorySize64 / 1MB)
    $row.vodka_working_set_mb = [int]($p.WorkingSet64 / 1MB)
    $elapsedMs = ($now - $prevAt).TotalMilliseconds
    $busy = foreach ($t in $p.Threads) {
        try {
            $ms = $t.TotalProcessorTime.TotalMilliseconds
            $before = $prevThreads[$t.Id]; $prevThreads[$t.Id] = $ms
            # A thread born since the last sample counts from 0.
            $delta = if ($null -ne $before) { $ms - $before } else { $ms }
            if ($delta -gt 0) {
                $g = (Get-ThreadLabel $t.Id).Group
                $groupMs[$g] = [double]$groupMs[$g] + $delta
            }
            if ($null -ne $before) { [pscustomobject]@{ time = $row.time; tid = $t.Id; core_pct = [math]::Round(100 * ($ms - $before) / $elapsedMs, 1); priority = $t.PriorityLevel; state = $t.ThreadState } }
        } catch {}
    }
    $busy = @($busy | Sort-Object core_pct -Descending | Select-Object -First $TopThreads | ForEach-Object {
        $l = Get-ThreadLabel $_.tid
        $_ | Add-Member -NotePropertyMembers @{ name = $l.Name; start = $l.Start; group = $l.Group } -PassThru
    })
    $row.vodka_cpu_cores_used_top = [math]::Round(($busy | Measure-Object core_pct -Sum).Sum / 100, 2)
    $row.vodka_hottest_thread_pct = if ($busy.Count) { $busy[0].core_pct } else { 0 }
    $prevAt = $now

    # The GPU engine and nvidia-smi columns vary between samples, and Export-Csv -Append keeps
    # only the first row's columns. Rewrite the whole file with every column seen so far, so a
    # column that appears later is kept and an interrupted capture still has every row.
    $rows.Add([pscustomobject]$row)
    foreach ($k in $row.Keys) { if (-not $columns.Contains($k)) { $columns.Add($k) } }
    $rows | Select-Object -Property @($columns) | Export-Csv -NoTypeInformation -Encoding UTF8 $sysCsv -Force
    $busy | Export-Csv -Append -NoTypeInformation -Encoding UTF8 $thrCsv -Force
    "{0:HH:mm:ss}  gpu {1}%  3D {2}%  compute {3}%  {4} W  hottest thread {5}%  commit {6}/{7} MB  hard faults {8}/s" -f $now, $row.smi_utilization_gpu, $row.gpu_engine_3D, $row.gpu_engine_Compute, $row.smi_power_draw, $row.vodka_hottest_thread_pct, $row.commit_used_mb, $row.commit_limit_mb, $row.hard_faults_pages_s
}

if ($pm -and -not $pm.HasExited) { $pm.WaitForExit(10000) | Out-Null }

# CPU by thread group over the whole capture, in % of one core: the 66 unnamed title threads
# or the 8 larp-list workers add up here even when no single one of them is in the top rows.
$groupCsv = Join-Path $OutDir 'thread-groups.csv'
$spanMs = [math]::Max(1, ($prevAt - $captureStart).TotalMilliseconds)
$groups = @($groupMs.Keys | ForEach-Object {
    [pscustomobject]@{ group = $_; threads = @($labels.Values | Where-Object Group -eq $_).Count; core_pct = [math]::Round(100 * $groupMs[$_] / $spanMs, 1) }
} | Sort-Object core_pct -Descending)
$groups | Export-Csv -NoTypeInformation -Encoding UTF8 $groupCsv -Force
"CPU by thread group (% of one core, whole capture):"
$groups | Select-Object -First 12 | Format-Table -AutoSize | Out-String -Width 200
"done: $sysCsv, $thrCsv, $groupCsv"
