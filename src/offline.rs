//! Tools for offline data sets served on this computer: Wikipedia through kiwix-serve, places and addresses
//! through Photon, directions through GraphHopper, and maps in the browser through mapserve. Each tool is
//! offered only when its server answers at startup (see `detect`), so a coding session doesn't carry them.
//!
//! Addresses: HARNESS_KIWIX (default http://127.0.0.1:8090), HARNESS_PHOTON (http://127.0.0.1:2322),
//! HARNESS_GRAPHHOPPER (http://127.0.0.1:8989) and HARNESS_MAP (http://127.0.0.1:8070). Set HARNESS_NO_BROWSER
//! to make the map tool save views without opening a browser.

use crate::Res;
use crate::agent::Ev;
use crate::html;
use crate::tools::Ui;
use serde_json::{Value, json};
use std::sync::OnceLock;
use std::time::Duration;

/// Characters of an article returned at a time.
const WIKI_PAGE: usize = 12_000;
/// Turn-by-turn steps listed before the rest are summarised.
const MAX_STEPS: usize = 80;

pub struct Services {
    /// kiwix-serve's address and the name of its Wikipedia book.
    wiki: Option<(String, String)>,
    photon: Option<String>,
    graphhopper: Option<String>,
    /// mapserve, which shows map views in the browser.
    map: Option<String>,
}

static SERVICES: OnceLock<Services> = OnceLock::new();

fn agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder().timeout_global(Some(timeout)).http_status_as_error(false).build().into()
}

fn base(var: &str, default: &str) -> String {
    std::env::var(var).unwrap_or_else(|_| default.into()).trim_end_matches('/').to_string()
}

/// Finds which servers answer. Called once at startup; a refused connection returns at once.
pub fn detect() -> &'static Services {
    SERVICES.get_or_init(|| {
        let quick = agent(Duration::from_secs(2));
        let get = |url: &str| -> Option<String> {
            let mut resp = quick.get(url).call().ok()?;
            resp.status().is_success().then(|| resp.body_mut().read_to_string().ok()).flatten()
        };
        let kiwix = base("HARNESS_KIWIX", "http://127.0.0.1:8090");
        // Each catalog entry links to its book as /content/<book>, the name URLs use (the entry's <name> is
        // another, shorter one). The first Wikipedia book is the one.
        let wiki = get(&format!("{kiwix}/catalog/v2/entries?count=50")).and_then(|xml| {
            xml.split("<entry>").skip(1).find_map(|entry| {
                let book = entry.split("href=\"/content/").nth(1)?.split('"').next()?.to_string();
                book.starts_with("wikipedia").then(|| (kiwix.clone(), book))
            })
        });
        let photon = base("HARNESS_PHOTON", "http://127.0.0.1:2322");
        let photon = get(&format!("{photon}/api?q=a&limit=1")).map(|_| photon);
        let gh = base("HARNESS_GRAPHHOPPER", "http://127.0.0.1:8989");
        let graphhopper = get(&format!("{gh}/health")).map(|_| gh);
        let map = base("HARNESS_MAP", "http://127.0.0.1:8070");
        let map = get(&format!("{map}/health")).map(|_| map);
        Services { wiki, photon, graphhopper, map }
    })
}

/// One line for the startup banner, such as "offline data: wiki, places, route".
pub fn summary() -> Option<String> {
    let s = detect();
    let names: Vec<&str> =
        [("wiki", s.wiki.is_some()), ("places", s.photon.is_some()), ("route", s.graphhopper.is_some()), ("map", s.map.is_some())]
            .into_iter()
            .filter_map(|(n, on)| on.then_some(n))
            .collect();
    (!names.is_empty()).then(|| format!("offline data: {}", names.join(", ")))
}

