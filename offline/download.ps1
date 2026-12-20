# Resumable downloads of the offline data sets. Keeps the PC awake while it runs (sleep cut the first try short).
# Re-run to continue after an interruption; finished files are skipped by curl's resume.
Add-Type -Namespace Win -Name Power -MemberDefinition '[DllImport("kernel32.dll")] public static extern uint SetThreadExecutionState(uint flags);'
# ES_CONTINUOUS | ES_SYSTEM_REQUIRED: no sleep until this script ends.
[Win.Power]::SetThreadExecutionState(0x80000001) | Out-Null

$downloads = @(
    @{ Out = 'D:\offline-data\wikipedia\wikipedia_en_all_nopic_2026-06.zim'; Url = 'https://mirrors.dotsrc.org/kiwix/zim/wikipedia/wikipedia_en_all_nopic_2026-06.zim' },
    @{ Out = 'D:\offline-data\osm\north-america-latest.osm.pbf'; Url = 'https://download.geofabrik.de/north-america-latest.osm.pbf' },
    @{ Out = 'D:\offline-data\photon\photon-db-north-america-1.0-latest.tar.bz2'; Url = 'https://download1.graphhopper.com/public/north-america/photon-db-north-america-1.0-latest.tar.bz2' }
)
$procs = foreach ($d in $downloads) {
    Start-Process -FilePath curl.exe -NoNewWindow -PassThru -ArgumentList @(
        '-sSL', '-C', '-', '--retry', '50', '--retry-delay', '10', '--retry-all-errors', '-o', "`"$($d.Out)`"", $d.Url)
}
$procs | Wait-Process
foreach ($d in $downloads) { '{0}: {1:N0} bytes' -f $d.Out, (Get-Item $d.Out).Length }
