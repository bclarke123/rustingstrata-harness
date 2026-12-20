# Starts the offline data servers in the background, each logging to D:\offline-data\logs:
#   Wikipedia (kiwix-serve)  http://127.0.0.1:8090
#   Photon (places)          http://127.0.0.1:2322
#   GraphHopper (directions) http://127.0.0.1:8989
#   Map viewer (mapserve)    http://127.0.0.1:8070  (map data: tiles\na.pmtiles, from download-tiles.ps1)
# The harness offers its wiki, places, route and map tools for the servers that answer when it starts.
# Heaps are small so they fit beside the LLM server; their data is memory-mapped from disk.
# Stop them with: .\start-offline.ps1 -Stop
param([switch]$Stop)

$root = 'D:\offline-data'
$java = Get-ChildItem "$root\tools\jdk-*\bin\java.exe" | Select-Object -First 1 -ExpandProperty FullName
New-Item -ItemType Directory -Force "$root\logs" | Out-Null

function Find-Server($pattern) {
    Get-CimInstance Win32_Process | Where-Object { $_.CommandLine -and $_.CommandLine -like $pattern }
}

$servers = @(
    @{ Name = 'Wikipedia'; Match = '*kiwix-serve*'; Port = 8090; Dir = "$root\wikipedia";
       Exe = "$root\tools\kiwix-serve.exe";
       Args = @('--address', '127.0.0.1', '--port', '8090') + (Get-ChildItem "$root\wikipedia\*.zim" | ForEach-Object { "`"$($_.FullName)`"" }) },
    @{ Name = 'Photon'; Match = '*photon-*.jar*'; Port = 2322; Dir = "$root\photon";
       Exe = $java;
       Args = @('-Xmx3g', '-jar', (Get-ChildItem "$root\photon\photon-*.jar" | Select-Object -First 1 -ExpandProperty Name),
                'serve', '-data-dir', "`"$root\photon`"", '-listen-ip', '127.0.0.1', '-listen-port', '2322') },
    @{ Name = 'GraphHopper'; Match = '*graphhopper-web*server*'; Port = 8989; Dir = "$root\graphhopper";
       Exe = $java;
       Args = @('-Xmx2g', '-jar', (Get-ChildItem "$root\graphhopper\graphhopper-web-*.jar" | Select-Object -First 1 -ExpandProperty Name),
                'server', 'config.yml') },
    @{ Name = 'Map'; Match = '*mapserve*'; Port = 8070; Dir = "$root\map";
       Exe = "$root\tools\mapserve.exe";
       Args = @('--port', '8070', '--root', "`"$root\map`"", '--tiles', "`"$root\tiles`"") }
)

foreach ($s in $servers) {
    $running = Find-Server $s.Match
    if ($Stop) {
        $running | ForEach-Object { Stop-Process -Id $_.ProcessId -Force; "stopped $($s.Name) ($($_.ProcessId))" }
        continue
    }
    if ($running) { "$($s.Name) is already running"; continue }
    $log = "$root\logs\$($s.Name.ToLower())"
    Start-Process -FilePath $s.Exe -ArgumentList $s.Args -WorkingDirectory $s.Dir -WindowStyle Hidden `
        -RedirectStandardOutput "$log.out.log" -RedirectStandardError "$log.err.log" | Out-Null
    "started $($s.Name) on port $($s.Port), log in $log.*.log"
}
