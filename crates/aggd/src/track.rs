//! The aircraft table: what the network currently knows about each
//! airframe, and the rules by which one decoded message changes it.

use modes::{cpr, AddrType, Cpr, Heading, Msg, Source};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

/// Milliseconds since the Unix epoch.
pub type Ms = u64;

/// A field stays valid this long after its last update.
// (Measured against a running readsb whose file is up to a second old: on
// recorded traffic it still showed a value 60.0 s old 9 times in 10 and
// one 61.0 s old 1 time in 10. Written every 0.1 s, readsb showed an ADS-B
// and a BaseStation position 60.56 s old and not 60.66; on a replay of
// bhs1's input positions 60.4 s old were shown on readsb only: it lets
// them go somewhere in the second after 60 s, half a second on average.)
pub const FIELD_TTL: Ms = 60_500;
/// A lesser source may replace a field once the better one has been
/// silent this long (on readsb: more than 14 s, at most 21 s; three
/// times that for the rarely sent callsign).
pub const LESSER_AFTER: Ms = 15_000;
/// How long an aircraft stays an ADS-B aircraft (its kind of source, the
/// version it stated) after its last extended squitter (from readsb's
/// behaviour in experiments and on recorded traffic).
pub const ES_TTL: Ms = 90_000;
/// A lesser source may replace a position once it is this old.
pub const STALE: Ms = 15_000;
/// An ADS-C report may replace a position from another source once it
/// is this old (five minutes, measured on readsb).
pub const JAERO_AFTER: Ms = 300_000;
/// An aircraft placed by MLAT or ADS-C and also heard directly is shown
/// as that kind for this long after the last such position, then as the
/// Mode S aircraft it is, the position staying (measured on readsb with
/// tools/src_probe.py: 45 s after the last MLAT result, 91 s after an
/// ADS-C report; one heard no other way keeps the kind).
pub const MLAT_TYPE_TTL: Ms = 45_000;
pub const JAERO_TYPE_TTL: Ms = 90_000;
/// The emitter category is shown for 37 minutes after the identification
/// message that stated it. Measured on readsb: it went exactly 2,220 s
/// after the last identification in 4 of 4 histories, whatever else kept
/// the aircraft listed (BaseStation lines every 2 or 5 s, Mode S replies
/// every 20 s, a velocity or position squitter); an identification at
/// 120 s moved that to 2,340 s. On live ghost-fed aircraft, 119 of 120
/// that readsb showed with a category had had a message of their own in
/// the last 45 minutes, and 119 of 120 shown without one had not in 15.
pub const CATEGORY_TTL: Ms = 2_220_000;
/// Even and odd position messages pair up within a window that depends
/// on how far the aircraft can have gone. Measured on readsb with pairs
/// a set time apart: half a minute for an aircraft whose ground speed
/// was heard in the last 20 s (30 s yes, 30.5 no), less above 318 kt so
/// that it covers about 2.65 nautical miles (440 kt: 20 s yes, 21 no;
/// 600 kt: 14 yes, 16 no; 900 kt: 10.5 yes, 12 no), and ten seconds when
/// no recent speed is known (10 s yes, 10.5 no).
const PAIR_AIRBORNE_MAX: Ms = 30_200;
const PAIR_AIRBORNE_BLIND: Ms = 10_200;
const PAIR_SPEED_FRESH: Ms = 20_500;
const PAIR_REACH_NM: f64 = 2.65;
fn pair_airborne(a: &Aircraft, now: Ms) -> Ms {
    match a.gs.get(now) {
        Some(gs) if now.saturating_sub(a.gs.t) <= PAIR_SPEED_FRESH => {
            if gs as f64 * (PAIR_AIRBORNE_MAX as f64) <= PAIR_REACH_NM * 3_600_000.0 {
                PAIR_AIRBORNE_MAX
            } else {
                (PAIR_REACH_NM * 3_600_000.0 / gs as f64) as Ms
            }
        }
        _ => PAIR_AIRBORNE_BLIND,
    }
}
const PAIR_SURFACE: Ms = 25_000;

#[derive(Clone, Copy, Default)]
pub struct F<T> {
    pub v: T,
    pub t: Ms,
    pub src: Source,
    /// a field sent rarely, kept three times as long
    pub long: bool,
}

impl<T: Copy> F<T> {
    #[inline]
    pub fn valid(&self, now: Ms) -> bool {
        self.src != Source::Invalid && now.saturating_sub(self.t) <= self.ttl()
    }
    #[inline]
    fn ttl(&self) -> Ms {
        match self.src {
            Source::Jaero => JAERO_TTL.load(std::sync::atomic::Ordering::Relaxed),
            _ if self.long => 3 * FIELD_TTL,
            _ => FIELD_TTL,
        }
    }
    #[inline]
    pub fn get(&self, now: Ms) -> Option<T> {
        self.valid(now).then_some(self.v)
    }
    /// Take `v` unless a better source set the field in the last
    /// half minute (or it has expired sooner).
    #[inline]
    pub fn accept(&mut self, v: T, src: Source, now: Ms) -> bool {
        let wait = if self.long { 3 * LESSER_AFTER } else { LESSER_AFTER };
        if src < self.src && now.saturating_sub(self.t) < wait.min(self.ttl()) {
            return false;
        }
        self.v = v;
        self.t = now;
        self.src = src;
        true
    }
    /// Take `v` unless a better source set the field within `stale`.
    #[inline]
    pub fn accept_after(&mut self, v: T, src: Source, now: Ms, stale: Ms) -> bool {
        if src < self.src && now.saturating_sub(self.t) < stale {
            return false;
        }
        self.v = v;
        self.t = now;
        self.src = src;
        true
    }
    #[inline]
    pub fn age_s(&self, now: Ms) -> f64 {
        now.saturating_sub(self.t) as f64 / 1000.0
    }
}

/// How long a JAERO (ADS-C) datum stays on the map; set from the command line.
pub static JAERO_TTL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(33 * 60_000);

/// How reliable a position must be to be put out (`--json-reliable`);
/// set from the command line.
pub static JSON_RELIABLE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(1);

#[derive(Clone, Copy, Default)]
struct CprSlot {
    c: Option<Cpr>,
    t: Ms,
}

/// Receivers whose position message pairs are kept per aircraft.
const CPR_ROWS: usize = 3;

/// Frames remembered per aircraft for duplicate detection, and for how
/// long (ms). A transponder repeats an unchanged message at most twice
/// a second, so within the window equal bytes are the same transmission
/// heard by another receiver, or one that changes nothing.
const RECENT: usize = 12;
const DUP_WINDOW: u32 = 400;
/// How long a contradicting position waits for a second receiver to
/// relay the same message before its only witness is held responsible
/// (ms): longer than any feeder's path to us.
const BLAME_AFTER: u32 = 2500;
/// A receiver counts towards an aircraft's receiver count this long (ms).
const RX_WINDOW: u32 = 5000;


/// Message classes for the reduced output stream.
pub const KINDS: usize = 12;

pub struct Aircraft {
    pub addr: u32,
    pub addr_type: AddrType,
    pub addr_type_t: Ms,
    pub seen: Ms,
    /// When a message that carries its own checksum was last heard (an
    /// all-call reply or an extended squitter), or one from another kind
    /// of feed. Replies addressed by parity alone lean on it.
    pub checked: Ms,
    pub messages: u32,
    sig: [f32; 8],
    sig_i: u8,
    pub callsign: F<[u8; 8]>,
    pub alt_baro: F<i32>,
    /// an altitude from a surveillance reply, waiting to be confirmed
    alt_candidate: (i32, Ms),
    pub alt_geom: F<i32>,
    pub geom_delta: F<i32>,
    pub gs: F<f32>,
    pub ias: F<u16>,
    pub tas: F<u16>,
    pub mach: F<f32>,
    pub track: F<f32>,
    pub track_rate: F<f32>,
    pub roll: F<f32>,
    pub mag_heading: F<f32>,
    pub true_heading: F<f32>,
    pub baro_rate: F<i32>,
    pub geom_rate: F<i32>,
    pub squawk: F<u16>,
    /// a squawk heard once; it counts when heard again
    squawk_tentative: u16,
    /// callsign last sent on the BaseStation output
    pub sbs_callsign: [u8; 8],
    pub emergency: F<u8>,
    pub category: u8,
    /// when an identification message last stated the category
    pub category_t: Ms,
    pub ground: F<bool>,
    pub nav_qnh: F<f32>,
    pub nav_alt_mcp: F<u32>,
    pub nav_alt_fms: F<u32>,
    pub nav_heading: F<f32>,
    pub nav_modes: F<u8>,
    pub alert: F<bool>,
    pub spi: F<bool>,
    pub version: i8,
    /// the version stated through a rebroadcast (ADS-R) and through TIS-B
    pub adsr_version: i8,
    pub tisb_version: i8,
    pub nic_a: bool,
    /// when a status message last stated NIC supplement-A
    pub nic_a_t: Ms,
    pub nic_c: bool,
    pub hrd_magnetic: bool,
    pub track_not_heading: bool,
    pub nic_baro: F<bool>,
    pub nac_p: F<u8>,
    pub nac_v: F<u8>,
    pub sil: F<u8>,
    /// 0 unknown, 1 per hour, 2 per sample; 255 never stated
    pub sil_type: u8,
    /// when an extended squitter was last heard from it
    pub es_seen: Ms,
    /// when one of its own transmissions last came in through a receiver
    /// (as opposed to a position solved elsewhere: MLAT, ADS-C)
    pub direct: Ms,
    /// when it was first heard
    pub created: Ms,
    /// a BaseStation feed (sbs_in) has described it
    pub sbs_fed: bool,
    /// its own squitters currently count it as an ADS-B aircraft: set by a
    /// decoded position, cleared by a squitter that finds none current
    pub adsb_pos: Ms,
    /// When the version was last set.
    pub ver_t: Ms,
    /// The last position of its own that came while its stated accuracy was
    /// good (readsb's gpsOkBefore, gpsOkLat and gpsOkLon; 0: none), and
    /// how many messages since have said the accuracy or the position is
    /// gone (see gps_bad)
    pub gps_ok: Ms,
    pub gps_ok_at: (f64, f64),
    pub gps_bad: u8,
    pub gva: F<u8>,
    pub sda: F<u8>,
    pub pos: F<(f64, f64)>,
    pub nic: u8,
    pub rc: u32,
    /// receiver that supplied the current position
    pub pos_rx: u64,
    pub pos_surface: bool,
    pos_bad: u8,
    /// messages from elsewhere that more receivers relayed than stand
    /// behind the track
    outvoted: u8,
    /// position fixes from an even and an odd message that fitted the
    /// track, since it began: after a few the track is established. A fix
    /// whose older half is the one the last counted fix was paired with
    /// adds nothing (see `glob_half`).
    pos_globals: u8,
    /// the older half (`words`) of the last fix counted in `pos_globals`,
    /// `NO_HALF` if none. Fixes in a row normally pair alternately with
    /// an even and an odd; one bad message paired with each of the next
    /// several of the other kind gives fixes that agree only because they
    /// share it.
    glob_half: u64,
    /// the track was dropped for messages from elsewhere: the next fix
    /// needs a second to agree before it places the aircraft
    restarted: bool,
    /// How far the position can be believed (`--json-reliable`): one
    /// for a first fix, raised by a fix that fits it some seconds after
    /// the last that raised it, back to one by a fix from somewhere else.
    pub rel: u8,
    /// when `rel` was last set
    rel_t: Ms,
    /// when an even and an odd message were last heard: decoded, or
    /// said again unchanged to the receiver that gave the position
    heard: [u32; 2],
    /// when the position was last backed by a second receiver hearing
    /// the same transmission
    pub pos_confirmed: Ms,
    /// a position message that contradicted a confirmed track, heard so
    /// far from one receiver only: (receiver, frame key, time)
    suspect: Option<Suspect>,
    /// receivers already found at fault, not yet reported
    blame_due: ([u64; 4], u8),
    /// a decoded position that a place solved elsewhere could not have
    /// led to, waiting for another of the aircraft's messages to agree:
    /// (lat, lon, time, frame key, the other half's `words` if it came
    /// from a pair, else `NO_HALF`)
    far: Option<(f64, f64, Ms, u64, u64)>,
    /// how many decodes in a row, each from messages of its own, have
    /// agreed with `far`, and whether one of them read alone landed near
    /// the solved place (see `ZONED_FAR_FIXES`)
    far_n: u8,
    far_zoned: bool,
    /// the position is one message read alone against a place solved
    /// elsewhere (or against such a reading): it rests on that place, and
    /// far pairs are held against it as against the place itself
    pos_on_feed: bool,
    /// the aircraft's own pairs that place it far from the track, agreeing
    /// with each other, while no pair has fitted the track: (lat, lon,
    /// first, last, frame key). See `CONTRA_HOLD`.
    contra: Option<(f64, f64, Ms, Ms, u64)>,
    /// the message in hand came over a link the operator trusts
    /// (`--net-trusted`); set by the caller before each message
    pub by_trusted: bool,
    /// when a trusted link last supplied or confirmed the track's
    /// position (0: never)
    anchor: u32,
    /// the current position was supplied by a trusted link
    pos_trusted: bool,
    /// receivers that supplied or confirmed the current track's
    /// positions lately: (receiver, time)
    pos_wit: [(u64, u32); 6],
    cpr: [RxCpr; CPR_ROWS],
    /// frames accepted in the last moments: (content key, time, was a position)
    recent: [(u64, u32, bool); RECENT],
    recent_n: u8,
    recent_cpr: [u64; 6],
    recent_i: u8,
    /// last forward per message class on the reduced stream
    pub reduce_last: [Ms; KINDS],
    /// the content key of the last frame of each class passed on (see
    /// net::reduce_pass); the BaseStation output follows the same decisions
    pub reduce_key: [u64; KINDS],
    pub json_port_last: Ms,
    /// receivers that heard this aircraft lately: (receiver, time)
    rx_recent: [(u64, u32); 8],
    /// the receiver that heard it last
    pub last_rx: u64,
    /// course over ground worked out from successive positions, for
    /// aircraft that do not report a track
    pub calc_track: F<f32>,
    /// wind (direction from, speed kt) and temperatures (outside, total
    /// °C), worked out when the inputs were all fresh at once
    pub wind: F<(f32, f32)>,
    /// The barometric altitude the wind was worked out at.
    pub wind_alt: Option<i32>,
    pub temps: F<(f32, f32)>,
    /// last ACAS resolution advisory: (time, the 56-bit report)
    pub acas_ra: Option<(Ms, [u8; 7])>,
    /// consecutive surface position messages
    surface_run: u8,
    /// what the heat map last recorded of its callsign and squawk
    pub heat_tag: u64,
    /// message rate estimate for the binary output
    pub rate: f32,
    pub rate_n: u32,
    pub rate_t: Ms,
    pub db: Option<std::sync::Arc<crate::db::Entry>>,
    pub db_checked: bool,
    pub trace: crate::trace::Trace,
    /// the position heard last, whether or not the trace kept it
    pub trace_prev: Option<crate::trace::Packed>,
    /// until when the trace keeps a point every second
    pub trace_dense_until: Ms,
    /// trace points since the last that said what else was known
    pub trace_plain: u8,
    /// its newest positions, while it is low enough to be landing
    pub trace_ring: Option<Box<crate::trace::Ring>>,
    /// Where the aircraft was before it was forgotten: nothing shown,
    /// only a rough place for surface messages to be read against.
    pub last_place: Option<(f64, f64)>,
}

impl Aircraft {
    /// A position an hour old is no longer shown at all: over 50 minutes
    /// of watching, the oldest lastPosition readsb gave was 3655 s, on
    /// restarted and continuous records alike.
    pub fn fade_position(&mut self, now: Ms) {
        if self.pos.src != Source::Invalid && now.saturating_sub(self.pos.t) > LAST_POSITION_KEPT && self.pos.src != Source::Jaero {
            self.last_place = Some(self.pos.v);
            self.pos.src = Source::Invalid;
        }
    }

    pub fn new(addr: u32, now: Ms) -> Self {
        Aircraft {
            addr,
            addr_type: AddrType::Unknown,
            addr_type_t: 0,
            seen: now,
            checked: now,
            messages: 0,
            sig: [0.0; 8],
            sig_i: 0,
            // the identification message comes every five seconds at best,
            // and far less often through a rate-limited feed
            callsign: F { long: true, ..F::default() },
            alt_baro: F::default(),
            alt_candidate: (0, 0),
            alt_geom: F::default(),
            geom_delta: F::default(),
            gs: F::default(),
            ias: F::default(),
            tas: F::default(),
            mach: F::default(),
            track: F::default(),
            track_rate: F::default(),
            roll: F::default(),
            mag_heading: F::default(),
            true_heading: F::default(),
            baro_rate: F::default(),
            geom_rate: F::default(),
            squawk: F::default(),
            squawk_tentative: u16::MAX,
            sbs_callsign: [0; 8],
            emergency: F::default(),
            category: 0,
            category_t: 0,
            ground: F::default(),
            nav_qnh: F::default(),
            nav_alt_mcp: F::default(),
            nav_alt_fms: F::default(),
            nav_heading: F::default(),
            nav_modes: F::default(),
            alert: F::default(),
            spi: F::default(),
            version: -1,
            adsr_version: -1,
            tisb_version: -1,
            nic_a: false,
            nic_a_t: 0,
            nic_c: false,
            hrd_magnetic: false,
            track_not_heading: true,
            nic_baro: F::default(),
            nac_p: F::default(),
            nac_v: F::default(),
            sil: F::default(),
            sil_type: 255,
            es_seen: 0,
            direct: 0,
            created: now,
            sbs_fed: false,
            adsb_pos: 0,
            ver_t: 0,
            gps_ok: 0,
            gps_ok_at: (0.0, 0.0),
            gps_bad: 0,
            gva: F::default(),
            sda: F::default(),
            pos: F::default(),
            nic: 0,
            rc: 0,
            pos_rx: 0,
            pos_surface: false,
            pos_bad: 0,
            outvoted: 0,
            pos_globals: 0,
            glob_half: NO_HALF,
            restarted: false,
            rel: 0,
            rel_t: 0,
            heard: [0; 2],
            pos_confirmed: 0,
            suspect: None,
            blame_due: ([0; 4], 0),
            far: None,
            far_n: 0,
            far_zoned: false,
            pos_on_feed: false,
            contra: None,
            by_trusted: false,
            anchor: 0,
            pos_trusted: false,
            pos_wit: [(0, 0); 6],
            cpr: [RxCpr::default(); CPR_ROWS],
            recent: [(0, 0, false); RECENT],
            recent_n: 0,
            recent_cpr: [u64::MAX; 6],
            recent_i: 0,
            reduce_last: [0; KINDS],
            reduce_key: [0; KINDS],
            json_port_last: 0,
            rx_recent: [(0, 0); 8],
            last_rx: 0,
            calc_track: F::default(),
            wind: F::default(),
            wind_alt: None,
            temps: F::default(),
            acas_ra: None,
            surface_run: 0,
            heat_tag: 0,
            rate: 0.0,
            rate_n: 0,
            rate_t: now,
            db: None,
            db_checked: false,
            trace: crate::trace::Trace::default(),
            trace_prev: None,
            trace_dense_until: now + crate::trace::DENSE_MS,
            trace_plain: 0,
            trace_ring: None,
            last_place: None,
        }
    }

    /// Whether this exact frame was accepted from another receiver
    /// within the window. Then nothing in it is news: the aircraft was
    /// heard again, and that is all. Some(position): it is a duplicate,
    /// and whether the original was a position message.
    #[inline]
    pub fn duplicate(&mut self, key: u64, signal: u8, now: Ms, rx: u64, checked: bool) -> Option<bool> {
        let t = now as u32;
        for e in &self.recent {
            if e.0 == key && t.wrapping_sub(e.1) < DUP_WINDOW {
                let pos = e.2;
                self.seen = now;
                self.direct = now;
                if checked {
                    self.checked = now;
                }
                self.messages = self.messages.wrapping_add(1);
                self.signal(signal);
                self.heard_by(rx, now);
                return Some(pos);
            }
        }
        None
    }

    /// A second receiver heard the position message the current
    /// position came from.
    #[inline]
    pub fn confirm_position(&mut self, rx: u64, now: Ms) {
        if rx != self.pos_rx {
            self.pos_confirmed = now;
        }
        if self.by_trusted {
            self.anchor = (now as u32).max(1);
        }
        self.witness(rx, now);
    }

    /// A trusted link stood behind the track in the last half minute.
    /// While it does, no number of other receivers moves the aircraft:
    /// agreement among strangers is the one thing a group of them can
    /// forge, and the operator's own receivers are the one thing they
    /// cannot. Only a trusted link's own contradiction lifts it.
    pub fn anchored(&self, now: Ms) -> bool {
        self.anchor != 0 && (now as u32).wrapping_sub(self.anchor) < ANCHOR_HOLD
    }

    /// Note that `rx` stands behind the current track.
    fn witness(&mut self, rx: u64, now: Ms) {
        let t = now as u32;
        let mut oldest = 0;
        for i in 0..self.pos_wit.len() {
            if self.pos_wit[i].0 == rx {
                self.pos_wit[i].1 = t;
                return;
            }
            if t.wrapping_sub(self.pos_wit[i].1) > t.wrapping_sub(self.pos_wit[oldest].1) {
                oldest = i;
            }
        }
        self.pos_wit[oldest] = (rx, t);
    }

    /// How many receivers have stood behind the current track in the
    /// last ten seconds.
    fn witnesses(&self, now: Ms) -> u8 {
        let t = now as u32;
        self.pos_wit.iter().filter(|w| w.0 != 0 && t.wrapping_sub(w.1) < 10_000).count() as u8
    }

    /// A few fixes in a row have fitted the track.
    fn established(&self) -> bool {
        self.pos_globals >= ESTABLISHED
    }

    /// A message from where the aircraft cannot be was really sent (a
    /// second receiver heard it, or the track has no one's backing).
    /// While the track's own messages keep coming it counts for nothing:
    /// two aircraft under one address, a replayed recording, a decode
    /// from halves that do not belong together. Measured on readsb with
    /// two aircraft under one address, 60 to 9,000 km apart: the first
    /// stays for as long as it is heard, through ten seconds of the
    /// other alone; when it stops, the second is shown 8 to 45 s later,
    /// sooner the more often it is heard (about seven seconds and
    /// seventeen messages). So here: once the track has been quiet for
    /// `QUIET`, `START_OVER` such messages drop it, and the aircraft is
    /// placed anew.
    fn refused(&mut self, now: Ms) {
        let held = self.established() || (self.pos_confirmed != 0 && now.saturating_sub(self.pos_confirmed) < 30_000);
        if held && now.saturating_sub(self.pos.t.max(self.pos_confirmed)) < QUIET {
            return;
        }
        self.pos_bad += 1;
        if self.pos_bad >= if held { START_OVER } else { 5 } {
            self.start_over();
        }
    }

    /// The track is no longer believed. It is shown until a new place
    /// is found (as readsb goes from one straight to the other), and is
    /// still the rough place surface messages are read against: better
    /// than where the aircraft last went quiet, which may be the far end
    /// of the flight it has just made. Where it last stood is kept
    /// against a fix that never became a track, though: that may be
    /// another aircraft under the same address.
    fn start_over(&mut self) {
        self.pos_bad = 0;
        self.outvoted = 0;
        if self.established() || self.last_place.is_none() {
            self.last_place = Some(self.pos.v);
        }
        self.pos_confirmed = 0;
        self.pos_globals = 0;
        self.glob_half = NO_HALF;
        self.restarted = true;
        self.far = None;
        self.far_n = 0;
        self.far_zoned = false;
        self.pos_on_feed = false;
        self.contra = None;
        self.suspect = None;
        self.cpr = [RxCpr::default(); CPR_ROWS];
    }

    /// Another receiver heard the suspect message too: the aircraft
    /// really sent it, or these receivers err together. Against a
    /// position no second receiver confirmed and no run of fixes
    /// established, it wins at once. Against any other it wins only when
    /// more receivers relay it than stand behind the track, after a few
    /// such messages: the many are believed over the few. Equal numbers
    /// are two aircraft under one address, and the first is kept (see
    /// `refused`).
    #[inline]
    pub fn corroborate_suspect(&mut self, key: u64, rx: u64, now: Ms) -> bool {
        let Some(mut s) = self.suspect else { return false };
        if !self.by_trusted && self.anchored(now) {
            return false;
        }
        if s.key != key || s.wit[..s.n as usize].contains(&rx) {
            return false;
        }
        if (s.n as usize) < s.wit.len() {
            s.wit[s.n as usize] = rx;
            s.n += 1;
        }
        if s.strong || self.established() {
            // the aircraft, or one under the same address, did send it
            if s.n == 2 {
                self.refused(now);
            }
            if s.n < 2 || s.n <= self.witnesses(now) {
                self.suspect = Some(s);
                return false;
            }
            self.suspect = None;
            self.outvoted += 1;
            if self.outvoted < 3 {
                return false;
            }
        }
        self.suspect = None;
        if !s.global {
            // read against the very place it contradicts, it says only
            // that the aircraft is not there
            self.start_over();
            return false;
        }
        adopt(self, s.lat, s.lon, &s.cpr, s.src, now, s.rx, false);
        self.pos_globals = 1;
        self.glob_half = NO_HALF;
        self.pos_confirmed = now;
        self.pos_wit = [(0, 0); 6];
        for w in &s.wit[..s.n as usize] {
            self.witness(*w, now);
        }
        true
    }