/// Tool definitions for the servers that are up.
pub fn specs() -> Vec<Value> {
    let s = detect();
    let f = |name: &str, desc: &str, props: Value, required: &[&str]| {
        json!({"type": "function", "function": {
            "name": name, "description": desc,
            "parameters": {"type": "object", "properties": props, "required": required}}})
    };
    let mut out = Vec::new();
    if let Some((_, book)) = &s.wiki {
        out.push(f(
            "wiki",
            &format!(
                "Search and read Wikipedia, from an offline copy on this computer ({book}). Search with query to find \
                 articles, then read one with title. A long article comes in parts: the result says which offset \
                 continues it."
            ),
            json!({"query": {"type": "string", "description": "Search terms. Returns article titles with a snippet."},
                   "title": {"type": "string", "description": "The title of an article to read, as search returned it."},
                   "offset": {"type": "integer", "description": "Where to continue a long article, from the last part."}}),
            &[],
        ));
    }
    if s.photon.is_some() {
        out.push(f(
            "places",
            "Find places in North America from offline OpenStreetMap data: towns, addresses, businesses, landmarks. \
             Returns names, addresses and coordinates. With near, only places around there, nearest first: to find \
             the nearest gas station, give tag amenity:fuel and near, with no query. With at and no query, returns \
             the address at a point.",
            json!({"query": {"type": "string", "description": "A place, address or business, such as \"Lake Placid\", \
                                \"1 Main St, Burlington VT\" or \"Mount Royal\". Add the state or province to narrow it down."},
                   "near": {"type": "string", "description": "Where to search around: lat,lon, or a place such as \"Burlington, VT\"."},
                   "tag": {"type": "string", "description": "Only this kind of place, as an OpenStreetMap key:value; needs no query: \
                                amenity:fuel, amenity:hospital, amenity:restaurant, amenity:cafe, shop:supermarket, \
                                tourism:hotel, amenity:pharmacy, tourism:attraction."},
                   "at": {"type": "string", "description": "lat,lon: the address at this point."},
                   "limit": {"type": "integer", "description": "Default 5, at most 20."}}),
            &[],
        ));
    }
    if s.graphhopper.is_some() {
        out.push(f(
            "route",
            "Directions in North America from offline OpenStreetMap data: distance, travel time and turn-by-turn \
             steps. from, to and via are place names or addresses (looked up like the places tool; say which state or \
             province) or lat,lon. Times assume no traffic.",
            json!({"from": {"type": "string"}, "to": {"type": "string"},
                   "via": {"type": "array", "items": {"type": "string"}, "description": "Stops on the way, in order."},
                   "mode": {"type": "string", "enum": ["car", "foot", "bike"], "description": "Default car."}}),
            &["from", "to"],
        ));
    }
    if s.map.is_some() {
        out.push(f(
            "map",
            "Show places on a map in the browser on this computer (offline map of North America). Each place \
             gets a numbered marker. With route true, also draws the route through the places in order, the first \
             being the start, with its distance, time and steps. Use it when the user asks to see something on a map.",
            json!({"places": {"type": "array", "items": {"type": "string"}, "description": "Place names or addresses \
                                (looked up like the places tool; say which state or province) or lat,lon."},
                   "route": {"type": "boolean", "description": "Draw the route through the places, in order."},
                   "mode": {"type": "string", "enum": ["car", "foot", "bike"], "description": "For route; default car."},
                   "title": {"type": "string", "description": "A heading for the map."}}),
            &["places"],
        ));
    }
    out
}

/// Runs an offline tool, or returns None when `name` isn't one.
pub fn run(name: &str, args: &Value, ui: &dyn Ui) -> Option<Res<String>> {
    let s = detect();
    let missing = |what: &str| Err(format!("the {what} server is not running; it was checked when the harness started").into());
    Some(match name {
        "wiki" => match &s.wiki {
            Some((base, book)) => wiki(base, book, args, ui),
            None => missing("Wikipedia (kiwix-serve)"),
        },
        "places" => match &s.photon {
            Some(base) => places(base, args, ui),
            None => missing("Photon"),
        },
        "route" => match &s.graphhopper {
            Some(base) => route(base, s.photon.as_deref(), args, ui),
            None => missing("GraphHopper"),
        },
        "map" => match &s.map {
            Some(base) => show_map(base, s.graphhopper.as_deref(), s.photon.as_deref(), args, ui),
            None => missing("map (mapserve)"),
        },
        _ => return None,
    })
}

fn get_text(url: &str, query: &[(&str, &str)]) -> Res<(u16, String)> {
    let mut req = agent(Duration::from_secs(60)).get(url);
    for (k, v) in query {
        req = req.query(*k, *v);
    }
    let mut resp = req.call().map_err(|e| format!("could not reach {url}: {e}"))?;
    let status = resp.status().as_u16();
    Ok((status, resp.body_mut().read_to_string()?))
}

fn get_json(url: &str, query: &[(&str, &str)]) -> Res<Value> {
    let (status, body) = get_text(url, query)?;
    let v: Value = serde_json::from_str(&body).map_err(|_| format!("{url} answered {status} with: {}", preview(&body)))?;
    if status >= 400 {
        let msg = v["message"].as_str().map_or_else(|| preview(&body), String::from);
        return Err(format!("{msg} (HTTP {status})").into());
    }
    Ok(v)
}

