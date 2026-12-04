#!/usr/bin/env python3
"""A reference readsb (readsb-main's flags: --json-reliable 2 and the globe
options) beside aggd, for when a position is shown: the reliability gate,
how far a BaseStation or MLAT position may move, and the time a line states.
One address per case; each side's label (absent, nowhere, the place shown)
is printed with the time it changed and seen_pos.

    parity_probe.py REF_BEAST REF_SBS REF_MLAT REF_JSON CAND_BEAST CAND_SBS CAND_MLAT_LISTEN CAND_JSON AGGBENCH RUN [GROUPS]

REF_MLAT leads to the reference's sbs_in_mlat connector; for the candidate
the script listens on CAND_MLAT_LISTEN and waits for its connector. RUN
(0-9) keeps addresses apart between runs. tools/parity_probe.sh runs both.
"""
import datetime, json, socket, subprocess, sys, time

P = (41.90, 12.50)
FAR = (35.0, -100.0)
Q = (44.60, 12.50)            # 300 km north of P
def north(km): return (P[0] + km / 111.2, P[1])
N5, N20, N50 = north(5), north(20), north(50)
PLACES = {"P": P, "FAR": FAR, "Q": Q, "N5": N5, "N20": N20, "N50": N50}
TICK = 0.05

def hp(s):
    h, p = s.rsplit(":", 1)
    return h, int(p)

def beast(frame, ticks):
    body = ticks.to_bytes(6, "big") + bytes([120]) + frame
    return b"\x1a" + (b"2" if len(frame) == 7 else b"3") + body.replace(b"\x1a", b"\x1a\x1a")