    /// The receivers to hold responsible for a position that
    /// contradicted a confirmed one and that too few others heard, once
    /// the time for others to hear it has passed.
    #[inline]
    pub fn take_blame(&mut self, now: Ms) -> ([u64; 4], u8) {
        if self.blame_due.1 > 0 {
            return std::mem::replace(&mut self.blame_due, ([0; 4], 0));
        }
        match self.suspect {
            Some(s) if (now as u32).wrapping_sub(s.t) > BLAME_AFTER => {
                self.suspect = None;
                // heard by two or more and not plainly outnumbered: an
                // aircraft sent it, and no receiver is at fault
                if s.strong && (s.n < 2 || s.n as u16 * 2 <= self.witnesses(now) as u16) {
                    (s.wit, s.n)
                } else {
                    ([0; 4], 0)
                }
            }
            _ => ([0; 4], 0),
        }
    }

    /// Remember an accepted frame for `duplicate`.
    #[inline]
    pub fn remember(&mut self, key: u64, now: Ms, position: bool) {
        self.recent[self.recent_n as usize % RECENT] = (key, now as u32, position);
        self.recent_n = self.recent_n.wrapping_add(1);
    }

    /// Note that `rx` heard the aircraft now.
    #[inline]
    pub fn heard_by(&mut self, rx: u64, now: Ms) {
        self.last_rx = rx;
        let t = now as u32;
        let mut oldest = 0;
        for i in 0..self.rx_recent.len() {
            if self.rx_recent[i].0 == rx {
                self.rx_recent[i].1 = t;
                return;
            }
            if t.wrapping_sub(self.rx_recent[i].1) > t.wrapping_sub(self.rx_recent[oldest].1) {
                oldest = i;
            }
        }
        self.rx_recent[oldest] = (rx, t);
    }

    /// How many receivers heard the aircraft in the last few seconds.
    pub fn receiver_count(&self, now: Ms) -> u8 {
        let t = now as u32;
        self.rx_recent.iter().filter(|e| e.0 != 0 && t.wrapping_sub(e.1) < RX_WINDOW).count().max(1) as u8
    }

    /// Signal level in dBFS: the mean power of the last eight messages.
    /// With fewer than four heard there is none to speak of (readsb
    /// reports its floor, -49.5, until the fourth).
    pub fn rssi(&self) -> f32 {
        let n = self.messages.min(8) as f32;
        let mean = if self.messages < 4 { 0.0 } else { self.sig.iter().sum::<f32>() / n };
        10.0 * (mean + 1.125e-5).log10()
    }

    pub fn signal(&mut self, s: u8) {
        let l = s as f32 / 255.0;
        self.sig[self.sig_i as usize & 7] = l * l;
        self.sig_i = self.sig_i.wrapping_add(1);
    }

    /// On the ground, as last reported. The air/ground state outlives
    /// the other fields: an aircraft parked at the edge of coverage is
    /// still on the ground while it is listed.
    pub fn on_ground(&self, now: Ms) -> bool {
        self.ground.src != Source::Invalid && self.ground.v && now.saturating_sub(self.ground.t) <= 3 * FIELD_TTL
    }

    /// True heading: as reported, or the magnetic heading corrected for
    /// the declination where the aircraft is. With the time it is from.
    pub fn true_heading_at(&self, now: Ms) -> Option<(f32, Ms)> {
        if let Some(h) = self.true_heading.get(now) {
            return Some((h, self.true_heading.t));
        }
        None
    }

    /// The wind, while it still describes where the aircraft is. Watched
    /// on readsb over recorded traffic: a wind reading goes after a
    /// minute, or as soon as the aircraft is 500 ft above or below where
    /// it was taken (of 272 readings that went, every one short of a
    /// minute had moved 450 ft or more; those that lasted the minute had
    /// not moved).
    pub fn wind_now(&self, now: Ms) -> Option<(f32, f32)> {
        let w = self.wind.get(now)?;
        if now.saturating_sub(self.wind.t) > 60_000 {
            return None;
        }
        if let (Some(then), Some(alt)) = (self.wind_alt, self.alt_baro.get(now)) {
            if (alt - then).abs() >= 500 {
                return None;
            }
        }
        Some(w)
    }

    /// The emitter category to show, if any: until `CATEGORY_TTL` after
    /// the identification message that stated it.
    pub fn category_shown(&self, now: Ms) -> Option<u8> {
        (self.category != 0 && now.saturating_sub(self.category_t) <= CATEGORY_TTL).then_some(self.category)
    }

    /// NIC supplement-A, while the status message that stated it is
    /// current. Measured on readsb: position messages every second whose
    /// integrity depends on it (type 11 with supplement-B, version 2)
    /// read as nic 9 / rc 75 until 60 s after the last status message
    /// and as 8 / 186 from 61 s, the version still shown (on two runs).
    pub fn nic_a_now(&self, now: Ms) -> bool {
        self.nic_a && now.saturating_sub(self.nic_a_t) <= FIELD_TTL
    }

    /// The ADS-B version to show, if any.
    pub fn version_shown(&self, now: Ms) -> Option<i8> {
        if self.version < 0 {
            return None;
        }
        // a device that is not a transponder is shown its version while its squitters last
        let own = matches!(self.addr_type, AddrType::AdsbIcao | AddrType::ModeS | AddrType::Other) || self.addr_type_t == 0;
        (own || now.saturating_sub(self.es_seen) <= ES_TTL).then_some(self.version)
    }

    /// Whether the position still counts as current.
    pub fn pos_valid(&self, now: Ms) -> bool {
        self.pos.valid(now)
    }

    /// Whether the position is put out: current, and believed as far as
    /// `--json-reliable` asks. Decoding goes on from one that is not.
    #[inline]
    pub fn pos_shown(&self, now: Ms) -> bool {
        self.pos.valid(now) && self.pos_reliable()
    }

    /// Whether the even (0) or odd (1) message was heard since the fix
    /// that last raised the position's reliability.
    #[inline]
    fn heard_since_belief(&self, half: usize) -> bool {
        (self.heard[half].wrapping_sub(self.rel_t as u32) as i32) > 0
    }

    /// Whether the position, current or not, had become reliable enough
    /// to be put out.
    /// A MLAT result is shown at once (readsb shows the first, alone, and
    /// a MLAT step it takes), as is an ADS-C report.
    #[inline]
    pub fn pos_reliable(&self) -> bool {
        self.rel as i32 >= JSON_RELIABLE.load(std::sync::atomic::Ordering::Relaxed) || (self.rel > 0 && matches!(self.pos.src, Source::Mlat | Source::Jaero))
    }
}

/// What one message did, for the outputs downstream.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Pos {
    None,
    /// A position message already heard from another receiver.
    Duplicate,
    New,
}

pub struct Applied {
    pub pos: Pos,
    pub lat: f64,
    pub lon: f64,
}

/// Great-circle distance in metres.
pub fn dist_m(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let (p1, p2) = (lat1.to_radians(), lat2.to_radians());
    let dp = p2 - p1;
    let dl = (lon2 - lon1).to_radians();
    let a = (dp / 2.0).sin().powi(2) + p1.cos() * p2.cos() * (dl / 2.0).sin().powi(2);
    2.0 * 6_371_000.0 * a.sqrt().atan2((1.0 - a).sqrt())
}

/// Initial bearing in degrees from point 1 to point 2.
pub fn bearing(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let (p1, p2) = (lat1.to_radians(), lat2.to_radians());
    let dl = (lon2 - lon1).to_radians();
    let y = dl.sin() * p2.cos();
    let x = p1.cos() * p2.sin() - p1.sin() * p2.cos() * dl.cos();
    y.atan2(x).to_degrees().rem_euclid(360.0)
}

/// Apply one decoded Mode S message. `rx_ref`: the receiver's rough
/// location when it is known, the last resort for surface positions.
pub fn apply(a: &mut Aircraft, m: &Msg, signal: u8, now: Ms, rx: u64, rx_ref: Option<(f64, f64)>, key: u64) -> Applied {
    silence_forgets_version(a, now);
    a.seen = now;
    a.direct = now;
    if matches!(m.df, 11 | 17 | 18) {
        a.checked = now;
    }
    a.messages = a.messages.wrapping_add(1);
    a.signal(signal);
    a.heard_by(rx, now);
    let src = m.source;
    if let Some(b) = m.acas_ra {
        a.acas_ra = Some((now, b));
    }
    // One surface message does not put an airborne aircraft on the
    // ground; the second in a row does.
    let surface = m.cpr.map_or(false, |c| c.surface);
    if surface {
        a.surface_run = a.surface_run.saturating_add(1);
    } else if m.cpr.is_some() {
        a.surface_run = 0;
    }
    let lone_surface = surface && a.surface_run < 2 && !(a.ground.v && a.ground.src != Source::Invalid);
    if m.df == 18 {
        // a rebroadcast or a non-transponder device is what it is from
        // its first message; a transponder's own squitters count once
        // they have given a position
        if let Some(t) = m.addr_type {
            // But a rebroadcast (TIS-B, ADS-R) of an aircraft whose own
            // position is current leaves it what it is: its own position
            // decides, as below, or 90 s without one. Measured on readsb,
            // its own squitters every second with rebroadcast positions or
            // velocities every second beside them: adsb_icao and its
            // version throughout; when its own stopped, tisb_icao or
            // adsr_icao once a rebroadcast position was taken (15 s on),
            // and with rebroadcast velocities alone tisb_icao 91 s on, the
            // version gone, as any message finds it then.
            let own = a.addr_type == AddrType::AdsbIcao && a.adsb_pos != 0;
            let rebroadcast = matches!(m.source, Source::Tisb | Source::Adsr);
            if !(rebroadcast && own && now.saturating_sub(a.adsb_pos) <= ES_TTL) {
                if rebroadcast && own {
                    a.version = -1;
                }
                a.addr_type = t;
                a.addr_type_t = now;
            }
        }
    }
    if matches!(m.df, 17 | 18) {
        a.es_seen = now;
    }
    if m.df == 17 && m.tc == 0 && m.cpr.is_none() {
        gps_stated(a, false, now);
    }
    // An ADS-B aircraft is one whose own squitters place it, and it has a
    // 45 s clock, started when its version was set. Probed on readsb with
    // some fifty short histories (`tools/version_probe.py`); nothing
    // lapses by the clock alone, only when a message arrives:
    // - any message 90 s after the last own position finds it a plain
    //   Mode S target again, its version forgotten;
    // - a squitter that finds the clock run out restarts it if the
    //   position is still current, and otherwise does the same as above;
    // - on an aircraft that is not an ADS-B one, any message that finds
    //   the clock run out forgets the version.
    if m.df != 18 {
        let ran_out = now.saturating_sub(a.ver_t) > VERSION_HOLD;
        if a.addr_type == AddrType::AdsbIcao && a.adsb_pos != 0 {
            let pos_age = now.saturating_sub(a.adsb_pos);
            if pos_age > ES_TTL || (m.df == 17 && ran_out && pos_age > FIELD_TTL) {
                a.addr_type = AddrType::ModeS;
                a.version = -1;
            } else if m.df == 17 && ran_out {
                a.ver_t = now;
            }
        } else if a.version >= 0 && ran_out && a.addr_type != AddrType::Other {
            // (not one a BaseStation feed places: beside readsb its
            // version was still shown 130 s after its last squitter,
            // and never blinked while they went on;
            // tools/sbs_src_probe.py)
            a.version = -1;
        }
    }
    if m.df == 17 {
        own_version(a, m.op.version, now);
    } else if a.version < 0 && matches!(m.addr_type, Some(AddrType::AdsbOther | AddrType::Unknown)) {
        a.version = 0;
        a.ver_t = now;
    }
    if let Some(g) = m.ground {
        // "Airborne" from a capability field does not outweigh surface
        // position messages still arriving; leaving the ground shows as
        // an airborne position message.
        let surface_recent = a.pos_surface && now.saturating_sub(a.pos.t) < 30_000;
        if !lone_surface && (g || m.cpr.is_some() || !(surface_recent && a.ground.v)) {
            a.ground.accept(g, src, now);
        }
    }
    if let Some(v) = m.alt_baro {
        if src >= Source::ModeSChecked {
            a.alt_baro.accept(v, src, now);
        } else {
            surveillance_altitude(a, v, src, now);
        }
    }
    // An air-to-air reply's altitude counts like a surveillance reply's
    // (probed: one alone is not shown, the second matching one is).
    if let Some(v) = m.acas_alt {
        surveillance_altitude(a, v, src, now);
    }
    if let Some(d) = m.geom_delta {
        a.geom_delta.accept(d, src, now);
    }
    if let Some(v) = m.alt_geom {
        a.alt_geom.accept(v, src, now);
    } else if m.geom_delta.is_some() || m.alt_baro.is_some() {
        // geometric altitude follows from the barometric one and the
        // difference the velocity message carries
        // Probed on readsb: a difference arriving after the altitude
        // gives a geometric altitude whatever kind of message the
        // altitude came in (a surveillance reply's too), but only once
        // per altitude: further differences with no new altitude do not
        // keep it alive, and it lapses with the altitude it was made from.
        if let (Some(b), Some(d)) = (a.alt_baro.get(now), a.geom_delta.get(now)) {
            let fresh_alt = !a.alt_geom.valid(now) || a.alt_baro.t >= a.alt_geom.t;
            if if m.alt_baro.is_some() { a.alt_baro.src == src } else { fresh_alt } {
                a.alt_geom.accept(b + d, src, now);
            }
        }
    }
    if let Some(v) = m.gs {
        if !lone_surface {
            a.gs.accept(v, src, now);
        }
    }
    if let Some(v) = m.track {
        a.track.accept(v, src, now);
    }
    match if lone_surface { None } else { m.heading } {
        Some(Heading::Magnetic(h)) => {
            if a.version >= 1 && !a.hrd_magnetic && m.df != 20 && m.df != 21 {
                a.true_heading.accept(h, src, now);
            } else if a.mag_heading.accept(h, src, now) && a.pos.valid(now) {
                // the true heading follows from the magnetic one and
                // the declination where the aircraft is, worked out as
                // the heading arrives and only with a current position
                // (readsb: with a position 50 s old, not 70; a position
                // that comes later does not bring it; tools/wind_probe2.py)
                let d = crate::geomag::lookup(a.pos.v.0, a.pos.v.1);
                a.true_heading.accept((h + d).rem_euclid(360.0), src, now);
            }
        }
        Some(Heading::True(h)) => {
            a.true_heading.accept(h, src, now);
        }
        Some(Heading::Ground(h)) => {
            // on the ground the field is the track unless the aircraft
            // has said it sends its heading there
            if a.track_not_heading {
                a.track.accept(h, src, now);
            } else if a.hrd_magnetic {
                // and the true heading follows from it as in the air
                // (readsb: a surface heading of 90.0 magnetic at 45.63 N
                // 8.72 E was 93.6 true; on live traffic 236.25 was 250.17
                // on a2a219, 5 of 5 sampled on the ground)
                if a.mag_heading.accept(h, src, now) && a.pos.valid(now) {
                    let d = crate::geomag::lookup(a.pos.v.0, a.pos.v.1);
                    a.true_heading.accept((h + d).rem_euclid(360.0), src, now);
                }
            } else {
                a.true_heading.accept(h, src, now);
            }
        }
        None => {}
    }
    if let Some(v) = m.ias {
        a.ias.accept(v, src, now);
    }
    if let Some(v) = m.tas {
        a.tas.accept(v, src, now);
    }
    if let Some(v) = m.mach {
        a.mach.accept(v, src, now);
    }
    if let Some(v) = m.baro_rate {
        a.baro_rate.accept(v, src, now);
    }
    if let Some(v) = m.geom_rate {
        a.geom_rate.accept(v, src, now);
    }
    if let Some(v) = m.roll {
        a.roll.accept(v, src, now);
    }
    if let Some(v) = m.track_rate {
        a.track_rate.accept(v, src, now);
    }
    if let Some(v) = m.squawk {
        // one reception of a code is not believed: a single corrupted
        // reply would otherwise show as a squawk change (or as 7700)
        if v == a.squawk_tentative || (a.squawk.valid(now) && a.squawk.v == v) {
            a.squawk.accept(v, src, now);
        }
        a.squawk_tentative = v;
    }
    if let Some(v) = m.callsign {
        a.callsign.accept(v, src, now);
    }
    if let Some(c) = m.category {
        a.category = c;
        a.category_t = now;
    }
    if let Some(v) = m.emergency {
        a.emergency.accept(v, src, now);
    }
    if let Some(v) = m.alert {
        a.alert.accept(v, src, now);
    }
    if let Some(v) = m.spi {
        a.spi.accept(v, src, now);
    }
    if let Some(v) = m.nac_v {
        a.nac_v.accept(v, src, now);
    }
    if let Some(v) = m.nav_qnh {
        a.nav_qnh.accept(v, src, now);
    }
    if let Some(v) = m.nav_alt_mcp {
        a.nav_alt_mcp.accept(v, src, now);
    }
    if let Some(v) = m.nav_alt_fms {
        a.nav_alt_fms.accept(v, src, now);
    }
    if let Some(v) = m.nav_heading {
        a.nav_heading.accept(v, src, now);
    }
    if let Some(v) = m.nav_modes {
        a.nav_modes.accept(v, src, now);
    }
    let op = &m.op;
    if let Some(v) = op.version {
        // a rebroadcast speaks for the rebroadcasting service's version
        // of the aircraft, kept apart from what the aircraft itself says
        match src {
            Source::Adsr => a.adsr_version = v as i8,
            Source::Tisb => a.tisb_version = v as i8,
            _ if m.df == 17 => {} // taken above
            _ => {
                a.version = v as i8;
                a.ver_t = now;
            }
        }
    }
    if let Some(v) = op.nic_a {
        a.nic_a = v;
        a.nic_a_t = now;
    }
    if let Some(v) = op.nic_c {
        a.nic_c = v;
    }
    if let Some(v) = op.hrd_magnetic {
        a.hrd_magnetic = v;
    }
    if let Some(v) = op.track_not_heading {
        a.track_not_heading = v;
    }
    if let Some(v) = op.nac_p {
        a.nac_p.accept(v, src, now);
        if m.df == 17 {
            gps_stated(a, v >= GPS_GOOD_NACP, now);
        }
    }
    if let Some(v) = op.sil {
        a.sil.accept(v, src, now);
    }
    if let Some(v) = op.sil_per_sample {
        a.sil_type = if v { 2 } else { 1 };
    } else if op.sil.is_some() {
        // a target state message, a version 1 status message
        sil_unqualified(a);
    }
    if let Some(v) = op.gva {
        a.gva.accept(v, src, now);
    }
    if let Some(v) = op.sda {
        a.sda.accept(v, src, now);
    }
    if let Some(v) = op.nic_baro {
        a.nic_baro.accept(v, src, now);
    }

    if m.tas.is_some() || m.mach.is_some() || m.heading.is_some() {
        derive_air_data(a, src, now);
    }
    if m.addr_type == Some(AddrType::Unknown) && m.df == 18 {
        // a target of unknown kind: all it yields is the accuracy its
        // type code would stand for
        if let Some((nac_p, sil)) = modes::v0_accuracy(m.tc) {
            a.nac_p.accept(nac_p, src, now);
            a.sil.accept(sil, src, now);
            sil_unqualified(a);
        }
    }
    let mut out = Applied { pos: Pos::None, lat: 0.0, lon: 0.0 };
    if let Some(c) = m.cpr {
        // the version that applies is the one stated through this kind of source
        let stated = match src {
            Source::Adsr => a.adsr_version,
            Source::Tisb => a.tisb_version,
            _ => a.version,
        };
        if stated <= 0 {
            if let Some((nac_p, sil)) = modes::v0_accuracy(c.tc) {
                a.nac_p.accept(nac_p, src, now);
                a.sil.accept(sil, src, now);
                sil_unqualified(a);
            }
        }
        out.pos = position(a, &c, src, now, rx, rx_ref, key);
        if m.df == 17 && (out.pos == Pos::New || (out.pos == Pos::Duplicate && a.pos.src == Source::Adsb)) {
            a.adsb_pos = now;
            if a.nac_p.get(now).map_or(false, |v| v >= GPS_GOOD_NACP) && a.pos_shown(now) {
                a.gps_ok = now;
                a.gps_ok_at = a.pos.v;
            }
        }
        if out.pos == Pos::New {
            // what kind of source an aircraft is follows its position
            if let Some(t) = m.addr_type {
                a.addr_type = t;
                a.addr_type_t = now;
            }
        }
        if out.pos != Pos::None {
            out.lat = a.pos.v.0;
            out.lon = a.pos.v.1;
        }
    }
    out
}

/// The even and odd position messages one receiver has relayed.
#[derive(Clone, Copy, Default)]
struct RxCpr {
    rx: u64,
    slots: [CprSlot; 2],
    t: Ms,
}

/// A position that contradicts the current one, waiting to see whether
/// a second receiver heard the message it came from.
#[derive(Clone, Copy)]
struct Suspect {
    rx: u64,
    /// every receiver that relayed this same message so far
    wit: [u64; 4],
    n: u8,
    key: u64,
    t: u32,
    lat: f64,
    lon: f64,
    cpr: Cpr,
    src: Source,
    /// the position it contradicts was itself confirmed
    strong: bool,
    /// decoded from a pair, not read against the place it contradicts
    global: bool,
}

/// The direction from the place before to this one, kept whether or
/// not a track is reported: it is shown when none is. Measured on readsb
/// with MLAT positions alone (tools/mlat_track_probe.py): the direction
/// changes only on a step of 100 m or more from one position to the
/// next, so an aircraft at 450 kt has it from its second position, one
/// at 60 kt heard every second never, and one standing still in 60 m of
/// jitter now and then.
fn track_from(a: &mut Aircraft, before: Option<(f64, f64)>, lat: f64, lon: f64, src: Source, now: Ms) {
    if let Some((plat, plon)) = before {
        let d = dist_m(plat, plon, lat, lon);
        if d >= 100.0 && d < 50_000.0 {
            // (due north is 360 there, 0 being the aircraft that has none yet)
            let b = bearing(plat, plon, lat, lon) as f32;
            a.calc_track.v = if b < 0.5 { 360.0 } else { b };
            a.calc_track.t = now;
            a.calc_track.src = src;
        }
    }
}

/// Make (lat, lon) the aircraft's position. `counts`: the fix may
/// raise its reliability (see `believe`).
fn adopt(a: &mut Aircraft, lat: f64, lon: f64, c: &Cpr, src: Source, now: Ms, rx: u64, counts: bool) {
    let before = (a.pos.src != Source::Invalid).then_some(a.pos.v);
    believe(a, lat, lon, src, c.surface, now, counts);
    a.pos.v = (lat, lon);
    a.pos.t = now;
    a.pos.src = src;
    track_from(a, before, lat, lon, src, now);
    if before.is_none() {
        // readsb's direction for a first position of the aircraft's own
        // is the one from 0 N 0 E (9 for an aircraft over Milan with no
        // place before, on the one-message probe), and for one placed
        // from elsewhere 0
        a.calc_track.v = bearing(0.0, 0.0, lat, lon) as f32;
        a.calc_track.t = now;
        a.calc_track.src = src;
    }
    let (nic, rc) = modes::nic_rc(c, a.version.max(0) as u8, a.nic_a_now(now), a.nic_c);
    a.nic = nic;
    a.rc = rc;
    a.pos_rx = rx;
    a.pos_surface = c.surface;
    a.pos_bad = 0;
    a.outvoted = 0;
    a.restarted = false;
    a.far = None;
    a.far_n = 0;
    a.far_zoned = false;
    a.anchor = if a.by_trusted { (now as u32).max(1) } else { 0 };
    a.pos_trusted = a.by_trusted;
    a.witness(rx, now);
}

/// How far the aircraft can have gone in `dt` seconds, in metres: its
/// ground speed with a third to spare (at least 60 kt on the surface,
/// 200 kt in the air), or 150 kt and 900 kt when no speed is known.
fn reach_m(a: &Aircraft, surface: bool, now: Ms, dt: f64) -> f64 {
    let speed_kt = match a.gs.get(now) {
        Some(g) => (g as f64 * 1.3).max(if surface { 60.0 } else { 200.0 }),
        None => {
            if surface {
                150.0
            } else {
                900.0
            }
        }
    };
    speed_kt * 0.5144 * (dt + 1.0) + 150.0
}

/// A position is believed further only on a fix that is news (an even
/// and an odd message both heard since the last such fix, or another
/// line from a feed) more than this long after the fix that last raised
/// it. Measured on readsb with --json-reliable 2 and readsb-main's globe
/// options (tools/parity_probe.py): a second pair 1.6 s after the first
/// never showed the aircraft, 2.4 s and more always did, and exactly 2 s
/// did 3 times in 10; a single message after the pair, 1.6 to 3.5 s
/// later, never did, though it decodes; a pair a second was shown from
/// the fix 2.5 s after the first; BaseStation lines 0.5 to 2.0 s apart
/// never, 2.5 and 3.0 s apart from the second line.
const REL_STEP: Ms = 2_000;
/// The most reliable a position gets (readsb's `--json-reliable` goes to 4).
const REL_MAX: u8 = 4;