fn preview(s: &str) -> String {
    s.chars().take(300).collect()
}

/// The text of every `<name>...</name>` in some XML.
fn tags(xml: &str, name: &str) -> Vec<String> {
    let (open, close) = (format!("<{name}>"), format!("</{name}>"));
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find(&open) {
        rest = &rest[i + open.len()..];
        let Some(j) = rest.find(&close) else { break };
        out.push(html::decode(&rest[..j]));
        rest = &rest[j + close.len()..];
    }
    out
}

// ------------------------------------------------------------------ wiki

fn wiki(base: &str, book: &str, args: &Value, ui: &dyn Ui) -> Res<String> {
    if let Some(title) = args["title"].as_str().filter(|t| !t.trim().is_empty()) {
        let offset = args["offset"].as_u64().unwrap_or(0) as usize;
        ui.show(Ev::ToolCall(format!("wiki: {title}{}", if offset > 0 { format!(" (from {offset})") } else { String::new() })));
        return wiki_read(base, book, title.trim(), offset);
    }
    let query = args["query"].as_str().filter(|q| !q.trim().is_empty()).ok_or("wiki needs query (to search) or title (to read)")?;
    ui.show(Ev::ToolCall(format!("wiki search: {query}")));
    let hits = wiki_search(base, book, query)?;
    if hits.is_empty() {
        return Ok(format!("No articles match \"{query}\". Try other words, or a shorter query."));
    }
    let list: Vec<String> = hits.iter().map(|(t, snippet)| format!("- {t}: {snippet}")).collect();
    Ok(format!("Articles matching \"{query}\" (read one with title):\n{}", list.join("\n")))
}

/// (title, snippet) of the best matches.
fn wiki_search(base: &str, book: &str, query: &str) -> Res<Vec<(String, String)>> {
    let (_, xml) = get_text(&format!("{base}/search"), &[("books.name", book), ("pattern", query), ("pageLength", "8"), ("format", "xml")])?;
    let mut hits = Vec::new();
    for item in xml.split("<item>").skip(1) {
        let title = tags(item, "title").into_iter().next().unwrap_or_default();
        let snippet = tags(item, "description").into_iter().next().map(|d| html::to_text(&d)).unwrap_or_default();
        let snippet: String = snippet.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect();
        if !title.is_empty() {
            hits.push((title, snippet));
        }
    }
    Ok(hits)
}

/// An article's HTML by its path (the title with underscores), or None when there is none.
fn fetch_article(base: &str, book: &str, path: &str) -> Res<Option<String>> {
    let path = encode_path(path);
    // Newer Wikipedia files keep articles at the top level, older ones under A/.
    for url in [format!("{base}/content/{book}/{path}"), format!("{base}/content/{book}/A/{path}")] {
        let (status, body) = get_text(&url, &[])?;
        if status == 200 {
            return Ok(Some(body));
        }
    }
    Ok(None)
}

/// Article titles starting like `term`, ignoring case, as (title, path).
fn suggest(base: &str, book: &str, term: &str) -> Res<Vec<(String, String)>> {
    let v = get_json(&format!("{base}/suggest"), &[("content", book), ("term", term), ("count", "8")])?;
    Ok(v.as_array()
        .into_iter()
        .flatten()
        .filter(|s| s["kind"] == "path")
        .filter_map(|s| Some((html::decode(s["value"].as_str()?), s["path"].as_str()?.to_string())))
        .collect())
}

fn wiki_read(base: &str, book: &str, title: &str, offset: usize) -> Res<String> {
    let mut title = title.to_string();
    let mut html = fetch_article(base, book, &title.replace(' ', "_"))?;
    if html.is_none() {
        // Titles are case-sensitive in the file. Suggestions are not, and trimming the end of a misspelled title
        // until some appear finds what was meant.
        let mut term = title.clone();
        let mut near = suggest(base, book, &term)?;
        while near.is_empty() && term.chars().count() > 4 && title.chars().count() - term.chars().count() < 6 {
            term.pop();
            near = suggest(base, book, &term)?;
        }
        match near.iter().find(|(t, _)| t.eq_ignore_ascii_case(&title)) {
            Some((t, path)) => {
                html = fetch_article(base, book, path)?;
                title = t.clone();
            }
            None => {
                let list: Vec<&str> = near.iter().map(|(t, _)| t.as_str()).collect();
                let hint = if list.is_empty() { String::new() } else { format!(" Titles like it: {}.", list.join("; ")) };
                return Err(format!("no article is titled \"{title}\".{hint} Or search with query.").into());
            }
        }
    }
    let html = html.ok_or(format!("could not read \"{title}\""))?;
    let text = without_end_matter(&html::to_text(&html));
    let total = text.chars().count();
    if offset >= total {
        return Ok(format!("\"{title}\" is {total} characters long; there is nothing after offset {offset}."));
    }
    let part: String = text.chars().skip(offset).take(WIKI_PAGE).collect();
    let end = offset + part.chars().count();
    // The article starts with its own title as a heading; a later part gets one saying where it is.
    let mut out = if offset == 0 { part } else { format!("# {title} (continued from {offset})\n\n{part}") };
    if end < total {
        out.push_str(&format!("\n\n[{} more characters: call wiki with title \"{title}\" and offset {end}]", total - end));
    }
    Ok(out)
}

