param(
    [int]$Seconds = 45,
    [int]$SampleIntervalSec = 2,
    [switch]$NoSmi
)

$ErrorActionPreference = "Continue"
$benchDir = "D:\flex\benchmark"
$outDir = "$benchDir\output"
$ringDir = "$benchDir\ring"
$framesDir = "$benchDir\frames"
New-Item -ItemType Directory -Force -Path $outDir, $ringDir, $framesDir | Out-Null
Remove-Item "$outDir\*", "$ringDir\*", "$framesDir\*", "$benchDir\stdout.log", "$benchDir\stderr.log", "$benchDir\metrics.csv" -Force -ErrorAction SilentlyContinue

# Write BOM-less UTF-8 config (PowerShell 5.1 Set-Content adds a BOM that serde_json rejects)
$cfg = @{
    adapter_index = 0
    output_index = 0
    fps = 60
    bitrate_kbps = 15000
    replay_enabled_on_start = $true
    replay_duration_secs = 30
    gop_secs = 2
    min_free_disk_gb = 2.0
    output_folder = $outDir
    ring_folder = $ringDir
    stream_targets = @()
} | ConvertTo-Json -Depth 4
[System.IO.File]::WriteAllText("$benchDir\flux_config.json", $cfg, (New-Object System.Text.UTF8Encoding($false)))

function Send-FluxIpc([string]$json) {
    try {
        $pipe = New-Object System.IO.Pipes.NamedPipeClientStream(".", "flux_daemon_v1", [System.IO.Pipes.PipeDirection]::InOut)
        $pipe.Connect(3000)
        $bytes = [System.Text.Encoding]::UTF8.GetBytes($json)
        $pipe.Write($bytes, 0, $bytes.Length)
        $pipe.Flush()
        $buf = New-Object byte[] 8192
        $n = $pipe.Read($buf, 0, $buf.Length)
        $pipe.Dispose()
        return [System.Text.Encoding]::UTF8.GetString($buf, 0, $n)
    } catch {
        return "IPC_ERROR: $($_.Exception.Message)"
    }
}

function Get-GroupSnapshot([string[]]$names) {
    $procs = Get-Process -Name $names -ErrorAction SilentlyContinue
    $cpu = 0.0; $ws = 0.0; $priv = 0.0; $count = 0
    foreach ($p in $procs) {
        $cpu += [double]$p.CPU
        $ws += [double]$p.WorkingSet64 / 1MB
        $priv += [double]$p.PrivateMemorySize64 / 1MB
        $count++
    }
    return [pscustomobject]@{ Count = $count; CpuSec = $cpu; WsMb = $ws; PrivMb = $priv }
}

$exe = "D:\flex\flux-suite-v2.1\target\release\flux-daemon.exe"
$cores = [Environment]::ProcessorCount
$nvNames = @("NVIDIA Overlay", "nvsphelper64")