/// The reliability of a position just taken at (lat, lon): one for a
/// fix that does not follow from the position it replaces (none, or out
/// of reach of a current one), one more for one that does and is news
/// (`counts`) more than `REL_STEP` after the last that raised it. A
/// position gone stale is no measure of the next: the next fix keeps the
/// reliability it had (readsb, --json-reliable 2: after 70 or 150 s of
/// silence one BaseStation line or one pair was shown at once, at the
/// same place or 20 km or the other side of the world away), except on
/// a record started afresh (`Shard::wake`). Only what is put out depends
/// on it; decoding goes on from any position. Call before the position
/// is replaced.
/// (A MLAT result or an ADS-C report is counted too, though it is shown
/// whatever its count: see `pos_reliable`.)
fn believe(a: &mut Aircraft, lat: f64, lon: f64, src: Source, surface: bool, now: Ms, counts: bool) {
    let follows = a.rel > 0 && a.rel_t != 0 && (!a.pos.valid(now) || {
        let dt = now.saturating_sub(a.pos.t) as f64 / 1000.0;
        // a place solved elsewhere is only so exact
        let slack = if a.pos.src < Source::Tisb || src < Source::Tisb { SOLVED_SLACK_M } else { 0.0 };
        dist_m(a.pos.v.0, a.pos.v.1, lat, lon) <= reach_m(a, surface, now, dt) + slack
    });
    if !follows {
        a.rel = 1;
        a.rel_t = now;
    } else if counts && now.saturating_sub(a.rel_t) > REL_STEP {
        a.rel = (a.rel + 1).min(REL_MAX);
        a.rel_t = now;
    }
}

/// How long a position holds against BaseStation or MLAT positions it
/// could not have led to. Measured on readsb with readsb-main's flags
/// (tools/parity_probe.py): a BaseStation position far off (20 km to the
/// other side of the world) replaced an established one 35 s after it with
/// lines every 2 s, 41 s with lines every 5 s, but 15 s with lines every
/// second; one heard in the aircraft's own ADS-B 42 s after it, lines
/// every 1 or 2 s; a MLAT result an established MLAT one 15 s after it,
/// lines every 1 or 3 s; and both replaced a position from one line, not
/// yet followed by another, 5 s after it.
const HOLD_ESTABLISHED: Ms = 40_000;
const HOLD_MLAT: Ms = 15_000;
const HOLD_NEW: Ms = 5_000;

/// Whether a BaseStation or MLAT position at (lat, lon) is one the
/// aircraft could not have reached from the current position, which
/// still holds against it (see the holds above). How far it can have
/// gone is `reach_m`, half as far again for MLAT. Measured on readsb with
/// lines every second giving 450 kt: a BaseStation position 0.5 to 3 km
/// on was taken once it was 250 to 300 m a second from the last, a MLAT
/// one at 500; a single far line changed nothing; and a refused line did
/// not renew the position it was refused against.
fn out_of_reach(a: &Aircraft, lat: f64, lon: f64, src: Source, now: Ms) -> bool {
    if !a.pos.valid(now) || a.pos.src == Source::Jaero || a.rel == 0 {
        return false;
    }
    let age = now.saturating_sub(a.pos.t);
    let mlat = src == Source::Mlat || a.pos.src == Source::Mlat;
    let reach = reach_m(a, false, now, age as f64 / 1000.0) * if mlat { 1.5 } else { 1.0 };
    if dist_m(a.pos.v.0, a.pos.v.1, lat, lon) <= reach {
        return false;
    }
    let hold = if a.rel < 2 {
        HOLD_NEW
    } else if a.pos.src == Source::Mlat {
        HOLD_MLAT
    } else {
        HOLD_ESTABLISHED
    };
    age < hold
}

/// How far a place solved elsewhere (MLAT, a BaseStation feed, ADS-C)
/// may be from the truth before the aircraft's own word, against it,
/// needs saying twice. MLAT a few kilometres off is ordinary.
const SOLVED_SLACK_M: f64 = 20_000.0;
/// How long a far decode waits for another to agree with it.
const FAR_HOLD: Ms = 10_000;

/// A pair that puts an aircraft placed elsewhere (a BaseStation feed, MLAT)
/// far off, while each of its messages read alone against that place lands
/// near it: the pair and the place disagree by whole CPR zones, which is
/// how a transponder whose messages are each a little off, or whose GNSS is
/// misled, looks (seen on the shadow: airliners over Myanmar and Turkey
/// shown 650 to 750 km, one longitude zone, east or west of the feed's
/// place, up to minutes before readsb moved them, or while it never did;
/// Lima for aircraft over the Ukrainian border). Measured on readsb
/// (tools/parity_probe.py groups O, Q, P, m and z), a feed placing the
/// aircraft and its own pairs saying elsewhere:
/// - Read alone, the messages landed 7 to 23 km (700 km west, a zone) and
///   130 to 150 km (9,000 km off) from the feed's place: readsb showed
///   that, and the pairs' place once 34 decodes had agreed on it (each new
///   message counting, the copies other receivers relay not). That
///   was 17.5 s with a pair a second, 35 s with a message a second, 85 s
///   with a pair every 5 s and 255 s with one every 15 s. Whether the feed
///   went on or stopped made no difference, nor a MLAT place for 7 to 23 km.
/// - The count survived 14.5 s between pairs and 40 s without one, not 50
///   s: ten pairs, none for 50 or 60 s, then 34 decodes again.
/// - Read alone they landed 177 km and more away (up to 3,000 km north or
///   west; held at 157 to 173), or where the pairs did (100 km north):
///   readsb showed the pairs' place at once. Against a MLAT place the bound
///   is nearer: at once from 34 km.
/// - The evens landing near and the odds not (140 and 268 km, 5,100 km
///   off; on the shadow 133 and 348 km, an aircraft saying Lima) was held
///   as when both do: decided by the run, not each message.
/// (9,000 km off, a pair a second, took 72 s, not 17.5; not followed here.)
/// Here the feed's place is shown meanwhile, not the messages read alone
/// against it: nothing says the aircraft is there.
const ZONED_NEAR_M: f64 = 175_000.0;
const ZONED_NEAR_MLAT_M: f64 = 28_000.0;
const ZONED_FAR_FIXES: u8 = 34;
const ZONED_FAR_GAP: Ms = 45_000;

/// No message: a fix read from one message alone has no other half.
const NO_HALF: u64 = u64::MAX;

/// What a position message says, without when (the low bits of its key
/// in `position`).
fn words(c: &Cpr) -> u64 {
    c.lat as u64 | (c.lon as u64) << 17 | (c.odd as u64) << 34 | (c.surface as u64) << 35
}

/// Whether a fix (from the message with frame key `key`, paired with
/// `half`, or `NO_HALF` for one read against the position) agrees with the
/// held far fix `f` only because of something both rest on: the same
/// message, the same other half, or, read one message at a time, the same
/// place they were both read against. Two cases seen:
/// - An aircraft placed by a BaseStation feed, one even message from
///   elsewhere, then its own odds (the probe, tools/parity_probe.py group
///   T): each odd paired with that even decoded 7,800 km off and agreed
///   with the last, and the aircraft was moved there.
/// - A feed's place 1,900 km from where the aircraft's own messages put
///   it (seen on the shadow), the messages heard one by one
///   receiver each: two evens, each read against the feed's place, landed
///   a whole number of zones from the truth, beside each other, and the
///   aircraft was shown there for nine minutes.
/// In the usual run the next pair shares a message too, but as the newer
/// half of one and the older of the other: each has been checked against
/// another.
fn shares(f: (f64, f64, Ms, u64, u64), key: u64, half: u64) -> bool {
    (key ^ f.3) & ((1 << 36) - 1) == 0 || half == f.4
}

/// Whether an even and an odd airborne message `dt` apart are one place:
/// each, read as the newer of the pair, gives the same place, give or take
/// where the aircraft can have gone between them. Halves that do not agree
/// decode a whole zone off as often as not: a transponder whose messages
/// are each a few kilometres off on their own (seen on the shadow, likely
/// GNSS trouble: an even and the next odd more than ~5.6 km apart decode 6
/// degrees north or south, and the two readings of such a pair ~3.5 km
/// apart), or one half from each of two aircraft under one address.
/// Measured on readsb (tools/parity_probe.py group N): an aircraft whose
/// odd messages are each 8 km north of its evens, or 0.13 degrees east, so
/// that every pair agrees on a place a zone off, is never shown, nor one
/// whose odds fall either side; shown 2.5 to 3.5 s after its first
/// pairs that agree. Of an aircraft already shown, it holds the last
/// place and shows none ~60 s on, and never the pairs' place; here the
/// track goes on as each message alone reads against it, which on the
/// probe is where the aircraft is.
fn halves_agree(a: &Aircraft, e: &Cpr, o: &Cpr, dt: Ms, now: Ms) -> bool {
    match (cpr::global_airborne(e.lat, e.lon, o.lat, o.lon, false), cpr::global_airborne(e.lat, e.lon, o.lat, o.lon, true)) {
        (Some((l, n)), Some((l2, n2))) => dist_m(l, n, l2, n2) <= reach_m(a, false, now, dt as f64 / 1000.0),
        _ => false,
    }
}

/// How long the aircraft's own pairs may agree with each other on a place
/// out of the track's reach, with none fitting the track, before the track
/// is dropped for them. Measured on readsb (--json-reliable 2), a track
/// near 0 N 0 E gone quiet for 150 or 400 s, then the aircraft's real
/// place 24 degrees away: read one message at a time against the old
/// track, four latitude zones off, as here; the real place shown 70 to 75 s
/// after its pairs began, a pair a second, and 94 to 97 s after, a pair
/// every 3 or 6 s.
const CONTRA_HOLD: Ms = 70_000;
/// How far from the aggregator's own location a surface position read
/// against it is believed: what one receiver there could hear.
const SITE_REACH_M: f64 = 500_000.0;
/// Fixes that fitted before a track holds against messages from elsewhere.
const ESTABLISHED: u8 = 3;
/// How long a track must have had no message of its own before
/// messages from elsewhere count against it, and how many then drop it.
const QUIET: Ms = 7_000;
const START_OVER: u8 = 17;

/// A pair at `lat`/`lon` that the track cannot have led to: noted, and
/// once pairs agreeing on their place (by place: an aircraft standing
/// still says the very same thing again, and over the hold that is
/// agreement enough) have done so for `CONTRA_HOLD`, the first of them,
/// the last's time and its key, for the track to give way.
fn held_against(a: &mut Aircraft, lat: f64, lon: f64, surface: bool, now: Ms, key: u64) -> Option<(f64, f64, Ms, u64)> {
    let agrees = a.contra.filter(|&(clat, clon, _, last, _)| dist_m(clat, clon, lat, lon) <= reach_m(a, surface, now, now.saturating_sub(last) as f64 / 1000.0));
    let first = agrees.map_or(now, |c| c.2);
    match agrees {
        Some((clat, clon, _, last, ckey)) if now.saturating_sub(first) >= CONTRA_HOLD => Some((clat, clon, last, ckey)),
        _ => {
            a.contra = Some((lat, lon, first, now, key));
            None
        }
    }
}

const GPS_GOOD_NACP: u8 = 3;
/// Messages that say so before an aircraft's GPS counts as lost, and the
/// most that are remembered.
const GPS_BAD: u8 = 17;
const GPS_BAD_MAX: u8 = 20;
/// How long a good position speaks for itself (on readsb a message 10.4 s
/// after one counts; at 10.0 s it did in one run and not in the next).
const GPS_OK_FOR: Ms = 10_000;

/// Count what an aircraft's own squitters say of its GPS, for readsb's
/// gpsOkBefore, gpsOkLat and gpsOkLon. Found by feeding readsb in Docker
/// about a hundred short histories:
/// - bad is a NACp below 3 (0, 1 and 2; not 3 to 8) in an operational
///   status or a target state message, or a squitter of type code 0, more
///   than 10 s after the last position that came with a good NACp (an
///   aircraft of version 0: the one its positions' type code implies). NIC
///   alone (type code 18 with NACp 9) is not;
/// - the fields show at the 17th, whether they come one a second (27 s
///   after the last good position), one in 5 s (95 s) or one in 7 (126 s);
///   and never for an aircraft that had no good position (one shown: the
///   first pair, before any status, does not count);
/// - the first good position hides them. A good NACp within 10 s of a good
///   position takes one off the count, of which at most 20 are kept, so
///   after a long loss and fewer than four of them the aircraft counts as
///   lost again once 15 s pass without a good position, from that one on;
/// - they last 900 s from the position they name, and as long as they show
///   readsb lists the aircraft, silent or not (json::listed).
fn gps_stated(a: &mut Aircraft, good: bool, now: Ms) {
    let since = now.saturating_sub(a.gps_ok);
    if a.gps_ok == 0 {
        return;
    }
    if good && since <= GPS_OK_FOR {
        a.gps_bad = a.gps_bad.saturating_sub(1);
    } else if !good && since > GPS_OK_FOR {
        a.gps_bad = (a.gps_bad + 1).min(GPS_BAD_MAX);
    }
}

impl Aircraft {
    /// readsb's gpsOk* fields: (when, lat, lon) while they show.
    pub fn gps_lost(&self, now: Ms) -> Option<(Ms, f64, f64)> {
        let since = now.saturating_sub(self.gps_ok);
        (self.gps_ok != 0 && self.gps_bad >= GPS_BAD && since > 15_000 && since <= 900_000).then(|| (self.gps_ok, self.gps_ok_at.0, self.gps_ok_at.1))
    }
}

fn position(a: &mut Aircraft, c: &Cpr, src: Source, now: Ms, rx: u64, rx_ref: Option<(f64, f64)>, frame_key: u64) -> Pos {
    // Both fields zero is a transponder with no fix saying so in a
    // position message. Decoded, a surface pair of them lands on the
    // equator at a multiple of 90 degrees, one alone on the corner of a
    // zone near the last place, and the aircraft's later messages are
    // read against that (seen beside readsb, which showed neither).
    if c.lat == 0 && c.lon == 0 {
        return Pos::None;
    }
    // The same transmission arrives once per receiver that heard it.
    let key = words(c) | (now / 16_384) << 36;
    let key_prev = key.wrapping_sub(1 << 36);
    if a.recent_cpr.iter().any(|&k| k == key || k == key_prev) {
        if !a.pos_valid(now) {
            return Pos::None;
        }
        // An aircraft standing still says the same thing again and
        // again: it is still there, and its position is as fresh as its
        // last word (readsb's seen_pos stays near zero for one; left to
        // age here, a parked aircraft's place went stale and a solved
        // position from elsewhere took it over).
        if a.pos.src == src {
            // Said again to the receiver that gave the position, not
            // relayed by another: an aircraft standing still is news once
            // it has said both halves again (readsb: the one message of a
            // pair said again, 1.6 to 3.5 s on, never showed it).
            if rx == a.pos_rx {
                let news = a.heard_since_belief(1 - c.odd as usize);
                a.heard[c.odd as usize] = now as u32;
                believe(a, a.pos.v.0, a.pos.v.1, src, c.surface, now, news);
            }
            a.restarted = false;
            a.pos.t = now;
            // and a message believed once, said again, fits the track
            a.pos_globals = a.pos_globals.saturating_add(1);
        }
        a.confirm_position(rx, now);
        return Pos::Duplicate;
    }

    // An even and an odd message make a position only when the same
    // receiver relayed both: halves from two sources that disagree
    // would decode to a place neither of them meant. So each receiver
    // (the last few) has its own pair.
    let row = match a.cpr.iter().position(|r| r.rx == rx && r.t != 0) {
        Some(r) => r,
        None => {
            let r = (0..a.cpr.len()).min_by_key(|&r| a.cpr[r].t).unwrap();
            a.cpr[r] = RxCpr { rx, ..Default::default() };
            r
        }
    };
    let i = c.odd as usize;
    a.cpr[row].t = now;
    a.cpr[row].slots[i] = CprSlot { c: Some(*c), t: now };
    // the fix is news: both halves were heard since the last that raised
    // the position's reliability
    let mut news = a.heard_since_belief(1 - i);
    a.heard[i] = now as u32;
    let mut other = a.cpr[row].slots[1 - i];
    let window = if c.surface { PAIR_SURFACE } else { pair_airborne(a, now) };
    let have_pos = !a.restarted && a.pos.src != Source::Invalid && now.saturating_sub(a.pos.t) < 600_000;
    // An aircraft that is nowhere yet may be placed from halves heard
    // by two receivers, as readsb does: at the edge of coverage each may
    // catch only one. Once it has a place, a receiver's halves pair only
    // with its own, so that no one answers for another's message.
    if !have_pos && !c.surface && !(other.c.is_some() && now.saturating_sub(other.t) <= window) {
        if let Some(o) = a.cpr.iter().map(|r| r.slots[1 - i]).filter(|o| o.c.map_or(false, |x| !x.surface) && now.saturating_sub(o.t) <= window).max_by_key(|o| o.t) {
            other = o;
        }
    }

    let mut fix: Option<(f64, f64)> = None;
    let mut global = false;
    // read against where it was, from one message alone
    let mut local = false;
    // the other half, for a fix from a pair (`shares`)
    let mut half = NO_HALF;
    if let Some(o) = other.c {
        if o.surface == c.surface && now.saturating_sub(other.t) <= window {
            let (e, d) = if c.odd { (o, *c) } else { (*c, o) };
            fix = if c.surface {
                // A surface pair is ambiguous by a quarter of the globe and
                // needs a rough place. The aircraft's own last position
                // serves however old it is: seen on a long live run,
                // readsb goes on placing an aircraft that has sat at an
                // airport for an hour and more, on a link whose receiver
                // has no location of its own.
                let known = if a.pos.src != Source::Invalid { Some(a.pos.v) } else { a.last_place };
                let r = if have_pos { Some(a.pos.v) } else { rx_ref.or(known) };
                // A place read against a rough one is believed only near it:
                // what one receiver there could hear. A rough place that is
                // not the aircraft's (one stray fix, another aircraft under
                // the same address) gives one a quarter of the globe off,
                // and the next is tried: the receiver's, then where the
                // aircraft last stood.
                let near = |(rl, ro): (f64, f64)| cpr::global_surface(e.lat, e.lon, d.lat, d.lon, c.odd, rl, ro).filter(|&(l, o)| dist_m(rl, ro, l, o) <= SITE_REACH_M);
                let placed = r.into_iter().chain(rx_ref).chain(known).chain(a.last_place).find_map(near);
                // A pair that fits no place the track could be at says the
                // track is wrong, as an airborne one does (`CONTRA_HOLD`):
                // its messages one at a time, read against the track, only
                // repeat it. Seen on the shadow: an aircraft standing at a
                // Nevada airport, its address also on another over Rio,
                // read against Rio for 86 minutes. readsb showed the same
                // place and dropped it 95 s after the pairs began (a pair
                // every 5 s); this aircraft is then nowhere until a place
                // it can be read against turns up (its receiver's).
                if placed.is_none() && have_pos && a.pos.src >= Source::Tisb && now.saturating_sub(a.pos.t) < 120_000 {
                    // (read as of its even half: read as of the newer, a pair
                    // and the next, the same words, land kilometres apart when
                    // the place they are read against is a quadrant off)
                    if let Some((l, o)) = r.and_then(|(rl, ro)| cpr::global_surface(e.lat, e.lon, d.lat, d.lon, false, rl, ro)) {
                        if held_against(a, l, o, true, now, key).is_some() {
                            // and nothing of it is kept: not shown (as readsb
                            // then shows nothing), nor a rough place to read by
                            let last = a.last_place;
                            a.start_over();
                            a.last_place = last;
                            a.pos.src = Source::Invalid;
                            a.recent_cpr = [u64::MAX; 6];
                            return Pos::None;
                        }
                    }
                }
                placed
            } else {
                global = true;
                let f = cpr::global_airborne(e.lat, e.lon, d.lat, d.lon, c.odd);
                if f.is_some() && !halves_agree(a, &e, &d, now.saturating_sub(other.t), now) {
                    // no place, and an end to any run of pairs agreeing on
                    // one (`CONTRA_HOLD`), as a pair of two aircraft's
                    // halves that decoded to a third place was
                    a.contra = None;
                    None
                } else {
                    f
                }
            };
            if fix.is_some() {
                half = words(&o);
            }
        }
    }
    // One message alone places the aircraft relative to where it last
    // was, as long as it cannot have left that zone since: ten minutes
    // at any airliner's speed is well inside it.
    if fix.is_none() && have_pos {
        global = false;
        news = false;
        fix = cpr::local(c.lat, c.lon, c.odd, c.surface, a.pos.v.0, a.pos.v.1);
        local = true;
        half = NO_HALF;
    }
    let Some((mut lat, mut lon)) = fix else { return Pos::None };

    // Two aircraft under one address, both heard by this receiver: the
    // pair is then one half from each, and decodes to a place neither is
    // at (seen on the probe: Rome and Texas gave the South Atlantic).
    // The message alone, read against an established track, says
    // whether it is the track's own.
    // The aircraft's own pairs agreeing, for long enough, on a place the
    // track cannot have led to, while none of them fits the track: the
    // track is the one in error. Messages read one at a time against a
    // wrong place stay as wrong as it, a whole number of zones off, and
    // fit it (see `CONTRA_HOLD`). The track is dropped, and this pair
    // agrees with the last.
    if global && !a.restarted && a.pos.src >= Source::Tisb && a.pos.src != Source::Invalid && now.saturating_sub(a.pos.t) < 120_000 {
        let dt = now.saturating_sub(a.pos.t) as f64 / 1000.0;
        if dist_m(a.pos.v.0, a.pos.v.1, lat, lon) > reach_m(a, c.surface, now, dt) {
            if let Some((clat, clon, last, _)) = held_against(a, lat, lon, false, now, key) {
                a.start_over();
                // the track's messages, said again, no longer renew it
                a.recent_cpr = [u64::MAX; 6];
                // and this pair agrees with the last (another message, or the
                // same said again): held as from no message this one could
                // share (`shares`), as the pairs before it were heard over
                // `CONTRA_HOLD`
                a.far = Some((clat, clon, last, !key, NO_HALF));
                a.far_n = 1;
                a.far_zoned = false;
            }
        }
    }
    let own_adsb = !a.restarted && a.pos.src >= Source::Tisb && a.pos.src != Source::Invalid && !a.pos_on_feed && now.saturating_sub(a.pos.t) < 120_000;
    if global && own_adsb && a.established() {
        let dt = now.saturating_sub(a.pos.t) as f64 / 1000.0;
        let reach = reach_m(a, c.surface, now, dt);
        if dist_m(a.pos.v.0, a.pos.v.1, lat, lon) > reach {
            if let Some((l, o)) = cpr::local(c.lat, c.lon, c.odd, c.surface, a.pos.v.0, a.pos.v.1).filter(|&(l, o)| dist_m(a.pos.v.0, a.pos.v.1, l, o) <= reach) {
                (lat, lon, global, news, local, half) = (l, o, false, false, true, NO_HALF);
            }
        }
    }
    // A track dropped for messages from elsewhere: those messages may
    // be two aircraft's, so the first fix waits for a second, from
    // another message, that agrees with it.
    if a.restarted && global {
        let agreed = a.far.map_or(false, |f| {
            let since = now.saturating_sub(f.2);
            !shares(f, key, half) && since <= FAR_HOLD && dist_m(f.0, f.1, lat, lon) <= reach_m(a, false, now, since as f64 / 1000.0)
        });
        if !agreed {
            a.far = Some((lat, lon, now, key, half));
            a.far_n = 1;
            a.far_zoned = false;
            return Pos::None;
        }
    }

    // a far place taken after many decodes agreed on it (`ZONED_FAR_FIXES`)
    let mut said_often = false;
    // A place solved elsewhere gives way to the aircraft's own word (as
    // below), but not to one message that puts it where it cannot have
    // got to. Taken at once, a single bad decode after a BaseStation
    // position moved an airliner 300 km, and was then the reference its
    // next messages were read against. A second message that agrees
    // settles it: then the solved place was the wrong one.
    // (A message read alone against the solved place, near it, is shown,
    // as readsb does, and the far pairs are held against it all the same:
    // readsb held a run whose first message read 7 km from the feed's place.)
    if !a.restarted && a.pos.src != Source::Invalid && (a.pos.src < Source::Tisb || a.pos_on_feed) && now.saturating_sub(a.pos.t) < 120_000 {
        let dt = now.saturating_sub(a.pos.t) as f64 / 1000.0;
        if dist_m(a.pos.v.0, a.pos.v.1, lat, lon) > reach_m(a, c.surface, now, dt) + SOLVED_SLACK_M {
            // this message read alone against the solved place: near it,
            // and not where the pair is (`ZONED_NEAR_M`)
            let near = global
                && cpr::local(c.lat, c.lon, c.odd, c.surface, a.pos.v.0, a.pos.v.1)
                    .map_or(false, |(l, o)| {
                        let bound = if a.pos.src == Source::Mlat { ZONED_NEAR_MLAT_M } else { ZONED_NEAR_M };
                        dist_m(a.pos.v.0, a.pos.v.1, l, o) <= bound && dist_m(l, o, lat, lon) > SOLVED_SLACK_M
                    });
            let zoned = near || a.far_zoned;
            // a late copy of the last message is no news to a count (a new
            // message paired with the same other half is: readsb's count
            // ran with the messages, 32 in the 18.6 s it held an aircraft
            // whose receivers relayed 52 copies of them)
            let same = |f: (f64, f64, Ms, u64, u64)| (key ^ f.3) & ((1 << 36) - 1) == 0;
            if zoned && a.far.map_or(false, same) {
                return Pos::None;
            }
            // nor does one message alone end a count under way (readsb: ten
            // pairs, 40 s without one, and the count went on from the first
            // message after, which had no other half)
            if !global && a.far_zoned && a.far.map_or(false, |f| now.saturating_sub(f.2) <= ZONED_FAR_GAP) {
                return Pos::None;
            }
            let agreed = a.far.map_or(false, |f| {
                let since = now.saturating_sub(f.2);
                let apart = if zoned { !same(f) } else { !shares(f, key, half) };
                apart && since <= if zoned { ZONED_FAR_GAP } else { FAR_HOLD } && dist_m(f.0, f.1, lat, lon) <= reach_m(a, c.surface, now, since as f64 / 1000.0)
            });
            // A run is held once any of its messages read alone lands near
            // (readsb: evens landing 133 km from the feed's place, odds 348
            // km, held as if both did), and every decode of it counts. Any
            // other agreeing pair moves the aircraft at once, as before.
            if agreed {
                a.far_zoned |= near;
                if a.far_zoned {
                    a.far_n = a.far_n.saturating_add(1);
                }
            } else {
                a.far_n = 1;
                a.far_zoned = near;
            }
            if !agreed || (a.far_zoned && a.far_n < ZONED_FAR_FIXES) {
                a.far = Some((lat, lon, now, key, half));
                return Pos::None;
            }
            // readsb showed the place with the decode that made the count
            said_often = a.far_zoned;
        }
    }

    // A position must be reachable from the previous one.
    // (One solved elsewhere, by MLAT or from an ADS-C report, is no
    // measure of that: the aircraft's own word replaces it. Held to a
    // MLAT result two kilometres off, an aircraft that began sending
    // ADS-B was refused, lost its place, and was given the MLAT one
    // back, every few seconds; readsb takes the first ADS-B position.)
    if own_adsb {
        let dt = now.saturating_sub(a.pos.t) as f64 / 1000.0;
        if dist_m(a.pos.v.0, a.pos.v.1, lat, lon) > reach_m(a, c.surface, now, dt) {
            if a.by_trusted && !a.pos_trusted && global {
                // Our own receiver against a place only strangers gave:
                // ours is believed at once, and they answer for it.
                a.suspect = None;
                a.blame_due = ([a.pos_rx, 0, 0, 0], 1);
                adopt(a, lat, lon, c, src, now, rx, false);
                a.pos_confirmed = 0;
                a.pos_wit = [(0, 0); 6];
                a.witness(rx, now);
                a.recent_cpr[a.recent_i as usize % 6] = key;
                a.recent_i = a.recent_i.wrapping_add(1);
                return Pos::New;
            } else if a.by_trusted {
                // two of our own disagree: the usual rules decide
                a.anchor = 0;
            } else if a.anchored(now) {
                // and whoever says so is at fault
                a.blame_due = ([rx, 0, 0, 0], 1);
                return Pos::None;
            }
            // the same message, late, through another receiver
            if a.corroborate_suspect(frame_key, rx, now) {
                return Pos::New;
            }
            let strong = a.pos_confirmed != 0 && now.saturating_sub(a.pos_confirmed) < 30_000;
            // Whether this is a receiver in error or the aircraft really
            // being elsewhere shows in whether a second receiver heard
            // the same message. Until then nothing moves.
            let waiting = a.suspect.map_or(false, |s| s.key == frame_key);
            // The same receiver contradicting again, its previous message
            // still unheard by anyone else: that one has had its chance.
            if let Some(old) = a.suspect {
                if old.strong && old.wit[..old.n as usize].contains(&rx) && old.key != frame_key && (now as u32).wrapping_sub(old.t) >= DUP_WINDOW {
                    a.blame_due = (old.wit, old.n);
                }
            }
            if (strong || global) && !waiting {
                a.suspect = Some(Suspect { rx, wit: [rx, 0, 0, 0], n: 1, key: frame_key, t: now as u32, lat, lon, cpr: *c, src, strong, global });
            }
            // against a confirmed position it counts once a second
            // receiver has heard it too (`corroborate_suspect`)
            if !strong {
                a.refused(now);
            }
            return Pos::None;
        }
    }
    if src < a.pos.src && now.saturating_sub(a.pos.t) < STALE {
        return Pos::None;
    }
    let fresh = a.restarted || a.pos.src == Source::Invalid || a.pos.src < Source::Tisb;
    let on_feed = local && !a.restarted && a.pos.src != Source::Invalid && (a.pos.src < Source::Tisb || a.pos_on_feed);
    let (ref_nic, ref_rc) = (a.nic, a.rc);
    adopt(a, lat, lon, c, src, now, rx, news);
    a.pos_on_feed = on_feed;
    if said_often {
        a.rel = a.rel.max(2);
    }
    if local {
        // A position read against the one before is no better than it.
        // Measured on readsb, single messages each read against the place
        // before: after a pair at nic 8 / rc 186, type 9 messages (11 / 8
        // by their type) read as 8 / 8; after a pair at 11 / 8, type 11
        // (8 / 186) as 8 / 8 and type 12 (7 / 371) as 7 / 8; after a
        // BaseStation position (0 / 0), type 11 as 0 / 0; every one of
        // them, the place moving with each. A pair gives its own again.
        // Each of the two is the lesser of the message's and the place's.
        a.nic = a.nic.min(ref_nic);
        a.rc = a.rc.min(ref_rc);
    } else {
        // a pair (or a surface pair) fits the track: nothing contradicts it
        a.contra = None;
    }
    if fresh {
        a.pos_globals = 0;
    }
    if global {
        // one half paired again and again counts once (`glob_half`)
        if a.pos_globals == 0 || half != a.glob_half {
            a.pos_globals = a.pos_globals.saturating_add(1);
        }
        a.glob_half = half;
    }
    // only a message that was believed can be confirmed by its repeats
    a.recent_cpr[a.recent_i as usize % 6] = key;
    a.recent_i = a.recent_i.wrapping_add(1);
    Pos::New
}