/// Cuts the article at its references and links, which are long and rarely needed.
fn without_end_matter(text: &str) -> String {
    const END: &[&str] = &["References", "Notes", "Citations", "Sources", "External links", "Further reading", "Bibliography", "Footnotes"];
    let mut out = Vec::new();
    for line in text.lines() {
        if line.starts_with("## ") && END.contains(&line[3..].trim()) {
            break;
        }
        // kiwix's footer on every article.
        if line.starts_with("This article is issued from Wikipedia") {
            break;
        }
        out.push(line);
    }
    out.join("\n")
}

/// Percent-encodes a URL path segment, keeping what is safe in one.
fn encode_path(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~!$'()*,;:@".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

// ------------------------------------------------------------------ places

/// "lat,lon" → (lat, lon).
fn coords(s: &str) -> Option<(f64, f64)> {
    let (a, b) = s.split_once(',')?;
    let (lat, lon) = (a.trim().parse::<f64>().ok()?, b.trim().parse::<f64>().ok()?);
    ((-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon)).then_some((lat, lon))
}

/// Great-circle distance in km.
fn distance_km((lat1, lon1): (f64, f64), (lat2, lon2): (f64, f64)) -> f64 {
    let (p1, p2) = (lat1.to_radians(), lat2.to_radians());
    let (dp, dl) = ((lat2 - lat1).to_radians(), (lon2 - lon1).to_radians());
    let a = (dp / 2.0).sin().powi(2) + p1.cos() * p2.cos() * (dl / 2.0).sin().powi(2);
    6371.0 * 2.0 * a.sqrt().asin()
}

fn km_mi(km: f64) -> String {
    let mi = km / 1.609_344;
    if km < 1.0 { format!("{:.0} m ({:.1} mi)", km * 1000.0, mi) } else { format!("{km:.1} km ({mi:.1} mi)") }
}

/// A Photon result as one line: name, kind, address and coordinates.
fn describe(f: &Value) -> String {
    let p = &f["properties"];
    let s = |k: &str| p[k].as_str().unwrap_or("").to_string();
    let street = [s("housenumber"), s("street")].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" ");
    let name = if s("name").is_empty() { street.clone() } else { s("name") };
    let mut address: Vec<String> = Vec::new();
    if street != name {
        address.push(street);
    }
    for k in ["city", "county", "state", "postcode", "country"] {
        let v = s(k);
        if !v.is_empty() && v != name {
            address.push(v);
        }
    }
    address.retain(|x| !x.is_empty());
    let kind = match (s("osm_key"), s("osm_value")) {
        (k, v) if !k.is_empty() => format!(" [{k}:{v}]"),
        _ => String::new(),
    };
    let (lat, lon) = point(f).unwrap_or((0.0, 0.0));
    format!("{name}{kind}, {} ({lat:.5},{lon:.5})", address.join(", "))
}

fn point(f: &Value) -> Option<(f64, f64)> {
    let c = f["geometry"]["coordinates"].as_array()?;
    Some((c.get(1)?.as_f64()?, c.first()?.as_f64()?))
}

