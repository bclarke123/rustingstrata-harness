# Downloads the US + Canada part of the Protomaps world map (vector tiles, all zoom levels) to tiles\na.pmtiles.
# Keeps the PC awake while it runs. To update the map later, pick a newer build from
# https://build-metadata.protomaps.dev/builds.json and run this again.
param([string]$Build = '20261219')
Add-Type -Namespace Win32 -Name Power -MemberDefinition '[DllImport("kernel32.dll")] public static extern uint SetThreadExecutionState(uint f);'
[Win32.Power]::SetThreadExecutionState(0x80000001) | Out-Null
Set-Location D:\offline-data\tiles
& D:\offline-data\tools\pmtiles\pmtiles.exe extract "https://build.protomaps.com/$Build.pmtiles" na.pmtiles.part `
    --region=us-canada.geojson --download-threads=8
if ($LASTEXITCODE -eq 0) { Move-Item -Force na.pmtiles.part na.pmtiles; 'done' } else { "pmtiles exited $LASTEXITCODE" }