def sbs_line(h, place, stated, gs="450.0"):
    t = datetime.datetime.fromtimestamp(stated, datetime.timezone.utc)
    d, c = t.strftime("%Y/%m/%d"), t.strftime("%H:%M:%S.") + "%03d" % (t.microsecond // 1000)
    return f"MSG,3,1,1,{h},1,{d},{c},{d},{c},PRB{h[-3:]},35000,{gs},90.0,{place[0]:.6f},{place[1]:.6f},,,,,,0\n"

def load(path):
    try:
        return {a["hex"]: a for a in json.load(open(path))["aircraft"]}
    except Exception:
        return None

def label(a):
    if a is None:
        return "absent"
    if a.get("lat") is None:
        return "nowhere"
    if abs(a["lon"] - P[1]) < 0.01 and -0.01 < a["lat"] - P[0] < 0.1:
        return "P%+.1fkm" % ((a["lat"] - P[0]) * 111.2) if abs(a["lat"] - P[0]) > 0.002 else "P"
    best, bd = None, 9e9
    for n, p in PLACES.items():
        d = abs(a["lat"] - p[0]) + abs(a["lon"] - p[1])
        if d < bd:
            best, bd = n, d
    return best if bd < 0.02 else "%.2f,%.2f" % (a["lat"], a["lon"])

# A case is a list of events (t seconds, kind, place, extra):
#   kind "even"/"odd": an ADS-B position message (with a DF11 each whole second the case is alive)
#   kind "sbs": a BaseStation line, extra = age of the stated time in s (negative: ahead)
#   kind "mlat": the same line on the MLAT connection
def pair(t, place, gap=0.05):
    return [(t, "even", place, 0), (t + gap, "odd", place, 0)]

CASES = {}
def case(group, name, events, end):
    CASES[f"{group}: {name}"] = (group, sorted(events, key=lambda e: e[0]), end)

for d in (1.6, 1.8, 2.0, 2.2, 2.4, 2.6, 2.8, 3.0, 3.5):
    case("A", f"pair, one message {d} s later", pair(1.0, P) + [(1.05 + d, "odd", P, 0)], 15)
for d in (1.6, 2.0, 2.4, 2.8, 3.2):
    case("A", f"pair, pair {d} s later", pair(1.0, P) + pair(1.0 + d, P), 15)
case("B", "steady 1 pair/s", sum((pair(1.0 + s, P, 0.5) for s in range(40)), []), 42)
case("B", "steady 2 msg/s, first at 1.0", [(1.0 + s * 0.5, "even" if s % 2 == 0 else "odd", P, 0) for s in range(80)], 42)
for d in (0.5, 1.0, 1.5, 2.0, 2.5, 3.0):
    case("C", f"SBS lines {d} s apart", [(1.0, "sbs", P, 0), (1.0 + d, "sbs", P, 0)], 15)
case("C", "SBS steady 1 line/s", [(1.0 + s, "sbs", P, 0) for s in range(40)], 42)
case("D", "SBS P to 20, far from 21 on", [(1.0 + 2 * s, "sbs", P if 1.0 + 2 * s < 21 else FAR, 0) for s in range(55)], 112)
case("E", "ADS-B P to 10, SBS far from 12", sum((pair(1.0 + s, P, 0.5) for s in range(10)), []) + [(12.0 + 2 * s, "sbs", FAR, 0) for s in range(35)], 82)
case("E", "ADS-B P to 10, SBS P+50 km from 12", sum((pair(1.0 + s, P, 0.5) for s in range(10)), []) + [(12.0 + 2 * s, "sbs", N50, 0) for s in range(35)], 82)
for n, pl in (("5", N5), ("20", N20), ("50", N50)):
    case("F", f"SBS P to 20, then {n} km north", [(1.0 + 2 * s, "sbs", P if 1.0 + 2 * s < 21 else pl, 0) for s in range(30)], 62)
for age in (60, 300, 600, 900, 1200, 1500):
    case("G", f"SBS stated {age} s old", [(1.0 + 2 * s, "sbs", P, age) for s in range(15)], 32)
case("G", "SBS older-stated line after a newer one", [(1.0 + 2 * s, "sbs", P, 0) for s in range(10)] + [(21.0, "sbs", N50, 0), (22.0, "sbs", P, 5)] + [(24.0 + 2 * s, "sbs", N50, 0) for s in range(5)], 36)
for d in (1.0, 2.0, 3.0):
    case("H", f"MLAT lines {d} s apart", [(1.0, "mlat", P, 0), (1.0 + d, "mlat", P, 0)], 15)
case("H", "MLAT steady 1 line/s", [(1.0 + s, "mlat", P, 0) for s in range(40)], 42)
case("H", "MLAT steady, one far line at 20", [(1.0 + s, "mlat", FAR if s == 19 else P, 0) for s in range(40)], 42)
case("H", "MLAT steady, 20 km step at 20", [(1.0 + s, "mlat", P if s < 19 else N20, 0) for s in range(40)], 42)
case("H", "MLAT stated 4 s old", [(1.0 + s, "mlat", P, 4) for s in range(20)], 22)
case("I", "SBS P to 20, ADS-B P from 20", [(1.0 + 2 * s, "sbs", P, 0) for s in range(10)] + sum((pair(20.0 + s, P, 0.5) for s in range(20)), []), 42)
case("I", "MLAT P to 20, ADS-B P from 20", [(1.0 + s, "mlat", P, 0) for s in range(19)] + sum((pair(20.0 + s, P, 0.5) for s in range(20)), []), 42)
case("J", "ADS-B P to 20, then ADS-B Q (300 km)", sum((pair(1.0 + s, P if s < 19 else Q, 0.5) for s in range(70)), []), 72)
case("J", "ADS-B P to 20, then ADS-B FAR", sum((pair(1.0 + s, P if s < 19 else FAR, 0.5) for s in range(70)), []), 72)

def seq(kind, start, step, until, place_at):
    out, t = [], start
    while t < until:
        out.append((t, kind, place_at(t), 0))
        t += step
    return out
case("K", "SBS P 1/s to 20, FAR 1/s", seq("sbs", 1.0, 1.0, 100, lambda t: P if t < 20.5 else FAR), 100)
case("K", "SBS P 1/s to 20, FAR every 5 s", seq("sbs", 1.0, 1.0, 20.5, lambda t: P) + seq("sbs", 21.0, 5.0, 115, lambda t: FAR), 115)
case("K", "SBS P 1/s to 20, 20 km north 1/s", seq("sbs", 1.0, 1.0, 100, lambda t: P if t < 20.5 else N20), 100)
case("K", "SBS P 1/s to 20, 5 km north 1/s", seq("sbs", 1.0, 1.0, 100, lambda t: P if t < 20.5 else N5), 100)
case("K", "SBS P 1/s to 20, 5 km north 1/s, gs 100", [(e[0], e[1], e[2], (0, "100.0")) for e in seq("sbs", 1.0, 1.0, 100, lambda t: P if t < 20.5 else N5)], 100)
case("K", "SBS P 1/s to 20, 5 km north 1/s, no gs", [(e[0], e[1], e[2], (0, "")) for e in seq("sbs", 1.0, 1.0, 100, lambda t: P if t < 20.5 else N5)], 100)
case("K", "ADS-B P to 20, SBS FAR 1/s from 21", sum((pair(1.0 + s, P, 0.5) for s in range(20)), []) + seq("sbs", 21.0, 1.0, 100, lambda t: FAR), 100)
case("K", "MLAT P 1/s to 20, MLAT FAR 1/s", seq("mlat", 1.0, 1.0, 100, lambda t: P if t < 20.5 else FAR), 100)
case("K", "MLAT P 1/s to 20, MLAT FAR every 3 s", seq("mlat", 1.0, 1.0, 20.5, lambda t: P) + seq("mlat", 21.0, 3.0, 110, lambda t: FAR), 110)
case("K", "SBS first line FAR, then P 1/s", [(1.0, "sbs", FAR, 0)] + seq("sbs", 2.0, 1.0, 40, lambda t: P), 42)
case("K", "MLAT first line FAR, then P 1/s", [(1.0, "mlat", FAR, 0)] + seq("mlat", 2.0, 1.0, 40, lambda t: P), 42)
for age in (1000, 1100, 1190):
    case("K", f"SBS stated {age} s old", [(1.0 + 2 * s, "sbs", P, age) for s in range(10)], 22)
case("K", "SBS P to 19, line stated 5 s older at 21 (N50), P again", [(1.0 + 2 * s, "sbs", P, 0) for s in range(10)] + [(21.0, "sbs", N5, 5)] + seq("sbs", 23.0, 2.0, 40, lambda t: P), 42)

import random as _r
_r.seed(3)
RAND = [(_r.uniform(-60, 70), _r.uniform(-180, 180)) for _ in range(240)]
ZERO = (0.10, 0.50)
PLACES["ZERO"] = ZERO
case("R", "ADS-B random place every second", sum((pair(1.0 + s, RAND[s], 0.5) for s in range(40)), []), 42)
case("R", "ADS-B far pair first, then good 1/s from 4", pair(1.0, FAR, 0.5) + sum((pair(4.0 + s, P, 0.5) for s in range(36)), []), 42)
case("R", "ADS-B zero pair first, then good 1/s from 4", pair(1.0, ZERO, 0.5) + sum((pair(4.0 + s, P, 0.5) for s in range(36)), []), 42)
case("R", "ADS-B steady, one far pair at 20", sum((pair(1.0 + s, FAR if s == 19 else P, 0.5) for s in range(40)), []), 42)
case("R", "ADS-B steady, 3 s of far at 20", sum((pair(1.0 + s, FAR if 19 <= s < 22 else P, 0.5) for s in range(40)), []), 42)
case("R", "ADS-B one pair", pair(1.0, P, 0.5), 15)

for km in (0.5, 1, 2, 3):
    case("M", f"MLAT 1/s, {km} km step at 20 then on", seq("mlat", 1.0, 1.0, 42, lambda t, km=km: P if t < 19.5 else north(km)), 42)
    case("M", f"SBS 1/s, {km} km step at 20 then on", seq("sbs", 1.0, 1.0, 42, lambda t, km=km: P if t < 19.5 else north(km)), 42)
case("M", "MLAT 1/s, no gs, 2 km step at 20", [(e[0], e[1], e[2], (0, "")) for e in seq("mlat", 1.0, 1.0, 42, lambda t: P if t < 19.5 else north(2))], 42)
case("M", "MLAT 1/s, one 2 km line at 20", seq("mlat", 1.0, 1.0, 42, lambda t: north(2) if 19.5 < t < 20.5 else P), 42)
case("M", "SBS every 5 s, 2 km step at 21", seq("sbs", 1.0, 5.0, 42, lambda t: P if t < 20 else north(2)), 42)

def main():
    rb, rs, rm, rj, cb, cs, cm, cj, bench, run = sys.argv[1:11]
    groups = sys.argv[11] if len(sys.argv) > 11 else "ABCDEFGHIJ"
    run = int(run)
    cases = {n: c for n, c in CASES.items() if c[0] in groups}
    lst = socket.socket()
    lst.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    lst.bind(hp(cm))
    lst.listen(1)
    print("listening", flush=True)
    lst.settimeout(60)
    cand_mlat, _ = lst.accept()

    def connect(addr):
        for _ in range(120):
            try:
                return socket.create_connection(hp(addr))
            except OSError:
                time.sleep(0.5)
        raise SystemExit("cannot connect " + addr)

    ref_mlat = connect(rm)
    socks = {"beast": (connect(rb), connect(cb)), "sbs": (connect(rs), connect(cs)), "mlat": (ref_mlat, cand_mlat)}
    time.sleep(2)
    fr = {}

    def frames(h, place):
        k = (h, place)
        if k not in fr:
            out = subprocess.run([bench, "frames", "--hex", h, "--lat", str(place[0]), "--lon", str(place[1])], capture_output=True, text=True, check=True).stdout
            fr[k] = {l.split()[0]: bytes.fromhex(l.split()[1]) for l in out.split("\n") if l}
        return fr[k]

    hexes = {}
    for i, n in enumerate(cases):
        h = "%X%01X%04X" % (0xB, run, i)
        hexes[n] = h.lower()
        for e in cases[n][1]:
            if e[1] in ("even", "odd"):
                frames(h, e[2])
        frames(h, P)
    queue = []
    for n, (g, evs, end) in cases.items():
        h = hexes[n]
        beast_times = [e[0] for e in evs if e[1] in ("even", "odd")]
        if beast_times:
            for s in range(int(min(beast_times)), int(max(beast_times)) + 1):
                queue.append((float(s) + 0.01, n, "df11", P, 0))
        for e in evs:
            queue.append((e[0], n) + e[1:])
    queue.sort(key=lambda q: q[0])
    total = max(c[2] for c in cases.values())
    t0 = time.time()
    qi = 0
    last = {}
    log = {n: [] for n in cases}
    minsp = {n: [None, None] for n in cases}
    next_sample = 0.25
    while True:
        el = time.time() - t0
        if el > total:
            break
        bufs = {"beast": [b"", b""], "sbs": ["", ""], "mlat": ["", ""]}
        while qi < len(queue) and queue[qi][0] <= el:
            t, n, kind, place, extra = queue[qi]
            qi += 1
            h = hexes[n]
            if kind in ("even", "odd", "df11"):
                g = frames(h.upper(), place)
                ticks = int(time.time() * 12e6) & 0xFFFFFFFFFFFF
                b = beast(g["df11"] if kind == "df11" else g["pos_even" if kind == "even" else "pos_odd"], ticks)
                if kind == "even":
                    b += beast(g["velocity"], ticks + 600)
                bufs["beast"][0] += b
                bufs["beast"][1] += b
            else:
                age, gs = extra if isinstance(extra, tuple) else (extra, "450.0")
                line = sbs_line(h.upper(), place, time.time() - age, gs)
                bufs[kind][0] += line
                bufs[kind][1] += line
        for k, (r, c) in socks.items():
            for j, s in enumerate((r, c)):
                data = bufs[k][j]
                if data:
                    s.sendall(data if isinstance(data, bytes) else data.encode())
        if el >= next_sample:
            next_sample += 0.25
            r, c = load(rj), load(cj)
            for n in cases:
                h = hexes[n]
                ra = r.get(h) if r is not None else "skip"
                ca = c.get(h) if c is not None else "skip"
                for j, a in enumerate((ra, ca)):
                    if isinstance(a, dict) and a.get("seen_pos") is not None and el > 6:
                        minsp[n][j] = a["seen_pos"] if minsp[n][j] is None else min(minsp[n][j], a["seen_pos"])
                now = (label(ra) if ra != "skip" else last.get(n, ("?", "?"))[0], label(ca) if ca != "skip" else last.get(n, ("?", "?"))[1])
                if last.get(n) != now:
                    sp = tuple((a.get("seen_pos") if isinstance(a, dict) else None) for a in (ra, ca))
                    log[n].append((round(el, 2), now, sp))
                    last[n] = now
        time.sleep(TICK / 5)
    for n in cases:
        print(f"{n}  [{hexes[n]}]")
        for j, who in ((0, "readsb"), (1, "aggd  ")):
            seq = [(t, x[j], sp[j]) for i, (t, x, sp) in enumerate(log[n]) if i == 0 or log[n][i - 1][1][j] != x[j]]
            ms = minsp[n][j]
            print(f"   {who}: " + "  ".join(f"{t:.2f} {x}" + (f"({s:.1f})" if s is not None else "") for t, x, s in seq) + (f"   min seen_pos {ms:.1f}" if ms is not None else ""))
        sys.stdout.flush()

main()