fn places(base: &str, args: &Value, ui: &dyn Ui) -> Res<String> {
    let limit = args["limit"].as_u64().unwrap_or(5).clamp(1, 20) as usize;
    let query = args["query"].as_str().map(str::trim).filter(|q| !q.is_empty());
    if query.is_none() && args["tag"].as_str().is_none_or(|t| t.trim().is_empty()) {
        let at = args["at"].as_str().ok_or("places needs query, or at (lat,lon) to find the address at a point")?;
        let (lat, lon) = coords(at).ok_or(format!("at must be lat,lon, like 44.4759,-73.2121, not {at}"))?;
        ui.show(Ev::ToolCall(format!("places: address at {lat},{lon}")));
        let v = get_json(&format!("{base}/reverse"), &[("lat", &lat.to_string()), ("lon", &lon.to_string()), ("limit", "1")])?;
        return Ok(match v["features"].as_array().and_then(|a| a.first()) {
            Some(f) => describe(f),
            None => format!("No address found near {lat},{lon}."),
        });
    }
    let tag = args["tag"].as_str().map(str::trim).filter(|t| !t.is_empty());
    if query.is_none() && args["near"].as_str().is_none_or(|n| n.trim().is_empty()) {
        return Err("a tag on its own needs near: the place to search around".into());
    }
    let near = match args["near"].as_str().map(str::trim).filter(|n| !n.is_empty()) {
        Some(n) => Some(locate(Some(base), n)?),
        None => None,
    };
    ui.show(Ev::ToolCall(format!(
        "places: {}{}{}",
        query.unwrap_or(""),
        tag.map(|t| format!(" [{t}]")).unwrap_or_default(),
        near.as_ref().map(|(_, name)| format!(" near {name}")).unwrap_or_default()
    )));
    let near_point = near.as_ref().map(|(p, _)| *p);
    let found = search(base, query, tag, near_point, limit)?;
    let query = query.unwrap_or_else(|| tag.unwrap_or(""));
    if found.is_empty() {
        return Ok(format!("Nothing found for \"{query}\". Check the spelling, or add or drop the town or state."));
    }
    let lines: Vec<String> = found
        .iter()
        .take(limit)
        .enumerate()
        .map(|(i, f)| {
            let away = near_point.zip(point(f)).map(|(n, p)| format!(" — {} away", km_mi(distance_km(n, p)))).unwrap_or_default();
            format!("{}. {}{away}", i + 1, describe(f))
        })
        .collect();
    Ok(lines.join("\n"))
}

/// Kilometres from the point to search within, widening until enough are found.
const RADII_KM: [f64; 4] = [8.0, 40.0, 150.0, 600.0];

/// Photon features for a name and/or a kind of place. Near a point, only places within a box around it,
/// widening until there are enough, nearest first.
fn search(base: &str, query: Option<&str>, tag: Option<&str>, near: Option<(f64, f64)>, limit: usize) -> Res<Vec<Value>> {
    let url = format!("{base}/api");
    let mut q: Vec<(&str, String)> = vec![("lang", "en".into())];
    if let Some(text) = query {
        q.push(("q", text.to_string()));
    }
    if let Some(t) = tag {
        // Category search needs no text: osm.amenity.fuel finds every fuel station.
        let t = t.trim_start_matches("osm.").replacen([':', '='], ".", 1);
        if !t.contains('.') {
            return Err(format!("tag must be an OpenStreetMap key:value such as amenity:fuel, not {t}").into());
        }
        q.push(("include", format!("osm.{t}")));
    }
    let fetch = |extra: &[(&str, String)], n: usize| -> Res<Vec<Value>> {
        let n = n.to_string();
        let all: Vec<(&str, &str)> =
            q.iter().chain(extra).map(|(k, v)| (*k, v.as_str())).chain([("limit", n.as_str())]).collect();
        let v = get_json(&url, &all)?;
        if let Some(m) = v["message"].as_str() {
            return Err(format!("Photon: {m}").into());
        }
        Ok(v["features"].as_array().cloned().unwrap_or_default())
    };
    let Some((lat, lon)) = near else { return fetch(&[], limit) };
    let mut found = Vec::new();
    for km in RADII_KM {
        let dlat = km / 111.0;
        let dlon = km / (111.0 * lat.to_radians().cos().max(0.1));
        let bbox = format!("{},{},{},{}", lon - dlon, lat - dlat, lon + dlon, lat + dlat);
        found = fetch(&[("lat", lat.to_string()), ("lon", lon.to_string()), ("bbox", bbox)], (limit * 3).min(50))?;
        if found.len() >= limit {
            break;
        }
    }
    let d = |f: &Value| point(f).map_or(f64::MAX, |p| distance_km((lat, lon), p));
    found.sort_by(|a, b| d(a).total_cmp(&d(b)));
    Ok(found)
}

// ------------------------------------------------------------------ route

