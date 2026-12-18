//! The query API readsb calls re-api: one base query (all, circle, box,
//! closest, find_*) narrowed by filters, answered from memory.

use crate::json::{self, View};
use crate::track::{bearing, dist_m, Aircraft, Ms};
use crate::Ctx;

#[derive(Default)]
struct Query {
    /// an aircraft is returned when any of these selects it
    bases: Vec<Base>,
    squawk: Option<u16>,
    callsign_exact: Option<String>,
    callsign_prefix: Option<String>,
    types: Vec<String>,
    db_flags: u32,
    with_pos: bool,
    above: Option<i32>,
    below: Option<i32>,
    jv2: bool,
    bin: bool,
    zstd: bool,
}

enum Base {
    All,
    Circle(f64, f64, f64, bool),
    Box(f64, f64, f64, f64),
    Hex(Vec<u32>),
    Callsign(Vec<String>),
    Reg(Vec<String>),
    Type(Vec<String>),
}

fn nums(v: &str, n: usize) -> Option<Vec<f64>> {
    let f: Vec<f64> = v.split(',').map(|x| x.trim().parse()).collect::<Result<_, _>>().ok()?;
    (f.len() == n).then_some(f)
}

fn list(v: &str) -> Vec<String> {
    v.split(',').map(|s| s.trim().to_ascii_uppercase()).filter(|s| !s.is_empty()).collect()
}

fn parse(q: &str) -> Result<Query, String> {
    let mut out = Query::default();
    for part in q.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = part.split_once('=').unwrap_or((part, ""));
        let v = v.replace("%2C", ",").replace("%2c", ",").replace("%20", " ").replace('+', " ");
        let bad = || format!("invalid value for {k}");
        let base = |b: Base, out: &mut Query| -> Result<(), String> {
            out.bases.push(b);
            Ok(())
        };
        match k {
            "all" => base(Base::All, &mut out)?,
            "all_with_pos" => {
                base(Base::All, &mut out)?;
                out.with_pos = true;
            }
            "circle" | "closest" => {
                let f = nums(&v, 3).ok_or_else(bad)?;
                base(Base::Circle(f[0], f[1], f[2], k == "closest"), &mut out)?;
            }
            "box" => {
                let f = nums(&v, 4).ok_or_else(bad)?;
                base(Base::Box(f[0], f[1], f[2], f[3]), &mut out)?;
            }
            "find_hex" | "hexlist" => {
                let mut hexes = Vec::new();
                for h in v.split(',').filter(|h| !h.is_empty()) {
                    let (h, flag) = match h.strip_prefix('~') {
                        Some(r) => (r, modes::NON_ICAO),
                        None => (h, 0),
                    };
                    hexes.push(u32::from_str_radix(h.trim(), 16).map_err(|_| bad())? | flag);
                }
                base(Base::Hex(hexes), &mut out)?;
            }
            "find_callsign" => base(Base::Callsign(list(&v)), &mut out)?,
            "find_reg" => base(Base::Reg(list(&v)), &mut out)?,
            "find_type" => base(Base::Type(list(&v)), &mut out)?,
            "filter_squawk" => out.squawk = Some(u16::from_str_radix(&v, 16).map_err(|_| bad())?),
            "filter_callsign_exact" => out.callsign_exact = Some(v.to_ascii_uppercase()),
            "filter_callsign_prefix" => out.callsign_prefix = Some(v.to_ascii_uppercase()),
            "filter_type" => out.types = list(&v),
            "filter_mil" => out.db_flags |= 1,
            "filter_pia" => out.db_flags |= 4,
            "filter_ladd" => out.db_flags |= 8,
            "filter_dbFlag" => out.db_flags |= v.parse::<u32>().map_err(|_| bad())?,
            "filter_with_pos" => out.with_pos = true,
            "above_alt_baro" => out.above = Some(v.parse().map_err(|_| bad())?),
            "below_alt_baro" => out.below = Some(v.parse().map_err(|_| bad())?),
            "jv2" => out.jv2 = true,
            "binCraft" => out.bin = true,
            "zstd" => out.zstd = true,
            _ => {}
        }
    }
    if out.bases.is_empty() {
        if out.squawk.is_some() || out.db_flags != 0 || out.callsign_exact.is_some() || out.callsign_prefix.is_some() || !out.types.is_empty() {
            out.bases.push(Base::All);
        } else {
            return Err("no query: use all, circle, closest, box, find_hex, find_callsign, find_reg or find_type".into());
        }
    }
    // closest answers with one aircraft; it does not combine
    if out.bases.len() > 1 && out.bases.iter().any(|b| matches!(b, Base::Circle(_, _, _, true))) {
        return Err("closest cannot be combined with another query".into());
    }
    Ok(out)
}