/// An altitude from a reply addressed by parity alone (DF4, DF20). The
/// address could be a coincidence, so the value must fit what is known
/// or be said twice. Measured on readsb: taken at once while a better
/// altitude is under half a minute old; taken if it agrees with an
/// older one, which it otherwise unseats; and with nothing to compare
/// against, taken on the second matching reply.
/// How long a trusted link's word on a position holds against others.
const ANCHOR_HOLD: u32 = 30_000;

/// How long a version stands on an aircraft that is not placed.
const VERSION_HOLD: Ms = 45_000;

/// An aircraft a BaseStation feed places keeps the version it stated for
/// as long as messages keep coming, whatever they are, and loses it to
/// the first message after a silence of more than VERSION_HOLD. Measured
/// on readsb, its own squitters (version 2) until 30 s, then lines every
/// 2 s until 100 s, then silence: lines back after 30, 36 and 40 s found
/// the version, after 46, 50, 56, 58, 60, 62, 90 s and longer did not
/// (it was shown through the silence, and the category stayed); an
/// all-call reply after 240 s did not either. Lines 30 s apart kept it
/// for the 23 minutes watched.
fn silence_forgets_version(a: &mut Aircraft, now: Ms) {
    if a.addr_type == AddrType::Other && a.version >= 0 && now.saturating_sub(a.seen) > VERSION_HOLD {
        a.version = -1;
    }
}

/// A SIL from a message that says nothing of what it is per (a target
/// state message, a version 1 status message, a version 0 position): its
/// kind is "unknown" where none is held, or where a BaseStation position
/// has hidden the one stated. One stated per hour or per sample stands.
/// Measured on readsb (sil_type after each, aggd showing none in the
/// first four): target state messages alone, "unknown"; a BaseStation
/// position, then target state messages, "unknown", and so with the
/// status message's "perhour" stated before the BaseStation position; a
/// BaseStation position, then version 0 position messages, "unknown";
/// version 1 status messages alone, "unknown"; "perhour" or "persample"
/// stated, then target state messages, as stated. (The supplement bit a
/// target state message may carry changes none of that.)
fn sil_unqualified(a: &mut Aircraft) {
    if a.sil_type == 255 || a.sil_type == 3 {
        a.sil_type = 0;
    }
}

/// The version of an aircraft's own ADS-B, from one of its squitters
/// (`stated` if it is a status message): what is stated, when that
/// differs from what is held (stating it again renews nothing); 0 when
/// none is held.
fn own_version(a: &mut Aircraft, stated: Option<u8>, now: Ms) {
    match stated {
        Some(v) if a.version != v as i8 => {
            a.version = v as i8;
            a.ver_t = now;
        }
        None if a.version < 0 => {
            a.version = 0;
            a.ver_t = now;
        }
        _ => {}
    }
}

fn surveillance_altitude(a: &mut Aircraft, v: i32, src: Source, now: Ms) {
    let near = |x: i32, _since: Ms| (v - x).abs() <= 500;
    if a.alt_baro.valid(now) {
        let age = now.saturating_sub(a.alt_baro.t);
        if a.alt_baro.src <= src || age < 30_000 || near(a.alt_baro.v, a.alt_baro.t) {
            a.alt_baro.v = v;
            a.alt_baro.t = now;
            a.alt_baro.src = src;
            a.alt_candidate = (v, now);
            return;
        }
        // it contradicts an altitude that is no longer fresh: neither stands
        a.alt_baro.src = Source::Invalid;
    }
    if a.alt_candidate.1 != 0 && now.saturating_sub(a.alt_candidate.1) < FIELD_TTL && near(a.alt_candidate.0, a.alt_candidate.1) {
        a.alt_baro.v = v;
        a.alt_baro.t = now;
        a.alt_baro.src = src;
    }
    a.alt_candidate = (v, now);
}

/// Wind and temperature follow from quantities that arrive in different
/// messages; they mean something only when those describe the same
/// moment, in steady flight.
fn derive_air_data(a: &mut Aircraft, src: Source, now: Ms) {
    // measured on readsb: wind appears when airspeed and heading arrive
    // within a second and a quarter of ground speed and track
    // measured again with finer steps (tools/wind_probe2.py): wind up to
    // 1.2 s apart and not at 1.25; temperature up to 2.4 s and not at 2.6
    // The airspeed may be the older of the two: wind when heading comes
    // 2.4 s after airspeed, not when airspeed comes 1.5 s after heading.
    const TOGETHER: Ms = 1240;
    const TEMP_TOGETHER: Ms = 2500;
    let fresh = |t: Ms| now.saturating_sub(t) <= TOGETHER;
    let fresh_t = |t: Ms| now.saturating_sub(t) <= TEMP_TOGETHER;
    let temps = match (a.mach.get(now), a.tas.get(now)) {
        (Some(mach), Some(tas)) if !a.on_ground(now) && fresh_t(a.mach.t) && fresh_t(a.tas.t) && mach >= 0.395 => {
            let k = (tas as f64 / (661.47 * mach as f64)).powi(2) * 288.15;
            let oat = k - 273.15;
            let tat = k * (1.0 + 0.2 * (mach as f64).powi(2)) - 273.15;
            (-100.0..=60.0).contains(&oat).then_some((oat as f32, tat as f32))
        }
        _ => None,
    };
    match temps {
        Some(t) => {
            a.temps.accept(t, src, now);
        }
        None => {}
    }
    let wind = (|| {
        let (tas, gs, trk, (hdg, hdg_t)) = (a.tas.get(now)?, a.gs.get(now)?, a.track.get(now)?, a.true_heading_at(now)?);
        if a.on_ground(now) || !(fresh_t(a.tas.t) && fresh(a.gs.t) && fresh(a.track.t) && fresh(hdg_t) && a.pos.valid(now)) {
            return None;
        }
        // in a turn the air and ground vectors are not comparable:
        // readsb gives wind at 9.8 degrees of roll and not at 10.0
        if a.roll.get(now).map_or(false, |r| r.abs() >= 9.95) {
            return None;
        }
        let (trk, hdg, tas, gs) = ((trk as f64).to_radians(), (hdg as f64).to_radians(), tas as f64, gs as f64);
        let (wx, wy) = (tas * hdg.sin() - gs * trk.sin(), tas * hdg.cos() - gs * trk.cos());
        let ws = (wx * wx + wy * wy).sqrt();
        (ws < 250.0).then(|| (wx.atan2(wy).to_degrees().rem_euclid(360.0) as f32, ws as f32))
    })();
    if let Some(w) = wind {
        if a.wind.accept(w, src, now) {
            a.wind_alt = a.alt_baro.get(now);
        }
    }
}

/// A position that arrives already solved: MLAT, ADS-C over JAERO, a
/// BaseStation feed.
#[derive(Default)]
pub struct External {
    pub source: Source,
    pub addr_type: Option<AddrType>,
    pub pos: Option<(f64, f64)>,
    pub alt_baro: Option<i32>,
    pub alt_geom: Option<i32>,
    pub gs: Option<f32>,
    pub track: Option<f32>,
    pub baro_rate: Option<i32>,
    pub squawk: Option<u16>,
    pub callsign: Option<[u8; 8]>,
    pub ground: Option<bool>,
    pub alert: Option<bool>,
    pub spi: Option<bool>,
    /// When the data was true, if the feed says.
    pub time: Option<Ms>,
}

/// Take `v` from a line of time `now`, unless what is held is newer: a
/// line that says it is older than one already taken changes nothing (seen
/// on readsb: a line stated 5 s before the one it had, arriving after it,
/// moved neither the position nor the altitude or speed). Whether it took.
fn take<T: Copy>(f: &mut F<T>, v: Option<T>, src: Source, now: Ms) -> bool {
    match v {
        Some(v) if f.src == Source::Invalid || f.t <= now => f.accept(v, src, now),
        _ => false,
    }
}

/// A barometric altitude from elsewhere gives a geometric one by the
/// difference the aircraft's last velocity message carried, while that
/// difference is current. Measured on readsb with BaseStation lines every
/// 2 s and velocity messages stating +225 ft: every line's altitude came
/// back as alt_geom 225 ft higher until 60 s after the last velocity
/// message (in three histories: lines that took over from the aircraft's
/// own altitude, lines that were its only altitude, one velocity message
/// among lines), and the last one made then stood its own 60 s and went,
/// 120 s after the velocity message.
fn geom_from_delta(a: &mut Aircraft, baro: i32, src: Source, now: Ms) {
    if let Some(d) = a.geom_delta.get(now) {
        a.alt_geom.accept(baro + d, src, now);
    }
}

/// `now` is the time of the data, `wall` the time it arrived.
pub fn apply_external(a: &mut Aircraft, e: &External, now: Ms, wall: Ms) -> Pos {
    silence_forgets_version(a, wall);
    a.seen = a.seen.max(if e.source == Source::Jaero { now } else { wall });
    a.checked = a.seen;
    a.messages = a.messages.wrapping_add(1);
    let src = e.source;
    a.sbs_fed |= src == Source::Sbs;
    if take(&mut a.alt_baro, e.alt_baro, src, now) && e.alt_geom.is_none() {
        geom_from_delta(a, a.alt_baro.v, src, now);
    }
    take(&mut a.alt_geom, e.alt_geom, src, now);
    take(&mut a.gs, e.gs, src, now);
    take(&mut a.track, e.track, src, now);
    take(&mut a.baro_rate, e.baro_rate, src, now);
    take(&mut a.squawk, e.squawk, src, now);
    take(&mut a.callsign, e.callsign, src, now);
    take(&mut a.ground, e.ground, src, now);
    take(&mut a.alert, e.alert, src, now);
    take(&mut a.spi, e.spi, src, now);
    let Some((lat, lon)) = e.pos else { return Pos::None };
    if a.pos.src != Source::Invalid && a.pos.t > now {
        return Pos::None;
    }
    if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        return Pos::None;
    }
    // An ADS-C report is the last resort: readsb takes one for an
    // aircraft with no place, and for one whose place came from anything
    // else not until that is long gone (tools/src_probe.py: with ADS-B or
    // MLAT silent and JAERO lines every 3 s, the first was taken 302 s
    // and 301 s after the last position; from 90 s on the aircraft was
    // shown as "adsc" with no position).
    if src == Source::Jaero && !matches!(a.pos.src, Source::Invalid | Source::Jaero) && wall.saturating_sub(a.pos.t) < JAERO_AFTER {
        // not placed by it yet, but known by it once nothing else has
        // said what the aircraft is for a minute and a half
        let quiet = wall.saturating_sub(a.addr_type_t) > JAERO_TYPE_TTL && wall.saturating_sub(a.es_seen) > ES_TTL;
        if a.addr_type == AddrType::Jaero || quiet {
            a.addr_type = AddrType::Jaero;
            a.addr_type_t = wall;
        }
        return Pos::None;
    }
    let before = (a.pos.src != Source::Invalid && now.saturating_sub(a.pos.t) < FIELD_TTL).then_some(a.pos.v);
    if src < a.pos.src && now.saturating_sub(a.pos.t) < STALE {
        return Pos::None;
    }
    if src != Source::Jaero && out_of_reach(a, lat, lon, src, now) {
        return Pos::None;
    }
    believe(a, lat, lon, src, false, now, true);
    a.pos.accept_after((lat, lon), src, now, STALE);
    track_from(a, before, lat, lon, src, now);
    if src == Source::Sbs {
        // A place from a BaseStation feed says nothing of how good the
        // aircraft's own fix is, and readsb drops what the aircraft said
        // of it with each one: an aircraft heard directly as well shows
        // nac_p, nac_v, sil, gva and sda only from each status message
        // to the next feed position (tools/sbs_src_probe.py).
        for f in [&mut a.nac_p, &mut a.nac_v, &mut a.sil, &mut a.gva, &mut a.sda] {
            f.src = Source::Invalid;
        }
        a.sil_type = 3;
    }
    a.nic = 0;
    a.rc = 0;
    a.pos_rx = 0;
    a.pos_surface = false;
    if let Some(t) = e.addr_type {
        a.addr_type = t;
        a.addr_type_t = wall;
    }
    Pos::New
}

/// Apply a UAT (978 MHz) ADS-B message. readsb treats these as
/// rebroadcasts (it turns them into extended squitters first), and what
/// it then shows is what is reproduced here: the kind of source by
/// address qualifier, no integrity or accuracy claimed.
pub fn apply_uat(a: &mut Aircraft, u: &modes::uat::Uat, now: Ms) -> Pos {
    let src = if matches!(u.qualifier, 2 | 3) { Source::Tisb } else { Source::Adsr };
    a.seen = now;
    a.direct = now;
    a.checked = now;
    a.messages = a.messages.wrapping_add(1);
    a.es_seen = now;
    a.addr_type = match u.qualifier {
        0 => AddrType::AdsrIcao,
        2 => AddrType::TisbIcao,
        3 => AddrType::TisbTrackfile,
        6 => AddrType::AdsbOther,
        _ => AddrType::AdsrOther,
    };
    a.addr_type_t = now;
    if let Some(db) = u.rssi {
        a.signal((255.0 * 10f32.powf(db / 20.0)).clamp(0.0, 255.0) as u8);
    }
    if u.qualifier == 6 {
        a.version = 0;
    } else {
        if let Some(c) = u.callsign {
            a.callsign.accept(c, src, now);
        }
        if let Some(c) = u.category {
            // (the same lifetime as an extended squitter's; not probed)
            a.category = c;
            a.category_t = now;
        }
    }
    a.ground.accept(u.ground, src, now);
    if let Some(v) = u.alt_baro {
        a.alt_baro.accept(v, src, now);
    }
    if let Some(v) = u.alt_geom {
        a.alt_geom.accept(v, src, now);
    }
    if let Some(v) = u.gs {
        a.gs.accept(v, src, now);
    }
    if let Some(v) = u.track {
        a.track.accept(v, src, now);
    }
    if let Some(v) = u.baro_rate {
        a.baro_rate.accept(v, src, now);
    }
    if let Some(v) = u.geom_rate {
        a.geom_rate.accept(v, src, now);
    }
    if let Some(v) = u.squawk {
        a.squawk.accept(v, src, now);
    }
    if let Some(v) = u.emergency {
        a.emergency.accept(v, src, now);
    }
    a.nac_p.accept(0, src, now);
    a.sil.accept(0, src, now);
    if a.sil_type == 255 {
        a.sil_type = 0;
    }
    if !u.ground {
        a.nac_v.accept(0, src, now);
        a.alert.accept(false, src, now);
        a.spi.accept(false, src, now);
    }
    let Some((lat, lon)) = u.pos else { return Pos::None };
    if src < a.pos.src && now.saturating_sub(a.pos.t) < STALE {
        return Pos::None;
    }
    believe(a, lat, lon, src, u.ground, now, true);
    a.pos.v = (lat, lon);
    a.pos.t = now;
    a.pos.src = src;
    a.nic = 0;
    a.rc = 0;
    a.pos_rx = 0;
    a.pos_surface = u.ground;
    Pos::New
}