/// A route point: coordinates as given, or the best Photon match for a name, with what it matched.
fn locate(photon: Option<&str>, s: &str) -> Res<((f64, f64), String)> {
    if let Some(c) = coords(s) {
        return Ok((c, format!("{:.5},{:.5}", c.0, c.1)));
    }
    let base = photon.ok_or(format!("\"{s}\" is not lat,lon, and the Photon server (to look up names) is not running"))?;
    let v = get_json(&format!("{base}/api"), &[("q", s), ("limit", "1"), ("lang", "en")])?;
    let f = v["features"].as_array().and_then(|a| a.first()).ok_or(format!("no place matches \"{s}\"; try adding the state or province"))?;
    Ok((point(f).ok_or("a place without coordinates")?, describe(f)))
}

fn hours_min(ms: u64) -> String {
    let min = (ms as f64 / 60_000.0).round() as u64;
    if min < 60 { format!("{min} min") } else { format!("{} h {:02} min", min / 60, min % 60) }
}

fn check_mode(mode: &str) -> Res<()> {
    if ["car", "foot", "bike"].contains(&mode) { Ok(()) } else { Err(format!("mode must be car, foot or bike, not {mode}").into()) }
}

fn how(mode: &str) -> &'static str {
    match mode {
        "foot" => "on foot",
        "bike" => "by bike",
        _ => "by car",
    }
}

/// A route found by GraphHopper.
struct Plan {
    /// Each stop's coordinates and the place it matched.
    stops: Vec<((f64, f64), String)>,
    km: f64,
    ms: u64,
    /// Each turn-by-turn step and its length in km.
    steps: Vec<(String, f64)>,
    /// The route's line, as GeoJSON [lon, lat] pairs.
    line: Vec<Value>,
}

fn plan(base: &str, photon: Option<&str>, names: &[String], mode: &str) -> Res<Plan> {
    let stops: Vec<((f64, f64), String)> = names.iter().map(|n| locate(photon, n)).collect::<Res<_>>()?;
    let points: Vec<String> = stops.iter().map(|((lat, lon), _)| format!("{lat},{lon}")).collect();
    let mut q: Vec<(&str, &str)> = points.iter().map(|p| ("point", p.as_str())).collect();
    q.extend([("profile", mode), ("locale", "en"), ("instructions", "true"), ("points_encoded", "false")]);
    // Only car has the fast-routing preparation; walking and cycling search the plain graph.
    if mode != "car" {
        q.push(("ch.disable", "true"));
    }
    let v = get_json(&format!("{base}/route"), &q)?;
    let path = v["paths"].as_array().and_then(|p| p.first()).ok_or("GraphHopper found no route")?;
    let steps = path["instructions"].as_array().into_iter().flatten().map(|s| {
        (s["text"].as_str().unwrap_or("").to_string(), s["distance"].as_f64().unwrap_or(0.0) / 1000.0)
    });
    Ok(Plan {
        km: path["distance"].as_f64().unwrap_or(0.0) / 1000.0,
        ms: path["time"].as_u64().unwrap_or(0),
        steps: steps.collect(),
        line: path["points"]["coordinates"].as_array().cloned().unwrap_or_default(),
        stops,
    })
}

/// The stops named by from, via and to.
fn route_names(args: &Value) -> Res<Vec<String>> {
    let mut names = vec![args["from"].as_str().ok_or("route needs from")?.to_string()];
    names.extend(args["via"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)));
    names.push(args["to"].as_str().ok_or("route needs to")?.to_string());
    Ok(names)
}

fn route(base: &str, photon: Option<&str>, args: &Value, ui: &dyn Ui) -> Res<String> {
    let mode = args["mode"].as_str().unwrap_or("car");
    check_mode(mode)?;
    let names = route_names(args)?;
    ui.show(Ev::ToolCall(format!("route ({mode}): {}", names.join(" → "))));
    let p = plan(base, photon, &names, mode)?;

    let mut out = format!("Route {}: {}, about {} (no traffic).\n", how(mode), km_mi(p.km), hours_min(p.ms));
    for (i, (_, matched)) in p.stops.iter().enumerate() {
        let label = if i == 0 { "From" } else if i == p.stops.len() - 1 { "To" } else { "Via" };
        out.push_str(&format!("{label}: {matched}\n"));
    }
    out.push_str("Steps:\n");
    for (i, (text, d)) in p.steps.iter().enumerate().take(MAX_STEPS) {
        if *d > 0.0 { out.push_str(&format!("{}. {text}, {}\n", i + 1, km_mi(*d))) } else { out.push_str(&format!("{}. {text}\n", i + 1)) }
    }
    if p.steps.len() > MAX_STEPS {
        let rest: f64 = p.steps[MAX_STEPS..].iter().map(|(_, d)| d).sum();
        out.push_str(&format!("... {} more steps over the last {}, to the destination.\n", p.steps.len() - MAX_STEPS, km_mi(rest)));
    }
    Ok(out.trim_end().to_string())
}