Write-Host "=== Starting flux-daemon.exe for ${Seconds}s benchmark (${cores} logical cores) ==="
$proc = Start-Process -FilePath $exe -WorkingDirectory $benchDir `
    -RedirectStandardOutput "$benchDir\stdout.log" `
    -RedirectStandardError "$benchDir\stderr.log" `
    -PassThru -NoNewWindow
Start-Sleep -Seconds 4

Write-Host ("START_REC: " + (Send-FluxIpc '{"cmd":"ToggleRecording"}'))
Start-Sleep -Seconds 1

$csvLines = New-Object System.Collections.Generic.List[string]
$csvLines.Add("t_sec,flux_cpu_pct,flux_ws_mb,flux_priv_mb,nv_count,nv_cpu_pct,nv_ws_mb,nv_priv_mb,gpu_util_pct,enc_util_pct,vram_mib")

$prevFlux = Get-GroupSnapshot @("flux-daemon")
$prevNv = Get-GroupSnapshot $nvNames
$prevTime = Get-Date
$startTime = $prevTime

$fluxSamples = @()
$nvSamples = @()
$gpuSamples = @()
$encSamples = @()
$savedReplayAt50 = $false

while (((Get-Date) - $startTime).TotalSeconds -lt $Seconds) {
    Start-Sleep -Seconds $SampleIntervalSec
    $now = Get-Date
    $dt = ($now - $prevTime).TotalSeconds
    $t = [math]::Round(($now - $startTime).TotalSeconds, 1)

    if (-not $savedReplayAt50 -and $t -ge 50) {
        Write-Host ("SAVE_REPLAY_AT_${t}s: " + (Send-FluxIpc '{"cmd":"SaveReplay"}'))
        $savedReplayAt50 = $true
    }

    $curFlux = Get-GroupSnapshot @("flux-daemon")
    $curNv = Get-GroupSnapshot $nvNames

    $fCpuPct = if ($dt -gt 0 -and $curFlux.Count -gt 0) { [math]::Round((($curFlux.CpuSec - $prevFlux.CpuSec) / $dt / $cores) * 100, 2) } else { 0.0 }
    $nvCpuPct = if ($dt -gt 0 -and $curNv.Count -gt 0) { [math]::Round((($curNv.CpuSec - $prevNv.CpuSec) / $dt / $cores) * 100, 2) } else { 0.0 }
    if ($fCpuPct -lt 0) { $fCpuPct = 0.0 }
    if ($nvCpuPct -lt 0) { $nvCpuPct = 0.0 }

    $gpuUtil = 0; $encUtil = 0; $vram = 0
    if (-not $NoSmi) {
        $smi = (& nvidia-smi --query-gpu=utilization.gpu,utilization.encoder,memory.used --format=csv,noheader,nounits 2>$null | Select-Object -First 1)
        if ($smi) {
            $parts = $smi -split ','
            if ($parts.Length -ge 3) {
                $gpuUtil = [int]($parts[0].Trim())
                $encUtil = [int]($parts[1].Trim())
                $vram = [int]($parts[2].Trim())
            }
        }
    }

    $fWs = [math]::Round($curFlux.WsMb, 1)
    $fPriv = [math]::Round($curFlux.PrivMb, 1)
    $nWs = [math]::Round($curNv.WsMb, 1)
    $nPriv = [math]::Round($curNv.PrivMb, 1)

    if ($NoSmi) {
        $csvLines.Add("$t,$fCpuPct,$fWs,$fPriv,$($curNv.Count),$nvCpuPct,$nWs,$nPriv,NA,NA,NA")
        Write-Host ("t={0,4}s | Flux: {1,5}% WS={2,5}MB Priv={3,5}MB | NV Overlay({4}): {5,5}% WS={6,5}MB Priv={7,5}MB | (NoSmi)" -f $t, $fCpuPct, $fWs, $fPriv, $curNv.Count, $nvCpuPct, $nWs, $nPriv)
    } else {
        $csvLines.Add("$t,$fCpuPct,$fWs,$fPriv,$($curNv.Count),$nvCpuPct,$nWs,$nPriv,$gpuUtil,$encUtil,$vram")
        Write-Host ("t={0,4}s | Flux: {1,5}% WS={2,5}MB Priv={3,5}MB | NV Overlay({4}): {5,5}% WS={6,5}MB Priv={7,5}MB | GPU={8,3}% ENC={9,3}% VRAM={10}MiB" -f $t, $fCpuPct, $fWs, $fPriv, $curNv.Count, $nvCpuPct, $nWs, $nPriv, $gpuUtil, $encUtil, $vram)
    }

    $fluxSamples += [pscustomobject]@{ Cpu = $fCpuPct; Ws = $fWs; Priv = $fPriv }
    $nvSamples += [pscustomobject]@{ Cpu = $nvCpuPct; Ws = $nWs; Priv = $nPriv }
    $gpuSamples += $gpuUtil
    $encSamples += $encUtil

    $prevFlux = $curFlux
    $prevNv = $curNv
    $prevTime = $now
}

if (-not $savedReplayAt50) {
    Write-Host ("SAVE_REPLAY: " + (Send-FluxIpc '{"cmd":"SaveReplay"}'))
}
Write-Host ("STOP_REC: " + (Send-FluxIpc '{"cmd":"ToggleRecording"}'))
Start-Sleep -Seconds 2
if (!$proc.HasExited) { Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue }
Start-Sleep -Seconds 1

$csvLines | Set-Content -Path "$benchDir\metrics.csv" -Encoding ASCII

function Stats($arr, [string]$prop) {
    if ($arr.Count -eq 0) { return "N/A" }
    $m = $arr | Measure-Object -Property $prop -Minimum -Average -Maximum
    return ("avg={0:N2} min={1:N2} max={2:N2}" -f $m.Average, $m.Minimum, $m.Maximum)
}

Write-Host "`n=== SUMMARY (${Seconds}s window) ==="
Write-Host "Flux CPU%        : $(Stats $fluxSamples 'Cpu')"
Write-Host "Flux WS (MB)     : $(Stats $fluxSamples 'Ws')"
Write-Host "Flux Priv (MB)   : $(Stats $fluxSamples 'Priv')"
Write-Host "NV Overlay CPU%  : $(Stats $nvSamples 'Cpu')"
Write-Host "NV Overlay WS MB : $(Stats $nvSamples 'Ws')"
Write-Host "NV Overlay Priv  : $(Stats $nvSamples 'Priv')"
Write-Host ("GPU% avg/max     : {0:N1}% / {1}%" -f (($gpuSamples | Measure-Object -Average).Average), (($gpuSamples | Measure-Object -Maximum).Maximum))
Write-Host ("NVENC% avg/max   : {0:N1}% / {1}%" -f (($encSamples | Measure-Object -Average).Average), (($encSamples | Measure-Object -Maximum).Maximum))

