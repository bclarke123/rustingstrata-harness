# Offline data: Wikipedia, places, directions and maps

The harness's `wiki`, `places`, `route` and `map` tools talk to four local servers. This is how to set them up
from scratch, for the US and Canada, on Windows. Everything lives in `D:\offline-data`; the scripts and configs
in [`offline/`](offline/) are copies of the ones used there.

| Tool | Server | Port | Data | Size |
|---|---|---|---|---|
| `wiki` | [kiwix-serve](https://github.com/kiwix/kiwix-tools) 3.8.1 | 8090 | `wikipedia\wikipedia_en_all_nopic_2026-06.zim` | 52 GB |
| `places` | [Photon](https://github.com/komoot/photon) 1.3.0 (Java) | 2322 | `photon\photon_data` | 22 GB |
| `route` | [GraphHopper](https://github.com/graphhopper/graphhopper) 11.1 (Java) | 8989 | `graphhopper\graph-cache` | 13 GB |
| `map` | mapserve (`../mapserve`, Rust) | 8070 | `tiles\na.pmtiles` + `map\` viewer | 33 GB |

Plan for about 200 GB free while setting up (downloads and their unpacked forms overlap) and about 120 GB once
the downloads are deleted. All four servers together use about 1 GB of RAM, so they run beside the LLM.

Run the commands below in Git Bash unless they are PowerShell (`.ps1`). Big downloads and imports take hours:
run them in your own terminal, not as a background job of an agent, which may get killed for using memory.

## 1. Folders and Java

```bash
mkdir -p /d/offline-data/{wikipedia,osm,photon,graphhopper,tiles,tools,map,logs}
cp offline/*.ps1 /d/offline-data/
cp offline/us-canada.geojson /d/offline-data/tiles/
cp offline/graphhopper-config.yml /d/offline-data/graphhopper/config.yml
cd /d/offline-data/tools
curl -L -o jre.zip https://api.adoptium.net/v3/binary/latest/25/ga/windows/x64/jre/hotspot/normal/eclipse
unzip -q jre.zip && rm jre.zip          # gives tools/jdk-25.*-jre; the scripts find it by that name
```

## 2. Downloads

`download.ps1` fetches the Wikipedia file, the OpenStreetMap extract (for GraphHopper) and the Photon database,
in parallel, keeping the PC awake. Re-run it to resume after an interruption.

```powershell
D:\offline-data\download.ps1
```

- **Wikipedia:** newer files appear about monthly at <https://download.kiwix.org/zim/wikipedia/>; change the file
  name in `download.ps1`. `nopic` is text only; `maxi` adds pictures (about twice the size). Any other `.zim`
  dropped into `wikipedia\` is served too (Wikivoyage, iFixit, ...), though the `wiki` tool reads the Wikipedia one.
- **OpenStreetMap:** `north-america-latest.osm.pbf` from Geofabrik, about 20 GB. Only needed to build the
  GraphHopper graph; delete it afterwards.
- **Photon:** the prebuilt North America database, about 15 GB packed. Delete it after unpacking.

## 3. Wikipedia: kiwix-serve

```bash
cd /d/offline-data/tools
curl -L -o kiwix-tools.zip https://download.kiwix.org/release/kiwix-tools/kiwix-tools_win-x86_64-3.8.1.zip
unzip -j kiwix-tools.zip                # kiwix-serve.exe and its DLLs straight into tools/
```

Nothing to build. Check: <http://127.0.0.1:8090> once the servers are started (step 7).

## 4. Places: Photon

```bash
cd /d/offline-data/photon
curl -L -O https://github.com/komoot/photon/releases/download/1.3.0/photon-1.3.0.jar
tar -xjf photon-db-north-america-1.0-latest.tar.bz2   # slow (single-threaded); gives photon_data/
rm photon-db-north-america-1.0-latest.tar.bz2
```

The Photon jar and database versions must match: jar 1.x reads the `1.0` database.

## 5. Directions: GraphHopper

```bash
cd /d/offline-data/graphhopper
curl -L -O https://repo1.maven.org/maven2/com/graphhopper/graphhopper-web/11.1/graphhopper-web-11.1.jar
```

Build the routing graph once. It needs about 20 GB of heap: **stop the LLM server and the harness first.** It takes
a few hours (it goes through several passes, then prepares fast car routing).

```bash
../tools/jdk-*/bin/java -Xmx20g -jar graphhopper-web-11.1.jar import config.yml
```

When it finishes, `graph-cache\properties` lists `prepare.ch.date.car` and the `.osm.pbf` can be deleted:
`rm /d/offline-data/osm/north-america-latest.osm.pbf`.

`config.yml` builds car, foot and bike profiles, with fast routing (contraction hierarchies) only for car. The
`route` tool turns it off for walking and cycling (`ch.disable=true`), which is fine for their shorter distances.
To rebuild later (newer map data), download a fresh `.osm.pbf`, delete `graph-cache`, and import again.

## 6. Map: tiles, viewer and mapserve

**Tiles.** Get [go-pmtiles](https://github.com/protomaps/go-pmtiles) and cut the US and Canada out of the
Protomaps world map. It downloads only that region (about 33 GB, all zoom levels to street detail);
the script keeps the PC awake while it runs.

```bash
mkdir -p /d/offline-data/tools/pmtiles && cd /d/offline-data/tools/pmtiles
curl -L -o p.zip https://github.com/protomaps/go-pmtiles/releases/download/v1.31.2/go-pmtiles_1.31.2_Windows_x86_64.zip
unzip -q p.zip && rm p.zip
```

```powershell
D:\offline-data\download-tiles.ps1                  # or -Build <yyyymmdd> for a newer build
```

Builds are listed at <https://build-metadata.protomaps.dev/builds.json>. To cover another area, edit
`tiles\us-canada.geojson` (lon/lat boxes) or pass `--bbox` to `pmtiles extract`. Check the result with
`pmtiles.exe verify na.pmtiles`.

**Viewer.** `offline/map/index.html` plus the libraries, fonts and icons it loads, all served locally:

```bash
cd /d/offline-data/map
cp ~/src/offline/harness/offline/map/index.html .
mkdir -p lib views && cd lib && J=https://cdn.jsdelivr.net/npm
for f in maplibre-gl.css maplibre-gl.mjs maplibre-gl-worker.mjs maplibre-gl-shared.mjs; do
  curl -sSfL -o $f "$J/maplibre-gl@6.23.0/dist/$f"; done
curl -sSfL -o LICENSE-maplibre.txt "$J/maplibre-gl@6.23.0/LICENSE.txt"
curl -sSfL -o pmtiles.js  "$J/pmtiles@4.5.0/dist/pmtiles.js"
curl -sSfL -o basemaps.js "$J/@protomaps/basemaps@5.7.2/dist/basemaps.js"
cd .. && curl -sSfL -o assets.zip https://codeload.github.com/protomaps/basemaps-assets/zip/028c18f713
unzip -q assets.zip && D=$(ls -d basemaps-assets-*)
mkdir -p fonts sprites && cp -r "$D/sprites/v4" sprites/
cp -r "$D/fonts/Noto Sans Regular" "$D/fonts/Noto Sans Medium" "$D/fonts/Noto Sans Italic" "$D/fonts/OFL.txt" fonts/
rm -rf assets.zip "$D"
```

MapLibre 6 is an ES module (`import * as maplibregl from './lib/maplibre-gl.mjs'`); if you update it, keep the
worker next to it. The viewer needs WebGL, so open it in a normal browser.

**mapserve.**

```bash
cd ~/src/offline/mapserve && cargo build --release
cp target/release/mapserve.exe /d/offline-data/tools/
```

## 7. Start everything

```powershell
D:\offline-data\start-offline.ps1           # start the four servers (skips any already running)
D:\offline-data\start-offline.ps1 -Stop     # stop them
```

Logs go to `D:\offline-data\logs`. Photon and GraphHopper take up to a minute to answer after starting. Start the
servers **before** the harness: it offers a tool only if its server answers at startup, and the banner says which
(`offline data: wiki, places, route, map`).

Quick checks:

```bash
curl -s "http://127.0.0.1:2322/api?q=space+needle&limit=1"
curl -s "http://127.0.0.1:8989/route?point=47.62,-122.35&point=49.28,-123.12&profile=car&calc_points=false" | head -c 300
curl -s http://127.0.0.1:8070/health
```

Then open <http://127.0.0.1:8070> to browse the map, or ask in the harness: "directions from Seattle to Vancouver,
show me on a map".

## Settings

| Variable | Default | |
|---|---|---|
| `HARNESS_KIWIX` | `http://127.0.0.1:8090` | kiwix-serve |
| `HARNESS_PHOTON` | `http://127.0.0.1:2322` | Photon |
| `HARNESS_GRAPHHOPPER` | `http://127.0.0.1:8989` | GraphHopper |
| `HARNESS_MAP` | `http://127.0.0.1:8070` | mapserve |
| `HARNESS_NO_BROWSER` | unset | set it to save map views without opening a browser |

## Other regions

Each data set can be swapped for another area: a different Geofabrik extract for GraphHopper, a different
Photon database from <https://download1.graphhopper.com/public/> (by continent, or by country under
`extracts/by-country-code/`), and a different region file for the tiles. Wikipedia is the same everywhere; other
languages are separate `.zim` files.