// ------------------------------------------------------------------ map

/// Places on one map, so markers stay readable.
const MAX_MAP_PLACES: usize = 25;

/// Saves a view of places (and a route through them) to mapserve and opens it in the browser.
fn show_map(base: &str, graphhopper: Option<&str>, photon: Option<&str>, args: &Value, ui: &dyn Ui) -> Res<String> {
    let names: Vec<String> = match &args["places"] {
        Value::Array(a) => a.iter().filter_map(|v| v.as_str()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
        Value::String(s) => vec![s.trim().to_string()],
        _ => Vec::new(),
    };
    if names.is_empty() {
        return Err("map needs places: a list of place names, addresses or lat,lon".into());
    }
    if names.len() > MAX_MAP_PLACES {
        return Err(format!("at most {MAX_MAP_PLACES} places on one map, not {}", names.len()).into());
    }
    let routed = args["route"].as_bool().unwrap_or(false);
    let mode = args["mode"].as_str().unwrap_or("car");
    check_mode(mode)?;
    ui.show(Ev::ToolCall(format!("map{}: {}", if routed { format!(" with route ({mode})") } else { String::new() }, names.join(", "))));

    let (stops, summary, steps, line) = if routed {
        let gh = graphhopper.ok_or("route needs the GraphHopper server, which is not running")?;
        if names.len() < 2 {
            return Err("a route needs at least two places".into());
        }
        let p = plan(gh, photon, &names, mode)?;
        let summary = format!("{} {}, about {} (no traffic)", km_mi(p.km), how(mode), hours_min(p.ms));
        let steps: Vec<String> =
            p.steps.iter().map(|(t, d)| if *d > 0.0 { format!("{t}, {}", km_mi(*d)) } else { t.clone() }).collect();
        (p.stops, Some(summary), steps, p.line)
    } else {
        let stops: Vec<((f64, f64), String)> = names.iter().map(|n| locate(photon, n)).collect::<Res<_>>()?;
        (stops, None, Vec::new(), Vec::new())
    };

    let mut features = Vec::new();
    if line.len() > 1 {
        features.push(json!({"type": "Feature", "properties": {}, "geometry": {"type": "LineString", "coordinates": line}}));
    }
    for (i, (((lat, lon), matched), given)) in stops.iter().zip(&names).enumerate() {
        features.push(json!({"type": "Feature",
            "properties": {"label": (i + 1).to_string(), "name": given, "description": matched},
            "geometry": {"type": "Point", "coordinates": [lon, lat]}}));
    }
    let title = args["title"].as_str().map(str::trim).filter(|t| !t.is_empty()).map(String::from).unwrap_or_else(|| {
        if routed { names.join(" → ") } else { names.join(", ") }
    });
    let view = json!({"title": title, "summary": summary, "steps": steps,
                      "features": {"type": "FeatureCollection", "features": features}});

    let mut resp = agent(Duration::from_secs(30))
        .post(&format!("{base}/views"))
        .header("Content-Type", "application/json")
        .send(view.to_string())
        .map_err(|e| format!("could not reach the map server at {base}: {e}"))?;
    let body = resp.body_mut().read_to_string()?;
    let saved: Value = serde_json::from_str(&body).map_err(|_| format!("the map server answered: {}", preview(&body)))?;
    let id = saved["id"].as_str().ok_or_else(|| format!("the map server answered: {}", preview(&body)))?;
    let url = format!("{base}/?view={id}");

    let opened = if std::env::var_os("HARNESS_NO_BROWSER").is_some() {
        format!("Saved the map (not opened: HARNESS_NO_BROWSER is set): {url}")
    } else {
        match open_in_browser(&url) {
            Ok(()) => format!("Opened the map in the browser: {url}"),
            Err(e) => format!("Saved the map, but could not open a browser ({e}); the user can open {url}"),
        }
    };
    let mut out = vec![opened];
    out.extend(summary);
    for (i, (_, matched)) in stops.iter().enumerate() {
        out.push(format!("{}. {matched}", i + 1));
    }
    Ok(out.join("\n"))
}

/// Opens a URL in the default browser.
fn open_in_browser(url: &str) -> std::io::Result<()> {
    use std::process::Command;
    // url.dll opens it directly, so cmd never parses the URL.
    #[cfg(windows)]
    let mut cmd = {
        let mut c = Command::new("rundll32");
        c.args(["url.dll,FileProtocolHandler", url]);
        c
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = Command::new("open");
        c.arg(url);
        c
    };
    #[cfg(not(any(windows, target_os = "macos")))]
    let mut cmd = {
        let mut c = Command::new("xdg-open");
        c.arg(url);
        c
    };
    cmd.spawn().map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shows nothing and approves everything.
    struct Quiet;
    impl Ui for Quiet {
        fn show(&self, _: Ev) {}
        fn approve(&self) -> Option<String> {
            None
        }
        fn send_to_agent(&self, _: crate::agent::ToAgent) -> Result<(), String> {
            Ok(())
        }
    }

    /// Against the running servers: cargo test live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_servers() {
        // SAFETY: set before any other thread reads the environment.
        unsafe { std::env::set_var("HARNESS_NO_BROWSER", "1") };
        let s = detect();
        println!("{:?} {:?} {:?} {:?}", s.wiki, s.photon, s.graphhopper, s.map);
        for (tool, args) in [
            ("wiki", json!({"query": "lake champlain"})),
            ("wiki", json!({"title": "Lake Champlain"})),
            ("wiki", json!({"title": "Lake Champlain", "offset": 12000})),
            ("wiki", json!({"title": "Lake Champlainn"})),
            ("wiki", json!({"title": "lake champlain bridge"})),
            ("places", json!({"query": "Burlington, Vermont"})),
            ("places", json!({"near": "44.4759,-73.2121", "tag": "amenity:hospital"})),
            ("places", json!({"near": "Burlington, Vermont", "tag": "amenity:fuel"})),
            ("places", json!({"query": "pizza", "near": "Burlington, Vermont"})),
            ("places", json!({"near": "Lake Placid, NY", "tag": "amenity:hospital", "limit": 3})),
            ("places", json!({"tag": "amenity:fuel"})),
            ("places", json!({"at": "44.4759,-73.2121"})),
            ("route", json!({"from": "Burlington, Vermont", "to": "Montreal, Quebec"})),
            ("route", json!({"from": "44.4759,-73.2121", "to": "Church Street Marketplace, Burlington", "mode": "foot"})),
            ("map", json!({"places": ["Burlington, Vermont", "Montreal, Quebec"], "route": true})),
            ("map", json!({"places": ["Space Needle, Seattle", "Pike Place Market, Seattle"], "title": "Seattle sights"})),
        ] {
            let out = match run(tool, &args, &Quiet) {
                Some(Ok(text)) => text,
                Some(Err(e)) => format!("ERROR {e}"),
                None => "not a tool".into(),
            };
            let shown: String = out.chars().take(900).collect();
            println!("\n=== {tool} {args}\n{shown}");
        }
    }

    #[test]
    fn parses_coordinates() {
        assert_eq!(coords("44.4759, -73.2121"), Some((44.4759, -73.2121)));
        assert_eq!(coords("Burlington, VT"), None);
        assert_eq!(coords("95,10"), None);
    }

    #[test]
    fn distance_and_units() {
        // Montreal to Toronto is about 504 km in a straight line.
        let d = distance_km((45.5017, -73.5673), (43.6532, -79.3832));
        assert!((d - 504.0).abs() < 5.0, "{d}");
        assert_eq!(km_mi(0.25), "250 m (0.2 mi)");
        assert_eq!(km_mi(16.09344), "16.1 km (10.0 mi)");
        assert_eq!(hours_min(5_400_000), "1 h 30 min");
        assert_eq!(hours_min(600_000), "10 min");
    }

    #[test]
    fn describes_a_photon_feature() {
        let f = json!({"geometry": {"coordinates": [-73.2121, 44.4759]}, "properties": {
            "name": "City Hall", "housenumber": "149", "street": "Church Street", "city": "Burlington",
            "state": "Vermont", "country": "United States", "osm_key": "amenity", "osm_value": "townhall"}});
        assert_eq!(describe(&f), "City Hall [amenity:townhall], 149 Church Street, Burlington, Vermont, United States (44.47590,-73.21210)");
    }

    #[test]
    fn reads_xml_tags_and_cuts_end_matter() {
        assert_eq!(tags("<a><name>x &amp; y</name><name>z</name></a>", "name"), ["x & y", "z"]);
        assert_eq!(without_end_matter("Intro\n## History\nOld\n## References\n1. A book"), "Intro\n## History\nOld");
        assert_eq!(without_end_matter("Text\nThis article is issued from Wikipedia. The text is ..."), "Text");
        assert_eq!(encode_path("C++_(language)"), "C%2B%2B_(language)");
    }
}