$initCount = (Select-String -Path "$benchDir\stdout.log" -Pattern "Initialized 4-slot").Count
Write-Host "TOTAL_DXGI_INITS : $initCount"
Write-Host "`n=== DAEMON TELEMETRY ==="
Get-Content "$benchDir\stdout.log" | Select-String "flux-dxgi|flux-enc|flux-pipeline|flux-telemetry|flux-replay|flux-rec"
Write-Host "=== DAEMON STDERR ==="
Get-Content "$benchDir\stderr.log" -ErrorAction SilentlyContinue

Write-Host "`n=== OUTPUT FILES & VERIFICATION ==="
foreach ($f in (Get-ChildItem "$outDir\*.mp4" -ErrorAction SilentlyContinue | Sort-Object Name)) {
    Write-Host "--- $($f.Name) ($($f.Length) bytes) ---"
    $probe = ffprobe -v error -show_entries format=duration,size,bit_rate:stream=codec_name,profile,width,height,pix_fmt,avg_frame_rate -of default=noprint_wrappers=1 $f.FullName
    $probe
    ffmpeg -v error -i $f.FullName -f null - 2>&1
    Write-Host "FFMPEG_DECODE_EXIT: $LASTEXITCODE"
    $durStr = (ffprobe -v error -show_entries format=duration -of csv=p=0 $f.FullName 2>$null)
    $dur = 0.0
    if ([double]::TryParse($durStr, [ref]$dur) -and $dur -gt 0.5) {
        $prefix = if ($f.Name -like "Clip_*") { "clip" } else { "rec" }
        foreach ($pt in @(@("start", 0.3), @("mid", [math]::Round($dur/2, 2)), @("end", [math]::Round([math]::Max(0.3, $dur-0.3), 2)))) {
            $png = "$framesDir\${prefix}_$($pt[0]).png"
            ffmpeg -y -v error -ss $pt[1] -i $f.FullName -frames:v 1 $png 2>&1
            if (Test-Path $png) { Write-Host "EXTRACTED: $png ($((Get-Item $png).Length) bytes)" }
        }
    }
}
Write-Host "`nCSV saved to: $benchDir\metrics.csv"