#[derive(Default)]
pub struct Addr(u64);
impl Hasher for Addr {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, _: &[u8]) {}
    fn write_u32(&mut self, n: u32) {
        self.0 = (n as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}
pub type Map = HashMap<u32, Box<Aircraft>, BuildHasherDefault<Addr>>;

/// What is kept of an aircraft that has gone silent: its trace, packed
/// away, and where it last was. A day's traffic is mostly these, so they
/// are kept apart from the aircraft being tracked, at a fraction of the
/// size, and are not walked when the outputs are written.
pub struct Gone {
    pub seen: Ms,
    pub pos: F<(f64, f64)>,
    pub nic: u8,
    pub rc: u32,
    pub last_place: Option<(f64, f64)>,
    pub heat_tag: u64,
    pub trace: crate::trace::Trace,
}

#[derive(Default)]
pub struct Shard {
    pub map: Map,
    pub gone: HashMap<u32, Gone, BuildHasherDefault<Addr>>,
    pub messages: u64,
}

impl Shard {
    /// An aircraft heard again after being forgotten starts afresh, as
    /// readsb has it, except for its trace and where it last was (which
    /// readsb goes on showing as lastPosition on the new record, up to an
    /// hour old). Call before looking an address up for a message.
    #[inline]
    pub fn wake(&mut self, addr: u32, now: Ms) {
        if self.gone.is_empty() {
            return;
        }
        if let Some(g) = self.gone.remove(&addr) {
            let mut a = Box::new(Aircraft::new(addr, g.seen));
            a.messages = 0;
            a.pos = g.pos;
            // It was put out before, and readsb shows it as lastPosition;
            // but the record is new, and its next fix starts over (rel_t 0).
            a.rel = REL_MAX;
            a.rel_t = 0;
            a.nic = g.nic;
            a.rc = g.rc;
            a.last_place = g.last_place;
            a.heat_tag = g.heat_tag;
            a.trace = g.trace;
            a.fade_position(now);
            self.map.insert(addr, a);
        }
    }
}

pub const SHARDS: usize = 64;

pub struct Store {
    shards: Vec<Mutex<Shard>>,
    /// aircraft in the table, counted at the last sweep plus those added since
    pub count: std::sync::atomic::AtomicUsize,
}

/// Silence after which an aircraft is forgotten: with a position, without.
const FORGET_PLACED: Ms = 960_000;
const FORGET: Ms = 300_000;
const LAST_POSITION_KEPT: Ms = 3_600_000;

impl Store {
    pub fn new() -> Self {
        Store { shards: (0..SHARDS).map(|_| Mutex::new(Shard::default())).collect(), count: std::sync::atomic::AtomicUsize::new(0) }
    }
    #[inline]
    pub fn shard(&self, addr: u32) -> &Mutex<Shard> {
        let h = (addr as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40;
        &self.shards[h as usize % SHARDS]
    }
    pub fn known(&self, addr: u32) -> bool {
        self.shard(addr).lock().map.contains_key(&addr)
    }
    pub fn shards(&self) -> &[Mutex<Shard>] {
        &self.shards
    }
    pub fn messages(&self) -> u64 {
        self.shards.iter().map(|s| s.lock().messages).sum()
    }
    /// Forget aircraft only `rx` ever reported: called when that
    /// receiver turns out to have been inventing traffic.
    pub fn purge_receiver(&self, rx: u64) -> usize {
        let mut n = 0;
        for s in &self.shards {
            let mut s = s.lock();
            let before = s.map.len();
            s.map.retain(|_, a| !(a.last_rx == rx && a.rx_recent.iter().all(|e| e.0 == rx || e.0 == 0) && a.pos_confirmed == 0));
            n += before - s.map.len();
        }
        self.count.fetch_sub(n.min(self.count.load(std::sync::atomic::Ordering::Relaxed)), std::sync::atomic::Ordering::Relaxed);
        n
    }

    /// Drop aircraft not heard for `ttl`. One with a recorded track
    /// stays for `keep_trace` so its history can still be served, with
    /// points older than that trimmed; one with a JAERO position stays
    /// for that position's longer lifetime.
    pub fn expire(&self, now: Ms, ttl: Ms, keep_trace: Ms) -> usize {
        let mut left = 0;
        for s in &self.shards {
            let mut s = s.lock();
            s.map.retain(|_, a| {
                let idle = now.saturating_sub(a.seen);
                if idle <= ttl || (a.pos.src == Source::Jaero && a.pos.valid(now)) || a.gps_lost(now).is_some() {
                    return true;
                }
                !a.trace.is_empty() && idle <= keep_trace
            });
            // An aircraft silent for a while is forgotten, though its trace
            // stays to be served: if it returns it starts afresh. Watched
            // on readsb over 45 minutes of live traffic: records came back
            // intact after up to 17 minutes of silence when the aircraft
            // had a position and were new from 16 minutes on; without a
            // position, new from 5 to 12 minutes on.
            let s = &mut *s;
            let forget: Vec<u32> = s
                .map
                .values()
                .filter(|a| {
                    let idle = now.saturating_sub(a.seen);
                    let had_pos = a.pos.src != Source::Invalid;
                    idle > if had_pos { FORGET_PLACED } else { FORGET } && !(a.pos.src == Source::Jaero && a.pos.valid(now))
                })
                .map(|a| a.addr)
                .collect();
            for addr in forget {
                let Some(mut a) = s.map.remove(&addr) else { continue };
                if a.trace.is_empty() {
                    continue;
                }
                crate::trace::settle(&mut a, now);
                a.trace.compact(0);
                s.gone.insert(addr, Gone { seen: a.seen, pos: a.pos, nic: a.nic, rc: a.rc, last_place: a.last_place, heat_tag: a.heat_tag, trace: std::mem::take(&mut a.trace) });
            }
            s.gone.retain(|_, g| now.saturating_sub(g.seen) <= keep_trace && !g.trace.is_empty());
            // Points past the limit go.
            let cut = now.saturating_sub(keep_trace);
            for a in s.map.values_mut() {
                a.fade_position(now);
                crate::trace::settle(a, now);
                a.trace.trim_before(cut);
            }
            for g in s.gone.values_mut() {
                g.trace.trim_before(cut);
            }
            s.gone.retain(|_, g| !g.trace.is_empty());
            left += s.map.len() + s.gone.len();
        }
        self.count.store(left, std::sync::atomic::Ordering::Relaxed);
        left
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use modes::encode as enc;

    const T0: Ms = 1_800_000_000_000;

    fn feed(a: &mut Aircraft, frame: &[u8], now: Ms) -> Applied {
        let m = modes::decode(frame, |_| true).expect("frame decodes");
        apply(a, &m, 100, now, 1, None, 0)
    }

    #[test]
    fn an_even_odd_pair_gives_a_position() {
        let mut a = Aircraft::new(0x4CA2D6, T0);
        let r = feed(&mut a, &enc::airborne_position(0x4CA2D6, 45.5, 9.25, 35000, false, 11), T0);
        assert_eq!(r.pos, Pos::None, "one message alone is ambiguous");
        let r = feed(&mut a, &enc::airborne_position(0x4CA2D6, 45.5, 9.25, 35000, true, 11), T0 + 500);
        assert_eq!(r.pos, Pos::New);
        assert!((r.lat - 45.5).abs() < 1e-4 && (r.lon - 9.25).abs() < 1e-4);
        assert_eq!(a.alt_baro.get(T0 + 500), Some(35000));
        assert_eq!((a.nic, a.rc), (8, 186));
        // the same message through a second receiver is not a new position
        let r = feed(&mut a, &enc::airborne_position(0x4CA2D6, 45.5, 9.25, 35000, true, 11), T0 + 600);
        assert_eq!(r.pos, Pos::Duplicate);
    }

    #[test]
    fn a_stale_pair_is_not_combined() {
        let mut a = Aircraft::new(1, T0);
        feed(&mut a, &enc::airborne_position(1, 45.5, 9.25, 35000, false, 11), T0);
        let r = feed(&mut a, &enc::airborne_position(1, 45.9, 9.9, 35000, true, 11), T0 + 17_000);
        assert_eq!(r.pos, Pos::None);
    }

    #[test]
    fn an_impossible_jump_is_rejected_then_believed() {
        let mut a = Aircraft::new(1, T0);
        feed(&mut a, &enc::velocity(1, 450.0, 90.0, 0, None), T0);
        feed(&mut a, &enc::airborne_position(1, 45.5, 9.25, 35000, false, 11), T0);
        feed(&mut a, &enc::airborne_position(1, 45.5, 9.25, 35000, true, 11), T0 + 400);
        // 300 km away a second later
        let mut t = T0 + 1400;
        let mut accepted = 0;
        for i in 0..8 {
            let r = feed(&mut a, &enc::airborne_position(1, 48.0 + i as f64 * 1e-4, 9.25, 35000, i % 2 == 1, 11), t);
            accepted += (r.pos == Pos::New) as u32;
            if i < 3 {
                assert_eq!(r.pos, Pos::None, "message {i} must not move the aircraft");
                assert!((a.pos.v.0 - 45.5).abs() < 1e-3);
            }
            t += 500;
        }
        // persistent evidence wins in the end
        assert!(accepted > 0 && (a.pos.v.0 - 48.0).abs() < 0.01);
    }

    #[test]
    fn mlat_does_not_override_fresh_adsb() {
        let mut a = Aircraft::new(1, T0);
        feed(&mut a, &enc::airborne_position(1, 45.5, 9.25, 35000, false, 11), T0);
        feed(&mut a, &enc::airborne_position(1, 45.5, 9.25, 35000, true, 11), T0 + 400);
        let mlat = External { source: Source::Mlat, pos: Some((45.6, 9.3)), addr_type: Some(modes::AddrType::Mlat), ..Default::default() };
        assert_eq!(apply_external(&mut a, &mlat, T0 + 2000, T0 + 2000), Pos::None);
        assert!((a.pos.v.0 - 45.5).abs() < 1e-3);
        // once ADS-B has been silent for a while, MLAT takes over
        assert_eq!(apply_external(&mut a, &mlat, T0 + 20_000, T0 + 20_000), Pos::New);
        assert_eq!(a.pos.src, Source::Mlat);
        assert_eq!(crate::json::type_str(&a, T0 + 20_000), "mlat");
    }

    #[test]
    fn its_own_position_replaces_a_solved_one_at_once() {
        // placed by MLAT a few kilometres from where it says it is
        let mut a = Aircraft::new(1, T0);
        let mlat = External { source: Source::Mlat, pos: Some((45.53, 9.25)), addr_type: Some(modes::AddrType::Mlat), ..Default::default() };
        assert_eq!(apply_external(&mut a, &mlat, T0, T0), Pos::New);
        feed(&mut a, &enc::airborne_position(1, 45.5, 9.25, 35000, false, 11), T0 + 1000);
        feed(&mut a, &enc::airborne_position(1, 45.5, 9.25, 35000, true, 11), T0 + 1400);
        assert_eq!(a.pos.src, Source::Adsb);
        assert!((a.pos.v.0 - 45.5).abs() < 1e-3);
        assert_eq!(crate::json::type_str(&a, T0 + 1400), "adsb_icao");
    }

    #[test]
    fn one_message_cannot_carry_an_aircraft_off_from_a_solved_place() {
        // Seen beside readsb: an airliner placed by a BaseStation feed at
        // 37.03 -112.36, then put 300 km away by a single ADS-B decode,
        // which readsb did not show.
        let place = (37.03, -112.36);
        let far = (39.125, -110.145);
        let sbs = |p| External { source: Source::Sbs, pos: Some(p), ..Default::default() };
        let mut a = Aircraft::new(1, T0);
        feed(&mut a, &enc::velocity(1, 424.0, 252.0, 0, None), T0);
        assert_eq!(apply_external(&mut a, &sbs(place), T0, T0), Pos::New);
        let m = modes::decode(&enc::airborne_position(1, far.0, far.1, 30000, false, 11), |_| true).unwrap();
        assert_eq!(apply(&mut a, &m, 100, T0 + 1000, 2, None, 0).pos, Pos::None);
        assert_eq!(a.pos.src, Source::Sbs);
        assert!((a.pos.v.0 - place.0).abs() < 1e-6);
        // its own messages from where the feed had it are taken at once
        let r = feed(&mut a, &enc::airborne_position(1, place.0, place.1 - 0.005, 30000, true, 11), T0 + 1500);
        assert_eq!(r.pos, Pos::New);
        assert_eq!(a.pos.src, Source::Adsb);
        assert!((a.pos.v.0 - place.0).abs() < 1e-3);

        // Two of its own messages that agree move it however far: then
        // the solved place was the wrong one.
        let mut b = Aircraft::new(2, T0);
        assert_eq!(apply_external(&mut b, &sbs(place), T0, T0), Pos::New);
        assert_eq!(feed(&mut b, &enc::airborne_position(2, far.0, far.1, 30000, false, 11), T0 + 1000).pos, Pos::None);
        let r = feed(&mut b, &enc::airborne_position(2, far.0, far.1 - 0.002, 30000, true, 11), T0 + 1500);
        assert_eq!(r.pos, Pos::New);
        assert!((b.pos.v.0 - far.0).abs() < 1e-3 && (b.pos.v.1 - far.1).abs() < 1e-2);
    }

    #[test]
    fn a_position_message_of_zeros_places_nothing() {
        // A transponder with no fix may still send position messages,
        // both fields zero. As a surface pair they decode to the equator
        // on a quarter meridian: beside readsb, (0, -90) for an aircraft
        // at a New Jersey airport and (0, -180) for one at Anchorage, and
        // one alone, read against the place before, to a zone corner.
        let newark = (40.692, -74.165);
        let mut a = Aircraft::new(1, T0);
        let sbs = External { source: Source::Sbs, pos: Some(newark), ..Default::default() };
        assert_eq!(apply_external(&mut a, &sbs, T0, T0), Pos::New);
        for i in 0..4u64 {
            let r = feed(&mut a, &enc::surface_position(1, 0.0, 0.0, 0.0, 0.0, i % 2 == 1), T0 + 500 * (i + 1));
            assert_eq!(r.pos, Pos::None, "message {i}");
        }
        assert_eq!(a.pos.v, newark);
        // nor with only the receiver's location to go by
        let mut b = Aircraft::new(2, T0);
        for i in 0..2u64 {
            let m = modes::decode(&enc::surface_position(2, 0.0, 0.0, 0.0, 0.0, i == 1), |_| true).unwrap();
            assert_eq!(apply(&mut b, &m, 100, T0 + 500 * i, 1, Some((61.2, -150.0)), 0).pos, Pos::None);
        }
        // airborne: a pair of zeros would be (0, 0)
        let mut c = Aircraft::new(3, T0);
        feed(&mut c, &enc::airborne_position(3, 0.0, 0.0, 1000, false, 11), T0);
        assert_eq!(feed(&mut c, &enc::airborne_position(3, 0.0, 0.0, 1000, true, 11), T0 + 500).pos, Pos::None);
        assert_eq!(c.pos.src, Source::Invalid);
        // a real place that merely has a zero field still decodes
        let mut d = Aircraft::new(4, T0);
        feed(&mut d, &enc::airborne_position(4, 0.0, 9.25, 1000, false, 11), T0);
        assert_eq!(feed(&mut d, &enc::airborne_position(4, 0.0, 9.25, 1000, true, 11), T0 + 500).pos, Pos::New);
    }

    #[test]
    fn an_adsc_report_does_not_displace_a_live_track() {
        let jaero = External { source: Source::Jaero, pos: Some((45.52, 9.25)), addr_type: Some(modes::AddrType::Jaero), ..Default::default() };
        // over ADS-B, fresh or a minute stale
        let mut a = Aircraft::new(1, T0);
        feed(&mut a, &enc::airborne_position(1, 45.5, 9.25, 35000, false, 11), T0);
        feed(&mut a, &enc::airborne_position(1, 45.5, 9.25, 35000, true, 11), T0 + 400);
        for dt in [2_000, 20_000, 100_000] {
            assert_eq!(apply_external(&mut a, &jaero, T0 + dt, T0 + dt), Pos::None);
        }
        assert_eq!(a.pos.src, Source::Adsb);
        // over MLAT
        let mut a = Aircraft::new(2, T0);
        let mlat = External { source: Source::Mlat, pos: Some((45.5, 9.25)), addr_type: Some(modes::AddrType::Mlat), ..Default::default() };
        assert_eq!(apply_external(&mut a, &mlat, T0, T0), Pos::New);
        assert_eq!(apply_external(&mut a, &jaero, T0 + 1000, T0 + 1000), Pos::None);
        assert_eq!(crate::json::type_str(&a, T0 + 1000), "mlat");
        // an aircraft with no place takes it, and MLAT takes over from it
        let mut a = Aircraft::new(3, T0);
        assert_eq!(apply_external(&mut a, &jaero, T0, T0), Pos::New);
        assert_eq!(crate::json::type_str(&a, T0 + 1000), "adsc");
        assert_eq!(apply_external(&mut a, &mlat, T0 + 16_000, T0 + 16_000), Pos::New);
        assert_eq!(crate::json::type_str(&a, T0 + 16_000), "mlat");
    }

    #[test]
    fn a_solved_aircraft_also_heard_directly_goes_back_to_mode_s() {
        let mut a = Aircraft::new(1, T0);
        let jaero = External { source: Source::Jaero, pos: Some((45.52, 9.25)), addr_type: Some(modes::AddrType::Jaero), ..Default::default() };
        assert_eq!(apply_external(&mut a, &jaero, T0, T0), Pos::New);
        // heard no other way: ADS-C for as long as the position stands
        assert_eq!(crate::json::type_str(&a, T0 + 600_000), "adsc");
        // heard directly: Mode S again a minute and a half on, the position kept
        a.direct = T0 + 100_000;
        assert_eq!(crate::json::type_str(&a, T0 + 80_000), "adsc");
        assert_eq!(crate::json::type_str(&a, T0 + 100_000), "mode_s");
        assert!(a.pos.valid(T0 + 100_000));
    }

    #[test]
    fn an_aircraft_standing_still_keeps_a_fresh_position() {
        let mut a = Aircraft::new(1, T0);
        for i in 0..30u64 {
            feed(&mut a, &enc::airborne_position(1, 45.5, 9.25, 35000, i % 2 == 1, 11), T0 + i * 1000);
        }
        assert_eq!(a.pos.src, Source::Adsb);
        assert!(T0 + 29_000 - a.pos.t <= 1000, "position {} ms old", T0 + 29_000 - a.pos.t);
    }

    #[test]
    fn surface_messages_keep_an_aircraft_on_the_ground() {
        let mut a = Aircraft::new(1, T0);
        let m = modes::decode(&enc::surface_position(1, 45.5, 9.25, 12.0, 90.0, false), |_| true).unwrap();
        apply(&mut a, &m, 100, T0, 1, Some((45.6, 9.3)), 0);
        let m = modes::decode(&enc::surface_position(1, 45.5, 9.25, 12.0, 90.0, true), |_| true).unwrap();
        let r = apply(&mut a, &m, 100, T0 + 500, 1, Some((45.6, 9.3)), 0);
        assert_eq!(r.pos, Pos::New);
        assert_eq!(a.receiver_count(T0 + 500), 1);
        assert!((r.lat - 45.5).abs() < 1e-4 && (r.lon - 9.25).abs() < 1e-4);
        assert!(a.on_ground(T0 + 500));
        // an identification message with "airborne" capability changes nothing
        feed(&mut a, &enc::ident(1, b"TEST123 ", 0xA3), T0 + 700);
        assert!(a.on_ground(T0 + 700));
        // an airborne position does
        feed(&mut a, &enc::airborne_position(1, 45.5, 9.25, 500, false, 11), T0 + 1200);
        assert!(!a.on_ground(T0 + 1200));
    }

    #[test]
    fn a_landing_aircraft_is_read_against_where_it_just_was() {
        // Seen beside readsb: airliners back from long flights landed, were
        // refused on the ground and started over, and were then read
        // against where they had stood hours before at the far end, one a
        // quarter of the globe away in latitude, one in longitude. readsb
        // kept them at the airport.
        let mut a = Aircraft::new(1, T0);
        a.last_place = Some((7.18, 79.89));
        feed(&mut a, &enc::airborne_position(1, 55.95, 37.40, 1000, false, 11), T0);
        feed(&mut a, &enc::airborne_position(1, 55.95, 37.40, 1000, true, 11), T0 + 500);
        assert!(a.pos_valid(T0 + 500));
        // on the ground, out of reach of that last fix until it starts over
        let mut t = T0 + 1500;
        for i in 0..12 {
            feed(&mut a, &enc::surface_position(1, 56.10, 37.40, 10.0, 0.0, i % 2 == 1), t);
            t += 500;
        }
        assert!(a.pos_valid(t) && (a.pos.v.0 - 56.10).abs() < 1e-3 && (a.pos.v.1 - 37.40).abs() < 1e-3, "placed at {:?}", a.pos.v);
    }

    #[test]
    fn a_stray_fix_does_not_carry_a_parked_aircraft_away() {
        // Seen beside readsb, on one trusted link carrying many receivers:
        // an aircraft parked overnight at a European airport was placed,
        // a minute and a half before it started to move, by one airborne
        // pair from 7,000 km away (low and slow over the American Midwest,
        // no doubt another aircraft under the same address). Its surface
        // messages were then read against that fix and showed it a quarter
        // of the globe west, on the ground, for seven minutes, until it
        // took off. readsb kept it at the airport throughout.
        let (airport, stray) = ((45.731, 4.938), (39.067, -94.897));
        let say = |a: &mut Aircraft, f: &[u8], now: Ms, rx: u64, key: u64| {
            let m = modes::decode(f, |_| true).unwrap();
            a.by_trusted = true;
            apply(a, &m, 100, now, rx, None, key)
        };
        let mut a = Aircraft::new(1, T0);
        // where it stood when it went quiet, hours before
        a.last_place = Some(airport);
        say(&mut a, &enc::airborne_position(1, stray.0, stray.1, 425, false, 11), T0, 2, 1);
        say(&mut a, &enc::airborne_position(1, stray.0, stray.1, 425, true, 11), T0 + 500, 2, 2);
        assert!(a.pos_valid(T0 + 500) && dist_m(a.pos.v.0, a.pos.v.1, stray.0, stray.1) < 1_000.0, "the stray fix is taken: {:?}", a.pos.v);
        let mut t = T0 + 95_000;
        for i in 0..420u64 {
            say(&mut a, &enc::surface_position(1, airport.0, airport.1, 0.0, 0.0, i % 2 == 1), t, 3, 10 + i);
            let at_airport = dist_m(a.pos.v.0, a.pos.v.1, airport.0, airport.1) < 500_000.0;
            let at_stray = dist_m(a.pos.v.0, a.pos.v.1, stray.0, stray.1) < 1_000.0;
            assert!(!a.pos_valid(t) || at_airport || at_stray, "message {i}: placed at {:?}", a.pos.v);
            t += 1000;
        }
        assert!(a.pos_valid(t - 1000) && dist_m(a.pos.v.0, a.pos.v.1, airport.0, airport.1) < 1_000.0, "at the end: {:?}", a.pos.v);
    }

    #[test]
    fn gps_lost_shows_and_keeps_the_aircraft_listed_as_on_readsb() {
        // every case and moment here was measured on readsb (gps_stated)
        struct Run {
            a: Aircraft,
            shown: Vec<(u64, u64)>, // (second first shown, the second it names)
        }
        // each second: a pair of positions, then a status every `cad`
        // (the first second only the status: the tests show a first pair,
        // which --json-reliable 2 does not)
        let run = |cad: u64, bad: std::ops::Range<u64>, pos_until: u64, es_until: u64, end: u64, tc0: bool, status: bool| {
            let mut r = Run { a: Aircraft::new(1, T0), shown: vec![] };
            for k in 0..end {
                let t = T0 + k * 1000;
                let lat = 45.0 + k as f64 * 0.002;
                if k < pos_until && (k > 0 || !status) {
                    for odd in [false, true] {
                        feed(&mut r.a, &enc::airborne_position(1, lat, 9.0, 35000, odd, 11), t);
                    }
                } else if tc0 && k < es_until {
                    feed(&mut r.a, &enc::raw_es(17, 5, 1, 0), t);
                }
                if status && k < es_until && k % cad == 0 {
                    let nacp = if bad.contains(&k) { 0 } else { 9 };
                    feed(&mut r.a, &enc::op_status(1, nacp, 3, 2, 2), t);
                }
                let now = t + 600;
                let named = r.a.gps_lost(now).map(|g| (g.0 - T0) / 1000);
                if let Some(s) = named {
                    if r.shown.last().map_or(true, |x| x.1 != s) {
                        r.shown.push((k, s));
                    }
                }
            }
            r
        };
        // 17 messages, whatever their rate
        for (cad, at, from) in [(1, 47, 20), (2, 64, 20), (3, 81, 21), (5, 115, 20), (7, 147, 21)] {
            assert_eq!(run(cad, 20..999, 999, 999, 160, false, true).shown, [(at, from)], "a status every {cad} s");
        }
        // type code 0, from the last position, with a NACp of 9 or none
        for status in [true, false] {
            assert_eq!(run(5, 999..999, 20, 999, 60, true, status).shown, [(46, 19)], "type code 0, status {status}");
        }
        assert!(run(5, 999..999, 20, 40, 120, true, true).shown.is_empty(), "too few of them");
        // never good, never lost
        assert!(run(1, 0..999, 999, 999, 100, false, true).shown.is_empty());
        // good again for too short a time: lost again 15 s after the last good position
        assert_eq!(run(5, 20..130, 150, 150, 200, false, true).shown, [(115, 20)], "19 bad, three taken off");
        assert_eq!(run(5, 20..132, 152, 152, 200, false, true).shown, [(115, 20), (166, 151)], "20 bad, three taken off");
        assert_eq!(run(5, 20..150, 180, 180, 220, false, true).shown, [(115, 20)], "good for 30 s");
        assert_eq!(run(1, 20..80, 83, 83, 120, false, true).shown, [(47, 20), (97, 82)]);
        assert_eq!(run(1, 20..80, 85, 85, 120, false, true).shown, [(47, 20)]);

        // silent from 130 s: listed until 900 s after the position it names
        let a = run(5, 20..999, 130, 130, 131, false, true).a;
        let list = |a: &Aircraft, s: u64| crate::json::listed(a, T0 + s * 1000, 60_000);
        assert!(list(&a, 180) && list(&a, 300) && list(&a, 919) && !list(&a, 922));
        // and kept so long even where no trace holds it
        let st = Store::new();
        st.shard(1).lock().map.insert(1, Box::new(a));
        st.expire(T0 + 900_000, 300_000, 0);
        assert!(st.shard(1).lock().map.contains_key(&1));
        // one that was never lost goes with its last minute
        let a = run(5, 999..999, 130, 130, 131, false, true).a;
        assert!(list(&a, 180) && !list(&a, 195));
    }

    #[test]
    fn a_parked_aircraft_is_placed_by_where_it_last_was() {
        // no receiver location at all: only the aircraft's own history
        let mut a = Aircraft::new(1, T0);
        feed(&mut a, &enc::airborne_position(1, 45.5, 9.25, 500, false, 11), T0);
        feed(&mut a, &enc::airborne_position(1, 45.5, 9.25, 500, true, 11), T0 + 500);
        assert!(a.pos_valid(T0 + 500));
        // an hour later it moves on the ground, a little way off
        let t = T0 + 3_600_000;
        feed(&mut a, &enc::surface_position(1, 45.51, 9.26, 12.0, 90.0, false), t);
        let r = feed(&mut a, &enc::surface_position(1, 45.51, 9.26, 12.0, 90.0, true), t + 500);
        assert_eq!(r.pos, Pos::New);
        assert!((r.lat - 45.51).abs() < 1e-4 && (r.lon - 9.26).abs() < 1e-4);
        // an aircraft never placed has nothing to go by
        let mut b = Aircraft::new(2, T0);
        feed(&mut b, &enc::surface_position(2, 45.51, 9.26, 12.0, 90.0, false), t);
        let r = feed(&mut b, &enc::surface_position(2, 45.51, 9.26, 12.0, 90.0, true), t + 500);
        assert_eq!(r.pos, Pos::None);
    }

    #[test]
    fn a_silent_aircraft_is_forgotten_but_its_trace_and_place_stay() {
        let st = Store::new();
        {
            let mut sh = st.shard(1).lock();
            let a = sh.map.entry(1).or_insert_with(|| Box::new(Aircraft::new(1, T0)));
            feed(a, &enc::airborne_position(1, 45.5, 9.25, 500, false, 11), T0);
            feed(a, &enc::airborne_position(1, 45.5, 9.25, 500, true, 11), T0 + 500);
            a.trace.points.push(crate::trace::Packed::pack(&crate::trace::Point { t: T0, lat: 45_500_000, lon: 9_250_000, alt: 500, alt_geom: crate::trace::NONE, gs: 0, track: 0, rate: 0, geom_rate: 0, ias: 0, flags: 0, addr_type: 0 }));
        }
        // ten minutes: still itself
        st.expire(T0 + 600_000, 300_000, 86_400_000);
        assert!(st.shard(1).lock().map[&1].pos.src != Source::Invalid);
        // twenty: a new record, which still says where it last was
        assert_eq!(st.expire(T0 + 1_200_000, 300_000, 86_400_000), 1);
        {
            let sh = st.shard(1).lock();
            let g = &sh.gone[&1];
            assert!(sh.map.is_empty() && g.pos.src != Source::Invalid && g.trace.len() == 1);
        }
        // past the hour that is gone too, kept only as a rough place
        let t = T0 + 3_700_000;
        st.expire(t, 300_000, 86_400_000);
        let mut sh = st.shard(1).lock();
        sh.wake(1, t);
        let a = sh.map.get_mut(&1).unwrap();
        assert!(a.pos.src == Source::Invalid && a.last_place.is_some() && a.messages == 0 && a.trace.len() == 1);
        feed(a, &enc::surface_position(1, 45.51, 9.26, 12.0, 90.0, false), t);
        let r = feed(a, &enc::surface_position(1, 45.51, 9.26, 12.0, 90.0, true), t + 500);
        assert_eq!(r.pos, Pos::New);
        assert!((r.lat - 45.51).abs() < 1e-4);
    }

    #[test]
    fn an_aircraft_only_mlat_places_has_a_direction() {
        // tools/mlat_track_probe.py beside readsb: north at first, then
        // the direction of each step of 100 m or more, and of no smaller
        let at = |p: (f64, f64)| External { source: Source::Mlat, pos: Some(p), addr_type: Some(modes::AddrType::Mlat), ..Default::default() };
        // as the JSON has it: none beside a reported track
        let shown = |a: &Aircraft, t: Ms| a.track.get(t).is_none().then(|| if a.calc_track.t != 0 { a.calc_track.v.round() } else { 0.0 });
        let mut a = Aircraft::new(1, T0);
        apply_external(&mut a, &at((45.0, 9.0)), T0, T0);
        assert_eq!(shown(&a, T0), Some(0.0));
        // 231 m east in a second: 450 kt
        apply_external(&mut a, &at((45.0, 9.00294)), T0 + 1000, T0 + 1000);
        assert_eq!(shown(&a, T0 + 1000), Some(90.0));
        // 31 m north, a helicopter at 60 kt: no word on direction
        apply_external(&mut a, &at((45.00028, 9.00294)), T0 + 2000, T0 + 2000);
        assert_eq!(shown(&a, T0 + 2000), Some(90.0));
        // due north is 360, 0 being an aircraft that has none yet
        apply_external(&mut a, &at((45.003, 9.00294)), T0 + 3000, T0 + 3000);
        assert_eq!(shown(&a, T0 + 3000), Some(360.0));
        // a track the solver gives is shown instead
        apply_external(&mut a, &External { track: Some(123.0), gs: Some(400.0), ..at((45.006, 9.00294)) }, T0 + 4000, T0 + 4000);
        assert_eq!(shown(&a, T0 + 4000), None);
    }

    #[test]
    fn an_aircraft_first_heard_on_the_ground_is_placed_by_the_site() {
        // no receiver location, no history: the aggregator's own place
        // serves, for an airport a receiver there could hear
        let say = |a: &mut Aircraft, p: (f64, f64), site: (f64, f64)| {
            for i in 0..2u64 {
                let m = modes::decode(&enc::surface_position(a.addr, p.0, p.1, 10.0, 90.0, i == 1), |_| true).unwrap();
                apply(a, &m, 100, T0 + 500 * i, 1, Some(site), i);
            }
        };
        let mut a = Aircraft::new(1, T0);
        say(&mut a, (45.63, 8.72), (45.5, 9.2));
        assert!(a.pos_valid(T0 + 500) && (a.pos.v.0 - 45.63).abs() < 1e-3 && (a.pos.v.1 - 8.72).abs() < 1e-3);
        // one a quarter of the globe from the site decodes to somewhere
        // near it, and is not believed
        let mut b = Aircraft::new(2, T0);
        say(&mut b, (40.64, -73.78), (45.5, 9.2));
        assert!(!b.pos_valid(T0 + 500), "placed at {:?}", b.pos.v);
    }

    #[test]
    fn two_aircraft_under_one_address() {
        // Rome and Texas, each sending twice a second, through one
        // receiver that hears both and through two receivers each.
        let (rome, texas) = ((41.9, 12.5), (35.0, -100.0));
        // standing still (the same words again and again) and under way
        for (nrx, step) in [(1u64, 0.0), (2, 0.0), (1, 0.0015), (2, 0.0015)] {
            let mut a = Aircraft::new(1, T0);
            let mut key = 0;
            let mut n = 0.0;
            // (each says where it is, the place it sends being returned)
            let mut say = |a: &mut Aircraft, p: (f64, f64), odd: bool, t: Ms, first_rx: u64| -> (f64, f64) {
                key += 1;
                n += step;
                let m = modes::decode(&enc::airborne_position(1, p.0 + n, p.1, 36000, odd, 11), |_| true).unwrap();
                // now one receiver is first with it, now the other
                let lead = first_rx + key % nrx;
                let r = apply(a, &m, 100, t, lead, None, key);
                if r.pos != Pos::None {
                    a.remember(key, t, true);
                }
                for rx in (first_rx..first_rx + nrx).filter(|&rx| rx != lead) {
                    match a.duplicate(key, 100, t + 20, rx, true) {
                        Some(_) => a.confirm_position(rx, t + 20),
                        None => {
                            a.corroborate_suspect(key, rx, t + 20);
                        }
                    }
                }
                (p.0 + n, p.1)
            };
            let at = |a: &Aircraft, p: (f64, f64), t: Ms| a.pos_valid(t) && dist_m(a.pos.v.0, a.pos.v.1, p.0, p.1) < 60_000.0;
            let mut rome_now = rome;
            let mut t = T0;
            for i in 0..40 {
                rome_now = say(&mut a, rome, i % 2 == 1, t, 1);
                t += 500;
            }
            assert!(at(&a, rome_now, t));
            // both for two minutes, longer than the second's pairs take to
            // drop a track that none of its own fit (`CONTRA_HOLD`): the
            // first is kept throughout
            for i in 0..240 {
                say(&mut a, texas, i % 2 == 1, t + 250, if nrx == 1 { 1 } else { 5 });
                rome_now = say(&mut a, rome, i % 2 == 0, t + 500, 1);
                t += 500;
                assert!(at(&a, rome_now, t), "{nrx} receivers, step {step}, message {i}: at {:?}", a.pos.v);
            }
            // the first stops: the second takes over, not at once
            let stopped = t;
            let mut moved = None;
            let mut texas_now;
            for i in 0..120 {
                texas_now = say(&mut a, texas, i % 2 == 1, t + 250, if nrx == 1 { 1 } else { 5 });
                t += 500;
                assert!(at(&a, rome_now, t) || at(&a, texas_now, t) || !a.pos_valid(t), "{nrx} receivers, step {step}: at {:?}", a.pos.v);
                if moved.is_none() && at(&a, texas_now, t) {
                    moved = Some(t - stopped);
                }
            }
            let moved = moved.expect("the second is believed in the end");
            assert!((8_000..=30_000).contains(&moved), "{nrx} receivers, step {step}: moved after {moved} ms");
        }
    }

    #[test]
    fn a_track_read_against_a_wrong_place_gives_way_to_its_own_pairs() {
        // Seen on the shadow: a Gulf airliner's transponder said it was
        // near 0 N 0 E for a while. When its real place came back, its
        // messages read one at a time against that track fell four
        // latitude zones south (24.4 degrees), and its pairs, decoded
        // where it was, were refused as out of the track's reach: held
        // there to its landing, 17 minutes; readsb had it right.
        let (real, zero) = ((24.40, 55.08), (-0.0136, -0.0516));
        // (under way, and standing still: the same words again and again)
        for (quiet, odd_first, step) in [(150_000, true, 5e-4), (150_000, false, 5e-4), (400_000, true, 5e-4), (0, true, 5e-4), (150_000, true, 0.0), (150_000, false, 0.0)] {
            let mut a = Aircraft::new(1, T0);
            feed(&mut a, &enc::velocity(1, 450.0, 90.0, 0, None), T0);
            let mut t = T0;
            for i in 0..30 {
                feed(&mut a, &enc::airborne_position(1, zero.0, zero.1 + i as f64 * 5e-4, 35000, i % 2 == 1, 11), t);
                t += 500;
            }
            assert!(dist_m(a.pos.v.0, a.pos.v.1, zero.0, zero.1) < 10_000.0);
            let back = t + quiet;
            let mut released = None;
            for i in 0..400u64 {
                let now = back + i * 500;
                if i % 20 == 0 {
                    feed(&mut a, &enc::velocity(1, 450.0, 90.0, 0, None), now);
                }
                let r = feed(&mut a, &enc::airborne_position(1, real.0, real.1 + i as f64 * step, 35000, (i % 2 == 0) == odd_first, 11), now);
                let there = a.pos_valid(now) && dist_m(a.pos.v.0, a.pos.v.1, real.0, real.1) < 50_000.0;
                match released {
                    None if there => released = Some(now - back),
                    Some(_) => assert!(there, "quiet {quiet}, odd first {odd_first}, step {step}: back off at {:?} after {} ms ({:?})", a.pos.v, now - back, r.pos),
                    None => {}
                }
            }
            let released = released.unwrap_or_else(|| panic!("quiet {quiet}, odd first {odd_first}, step {step}: still at {:?}", a.pos.v));
            assert!(released <= CONTRA_HOLD + 5_000, "quiet {quiet}, odd first {odd_first}, step {step}: released after {released} ms");
            if quiet > 0 {
                assert!(released >= CONTRA_HOLD, "quiet {quiet}, odd first {odd_first}, step {step}: released after {released} ms");
            }
        }
    }

    #[test]
    fn a_track_on_the_ground_read_against_another_aircraft_gives_way() {
        // Seen on the shadow: an address carried by an aircraft over Rio
        // (a BaseStation feed) and one standing at Henderson, Nevada. The
        // second's surface messages, read against Rio, put it in the zone
        // beside Rio, and each renewed it there: 86 minutes, until the
        // feed placed it in Nevada. readsb showed the same place and
        // dropped it 95 s after its pairs began, a pair every 5 s.
        let (rio, hen, rx_place) = ((-22.997, -43.236), (35.978, -115.139), (36.1, -115.2));
        // (standing, and taxiing; with the receiver's place, and without)
        for (step, receiver) in [(0.0, true), (0.0, false), (2e-5, true)] {
            let mut a = Aircraft::new(1, T0);
            let sbs = External { source: Source::Sbs, pos: Some(rio), gs: Some(90.0), ..Default::default() };
            for i in 0..10u64 {
                apply_external(&mut a, &sbs, T0 + i * 6000, T0 + i * 6000);
            }
            let start = T0 + 54_000 + 270_000;
            let (mut beside_rio, mut released, mut placed) = (false, None, None);
            for i in 0..80u64 {
                let now = start + i * 2500;
                let m = modes::decode(&enc::surface_position(1, hen.0 + i as f64 * step, hen.1, 0.0, 0.0, i % 2 == 1), |_| true).unwrap();
                // (as net.rs: the receiver's place only for an aircraft with none)
                let rx_ref = if receiver && !a.pos_valid(now) { Some(rx_place) } else { None };
                apply(&mut a, &m, 100, now, 1, rx_ref, 0);
                let valid = a.pos_valid(now);
                if valid && dist_m(a.pos.v.0, a.pos.v.1, rio.0, rio.1) < 200_000.0 {
                    beside_rio = true;
                    assert!(released.is_none(), "step {step}, receiver {receiver}: back beside Rio at {} ms", now - start);
                } else if beside_rio && released.is_none() {
                    released = Some(now - start);
                }
                if valid && dist_m(a.pos.v.0, a.pos.v.1, hen.0, hen.1) < 2_000.0 && placed.is_none() {
                    placed = Some(now - start);
                }
            }
            // read against Rio first, as readsb was
            assert!(beside_rio, "step {step}, receiver {receiver}");
            let released = released.unwrap_or_else(|| panic!("step {step}, receiver {receiver}: still at {:?}", a.pos.v));
            assert!((CONTRA_HOLD..=CONTRA_HOLD + 20_000).contains(&released), "step {step}, receiver {receiver}: released after {released} ms");
            if receiver {
                let placed = placed.unwrap_or_else(|| panic!("step {step}: never placed at Henderson, at {:?}", a.pos.v));
                assert!(placed <= released + 10_000, "step {step}: placed after {placed} ms, released after {released} ms");
            } else {
                assert!(!a.pos_valid(start + 79 * 2500), "nowhere to read it against, yet at {:?}", a.pos.v);
            }
        }
    }

    #[test]
    fn one_receiver_cannot_move_a_confirmed_aircraft() {
        let mut a = Aircraft::new(1, T0);
        let feed_rx = |a: &mut Aircraft, f: &[u8], now: Ms, rx: u64, key: u64| {
            let m = modes::decode(f, |_| true).unwrap();
            apply(a, &m, 100, now, rx, None, key)
        };
        feed_rx(&mut a, &enc::airborne_position(1, 45.5, 9.25, 35000, false, 11), T0, 1, 10);
        feed_rx(&mut a, &enc::airborne_position(1, 45.5, 9.25, 35000, true, 11), T0 + 400, 1, 11);
        // receiver 2 hears the same transmission
        a.confirm_position(2, T0 + 450);
        // receiver 3 alone insists on a place 280 km away, again and again
        let mut t = T0 + 1000;
        for i in 0..20u64 {
            let r = feed_rx(&mut a, &enc::airborne_position(1, 48.0 + i as f64 * 1e-4, 9.25, 35000, i % 2 == 1, 11), t, 3, 100 + i);
            assert_eq!(r.pos, Pos::None);
            a.confirm_position(2, t); // the honest receivers keep agreeing
            t += 500;
            // and each time it is receiver 3 that is held responsible
            if i > 0 {
                assert_eq!(a.take_blame(t), ([3, 0, 0, 0], 1));
            }
        }
        assert!((a.pos.v.0 - 45.5).abs() < 1e-3);

        // but when a second receiver hears those same messages, an
        // aircraft is sending them: nobody is blamed, and once the first
        // place has had no word for a while, it is believed
        let mut b = Aircraft::new(2, T0);
        feed_rx(&mut b, &enc::airborne_position(2, 45.5, 9.25, 35000, false, 11), T0, 1, 10);
        feed_rx(&mut b, &enc::airborne_position(2, 45.5, 9.25, 35000, true, 11), T0 + 400, 1, 11);
        b.confirm_position(2, T0 + 450);
        let mut t = T0 + 1000;
        for i in 0..40u64 {
            feed_rx(&mut b, &enc::airborne_position(2, 48.0 + i as f64 * 1e-4, 9.25, 35000, i % 2 == 1, 11), t, 3, 200 + i);
            b.corroborate_suspect(200 + i, 4, t);
            assert_eq!(b.take_blame(t + 3000).1, 0);
            assert!(i >= 12 || (b.pos.v.0 - 45.5).abs() < 1e-3, "not within seven seconds");
            t += 500;
        }
        assert!((b.pos.v.0 - 48.0).abs() < 0.01, "{}", b.pos.v.0);
    }

    #[test]
    fn the_many_are_believed_over_the_few() {
        let feed_rx = |a: &mut Aircraft, f: &[u8], now: Ms, rx: u64, key: u64| {
            let m = modes::decode(f, |_| true).unwrap();
            apply(a, &m, 100, now, rx, None, key)
        };
        let mut a = Aircraft::new(1, T0);
        feed_rx(&mut a, &enc::airborne_position(1, 45.5, 9.25, 35000, false, 11), T0, 1, 10);
        feed_rx(&mut a, &enc::airborne_position(1, 45.5, 9.25, 35000, true, 11), T0 + 400, 1, 11);
        let mut t = T0 + 1000;
        for i in 0..20u64 {
            // five receivers agree where it is
            for rx in 2..=5 {
                a.confirm_position(rx, t);
            }
            // two receivers relay the same false message, again and again
            let r = feed_rx(&mut a, &enc::airborne_position(1, 48.0 + i as f64 * 1e-4, 9.25, 35000, i % 2 == 1, 11), t, 8, 100 + i);
            assert_eq!(r.pos, Pos::None);
            assert!(!a.corroborate_suspect(100 + i, 9, t + 50), "two against five do not move it");
            t += 500;
        }
        assert!((a.pos.v.0 - 45.5).abs() < 1e-3);
        // and both are held responsible
        let (who, n) = a.take_blame(t + 5000);
        assert_eq!((n, who[0], who[1]), (2, 8, 9));
    }

    #[test]
    fn a_trusted_link_holds_a_track_against_any_number() {
        let feed_rx = |a: &mut Aircraft, f: &[u8], now: Ms, rx: u64, key: u64| {
            let m = modes::decode(f, |_| true).unwrap();
            apply(a, &m, 100, now, rx, None, key)
        };
        let mut a = Aircraft::new(1, T0);
        a.by_trusted = true;
        feed_rx(&mut a, &enc::airborne_position(1, 45.5, 9.25, 35000, false, 11), T0, 1, 1);
        feed_rx(&mut a, &enc::airborne_position(1, 45.5, 9.25, 35000, true, 11), T0 + 400, 1, 2);
        assert!(a.anchored(T0 + 400));
        // one trusted receiver, then five strangers telling the same lie
        // in the same messages, for twenty seconds
        a.by_trusted = false;
        let mut t = T0 + 1000;
        for i in 0..40u64 {
            let lie = enc::airborne_position(1, 48.0 + i as f64 * 1e-4, 9.25, 35000, i % 2 == 1, 11);
            assert_eq!(feed_rx(&mut a, &lie, t, 10, 100 + i).pos, Pos::None);
            for rx in 11..15 {
                assert!(!a.corroborate_suspect(100 + i, rx, t + 20));
            }
            t += 500;
        }
        assert!((a.pos.v.0 - 45.5).abs() < 1e-3, "it has not moved");
        // without the trusted link's word for half a minute, the many decide again
        assert!(!a.anchored(T0 + 400 + 31_000));
    }

    #[test]
    fn frames_repeat_only_within_the_window() {
        let mut a = Aircraft::new(1, T0);
        a.remember(42, T0, true);
        assert_eq!(a.duplicate(42, 10, T0 + 100, 7, true), Some(true));
        assert_eq!(a.duplicate(43, 10, T0 + 100, 7, true), None);
        assert_eq!(a.duplicate(42, 10, T0 + 500, 7, true), None, "a later repeat is a new transmission");
        assert_eq!(a.messages, 1);
    }

    #[test]
    fn fields_expire() {
        let mut a = Aircraft::new(1, T0);
        feed(&mut a, &enc::ident(1, b"TEST123 ", 0xA3), T0);
        feed(&mut a, &enc::velocity(1, 450.0, 90.0, 0, None), T0);
        assert!(a.gs.get(T0 + 59_000).is_some());
        assert!(a.gs.get(T0 + 63_000).is_none());
        // the identification comes rarely and is kept three minutes
        assert!(a.callsign.get(T0 + 179_000).is_some());
        assert!(a.callsign.get(T0 + 187_000).is_none());
    }

    #[test]
    fn a_lesser_source_waits_a_quarter_minute() {
        let mut a = Aircraft::new(1, T0);
        feed(&mut a, &enc::target_state(1, 38_016, 1013.6, 90.0, 0), T0);
        // version unknown: still, the selected altitude is taken
        assert_eq!(a.nav_alt_mcp.get(T0), Some(38_016));
        let commb = enc::long_ap(20, modes::alt::ac13_encode(38_000), 1, enc::bds40(38_000, 38_000, 1013.2));
        feed(&mut a, &commb, T0 + 14_000);
        assert_eq!(a.nav_alt_mcp.get(T0 + 14_000), Some(38_016), "ADS-B said so 14 s ago");
        feed(&mut a, &commb, T0 + 35_000);
        assert_eq!(a.nav_alt_mcp.get(T0 + 35_000), Some(38_000), "ADS-B silent for 21 s: Comm-B counts");
    }

    #[test]
    fn surveillance_altitudes_need_backing() {
        // each case as measured on readsb
        let df4 = |alt: i32| enc::df4(1, alt, false);
        let adsb = |a: &mut Aircraft, t: Ms| {
            feed(a, &enc::airborne_position(1, 45.5, 9.25, 36000, false, 11), t);
            feed(a, &enc::airborne_position(1, 45.5, 9.25, 36000, true, 11), t + 100);
        };
        let mut a = Aircraft::new(1, T0);
        feed(&mut a, &df4(34000), T0);
        assert_eq!(a.alt_baro.get(T0), None, "one reply, nothing known");
        feed(&mut a, &df4(34000), T0 + 300);
        assert_eq!(a.alt_baro.get(T0 + 300), Some(34000), "said twice");

        let mut a = Aircraft::new(1, T0);
        adsb(&mut a, T0);
        feed(&mut a, &df4(34000), T0 + 20_000);
        assert_eq!(a.alt_baro.get(T0 + 20_000), Some(34000), "ADS-B 20 s ago: taken");

        let mut a = Aircraft::new(1, T0);
        adsb(&mut a, T0);
        feed(&mut a, &df4(36000), T0 + 45_000);
        assert_eq!(a.alt_baro.get(T0 + 45_000), Some(36000), "agrees with ADS-B 45 s ago");

        let mut a = Aircraft::new(1, T0);
        adsb(&mut a, T0);
        feed(&mut a, &df4(34000), T0 + 45_000);
        assert_eq!(a.alt_baro.get(T0 + 45_000), None, "contradicts ADS-B 45 s ago: neither stands");

        let mut a = Aircraft::new(1, T0);
        adsb(&mut a, T0);
        feed(&mut a, &df4(36000), T0 + 80_000);
        assert_eq!(a.alt_baro.get(T0 + 80_000), None, "ADS-B altitude expired: one reply is not enough");
        feed(&mut a, &df4(36000), T0 + 80_300);
        assert_eq!(a.alt_baro.get(T0 + 80_300), Some(36000));
    }

    #[test]
    fn version_and_kind_follow_the_probed_rules() {
        let shown = |a: &Aircraft, t: Ms| (a.version_shown(t), crate::json::type_str(a, t));
        // never located: a Mode S target whose stated version holds 45 s,
        // stated again or not, until a message finds it that old
        let mut a = Aircraft::new(1, T0);
        feed(&mut a, &enc::op_status(1, 10, 3, 2, 2), T0);
        feed(&mut a, &enc::velocity(1, 450.0, 90.0, 0, None), T0 + 20_000);
        feed(&mut a, &enc::op_status(1, 10, 3, 2, 2), T0 + 30_000);
        assert_eq!(shown(&a, T0 + 50_000), (Some(2), "mode_s"));
        feed(&mut a, &enc::df11(1, false), T0 + 50_000);
        assert_eq!(shown(&a, T0 + 50_000), (None, "mode_s"));
        // a squitter that states none makes it 0
        feed(&mut a, &enc::velocity(1, 450.0, 90.0, 0, None), T0 + 51_000);
        assert_eq!(shown(&a, T0 + 51_000), (Some(0), "mode_s"));
        feed(&mut a, &enc::op_status(1, 10, 3, 2, 2), T0 + 52_000);
        assert_eq!(shown(&a, T0 + 52_000), (Some(2), "mode_s"));

        // located: an ADS-B aircraft, its version kept, until a message
        // comes 90 s after its last position
        let mut c = Aircraft::new(3, T0);
        feed(&mut c, &enc::airborne_position(3, 45.5, 9.25, 35000, false, 11), T0);
        feed(&mut c, &enc::airborne_position(3, 45.5, 9.25, 35000, true, 11), T0 + 400);
        feed(&mut c, &enc::op_status(3, 10, 3, 2, 2), T0 + 500);
        feed(&mut c, &enc::velocity(3, 450.0, 90.0, 0, None), T0 + 50_000);
        assert_eq!(shown(&c, T0 + 94_000), (Some(2), "adsb_icao"));
        feed(&mut c, &enc::velocity(3, 450.0, 90.0, 0, None), T0 + 95_000);
        assert_eq!(shown(&c, T0 + 95_000), (Some(0), "mode_s"));
        // an aircraft whose squitters kept coming while it was placed
        // is given until the 90 s; one that fell quiet is not
        let mut d = Aircraft::new(4, T0);
        feed(&mut d, &enc::airborne_position(4, 45.5, 9.25, 35000, false, 11), T0);
        feed(&mut d, &enc::airborne_position(4, 45.5, 9.25, 35000, true, 11), T0 + 400);
        feed(&mut d, &enc::op_status(4, 10, 3, 2, 2), T0 + 500);
        feed(&mut d, &enc::velocity(4, 450.0, 90.0, 0, None), T0 + 50_000);
        feed(&mut d, &enc::velocity(4, 450.0, 90.0, 0, None), T0 + 85_000);
        assert_eq!(shown(&d, T0 + 85_000), (Some(2), "adsb_icao"));
        let mut e = Aircraft::new(5, T0);
        feed(&mut e, &enc::airborne_position(5, 45.5, 9.25, 35000, false, 11), T0);
        feed(&mut e, &enc::airborne_position(5, 45.5, 9.25, 35000, true, 11), T0 + 400);
        feed(&mut e, &enc::op_status(5, 10, 3, 2, 2), T0 + 500);
        feed(&mut e, &enc::velocity(5, 450.0, 90.0, 0, None), T0 + 45_000);
        feed(&mut e, &enc::df11(5, false), T0 + 69_000);
        assert_eq!(shown(&e, T0 + 69_000), (Some(2), "adsb_icao"));
        feed(&mut e, &enc::velocity(5, 450.0, 90.0, 0, None), T0 + 70_000);
        assert_eq!(shown(&e, T0 + 70_000), (Some(0), "mode_s"));
        // a position without a status message: ADS-B again, version 0
        feed(&mut c, &enc::airborne_position(3, 45.5, 9.25, 35000, false, 11), T0 + 110_000);
        feed(&mut c, &enc::airborne_position(3, 45.5, 9.25, 35000, true, 11), T0 + 110_400);
        assert_eq!(shown(&c, T0 + 110_400), (Some(0), "adsb_icao"));
    }

    /// An even and an odd message 50 ms apart, the fix at `t` + 50.
    fn pair_at(a: &mut Aircraft, lon: f64, t: Ms) {
        feed(a, &enc::airborne_position(a.addr, 45.5, lon, 35000, false, 11), t);
        feed(a, &enc::airborne_position(a.addr, 45.5, lon, 35000, true, 11), t + 50);
    }

    /// Measured on readsb with --json-reliable 2 (tools/parity_probe.py):
    /// a second pair 1.6 s after the first did not show the aircraft,
    /// 2.4 s did; one message after the pair never did; a pair a second
    /// was shown from its fix 2.5 s on.
    #[test]
    fn a_position_is_believed_on_a_new_pair_more_than_two_seconds_on() {
        let mut a = Aircraft::new(7, T0);
        pair_at(&mut a, 9.25, T0);
        assert_eq!(a.rel, 1);
        assert!(a.pos_valid(T0 + 50) && a.pos_reliable(), "shown at --json-reliable 1");
        // one message, though it decodes with the old half, is no news
        feed(&mut a, &enc::airborne_position(7, 45.5, 9.26, 35000, true, 11), T0 + 3_050);
        assert_eq!((a.rel, a.pos.t), (1, T0 + 3_050));
        let mut b = Aircraft::new(7, T0);
        pair_at(&mut b, 9.25, T0);
        pair_at(&mut b, 9.26, T0 + 2_000);
        assert_eq!(b.rel, 1, "two seconds on is not enough");
        let mut c = Aircraft::new(7, T0);
        pair_at(&mut c, 9.25, T0);
        pair_at(&mut c, 9.26, T0 + 2_400);
        assert_eq!(c.rel, 2);
        // a pair a second: believed with the fix 2.5 s after the first
        let mut d = Aircraft::new(7, T0);
        for k in 0..8u64 {
            let lon = 9.25 + k as f64 * 0.001;
            feed(&mut d, &enc::airborne_position(7, 45.5, lon, 35000, false, 11), T0 + k * 1000);
            feed(&mut d, &enc::airborne_position(7, 45.5, lon, 35000, true, 11), T0 + k * 1000 + 500);
            if k == 2 {
                assert_eq!(d.rel, 1);
            }
        }
        assert_eq!(d.rel, 3);
        // the same messages, standing still, count once both are said again
        let mut e = Aircraft::new(7, T0);
        pair_at(&mut e, 9.25, T0);
        feed(&mut e, &enc::airborne_position(7, 45.5, 9.25, 35000, true, 11), T0 + 3_050);
        assert_eq!(e.rel, 1, "one half said again");
        feed(&mut e, &enc::airborne_position(7, 45.5, 9.25, 35000, false, 11), T0 + 3_500);
        assert_eq!(e.rel, 2);
    }

    #[test]
    fn a_fix_from_somewhere_else_is_believed_afresh_and_mlat_at_once() {
        let line = |lon: f64| External { source: Source::Sbs, pos: Some((45.5, lon)), addr_type: Some(AddrType::Other), gs: Some(450.0), ..Default::default() };
        let mut a = Aircraft::new(8, T0);
        apply_external(&mut a, &line(9.25), T0, T0);
        apply_external(&mut a, &line(9.2505), T0 + 2_000, T0 + 2_000);
        assert_eq!(a.rel, 1, "BaseStation lines two seconds apart");
        apply_external(&mut a, &line(9.251), T0 + 2_500, T0 + 2_500);
        assert_eq!(a.rel, 2);
        // its own messages at the same place carry the belief over
        pair_at(&mut a, 9.252, T0 + 3_500);
        assert_eq!((a.pos.src, a.rel), (Source::Adsb, 2));
        // a place out of reach of the last, once taken, starts over
        apply_external(&mut a, &line(12.0), T0 + 3_550 + HOLD_ESTABLISHED, T0 + 3_550 + HOLD_ESTABLISHED);
        assert_eq!((a.pos.v.1, a.rel), (12.0, 1));
        let mut m = Aircraft::new(9, T0);
        let mlat = External { source: Source::Mlat, pos: Some((45.5, 9.25)), addr_type: Some(AddrType::Mlat), ..Default::default() };
        apply_external(&mut m, &mlat, T0, T0);
        assert!(m.rel == 1 && m.pos_shown(T0), "readsb shows the first MLAT result");
    }

    /// A line every second (or 5 s) at 450 kt, from `from` s to `to` s at
    /// (45.5 + `north_km`, 9.25); the times of those that placed it.
    fn lines(a: &mut Aircraft, src: Source, north_km: f64, from: u64, to: u64, every: u64) -> Vec<u64> {
        let mut took = Vec::new();
        for k in (from..=to).step_by(every as usize) {
            let e = External { source: src, pos: Some((45.5 + north_km / 111.2, 9.25)), gs: Some(450.0), addr_type: Some(if src == Source::Mlat { AddrType::Mlat } else { AddrType::Other }), ..Default::default() };
            if apply_external(a, &e, T0 + k * 1000, T0 + k * 1000) == Pos::New && (a.pos.v.0 - (45.5 + north_km / 111.2)).abs() < 1e-9 {
                took.push(k);
            }
        }
        took
    }

    /// Measured on readsb (tools/parity_probe.py), lines every second
    /// from 1 s, the step at 20 s.
    #[test]
    fn a_feed_position_it_could_not_have_reached_waits() {
        // a step it can have made at 450 kt is taken as soon as it can
        let mut a = Aircraft::new(12, T0);
        lines(&mut a, Source::Sbs, 0.0, 1, 19, 1);
        assert_eq!(lines(&mut a, Source::Sbs, 2.0, 20, 30, 1)[0], 25, "readsb: 27");
        let mut m = Aircraft::new(13, T0);
        lines(&mut m, Source::Mlat, 0.0, 1, 19, 1);
        assert_eq!(lines(&mut m, Source::Mlat, 2.0, 20, 30, 1)[0], 22, "readsb: 23");
        // one far line changes nothing, nor renews the position
        let mut b = Aircraft::new(14, T0);
        lines(&mut b, Source::Mlat, 0.0, 1, 19, 1);
        assert!(lines(&mut b, Source::Mlat, 500.0, 20, 20, 1).is_empty());
        assert_eq!(b.pos.t, T0 + 19_000);
        // far lines: an established MLAT track holds 15 s, others 40 s
        assert_eq!(lines(&mut b, Source::Mlat, 500.0, 21, 60, 1)[0], 34, "readsb: 35");
        let mut c = Aircraft::new(15, T0);
        lines(&mut c, Source::Sbs, 0.0, 1, 19, 1);
        assert_eq!(lines(&mut c, Source::Sbs, 500.0, 21, 70, 5)[0], 61, "readsb: 61");
        // a position from one line holds 5 s
        let mut d = Aircraft::new(16, T0);
        lines(&mut d, Source::Sbs, 500.0, 1, 1, 1);
        assert_eq!(lines(&mut d, Source::Sbs, 0.0, 2, 10, 1)[0], 6, "readsb: 6");
    }

    /// readsb (tools/parity_probe.py, group S): shown, then silent 70 or
    /// 150 s, one line or one pair was shown at once, wherever it was.
    #[test]
    fn a_silence_keeps_the_belief_a_new_record_does_not() {
        let line = |lon: f64| External { source: Source::Sbs, pos: Some((45.5, lon)), gs: Some(450.0), addr_type: Some(AddrType::Other), ..Default::default() };
        let mut a = Aircraft::new(17, T0);
        for k in [0u64, 3, 6] {
            apply_external(&mut a, &line(9.25), T0 + k * 1000, T0 + k * 1000);
        }
        assert_eq!(a.rel, 3);
        apply_external(&mut a, &line(9.25), T0 + 76_000, T0 + 76_000);
        assert!(a.rel >= 3 && a.pos_shown(T0 + 76_000), "the same place after 70 s");
        apply_external(&mut a, &line(-100.0), T0 + 226_000, T0 + 226_000);
        assert!(a.rel >= 2 && a.pos.v.1 == -100.0, "anywhere after 150 s");
        // forgotten and heard again: a new record, which starts over
        let mut s = Shard::default();
        s.gone.insert(17, Gone { seen: T0, pos: a.pos, nic: 0, rc: 0, last_place: None, heat_tag: 0, trace: Default::default() });
        s.wake(17, T0 + 1_300_000);
        let b = s.map.get_mut(&17).unwrap();
        assert!(b.pos_reliable(), "its last position is still shown as such");
        apply_external(b, &line(-100.0), T0 + 1_300_000, T0 + 1_300_000);
        assert_eq!(b.rel, 1);
    }

    #[test]
    fn a_position_not_believed_is_not_shown_however_current() {
        let mut a = Aircraft::new(10, T0);
        a.pos = F { v: (45.5, 9.25), t: T0, src: Source::Adsb, long: false };
        assert!(a.pos_valid(T0) && !a.pos_shown(T0));
        a.rel = 1;
        assert!(a.pos_shown(T0));
    }

    /// readsb dates a BaseStation line by the time it states (seen_pos
    /// that old, tools/parity_probe.py), and a line stated before the one
    /// it holds, arriving after it, changes nothing.
    #[test]
    fn a_line_stated_before_the_one_held_changes_nothing() {
        let line = |lon: f64, alt: i32| External { source: Source::Sbs, pos: Some((45.5, lon)), alt_baro: Some(alt), gs: Some(450.0), addr_type: Some(AddrType::Other), ..Default::default() };
        let mut a = Aircraft::new(11, T0);
        assert_eq!(apply_external(&mut a, &line(9.25, 35000), T0 + 5_000, T0 + 8_000), Pos::New);
        assert_eq!(a.pos.age_s(T0 + 8_000), 3.0, "dated as stated");
        assert_eq!(apply_external(&mut a, &line(9.20, 34000), T0, T0 + 9_000), Pos::None);
        assert_eq!((a.pos.v, a.alt_baro.get(T0 + 9_000)), ((45.5, 9.25), Some(35000)));
        assert_eq!(apply_external(&mut a, &line(9.253, 35100), T0 + 6_000, T0 + 9_000), Pos::New);
        assert_eq!(a.alt_baro.get(T0 + 9_000), Some(35100));
    }

    #[test]
    fn the_category_goes_37_minutes_after_the_identification() {
        let json = |a: &Aircraft, t: Ms| {
            let v = crate::json::View { now: t, reg: None, receiver_count: false, site: None, long_db: false };
            let mut o = String::new();
            crate::json::aircraft(&mut o, a, &v, None);
            o
        };
        let mut a = Aircraft::new(1, T0);
        feed(&mut a, &enc::ident(1, b"TEST123 ", 0xA3), T0);
        // kept listed by a BaseStation feed, a reply and a squitter now
        // and then: none of them renews it
        let line = External { source: Source::Sbs, alt_baro: Some(36000), ..Default::default() };
        let mut t = T0;
        while t < T0 + 2_300_000 {
            t += 5_000;
            apply_external(&mut a, &line, t, t);
            if t % 600_000 == 0 {
                feed(&mut a, &enc::df11(1, false), t);
                feed(&mut a, &enc::velocity(1, 450.0, 90.0, 0, None), t);
            }
        }
        assert_eq!(a.category_shown(T0 + 2_220_000), Some(0xA3));
        assert!(json(&a, T0 + 2_220_000).contains("\"category\":\"A3\""));
        assert_eq!(a.category_shown(T0 + 2_221_000), None);
        assert!(!json(&a, T0 + 2_221_000).contains("category"));
        // an identification two minutes on moves the end two minutes on
        let mut b = Aircraft::new(2, T0);
        feed(&mut b, &enc::ident(2, b"TEST123 ", 0xA3), T0);
        feed(&mut b, &enc::ident(2, b"TEST123 ", 0xA3), T0 + 120_000);
        assert_eq!(b.category_shown(T0 + 2_339_000), Some(0xA3));
        assert_eq!(b.category_shown(T0 + 2_341_000), None);
    }

    #[test]
    fn a_basestation_altitude_gives_a_geometric_one_by_the_last_difference() {
        // as probed on readsb: its own messages (velocity +225 ft) until
        // 35 s, BaseStation lines every 2 s climbing 25 ft a second
        let line = |sec: u64| External { source: Source::Sbs, pos: Some((45.503, 9.25)), alt_baro: Some(30_000 + 25 * sec as i32), ..Default::default() };
        let mut a = Aircraft::new(1, T0);
        for sec in 0..=200u64 {
            let t = T0 + sec * 1000;
            if sec <= 35 {
                feed(&mut a, &enc::airborne_position(1, 45.5, 9.25, 36000, sec % 2 == 1, 11), t);
                feed(&mut a, &enc::velocity(1, 440.0, 250.0, -640, Some(225)), t + 100);
            }
            if sec >= 4 && sec % 2 == 0 {
                apply_external(&mut a, &line(sec), t + 200, t + 200);
            }
            let at = t + 300;
            match sec {
                30 => assert_eq!(a.alt_geom.get(at), Some(36225), "its own"),
                // the lines have the altitude once its own is 15 s old
                52 | 94 => {
                    assert_eq!(a.alt_baro.get(at), Some(30_000 + 25 * sec as i32));
                    assert_eq!(a.alt_geom.get(at), Some(30_225 + 25 * sec as i32), "{sec} s");
                    assert_eq!(a.alt_geom.src, Source::Sbs);
                }
                // the difference is 60 s old: the last one made stands
                96 | 153 => assert_eq!(a.alt_geom.get(at), Some(30_225 + 25 * 94), "{sec} s"),
                156 => assert_eq!(a.alt_geom.get(at), None),
                _ => {}
            }
        }
        // lines that are the only altitude it has
        let mut b = Aircraft::new(2, T0);
        feed(&mut b, &enc::velocity(2, 440.0, 250.0, -640, Some(225)), T0);
        apply_external(&mut b, &line(4), T0 + 4000, T0 + 4000);
        assert_eq!(b.alt_geom.get(T0 + 4000), Some(30_325));
        apply_external(&mut b, &line(60), T0 + 60_000, T0 + 60_000);
        assert_eq!(b.alt_geom.get(T0 + 60_000), Some(31_725));
        apply_external(&mut b, &line(62), T0 + 62_000, T0 + 62_000);
        assert_eq!(b.alt_geom.get(T0 + 62_000), Some(31_725), "the difference has lapsed");
    }

    #[test]
    fn nic_supplement_a_lasts_a_minute_after_the_status_message() {
        // type 11 with supplement-B set, version 2: 9 / 75 with
        // supplement-A, 8 / 186 without
        let nic_b = |f: [u8; 14]| {
            let mut me = [0u8; 8];
            me[1..].copy_from_slice(&f[4..11]);
            me[1] |= 1;
            enc::raw_es(17, 5, 1, u64::from_be_bytes(me))
        };
        let mut a = Aircraft::new(1, T0);
        for sec in 0..=100u64 {
            let t = T0 + sec * 1000;
            if sec % 5 == 0 && sec <= 30 {
                feed(&mut a, &enc::op_status(1, 10, 3, 2, 2), t);
            }
            feed(&mut a, &nic_b(enc::airborne_position(1, 45.6 + sec as f64 * 3e-4, 9.25, 36000, sec % 2 == 1, 11)), t);
            match sec {
                30 | 90 => assert_eq!((a.nic, a.rc), (9, 75), "{sec} s"),
                91 | 100 => assert_eq!((a.nic, a.rc), (8, 186), "{sec} s"),
                _ => {}
            }
        }
        assert_eq!(a.version_shown(T0 + 100_000), Some(2));
    }

    #[test]
    fn a_single_message_is_no_better_than_the_place_it_is_read_against() {
        // as probed on readsb: a pair of type 11 (8 / 186), then type 9
        // messages alone (11 / 8 by their type), long after the pair
        let mut a = Aircraft::new(1, T0);
        for sec in 0..=80u64 {
            let t = T0 + sec * 1000;
            let lat = 45.5 + 5e-4 * sec as f64;
            feed(&mut a, &enc::velocity(1, 440.0, 250.0, 0, None), t);
            if sec == 3 || sec == 5 {
                feed(&mut a, &enc::airborne_position(1, lat, 9.25, 36000, false, 11), t + 100);
                feed(&mut a, &enc::airborne_position(1, lat, 9.25, 36000, true, 11), t + 200);
                assert_eq!((a.nic, a.rc), (8, 186));
            }
            if (40..=64).contains(&sec) && sec % 2 == 0 {
                let r = feed(&mut a, &enc::airborne_position(1, lat, 9.25, 36000, true, 9), t + 100);
                assert_eq!(r.pos, Pos::New, "{sec} s");
                assert!((a.pos.v.0 - lat).abs() < 1e-4);
                assert_eq!((a.nic, a.rc), (8, 8), "{sec} s");
            }
            if sec == 70 {
                feed(&mut a, &enc::airborne_position(1, lat, 9.25, 36000, false, 9), t + 100);
                feed(&mut a, &enc::airborne_position(1, lat, 9.25, 36000, true, 9), t + 200);
                assert_eq!((a.nic, a.rc), (11, 8), "a pair gives its own");
            }
        }
        // after a pair at 11 / 8, worse messages alone: 8 / 8 and 7 / 8
        for (tc, want) in [(11u8, (8, 8)), (12, (7, 8))] {
            let mut c = Aircraft::new(3, T0);
            for sec in 0..=50u64 {
                let t = T0 + sec * 1000;
                let lat = 45.9 + 5e-4 * sec as f64;
                feed(&mut c, &enc::velocity(3, 440.0, 250.0, 0, None), t);
                if sec == 3 || sec == 5 {
                    feed(&mut c, &enc::airborne_position(3, lat, 9.25, 36000, false, 9), t + 100);
                    feed(&mut c, &enc::airborne_position(3, lat, 9.25, 36000, true, 9), t + 200);
                    assert_eq!((c.nic, c.rc), (11, 8));
                }
                if sec >= 40 && sec % 2 == 0 {
                    assert_eq!(feed(&mut c, &enc::airborne_position(3, lat, 9.25, 36000, true, tc), t + 100).pos, Pos::New);
                    assert_eq!((c.nic, c.rc), want, "type {tc}, {sec} s");
                }
            }
        }
        // read against a BaseStation position: 0 / 0, the place moving
        let mut b = Aircraft::new(2, T0);
        let sbs = External { source: Source::Sbs, pos: Some((45.7, 9.25)), ..Default::default() };
        apply_external(&mut b, &sbs, T0, T0);
        for i in 1..=5u64 {
            let lat = 45.7 + 6e-4 * i as f64;
            let r = feed(&mut b, &enc::airborne_position(2, lat, 9.25, 36000, true, 11), T0 + 2000 * i);
            assert_eq!(r.pos, Pos::New);
            assert!((b.pos.v.0 - lat).abs() < 1e-4);
            assert_eq!((b.nic, b.rc), (0, 0), "message {i}");
        }
    }

    #[test]
    fn a_sil_that_says_nothing_of_its_kind_is_unknown() {
        // each history as probed on readsb; 0 unknown, 1 per hour, 2 per
        // sample, 3 hidden by a BaseStation position, 255 never stated
        let ts = |addr: u32| enc::target_state(addr, 36000, 1013.6, 250.0, 0x13);
        let sbs = External { source: Source::Sbs, pos: Some((45.7, 9.25)), alt_baro: Some(36000), ..Default::default() };
        let me = |f: [u8; 14]| {
            let mut b = [0u8; 8];
            b[1..].copy_from_slice(&f[4..11]);
            u64::from_be_bytes(b)
        };
        // target state messages alone
        let mut a = Aircraft::new(1, T0);
        feed(&mut a, &ts(1), T0);
        assert_eq!(a.sil_type, 0);
        let v = crate::json::View { now: T0, reg: None, receiver_count: false, site: None, long_db: false };
        let mut o = String::new();
        crate::json::aircraft(&mut o, &a, &v, None);
        assert!(o.contains("\"sil_type\":\"unknown\""), "{o}");
        // per hour stated, a BaseStation position, target state messages
        let mut a = Aircraft::new(2, T0);
        feed(&mut a, &enc::op_status(2, 10, 3, 2, 2), T0);
        assert_eq!(a.sil_type, 1);
        apply_external(&mut a, &sbs, T0 + 4000, T0 + 4000);
        assert_eq!(a.sil_type, 3);
        feed(&mut a, &ts(2), T0 + 8000);
        assert_eq!(a.sil_type, 0);
        // a BaseStation position, then version 0 position messages
        let mut a = Aircraft::new(3, T0);
        apply_external(&mut a, &sbs, T0, T0);
        feed(&mut a, &enc::airborne_position(3, 45.7, 9.25, 36000, false, 11), T0 + 4000);
        assert_eq!(a.sil_type, 0);
        // version 1 status messages alone
        let mut a = Aircraft::new(4, T0);
        let v1 = (me(enc::op_status(4, 10, 3, 2, 2)) & !(7 << 13)) | 1 << 13;
        feed(&mut a, &enc::raw_es(17, 5, 4, v1), T0);
        assert_eq!((a.version, a.sil.get(T0), a.sil_type), (1, Some(3), 0));
        // stated per hour or per sample: target state messages change nothing
        let mut a = Aircraft::new(5, T0);
        feed(&mut a, &enc::op_status(5, 10, 3, 2, 2), T0);
        feed(&mut a, &ts(5), T0 + 6000);
        assert_eq!(a.sil_type, 1);
        let mut a = Aircraft::new(6, T0);
        feed(&mut a, &enc::raw_es(17, 5, 6, me(enc::op_status(6, 10, 3, 2, 2)) | 1 << 1), T0);
        assert_eq!(a.sil_type, 2);
        feed(&mut a, &ts(6), T0 + 6000);
        assert_eq!(a.sil_type, 2);
    }

    #[test]
    fn a_magnetic_heading_on_the_ground_gives_the_true_one() {
        // as probed on readsb: placed in the air, then on the ground at
        // 45.63 N 8.72 E, its surface status saying the heading it sends
        // is magnetic: 90.0 magnetic, 93.6 true, and no calc_track
        let status = 31u64 << 51 | 1 << 48 | 2 << 13 | 1 << 3 | 1 << 2;
        let mut a = Aircraft::new(1, T0);
        feed(&mut a, &enc::airborne_position(1, 45.63, 8.72, 1000, false, 11), T0);
        feed(&mut a, &enc::airborne_position(1, 45.63, 8.72, 1000, true, 11), T0 + 500);
        feed(&mut a, &enc::raw_es(17, 4, 1, status), T0 + 1000);
        assert!(a.hrd_magnetic && !a.track_not_heading);
        let mut t = T0 + 2000;
        for i in 0..6 {
            feed(&mut a, &enc::surface_position(1, 45.63, 8.72, 12.0, 90.0, i % 2 == 1), t);
            t += 1000;
        }
        assert!(a.on_ground(t) && a.pos_valid(t));
        assert_eq!(a.mag_heading.get(t), Some(90.0));
        let (th, _) = a.true_heading_at(t).expect("a true heading");
        assert!((th - 93.6).abs() < 0.06, "{th}");
        let v = crate::json::View { now: t, reg: None, receiver_count: false, site: None, long_db: false };
        let mut o = String::new();
        crate::json::aircraft(&mut o, &a, &v, None);
        assert!(o.contains("\"true_heading\":93.6") && !o.contains("calc_track"), "{o}");
    }

    #[test]
    fn a_rebroadcast_leaves_an_aircraft_its_kind_while_its_own_position_is_current() {
        // as probed on readsb: its own squitters every second until 40 s,
        // rebroadcasts of it every second from 10 s
        let df18 = |f: [u8; 14], cf: u8| {
            let mut b = [0u8; 8];
            b[1..].copy_from_slice(&f[4..11]);
            enc::raw_es(18, cf, 1, u64::from_be_bytes(b))
        };
        let shown = |a: &Aircraft, t: Ms| (crate::json::type_str(a, t), a.version_shown(t));
        // rebroadcast positions (TIS-B, ADS-R), a little off its own
        for (cf, kind) in [(2u8, "tisb_icao"), (6, "adsr_icao")] {
            let mut a = Aircraft::new(1, T0);
            for sec in 0..=70u64 {
                let t = T0 + sec * 1000;
                if sec <= 40 {
                    feed(&mut a, &enc::airborne_position(1, 45.5, 9.25, 36000, sec % 2 == 1, 11), t);
                    feed(&mut a, &enc::velocity(1, 440.0, 250.0, 0, None), t + 100);
                    if sec % 5 == 0 {
                        feed(&mut a, &enc::op_status(1, 10, 3, 2, 2), t + 200);
                    }
                }
                if sec >= 10 {
                    feed(&mut a, &df18(enc::airborne_position(1, 45.502, 9.25, 36000, sec % 2 == 1, 11), cf), t + 300);
                }
                let at = t + 400;
                match sec {
                    10 | 25 | 40 | 54 => assert_eq!(shown(&a, at), ("adsb_icao", Some(2)), "{kind} {sec} s"),
                    56 | 70 => {
                        assert_eq!(shown(&a, at), (kind, Some(2)), "{kind} {sec} s");
                        assert!((a.pos.v.0 - 45.502).abs() < 1e-3);
                    }
                    _ => {}
                }
            }
        }
        // rebroadcast velocities alone: the kind lapses 90 s after its
        // own last position, the version with it
        let mut a = Aircraft::new(1, T0);
        for sec in 0..=140u64 {
            let t = T0 + sec * 1000;
            if sec <= 40 {
                feed(&mut a, &enc::airborne_position(1, 45.5, 9.25, 36000, sec % 2 == 1, 11), t);
                if sec % 5 == 0 {
                    feed(&mut a, &enc::op_status(1, 10, 3, 2, 2), t + 200);
                }
            }
            if sec >= 10 {
                feed(&mut a, &df18(enc::velocity(1, 440.0, 250.0, 0, None), 2), t + 300);
            }
            let at = t + 400;
            match sec {
                20 | 60 | 129 => assert_eq!(shown(&a, at), ("adsb_icao", Some(2)), "{sec} s"),
                131 | 140 => assert_eq!(shown(&a, at), ("tisb_icao", None), "{sec} s"),
                _ => {}
            }
        }
    }

    #[test]
    fn a_silence_takes_the_version_of_an_aircraft_a_basestation_feed_places() {
        // as probed on readsb: its own squitters until 30 s, BaseStation
        // lines every 2 s until 100 s, then silence
        let fly = |gap: u64, back_by_reply: bool| {
            let mut a = Aircraft::new(1, T0);
            let line = External { source: Source::Sbs, pos: Some((45.503, 9.25)), alt_baro: Some(36000), addr_type: Some(AddrType::Other), ..Default::default() };
            for sec in 0..=100u64 {
                let t = T0 + sec * 1000;
                if sec <= 30 {
                    feed(&mut a, &enc::airborne_position(1, 45.5, 9.25, 36000, sec % 2 == 1, 11), t);
                    if sec % 5 == 0 {
                        feed(&mut a, &enc::ident(1, b"TEST123 ", 0xA3), t + 100);
                        feed(&mut a, &enc::op_status(1, 10, 3, 2, 2), t + 200);
                    }
                }
                if sec >= 10 && sec % 2 == 0 {
                    apply_external(&mut a, &line, t + 300, t + 300);
                }
            }
            assert_eq!(crate::json::type_str(&a, T0 + 100_300), "other");
            // shown through the silence
            assert_eq!(a.version_shown(T0 + 100_300 + gap * 1000 - 1000), Some(2));
            let t = T0 + 100_300 + gap * 1000;
            if back_by_reply {
                feed(&mut a, &enc::df11(1, false), t);
            } else {
                apply_external(&mut a, &line, t, t);
            }
            (a.version_shown(t), a.category_shown(t))
        };
        for gap in [30, 36, 40] {
            assert_eq!(fly(gap, false), (Some(2), Some(0xA3)), "back after {gap} s");
        }
        for gap in [46, 50, 58, 62, 90, 300] {
            assert_eq!(fly(gap, false), (None, Some(0xA3)), "back after {gap} s");
        }
        assert_eq!(fly(240, true).0, None, "back with a reply");
    }

    #[test]
    fn an_aircraft_a_feed_names_without_a_place_is_other() {
        // as net.rs does with a BaseStation line for an unknown aircraft
        let mut a = Aircraft::new(21, T0);
        a.addr_type = AddrType::Other;
        a.addr_type_t = T0;
        let line = External { source: Source::Sbs, alt_baro: Some(30000), callsign: Some(*b"LONE1   "), ..Default::default() };
        apply_external(&mut a, &line, T0, T0);
        assert_eq!(crate::json::type_str(&a, T0 + 30_000), "other");
        // heard directly too: "other" for a while, then the Mode S aircraft it is
        feed(&mut a, &enc::df11(21, false), T0 + 10_000);
        assert_eq!(crate::json::type_str(&a, T0 + 40_000), "other");
        feed(&mut a, &enc::df11(21, false), T0 + 50_000);
        assert_eq!(crate::json::type_str(&a, T0 + 50_000), "mode_s");
    }

    #[test]
    fn an_air_to_air_altitude_needs_saying_twice() {
        let mut a = Aircraft::new(1, T0);
        feed(&mut a, &enc::df0(1, 36000), T0);
        assert_eq!(a.alt_baro.get(T0), None);
        feed(&mut a, &enc::df0(1, 36000), T0 + 1000);
        assert_eq!(a.alt_baro.get(T0 + 1000), Some(36000));
    }

    /// The probe's aircraft (tools/parity_probe.py groups T and W): from
    /// Rome northwards at 30 m/s.
    fn probe_at(t: f64) -> (f64, f64) {
        (41.90 + 0.03 * t / 111.2, 12.50)
    }

    /// A frame as net.rs takes it: decoded from the first receiver to
    /// relay it; each copy from `copies` more receivers, 5 ms apart, a
    /// duplicate that confirms what it gave.
    fn heard(a: &mut Aircraft, frame: &[u8], now: Ms, key: u64, copies: u64) -> Applied {
        let m = modes::decode(frame, |_| true).unwrap();
        let r = apply(a, &m, 100, now, 1, None, key);
        a.remember(key, now, r.pos != Pos::None);
        for c in 0..copies {
            let t = now + 5 * (c + 1);
            if let Some(position) = a.duplicate(key, 100, t, 2 + c, true) {
                a.corroborate_suspect(key, 2 + c, t);
                if position {
                    a.confirm_position(2 + c, t);
                }
            }
        }
        r
    }

    #[test]
    fn one_half_from_elsewhere_paired_with_each_of_its_own_moves_nothing() {
        // On the probe: an aircraft placed by a BaseStation feed each
        // second, one even message encoded in Texas, then its own odds
        // (or the other way about). Each of its halves paired with that
        // one decoded 7,800 km off, and each agreed with the last because
        // they all rested on it: the aircraft was moved there, the odds
        // read one at a time against it kept it there, and its own pairs,
        // when they came, were refused (nowhere from 32 s to the end, 70 s;
        // readsb jumped 150 km and was back 5.5 s after the pairs began).
        let far = (35.0, -100.0);
        for (bad_odd, pairs, copies) in [(false, false, 0), (false, true, 0), (true, false, 0), (true, true, 0), (false, true, 1), (true, true, 2)] {
            let mut a = Aircraft::new(1, T0);
            let mut ev: Vec<(Ms, u8, (f64, f64))> = vec![];
            for k in 1..60u64 {
                ev.push((T0 + k * 1000 + 300, 0, probe_at(k as f64 + 0.3)));
            }
            ev.push((T0 + 30_000, if bad_odd { 2 } else { 1 }, far));
            for k in 30..38u64 {
                ev.push((T0 + k * 1000 + 500, if bad_odd { 1 } else { 2 }, probe_at(k as f64 + 0.5)));
            }
            if pairs {
                for k in 39..60u64 {
                    ev.push((T0 + k * 1000, 1, probe_at(k as f64)));
                    ev.push((T0 + k * 1000 + 500, 2, probe_at(k as f64 + 0.5)));
                }
            }
            ev.sort_by_key(|e| e.0);
            for (n, &(now, kind, (lat, lon))) in ev.iter().enumerate() {
                if kind == 0 {
                    let e = External { source: Source::Sbs, pos: Some((lat, lon)), gs: Some(450.0), track: Some(90.0), ..Default::default() };
                    apply_external(&mut a, &e, now, now);
                } else {
                    heard(&mut a, &enc::airborne_position(1, lat, lon, 35000, kind == 2, 11), now, 1000 + n as u64, copies);
                }
                let truth = probe_at((now - T0) as f64 / 1000.0);
                let off = dist_m(a.pos.v.0, a.pos.v.1, truth.0, truth.1);
                assert!(off < 5_000.0, "bad odd {bad_odd}, pairs {pairs}, copies {copies}: {off:.0} m off at {} ms", now - T0);
            }
            assert_eq!(a.pos.src, if pairs { Source::Adsb } else { Source::Sbs }, "bad odd {bad_odd}, pairs {pairs}, copies {copies}");
        }
    }

    #[test]
    fn a_new_aircraft_placed_from_one_bad_half_gives_way_to_its_own_pairs() {
        // On the probe: the first even heard encoded in Texas, then the
        // aircraft's own odds, then its pairs from 10 s. readsb showed it
        // in the right place at 18 s; the odds, each paired with that even,
        // had made the Texas fix a track that read the pairs' halves into
        // it, and it was shown nowhere until 73 s (`CONTRA_HOLD`). (On the
        // probe readsb showed it at 28.5 s, aggd now at 16 s.)
        let far = (35.0, -100.0);
        // (each message heard by one receiver, by two, by three)
        for copies in 0..3u64 {
        let mut a = Aircraft::new(1, T0);
        let mut ev: Vec<(Ms, bool, (f64, f64))> = vec![(T0 + 1000, false, far)];
        for k in 1..9u64 {
            ev.push((T0 + k * 1000 + 500, true, probe_at(k as f64 + 0.5)));
        }
        for k in 10..40u64 {
            ev.push((T0 + k * 1000, false, probe_at(k as f64)));
            ev.push((T0 + k * 1000 + 500, true, probe_at(k as f64 + 0.5)));
        }
        let mut shown_right = None;
        for (n, &(now, odd, (lat, lon))) in ev.iter().enumerate() {
            heard(&mut a, &enc::airborne_position(1, lat, lon, 35000, odd, 11), now, 1000 + n as u64, copies);
            let truth = probe_at((now - T0) as f64 / 1000.0);
            let off = dist_m(a.pos.v.0, a.pos.v.1, truth.0, truth.1);
            // what --json-reliable 2 puts out
            if a.pos.valid(now) && a.rel >= 2 {
                assert!(off < 1_000.0, "copies {copies}: shown {off:.0} m off at {} ms", now - T0);
                shown_right.get_or_insert(now - T0);
            }
        }
        let at = shown_right.unwrap_or_else(|| panic!("copies {copies}: never shown"));
        // (16 s heard by one receiver, 22 s by two or three: readsb 28.5)
        assert!(at <= 25_000, "copies {copies}: first shown at {at} ms");
        }
    }

    #[test]
    fn single_messages_read_against_a_wrong_solved_place_do_not_move_it() {
        // Seen on the shadow: a BaseStation feed had the
        // aircraft over central Mexico; its own messages, heard one here
        // and one there, put it over the Gulf of California. Each, read
        // against the feed's place, lands a whole number of zones from the
        // truth beside it (16.2 -96.7), and the second agreed with the
        // first: shown there for nine minutes. readsb showed the truth.
        let ghost = (18.6, -99.9);
        let truth = (28.4, -113.2);
        let mut a = Aircraft::new(1, T0);
        let mut far_shown = None;
        for k in 0..120u64 {
            let now = T0 + k * 1000;
            if k % 2 == 0 {
                let e = External { source: Source::Sbs, pos: Some((ghost.0 + k as f64 * 1e-4, ghost.1)), gs: Some(450.0), ..Default::default() };
                apply_external(&mut a, &e, now, now);
            }
            if k >= 10 {
                // one message per receiver, two of a kind in a row: none of them pairs
                let m = modes::decode(&enc::airborne_position(1, truth.0 + k as f64 * 1e-4, truth.1, 39000, k % 4 >= 2, 11), |_| true).unwrap();
                apply(&mut a, &m, 100, now + 300, 100 + k, None, 5000 + k);
            }
            let off_truth = dist_m(a.pos.v.0, a.pos.v.1, truth.0, truth.1);
            let off_ghost = dist_m(a.pos.v.0, a.pos.v.1, ghost.0, ghost.1);
            if a.pos.valid(now) && off_truth > 50_000.0 && off_ghost > 50_000.0 {
                far_shown.get_or_insert((k, a.pos.v));
            }
        }
        assert!(far_shown.is_none(), "placed where neither said, first at {:?}", far_shown);
    }

    /// A message heard by receivers `first`, then each of `others` 5 ms
    /// apart, as net.rs takes them from a link it opened (as the shadow's
    /// one is): decoded from the first, a duplicate that confirms what it
    /// gave from each of the others.
    fn heard_by(a: &mut Aircraft, frame: &[u8], now: Ms, key: u64, first: u64, others: &[u64]) {
        let m = modes::decode(frame, |_| true).unwrap();
        a.by_trusted = true;
        let r = apply(a, &m, 100, now, first, None, key);
        a.remember(key, now, r.pos != Pos::None);
        for (i, &rx) in others.iter().enumerate() {
            let t = now + 5 * (i as Ms + 1);
            if let Some(position) = a.duplicate(key, 100, t, rx, true) {
                a.corroborate_suspect(key, rx, t);
                if position {
                    a.confirm_position(rx, t);
                }
            }
        }
    }

    #[test]
    fn pairs_from_halves_that_disagree_do_not_carry_the_aircraft_off() {
        // Seen on the shadow: a transponder whose every position message
        // was a few kilometres off on its own, so that an even and the
        // next odd were often more than ~5.6 km apart and their pair
        // decoded a whole zone (6 degrees) north or south; read alone
        // against the track each message was about right. Its place also
        // stepped ~25 km by itself once. Each message was relayed by two
        // to four receivers, and each time a second relayed one whose pair
        // was a zone off the aircraft was moved there (6 degrees north,
        // then south, then back) while readsb held the last good place and
        // then showed nothing.
        let mut failed = vec![];
        let mut runs = 0;
        for (receivers, err, glitch) in [(1, 0.045, false), (1, 0.06, true), (2, 0.045, false), (2, 0.06, false), (2, 0.06, true), (3, 0.045, true), (3, 0.06, false), (3, 0.06, true), (4, 0.045, true), (4, 0.06, true)] {
            for run in 1..=8u64 {
                runs += 1;
                let mut seed = 0x2545_F491_4F6C_DD1Du64 ^ run.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ receivers << 40 ^ (err * 1000.0) as u64;
                let mut rnd = move || {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    (seed >> 11) as f64 / (1u64 << 53) as f64
                };
                let mut a = Aircraft::new(1, T0);
                let at = |t: f64| {
                    let (lat, lon) = probe_at(t);
                    (lat + if glitch && t >= 60.0 { 0.225 } else { 0.0 }, lon)
                };
                let mut n = 0u64;
                let mut far_shown = None;
                for k in 2..300u64 {
                    let t = k as f64 * 0.5;
                    let odd = k % 2 == 1;
                    let (lat, lon) = at(t);
                    // its own error, from 30 s on
                    let e = if t < 30.0 { 0.0 } else { (rnd() * 2.0 - 1.0) * err };
                    let now = T0 + (t * 1000.0) as Ms;
                    n += 1;
                    // some of the receivers relay it, in no set order
                    let first = (rnd() * receivers as f64) as u64;
                    let count = if receivers == 1 { 1 } else { 2 + (rnd() * (receivers - 1) as f64) as u64 };
                    let rxs: Vec<u64> = (0..count).map(|i| 1 + (first + i) % receivers).collect();
                    heard_by(&mut a, &enc::airborne_position(1, lat + e, lon, 35000, odd, 11), now, 1000 + n, rxs[0], &rxs[1..]);
                    if a.pos.valid(now) && a.rel >= 2 && dist_m(a.pos.v.0, a.pos.v.1, lat, lon) > 50_000.0 {
                        far_shown.get_or_insert((t, a.pos.v));
                    }
                }
                if let Some(f) = far_shown {
                    failed.push(format!("{receivers} receivers, error {err}, glitch {glitch}, run {run}: shown far off from {f:?}"));
                }
            }
        }
        assert!(failed.is_empty(), "{} of {runs}:\n{}", failed.len(), failed.join("\n"));
    }

    #[test]
    fn a_new_aircraft_whose_halves_disagree_is_shown_once_they_agree() {
        // Measured on readsb (tools/parity_probe.py group N): an aircraft
        // first heard with each odd message 8 km north of its even, or
        // south and north in turn, or 0.13 degrees east, is never shown,
        // though in the first case every pair agrees on a place 6 degrees
        // south; shown 2.5 to 3.5 s after its halves agree (here at 120 s).
        for (north, east, either_side) in [(0.07, 0.0, false), (0.07, 0.0, true), (0.0, 0.13, false)] {
            for receivers in [1u64, 3] {
                let mut a = Aircraft::new(1, T0);
                let mut n = 0u64;
                let mut first_shown = None;
                for k in 2..340u64 {
                    let t = k as f64 * 0.5;
                    let odd = k % 2 == 1;
                    let (lat, lon) = probe_at(t);
                    let sign = if either_side && (k / 2) % 2 == 1 { -1.0 } else { 1.0 };
                    let (dl, dn) = if t < 120.0 && odd { (sign * north, east) } else { (0.0, 0.0) };
                    let now = T0 + (t * 1000.0) as Ms;
                    n += 1;
                    let rxs: Vec<u64> = (0..receivers).map(|i| 1 + (n + i) % receivers).collect();
                    heard_by(&mut a, &enc::airborne_position(1, lat + dl, lon + dn, 35000, odd, 11), now, 1000 + n, rxs[0], &rxs[1..]);
                    if a.pos.valid(now) && a.rel >= 2 {
                        let off = dist_m(a.pos.v.0, a.pos.v.1, lat, lon);
                        assert!(off < 1_000.0, "north {north}, east {east}, either side {either_side}, {receivers} receivers: shown {off:.0} m off at {t} s");
                        first_shown.get_or_insert(t);
                    }
                }
                let at = first_shown.unwrap_or_else(|| panic!("north {north}, east {east}, either side {either_side}, {receivers} receivers: never shown"));
                assert!((120.0..=125.0).contains(&at), "north {north}, east {east}, either side {either_side}, {receivers} receivers: first shown at {at} s");
            }
        }
    }

    /// An aircraft a feed (`feed`: BaseStation or MLAT) places once a
    /// second, whose own pairs from 30 s on say `far(t)`, every `step`
    /// seconds; each message relayed by `receivers`, the copies from all
    /// but the first `late` ms after it (beyond the duplicate window when
    /// over 400). When, if ever before `end`, it is shown far (over 50 km)
    /// from the feed's place.
    fn far_from_feed(feed: Source, far: &dyn Fn(f64) -> (f64, f64), step: u64, receivers: u64, late: Ms, silent: Option<(f64, f64)>, end: f64) -> Option<f64> {
        let mut a = Aircraft::new(1, T0);
        let mut n = 0u64;
        for k in 2..(end * 10.0) as u64 {
            let t = k as f64 * 0.1;
            let now = T0 + (t * 1000.0) as Ms;
            let (lat, lon) = probe_at(t);
            if k % 10 == 3 {
                let line = External { source: feed, pos: Some((lat, lon)), gs: Some(450.0), alt_baro: Some(35000), ..Default::default() };
                apply_external(&mut a, &line, now, now);
            }
            let quiet = silent.map_or(false, |(s, e)| t >= s && t < e);
            if t >= 30.0 && !quiet && (k / 10 - 30) % step == 0 && (k % 10 == 0 || k % 10 == 5) {
                let odd = k % 10 == 5;
                let (fl, fo) = far(t);
                let frame = enc::airborne_position(1, fl, fo, 35000, odd, 11);
                n += 1;
                let m = modes::decode(&frame, |_| true).unwrap();
                a.by_trusted = false;
                let r = apply(&mut a, &m, 100, now, 1, None, 1000 + n);
                a.remember(1000 + n, now, r.pos != Pos::None);
                for rx in 2..=receivers {
                    let tc = now + late;
                    if a.duplicate(1000 + n, 100, tc, rx, true).is_none() {
                        apply(&mut a, &m, 100, tc, rx, None, 1000 + n);
                    }
                }
            }
            if a.pos.valid(now) && a.rel >= 2 && dist_m(a.pos.v.0, a.pos.v.1, lat, lon) > 50_000.0 {
                return Some(t);
            }
        }
        None
    }

    #[test]
    fn a_held_run_counts_each_new_message() {
        // An aircraft heard odd, odd, even, odd, odd, even... (one receiver
        // catching more of one kind, as on the shadow): each new message
        // counts, though two in a row rest on the same other half
        // (readsb held one such for 32 new messages, 52 with the copies).
        let mut a = Aircraft::new(1, T0);
        let west = |t: f64| (probe_at(t).0, 12.50 - 700.0 / (111.2 * 0.7443));
        let mut shown = None;
        let mut n = 0u64;
        for k in 2..1200u64 {
            let t = k as f64 * 0.1;
            let now = T0 + (t * 1000.0) as Ms;
            let (lat, lon) = probe_at(t);
            if k % 10 == 3 {
                let line = External { source: Source::Sbs, pos: Some((lat, lon)), gs: Some(450.0), alt_baro: Some(35000), ..Default::default() };
                apply_external(&mut a, &line, now, now);
            }
            if t >= 30.0 && k % 5 == 0 {
                n += 1;
                let (fl, fo) = west(t);
                let m = modes::decode(&enc::airborne_position(1, fl, fo, 35000, n % 3 != 0, 11), |_| true).unwrap();
                let r = apply(&mut a, &m, 100, now, 1, None, 1000 + n);
                a.remember(1000 + n, now, r.pos != Pos::None);
            }
            if a.pos.valid(now) && a.rel >= 2 && dist_m(a.pos.v.0, a.pos.v.1, lat, lon) > 50_000.0 {
                shown = Some((t, n));
                break;
            }
        }
        // 34 decodes: the first message (odd) has no other half yet
        let (t, msgs) = shown.expect("never shown far");
        assert!((34..=37).contains(&msgs), "shown far at {t} s after {msgs} messages");
    }

    #[test]
    fn pairs_a_zone_from_a_feeds_place_wait_for_34_decodes() {
        // Measured on readsb (tools/parity_probe.py groups O and Q): a feed
        // placing an aircraft, its own pairs from 30 s on saying a place one
        // longitude zone (700 km) west, each read alone landing 7 to 23 km
        // from the feed's place: shown there once 34 decodes agreed, 17.5 s
        // with a pair a second, 85 s with one every 5 s; ten pairs, a
        // minute's silence, then 34 again. Before this, a second message
        // that agreed moved it (4 s).
        let west = |t: f64| (probe_at(t).0, 12.50 - 700.0 / (111.2 * 0.7443));
        for (step, receivers, late, silent, lo, hi) in [
            (1, 1, 0, None, 46.0, 49.0),
            (5, 1, 0, None, 114.0, 117.0),
            // relayed: copies in the duplicate window, and late ones, are
            // the same messages
            (1, 3, 5, None, 46.0, 49.0),
            (1, 3, 450, None, 46.0, 49.0),
            (1, 1, 0, Some((40.0, 100.0)), 116.0, 119.0),
            // 40 s without a pair keeps the count
            (1, 1, 0, Some((40.0, 80.0)), 86.0, 89.0),
        ] {
            let at = far_from_feed(Source::Sbs, &west, step, receivers, late, silent, 300.0);
            assert!(at.map_or(false, |t| (lo..=hi).contains(&t)), "a pair every {step} s, {receivers} receivers, copies {late} ms late, silent {silent:?}: shown far at {at:?}, wanted {lo}..{hi}");
        }
        // Read alone landing far from the feed's place too (3,000 km north,
        // 350 km; 890 km west, 197 to 213 km), or where the pairs do (100 km
        // north): at once, as before.
        for (km, west_km) in [(3000.0, 0.0), (100.0, 0.0), (0.0, 890.0)] {
            let far = move |t: f64| (probe_at(t).0 + km / 111.2, 12.50 - west_km / (111.2 * 0.7443));
            let at = far_from_feed(Source::Sbs, &far, 1, 1, 0, None, 120.0);
            assert!(at.map_or(false, |t| t < 36.0), "{km} km north, {west_km} km west: shown far at {at:?}");
        }
        // Evens read alone landing near the feed's place and odds not
        // (140 and 268 km; 5,100 km off): held all the same. (readsb, a
        // pair every 5 s: 85 s, as here; a pair a second: 70 s, not 17.5.)
        let mix = |_: f64| (41.90 + 0.9 / 111.2 - 2600.0 / 111.2, 12.50 - 3850.0 / (111.2 * 0.7443));
        for (step, lo, hi) in [(1, 46.0, 49.0), (5, 114.0, 117.0)] {
            let at = far_from_feed(Source::Sbs, &mix, step, 1, 0, None, 300.0);
            assert!(at.map_or(false, |t| (lo..=hi).contains(&t)), "evens near, odds not, a pair every {step} s: shown far at {at:?}, wanted {lo}..{hi}");
        }
        // Against a MLAT place: held read alone 7 to 23 km off (700 km
        // west), at once from 34 km (727 west).
        for (west_km, lo, hi) in [(700.0, 46.0, 49.0), (727.0, 30.0, 36.0)] {
            let far = move |t: f64| (probe_at(t).0, 12.50 - west_km / (111.2 * 0.7443));
            let at = far_from_feed(Source::Mlat, &far, 1, 1, 0, None, 120.0);
            assert!(at.map_or(false, |t| (lo..=hi).contains(&t)), "MLAT, {west_km} km west: shown far at {at:?}, wanted {lo}..{hi}");
        }
    }
}