fn callsign(a: &Aircraft, now: Ms) -> Option<String> {
    a.callsign.get(now).map(|c| String::from_utf8_lossy(&c).trim_end().to_string())
}

/// `?status`: readsb answers it with an empty 200 (a 503 only while it
/// shuts down), for load balancers and health checks.
pub fn is_status(qs: &str) -> bool {
    qs.split('&').any(|p| p == "status" || p.starts_with("status="))
}

/// One aircraft as the API sees it this second.
struct Row {
    addr: u32,
    lat: f64,
    lon: f64,
    /// its position is shown (box, circle, with_pos)
    shown: bool,
    callsign: Option<String>,
    squawk: Option<u16>,
    db: Option<std::sync::Arc<crate::db::Entry>>,
    /// barometric altitude, 0 on the ground
    alt: Option<i32>,
    /// its object in `Snapshot::json`, closing brace included
    json: std::ops::Range<u32>,
}

/// Every listed aircraft rendered once, as readsb's API answers from a
/// copy it takes each second: a query filters the rows and copies bytes,
/// holding no lock on the table (answering from the table itself, `?all`
/// took 39 ms where readsb took 0.9, a box 1.7 ms against 0.03). The
/// same pass makes aircraft.json, which is these objects in this order.
pub struct Snapshot {
    pub now: Ms,
    pub messages: u64,
    rows: Vec<Row>,
    json: Vec<u8>,
    /// the binCraft record of each row, in row order
    bin: Vec<u8>,
    /// rows with a position shown, by latitude: a box or a circle looks at
    /// its band of latitude only (readsb answers a box in 0.01-0.2 ms)
    by_lat: Vec<(f64, u32)>,
}

impl Snapshot {
    pub fn take(ctx: &Ctx, now: Ms) -> Snapshot {
        let view: View = ctx.view(now);
        let window = ctx.cfg.list_window_ms;
        let mut snap = Snapshot { now, messages: ctx.store.messages(), rows: Vec::with_capacity(16_384), json: Vec::with_capacity(8 << 20), bin: Vec::with_capacity(2 << 20), by_lat: Vec::new() };
        let mut s = String::with_capacity(1024);
        for shard in ctx.store.shards() {
            let mut shard = shard.lock();
            for a in shard.map.values_mut() {
                if !json::listed(a, now, window) {
                    continue;
                }
                s.clear();
                json::aircraft(&mut s, a, &view, None);
                let at = snap.json.len() as u32;
                snap.json.extend_from_slice(s.as_bytes());
                crate::bincraft::record(a, now, &mut snap.bin);
                let shown = a.pos_shown(now);
                snap.rows.push(Row {
                    addr: a.addr,
                    lat: a.pos.v.0,
                    lon: a.pos.v.1,
                    shown,
                    callsign: callsign(a, now),
                    squawk: a.squawk.get(now),
                    db: a.db.clone(),
                    alt: if a.on_ground(now) { Some(0) } else { a.alt_baro.get(now) },
                    json: at..snap.json.len() as u32,
                });
            }
        }
        snap.by_lat = snap.rows.iter().enumerate().filter(|(_, r)| r.shown).map(|(i, r)| (r.lat, i as u32)).collect();
        snap.by_lat.sort_by(|a, b| a.0.total_cmp(&b.0));
        snap
    }

    /// Rows whose shown position lies between latitudes `s` and `n`.
    fn band(&self, s: f64, n: f64) -> impl Iterator<Item = usize> + '_ {
        let lo = self.by_lat.partition_point(|x| x.0 < s);
        let hi = self.by_lat.partition_point(|x| x.0 <= n);
        self.by_lat[lo..hi.max(lo)].iter().map(|x| x.1 as usize)
    }

    /// aircraft.json.
    pub fn aircraft_json(&self) -> String {
        let mut o = String::with_capacity(self.json.len() + self.rows.len() * 2 + 128);
        let _ = write!(o, "{{ \"now\" : {:.3},\n  \"messages\" : {},\n  \"aircraft\" : [\n", self.now as f64 / 1000.0, self.messages);
        for (i, r) in self.rows.iter().enumerate() {
            if i > 0 {
                o.push_str(",\n");
            }
            o.push_str(std::str::from_utf8(&self.json[r.json.start as usize..r.json.end as usize]).unwrap_or("{}"));
        }
        o.push_str("\n  ]\n}\n");
        o
    }
}

use std::fmt::Write as _;

/// Whether longitude `x` can lie within `rad` nautical miles of
/// (`lat`, `lon`): the widest a circle reaches east or west on the
/// sphere `dist_m` uses, with a margin, so nothing in the circle is
/// left out before its distance is measured.
fn lon_near(lat: f64, lon: f64, rad: f64, x: f64) -> bool {
    let d = rad * 1852.0 / 6_371_000.0;
    let w = d.sin() / lat.to_radians().cos();
    if !(w < 0.999) || d >= std::f64::consts::FRAC_PI_2 {
        return true;
    }
    let half = w.asin().to_degrees() * 1.01 + 0.01;
    ((x - lon + 540.0).rem_euclid(360.0) - 180.0).abs() <= half
}

fn row_filters(q: &Query, r: &Row) -> bool {
    if q.with_pos && !r.shown {
        return false;
    }
    if q.squawk.is_some() && r.squawk != q.squawk {
        return false;
    }
    if q.db_flags != 0 && r.db.as_ref().map_or(true, |d| d.flags & q.db_flags == 0) {
        return false;
    }
    if !q.types.is_empty() && r.db.as_ref().map_or(true, |d| !q.types.iter().any(|t| *t == d.typ)) {
        return false;
    }
    if q.callsign_exact.is_some() || q.callsign_prefix.is_some() {
        let Some(cs) = &r.callsign else { return false };
        if q.callsign_exact.as_ref().map_or(false, |e| e != cs) {
            return false;
        }
        if q.callsign_prefix.as_ref().map_or(false, |p| !cs.starts_with(p.as_str())) {
            return false;
        }
    }
    if q.above.is_some() || q.below.is_some() {
        let Some(alt) = r.alt else { return false };
        if q.above.map_or(false, |x| alt <= x) || q.below.map_or(false, |x| alt >= x) {
            return false;
        }
    }
    true
}

/// Answer a query string from `snap`. Err is a message for a 400 response.
pub fn query(snap: &Snapshot, ctx: &Ctx, qs: &str) -> Result<(Vec<u8>, &'static str), String> {
    let started = std::time::Instant::now();
    let q = parse(qs)?;
    let now = snap.now;
    // the rows selected, and for a circle the distance and bearing
    let mut items: Vec<(usize, f64, Option<(f64, f64)>)> = Vec::new();
    let only_hex = q.bases.iter().all(|b| matches!(b, Base::Hex(_)));
    if only_hex {
        let mut seen: Vec<u32> = Vec::new();
        for b in &q.bases {
            let Base::Hex(hexes) = b else { continue };
            for h in hexes {
                if seen.contains(h) {
                    continue;
                }
                seen.push(*h);
                if let Some(i) = snap.rows.iter().position(|r| r.addr == *h) {
                    if row_filters(&q, &snap.rows[i]) {
                        items.push((i, 0.0, None));
                    }
                }
            }
        }
    } else {
        // only boxes and circles: their bands of latitude, each row once
        let geo = q.bases.iter().all(|b| matches!(b, Base::Box(..) | Base::Circle(..)));
        let candidates: Vec<usize> = if geo {
            let mut v: Vec<usize> = Vec::new();
            for b in &q.bases {
                match b {
                    Base::Box(s, n, _, _) => v.extend(snap.band(*s, *n)),
                    Base::Circle(lat, _, rad, _) => v.extend(snap.band(lat - rad / 60.0, lat + rad / 60.0)),
                    _ => {}
                }
            }
            if q.bases.len() > 1 {
                v.sort_unstable();
                v.dedup();
            }
            v
        } else {
            (0..snap.rows.len()).collect()
        };
        for i in candidates {
            let r = &snap.rows[i];
            let mut extra = None;
            let mut ok = false;
            for base in &q.bases {
                ok = match base {
                    Base::All => true,
                    Base::Circle(lat, lon, rad, _) => {
                        r.shown && (r.lat - lat).abs() * 60.0 <= *rad && lon_near(*lat, *lon, *rad, r.lon) && {
                            let d = dist_m(*lat, *lon, r.lat, r.lon) / 1852.0;
                            extra = Some((d, bearing(*lat, *lon, r.lat, r.lon)));
                            d <= *rad
                        }
                    }
                    Base::Box(s, n, w, e) => r.shown && r.lat >= *s && r.lat <= *n && if w <= e { r.lon >= *w && r.lon <= *e } else { r.lon >= *w || r.lon <= *e },
                    Base::Hex(l) => l.contains(&r.addr),
                    Base::Callsign(l) => r.callsign.as_ref().map_or(false, |c| l.iter().any(|x| x == c)),
                    Base::Reg(l) => r.db.as_ref().map_or(false, |d| l.iter().any(|x| *x == d.reg)),
                    Base::Type(l) => r.db.as_ref().map_or(false, |d| l.iter().any(|x| *x == d.typ)),
                };
                if ok {
                    break;
                }
            }
            if ok && row_filters(&q, r) {
                items.push((i, extra.map_or(0.0, |e| e.0), extra));
            }
        }
    }
    if let [Base::Circle(_, _, _, closest)] = q.bases[..] {
        items.sort_by(|a, b| a.1.total_cmp(&b.1));
        if closest {
            items.truncate(1);
        }
    }
    let object = |o: &mut Vec<u8>, i: usize, extra: Option<(f64, f64)>| {
        let r = &snap.rows[i];
        let body = &snap.json[r.json.start as usize..r.json.end as usize];
        match extra {
            // the distance and bearing last, as json::aircraft puts them
            Some((dst, dir)) => {
                o.extend_from_slice(&body[..body.len() - 1]);
                let _ = write!(o, ",\"dst\":{dst:.3},\"dir\":{dir:.1}}}");
            }
            None => o.extend_from_slice(body),
        }
    };
    if q.bin {
        let stride = crate::bincraft::STRIDE;
        let with_pos = items.iter().filter(|it| snap.rows[it.0].shown).count() as u32;
        let mut o = Vec::with_capacity((items.len() + 1) * stride);
        crate::bincraft::header(ctx, now, crate::bincraft::WHOLE, with_pos, snap.messages, &mut o);
        for &(i, _, _) in &items {
            o.extend_from_slice(&snap.bin[i * stride..(i + 1) * stride]);
        }
        return Ok(if q.zstd {
            (zstd::bulk::compress(&o, 1).unwrap_or_default(), "application/zstd")
        } else {
            (o, "application/octet-stream")
        });
    }
    let mut o: Vec<u8> = Vec::with_capacity(items.iter().map(|it| (snap.rows[it.0].json.len()) + 40).sum::<usize>() + 128);
    let ptime = started.elapsed().as_secs_f64() * 1000.0;
    use std::io::Write as _;
    if q.jv2 {
        o.extend_from_slice(b"{\"ac\":[");
        for (n, &(i, _, extra)) in items.iter().enumerate() {
            if n > 0 {
                o.push(b',');
            }
            object(&mut o, i, extra);
        }
        let _ = write!(o, "],\"msg\":\"No error\",\"now\":{now},\"total\":{},\"ctime\":{now},\"ptime\":{:.0}}}\n", items.len(), ptime);
    } else {
        let _ = write!(o, "{{\"now\": {:.3}\n,\"aircraft\":[", now as f64 / 1000.0);
        for (n, &(i, _, extra)) in items.iter().enumerate() {
            o.extend_from_slice(if n > 0 { b",\n" } else { b"\n" });
            object(&mut o, i, extra);
        }
        let _ = write!(o, "\n]\n,\"resultCount\": {}\n,\"ptime\": {:.3}\n}}\n", items.len(), ptime);
    }
    // zstd without binCraft is the same JSON, compressed, as readsb sends it
    if q.zstd {
        return Ok((zstd::bulk::compress(&o, 1).unwrap_or_default(), "application/zstd"));
    }
    Ok((o, "application/json"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn lon_near_keeps_every_point_in_the_circle() {
        let mut seed = 7u64;
        let mut rnd = || { seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407); (seed >> 11) as f64 / (1u64 << 53) as f64 };
        for _ in 0..200_000 {
            let (lat, lon, rad) = (rnd() * 178.0 - 89.0, rnd() * 360.0 - 180.0, rnd() * 3000.0);
            let (y, x) = (rnd() * 180.0 - 90.0, rnd() * 360.0 - 180.0);
            if crate::track::dist_m(lat, lon, y, x) / 1852.0 <= rad {
                assert!(super::lon_near(lat, lon, rad, x), "{lat} {lon} {rad} {y} {x}");
            }
        }
    }

    use super::*;

    #[test]
    fn queries_parse() {
        // what tar1090 sends once an aircraft is selected
        let q = parse("binCraft&zstd&box=40.75,43.02,10.33,14.66&find_hex=302025").unwrap();
        assert!(q.bin && q.zstd && q.bases.len() == 2);
        assert!(matches!(&q.bases[1], Base::Hex(h) if h == &vec![0x302025]));
        assert!(parse("circle=41.9,12.5,100&filter_squawk=7700").unwrap().squawk == Some(0x7700));
        assert!(parse("filter_mil").unwrap().bases.len() == 1);
        assert!(parse("").is_err());
        assert!(parse("circle=41.9,12.5").is_err());
        assert!(parse("closest=41.9,12.5,100&find_hex=302025").is_err());
        assert!(matches!(&parse("find_hex=~abc123,4ca2d6").unwrap().bases[0], Base::Hex(h) if h == &vec![0xabc123 | modes::NON_ICAO, 0x4ca2d6]));
        assert!(parse("box=40,42,-75,-72&zstd").unwrap().zstd);
    }

    #[test]
    fn status_query() {
        assert!(is_status("status"));
        assert!(is_status("status&x=1") && is_status("a=b&status="));
        assert!(!is_status("") && !is_status("box=40,42,-75,-72") && !is_status("statusx"));
    }
}
