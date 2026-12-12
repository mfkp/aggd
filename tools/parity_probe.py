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
import datetime, json, os, socket, subprocess, sys, time

P = (41.90, 12.50)
FAR = (35.0, -100.0)
Q = (44.60, 12.50)            # 300 km north of P
def north(km): return (P[0] + km / 111.2, P[1])
N5, N20, N50 = north(5), north(20), north(50)
PLACES = {"P": P, "FAR": FAR, "Q": Q, "N5": N5, "N20": N20, "N50": N50}
TICK = 0.05
COARSE = False
COARSE_FAR = False   # far places to the whole degree (group O: they move)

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
    if COARSE and abs(a["lon"] - P[1]) < 0.01 and -0.01 < a["lat"] - P[0] < 3:
        return "P~%dkm" % (round((a["lat"] - P[0]) * 111.2 / 5) * 5) if abs(a["lat"] - P[0]) > 0.002 else "P"
    if abs(a["lon"] - P[1]) < 0.01 and -0.01 < a["lat"] - P[0] < 0.1:
        if COARSE:
            return "P~%dkm" % (round((a["lat"] - P[0]) * 111.2 / 5) * 5) if abs(a["lat"] - P[0]) > 0.002 else "P"
        return "P%+.1fkm" % ((a["lat"] - P[0]) * 111.2) if abs(a["lat"] - P[0]) > 0.002 else "P"
    best, bd = None, 9e9
    for n, p in PLACES.items():
        d = abs(a["lat"] - p[0]) + abs(a["lon"] - p[1])
        if d < bd:
            best, bd = n, d
    if COARSE_FAR and bd >= 0.02:
        return "%.0f,%.0f" % (a["lat"], a["lon"])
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

# An aircraft whose transponder says it is near 0 N 0 E for a while (seen on
# a Gulf airliner on the shadow), then its real place again.
AD = (24.40, 55.08)
ZN = (-0.0136, -0.0516)
PLACES["AD"] = AD; PLACES["ZN"] = ZN
def pairs(a, b, place): return sum((pair(float(s), place, 0.5) for s in range(a, b)), [])
case("Z", "AD to 20, near-zero 20-80, AD from 80", pairs(1, 20, AD) + pairs(20, 80, ZN) + pairs(80, 150, AD), 150)
case("Z", "near-zero 1-60, AD from 60", pairs(1, 60, ZN) + pairs(60, 130, AD), 130)
case("Z", "AD to 20, silence, near-zero 110-170, AD from 170", pairs(1, 20, AD) + pairs(110, 170, ZN) + pairs(170, 240, AD), 240)
case("Z", "AD to 20, near-zero 20-25, AD from 25", pairs(1, 20, AD) + pairs(20, 25, ZN) + pairs(25, 90, AD), 90)
case("Z", "AD to 20, near-zero 20-80 odd only, AD from 80", pairs(1, 20, AD) + [(float(s) + 0.5, "odd", ZN, 0) for s in range(20, 80)] + pairs(80, 150, AD), 150)

case("Y", "near-zero 1-30, silent 150 s, AD odd at 180, AD pairs from 181", pairs(1, 30, ZN) + [(180.0, "odd", AD, 0)] + pairs(181, 260, AD), 260)
case("Y", "near-zero 1-30, silent 150 s, AD pairs from 180", pairs(1, 30, ZN) + pairs(180, 260, AD), 260)
case("Y", "near-zero 1-30, silent 400 s, AD pairs from 430", pairs(1, 30, ZN) + pairs(430, 500, AD), 500)
case("Y", "near-zero 1-30, silent 400 s, AD odd at 430, AD pairs from 431", pairs(1, 30, ZN) + [(430.0, "odd", AD, 0)] + pairs(431, 500, AD), 500)
case("Y", "AD 1-30, silent 150 s, AD pairs from 180", pairs(1, 30, AD) + pairs(180, 260, AD), 260)

def every(a, b, step, place): return sum((pair(float(t), place, 0.5) for t in range(a, b, step)), [])
case("X", "near-zero 1-30, silent 150 s, AD odd at 180, AD 1/s from 181", pairs(1, 30, ZN) + [(180.0, "odd", AD, 0)] + pairs(181, 400, AD), 400)
case("X", "near-zero 1-30, silent 150 s, AD 1/s from 180", pairs(1, 30, ZN) + pairs(180, 400, AD), 400)
case("X", "near-zero 1-30, silent 400 s, AD odd at 430, AD 1/s from 431", pairs(1, 30, ZN) + [(430.0, "odd", AD, 0)] + pairs(431, 650, AD), 650)
case("X", "near-zero 1-30, silent 150 s, AD odd at 180, AD every 3 s from 181", pairs(1, 30, ZN) + [(180.0, "odd", AD, 0)] + every(181, 400, 3, AD), 400)
case("X", "near-zero 1-30, silent 150 s, AD odd at 180, AD every 6 s from 181", pairs(1, 30, ZN) + [(180.0, "odd", AD, 0)] + every(181, 400, 6, AD), 400)

sbs_shown = [(1.0 + 2 * k, "sbs", P, 0) for k in range(6)]
case("S", "SBS shown, silent 70 s, one line at P", sbs_shown + [(81.0, "sbs", P, 0)], 142)
case("S", "SBS shown, silent 70 s, two lines at P 3 s apart", sbs_shown + [(81.0, "sbs", P, 0), (84.0, "sbs", P, 0)], 145)
case("S", "ADS-B shown, silent 70 s, one pair at P", pairs(1, 12, P) + pair(81.0, P, 0.5), 142)
case("S", "SBS shown, silent 150 s, one line at P", sbs_shown + [(161.0, "sbs", P, 0)], 222)
case("S", "SBS shown, silent 150 s, two lines at P 3 s apart", sbs_shown + [(161.0, "sbs", P, 0), (164.0, "sbs", P, 0)], 225)
case("S", "ADS-B shown, silent 150 s, one pair at P", pairs(1, 12, P) + pair(161.0, P, 0.5), 222)
case("S", "SBS shown, silent 70 s, one line 20 km north", sbs_shown + [(81.0, "sbs", N20, 0)], 142)
case("S", "SBS shown, silent 70 s, one line FAR", sbs_shown + [(81.0, "sbs", FAR, 0)], 142)

# Two aircraft under one address (seen on the shadow): one over Rio on a
# BaseStation feed, the other standing at Henderson NV sending surface
# positions. Both sides first read the surface messages against Rio.
RIO = (-22.997, -43.236)
HEN = (35.978, -115.139)
PLACES["RIO"] = RIO; PLACES["HEN"] = HEN
def spairs(a, b, step, place): return sum(([(float(t), "seven", place, 0), (float(t) + 2.5, "sodd", place, 0)] for t in range(a, b, step)), [])
def sbs_every(a, b, step, place, gs="90.0"): return [(float(t), "sbs", place, (0, gs)) for t in range(a, b, step)]
case("U", "SBS RIO 1-60, silent 270 s, surface HEN pair/5 s from 330", sbs_every(1, 61, 6, RIO) + spairs(330, 700, 5, HEN), 700)
case("U", "SBS RIO 1-60, silent 30 s, surface HEN pair/5 s from 90", sbs_every(1, 61, 6, RIO) + spairs(90, 460, 5, HEN), 460)
case("U", "SBS RIO 1/6 s throughout, surface HEN pair/5 s from 90", sbs_every(1, 700, 6, RIO) + spairs(90, 700, 5, HEN), 700)
case("U", "SBS RIO 1-60, silent 270 s, surface RIO pair/5 s from 330", sbs_every(1, 61, 6, RIO) + spairs(330, 700, 5, RIO), 700)
case("U", "SBS RIO 1-60, silent 270 s, surface HEN even only /5 s from 330", sbs_every(1, 61, 6, RIO) + [(float(t), "seven", HEN, 0) for t in range(330, 700, 5)], 700)
case("U", "surface HEN pair/5 s from 1, nothing before", spairs(1, 300, 5, HEN), 300)

# One bad half held for pairing: an even message from elsewhere, then the
# aircraft's own odd messages, each of which pairs with that even into the
# same wrong place (12 and 14 odd zones off, seen on the shadow).
def odds(a, b, place, off=0.5): return [(float(t) + off, "odd", place, 0) for t in range(a, b)]
case("V", "new: even FAR at 1, odd P 1.5-8.5 each s, pairs P from 10", [(1.0, "even", FAR, 0)] + odds(1, 9, P) + pairs(10, 60, P), 60)
case("V", "new: even FAR at 1, one odd P at 1.5, pairs P from 4", [(1.0, "even", FAR, 0), (1.5, "odd", P, 0)] + pairs(4, 60, P), 60)
case("V", "P pairs 1-30, even FAR at 30, odd P 30.5-37.5, pairs P from 39", pairs(1, 30, P) + [(30.0, "even", FAR, 0)] + odds(30, 38, P) + pairs(39, 120, P), 120)
case("V", "P pairs 1-30 + SBS P /10 s, even FAR at 30, odd P 30.5-37.5, pairs P from 39", pairs(1, 30, P) + [(float(t) + 0.3, "sbs", P, 0) for t in range(5, 30, 10)] + [(30.0, "even", FAR, 0)] + odds(30, 38, P) + pairs(39, 120, P), 120)
case("V", "P pairs /4 s 1-30 + SBS P between, even FAR at 30, odd P 30.5-37.5, pairs P from 39", every(1, 30, 4, P) + [(float(t), "sbs", P, 0) for t in range(3, 30, 4)] + [(30.0, "even", FAR, 0)] + odds(30, 38, P) + pairs(39, 120, P), 120)

# The same with an aircraft under way (its words change with every message,
# as in the air), new or back after 150 s of silence, as on the shadow.
def mv(t): return north(0.03 * t)
def mpairs(a, b): return sum((pair(float(t), mv(t), 0.5) for t in range(a, b)), [])
def modds(a, b): return [(float(t) + 0.5, "odd", mv(t + 0.5), 0) for t in range(a, b)]
case("W", "new: even FAR at 1, odds 1.5-8.5, pairs from 10", [(1.0, "even", FAR, 0)] + modds(1, 9) + mpairs(10, 120), 120)
case("W", "new: even FAR at 1, one odd at 1.5, pairs from 4", [(1.0, "even", FAR, 0), (1.5, "odd", mv(1.5), 0)] + mpairs(4, 120), 120)
case("W", "pairs 1-30, silent 150 s, even FAR at 180, odds 180.5-187.5, pairs from 189", mpairs(1, 30) + [(180.0, "even", FAR, 0)] + modds(180, 188) + mpairs(189, 330), 330)
case("W", "pairs 1-30, silent 150 s, even FAR at 180, one odd, pairs from 183", mpairs(1, 30) + [(180.0, "even", FAR, 0), (180.5, "odd", mv(180.5), 0)] + mpairs(183, 330), 330)
case("W", "pairs 1-30, silent 150 s, pairs from 180", mpairs(1, 30) + mpairs(180, 330), 330)
case("W", "pairs 1-30, silent 150 s, even FAR at 180, odds 180.5-187.5, pairs every 3 s from 189", mpairs(1, 30) + [(180.0, "even", FAR, 0)] + modds(180, 188) + sum((pair(float(t), mv(t), 0.5) for t in range(189, 330, 3)), []), 330)

# How old a place readsb still reads one message alone against: an airliner
# under way (250 m/s north), heard in pairs to 30 s, silent, then odd
# messages only. MARK: when the lone messages begin; "fresh" is the first
# time after it that each side's seen_pos is under 1.5 s.
MARK = {}
def fast(t): return north(0.03 * t)
def fpairs(a, b): return sum((pair(float(t), fast(t), 0.5) for t in range(a, b)), [])
for gap in (3, 8, 15, 25, 40, 70, 150):
    case("L", f"pairs 1-30, silent {gap} s, lone odds 1/s", fpairs(1, 30) + [(float(t) + 0.5, "odd", fast(t + 0.5), 0) for t in range(29 + gap, 29 + gap + 40)], 29 + gap + 45)
    MARK[f"L: pairs 1-30, silent {gap} s, lone odds 1/s"] = 29.5 + gap
for gap in (15, 70):
    case("L", f"pairs 1-30, silent {gap} s, lone evens 1/s", fpairs(1, 30) + [(float(t), "even", fast(t), 0) for t in range(30 + gap, 30 + gap + 40)], 30 + gap + 45)
    MARK[f"L: pairs 1-30, silent {gap} s, lone evens 1/s"] = 30.0 + gap

# A track placed by a BaseStation feed when a bad half arrives: the
# aircraft's own odd messages, each paired with one even from elsewhere,
# agree with one another on a place it cannot be.
def msbs(a, b, step=1): return [(float(t) + 0.3, "sbs", mv(t + 0.3), 0) for t in range(a, b, step)]
case("T", "SBS 1/s 1-60, even FAR at 30, odds 30.5-37.5", msbs(1, 60) + [(30.0, "even", FAR, 0)] + modds(30, 38), 70)
case("T", "SBS 1/s 1-60, even FAR at 30, odds 30.5-37.5, pairs from 39", msbs(1, 60) + [(30.0, "even", FAR, 0)] + modds(30, 38) + mpairs(39, 60), 70)
case("T", "pairs 1-20, SBS 1/s 20-60, even FAR at 30, odds 30.5-37.5", mpairs(1, 20) + msbs(20, 60) + [(30.0, "even", FAR, 0)] + modds(30, 38), 70)
case("T", "pairs 1-20, SBS every 5 s 20-60, even FAR at 30, odds 30.5-37.5", mpairs(1, 20) + msbs(20, 60, 5) + [(30.0, "even", FAR, 0)] + modds(30, 38), 70)
case("T", "SBS 1/s 1-60, odd FAR at 30, evens 30.5-37.5", msbs(1, 60) + [(30.0, "odd", FAR, 0)] + [(float(t) + 0.5, "even", mv(t + 0.5), 0) for t in range(30, 38)], 70)
case("T", "SBS 1/s 1-60, one far pair at 30 (control)", msbs(1, 60) + pair(30.0, FAR, 0.5), 70)

# A transponder whose even and odd messages say places ~8 km apart (seen on
# the shadow, likely GNSS trouble): each pair decodes a whole zone off,
# south or north as the odd falls north or south of the even, while each
# message alone, read against the track, is about where the aircraft is.
D_HALF = 0.07
def npairs(a, b, sign, lon=0.0):
    return sum(([(float(t), "even", mv(t), 0), (float(t) + 0.5, "odd", (mv(t + 0.5)[0] + sign(t) * D_HALF, mv(t + 0.5)[1] + lon), 0)] for t in range(a, b)), [])
def alt(t): return 1 if t % 2 else -1
def same(t): return 1
def never(t): return 0
case("N", "pairs 1-30, odd 8 km north 30-150, pairs from 150", mpairs(1, 30) + npairs(30, 150, same) + mpairs(150, 200), 200)
case("N", "pairs 1-30, odd 8 km either side 30-150, pairs from 150", mpairs(1, 30) + npairs(30, 150, alt) + mpairs(150, 200), 200)
case("N", "pairs 1-30, odd 8 km either side 30-200", mpairs(1, 30) + npairs(30, 200, alt), 200)
case("N", "new: odd 8 km either side 1-120, pairs from 120", npairs(1, 120, alt) + mpairs(120, 170), 170)
case("N", "new: odd 8 km north 1-120, pairs from 120", npairs(1, 120, same) + mpairs(120, 170), 170)
case("N", "new: odd 0.13 deg east 1-120, pairs from 120", npairs(1, 120, never, 0.13) + mpairs(120, 170), 170)
case("N", "SBS 1/s 1-200, pairs 1-30, odd 8 km either side 30-150", msbs(1, 200) + mpairs(1, 30) + npairs(30, 150, alt), 200)
case("N", "SBS every 2 s 1-200, odd 8 km north from 20", [(float(t) + 0.3, "sbs", mv(t + 0.3), 0) for t in range(1, 200, 2)] + npairs(20, 200, same), 200)
case("N", "SBS every 2 s 1-200, odd 0.13 deg east from 20", [(float(t) + 0.3, "sbs", mv(t + 0.3), 0) for t in range(1, 200, 2)] + npairs(20, 200, never, 0.13), 200)
case("N", "pairs 1-30, odd 0.13 deg east 30-200", mpairs(1, 30) + npairs(30, 200, never, 0.13), 200)

# A transponder that starts saying a far place in good, agreeing pairs (as
# under GNSS spoofing, seen on the shadow: Lima, near 0,0, one longitude zone
# west) while the BaseStation feed goes on placing the aircraft where it is.
# The far place moves on with the aircraft. W700: 700 km west.
def west(km): return lambda t: (mv(t)[0], mv(t)[1] - km / (111.2 * 0.7443))
def up(km): return lambda t: (mv(t)[0] + km / 111.2, mv(t)[1])
def fixed(p): return lambda t: p
def fpairs_at(a, b, step, place_at): return sum((pair(float(t), place_at(t), 0.5) for t in range(a, b, step)), [])
for nm, far in (("W700", west(700)), ("FAR", fixed(FAR))):
    for step in (1, 5):
        case("O", f"SBS 1/s throughout, ADS-B {nm} every {step} s from 30", msbs(1, 330) + fpairs_at(30, 330, step, far), 330)
    case("O", f"SBS 1/s throughout, ADS-B {nm} 1/s 30-90, then none", msbs(1, 330) + fpairs_at(30, 90, 1, far), 330)
    case("O", f"SBS 1/s to 30, ADS-B {nm} 1/s from 30", msbs(1, 30) + fpairs_at(30, 200, 1, far), 200)
    case("O", f"SBS 1/s and pairs 1/s to 30, SBS on, ADS-B {nm} 1/s from 30", msbs(1, 330) + mpairs(1, 30) + fpairs_at(30, 330, 1, far), 330)
for km in (100, 700, 1500, 3000):
    for step in (1, 5):
        case("O", f"pairs 1/s to 30, pairs {km} km north every {step} s from 30", mpairs(1, 30) + fpairs_at(30, 330, step, up(km)), 330)

# What readsb counts before a far place takes over from a feed's: messages
# or pairs, over long gaps, and against MLAT.
def falt(a, b, place_at): return [(float(t), "even" if t % 2 == 0 else "odd", place_at(t), 0) for t in range(a, b)]
def mlat_every(a, b, step=1): return [(float(t) + 0.3, "mlat", mv(t + 0.3), 0) for t in range(a, b, step)]
case("Q", "SBS 1/s, ADS-B W700 one message a second (even, odd, ...) from 30", msbs(1, 200) + falt(30, 200, west(700)), 200)
case("Q", "SBS 1/s, ADS-B W700 pairs every 15 s from 30", msbs(1, 700) + fpairs_at(30, 700, 15, west(700)), 700)
case("Q", "SBS 1/s, ADS-B W700 pairs every 30 s from 30", msbs(1, 700) + fpairs_at(30, 700, 30, west(700)), 700)
case("Q", "SBS every 5 s, ADS-B W700 pairs 1/s from 30", msbs(1, 200, 5) + fpairs_at(30, 200, 1, west(700)), 200)
case("Q", "MLAT 1/s, ADS-B W700 pairs 1/s from 30", mlat_every(1, 200) + fpairs_at(30, 200, 1, west(700)), 200)
case("Q", "MLAT 1/s, ADS-B FAR pairs 1/s from 30", mlat_every(1, 200) + fpairs_at(30, 200, 1, fixed(FAR)), 200)
case("Q", "SBS 1/s, ADS-B W700 pairs 1/s 30-39, none 40-99, 1/s from 100", msbs(1, 250) + fpairs_at(30, 40, 1, west(700)) + fpairs_at(100, 250, 1, west(700)), 250)
case("Q", "SBS 1/s, ADS-B 100 km north pairs 1/s from 30", msbs(1, 200) + fpairs_at(30, 200, 1, up(100)), 200)
case("Q", "SBS 1/s, ADS-B 3000 km north pairs 1/s from 30", msbs(1, 200) + fpairs_at(30, 200, 1, up(3000)), 200)
case("Q", "SBS 1/s, ADS-B W3000 pairs 1/s from 30", msbs(1, 200) + fpairs_at(30, 200, 1, west(3000)), 200)
case("Q", "SBS 1/s, ADS-B FAR pairs every 2 s from 30", msbs(1, 300) + fpairs_at(30, 300, 2, fixed(FAR)), 300)
for gap in (20, 30, 40, 50):
    case("P", f"SBS 1/s, ADS-B W700 pairs 1/s 30-39, none for {gap} s, 1/s after", msbs(1, 250) + fpairs_at(30, 40, 1, west(700)) + fpairs_at(40 + gap, 250, 1, west(700)), 250)
# How near the messages read alone must land for readsb to hold (MLAT
# 23 to 130 km, BaseStation 153 to 228 km so far): W727 reads 34-50 km
# from the solved place, W750 57-73, W785 92-108, W850 157-173, W870
# 177-193, W890 197-213.
for km in (727, 750, 785):
    case("m", f"MLAT 1/s, ADS-B W{km} pairs 1/s from 30", mlat_every(1, 150) + fpairs_at(30, 150, 1, west(km)), 150)
for km in (850, 870, 890):
    case("m", f"SBS 1/s, ADS-B W{km} pairs 1/s from 30", msbs(1, 150) + fpairs_at(30, 150, 1, west(km)), 150)
# One parity reads near the feed's place and the other not (as seen on the
# shadow: an aircraft over the Ukrainian border saying Lima, its evens 133
# km from the feed's place read alone, its odds 348 km): 5,100 km off,
# evens read 140 km away, odds 268 km.
MIX = (41.90 + 0.9 / 111.2 - 2600 / 111.2, 12.50 - 3850 / (111.2 * 0.7443))
case("z", "SBS 1/s, ADS-B MIX (evens read near, odds not) pairs 1/s from 30", msbs(1, 150) + fpairs_at(30, 150, 1, fixed(MIX)), 150)
case("z", "SBS 1/s, ADS-B MIX pairs every 5 s from 30", msbs(1, 250) + fpairs_at(30, 250, 5, fixed(MIX)), 250)

def main():
    rb, rs, rm, rj, cb, cs, cm, cj, bench, run = sys.argv[1:11]
    groups = sys.argv[11] if len(sys.argv) > 11 else "ABCDEFGHIJ"
    global COARSE, COARSE_FAR
    COARSE = groups in ("W", "L", "T", "N", "O", "Q", "P", "m", "z") and not os.environ.get("PROBE_FINE")
    COARSE_FAR = COARSE and groups in ("O", "Q", "P", "m", "z")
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
            if e[1] in ("even", "odd", "seven", "sodd"):
                frames(h, e[2])
        frames(h, P)
    queue = []
    for n, (g, evs, end) in cases.items():
        h = hexes[n]
        beast_times = [e[0] for e in evs if e[1] in ("even", "odd", "seven", "sodd")]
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
    fresh = {n: [None, None] for n in cases}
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
            if kind in ("even", "odd", "df11", "seven", "sodd"):
                g = frames(h.upper(), place)
                ticks = int(time.time() * 12e6) & 0xFFFFFFFFFFFF
                fk = {"df11": "df11", "even": "pos_even", "odd": "pos_odd", "seven": "surface_even", "sodd": "surface_odd"}[kind]
                b = beast(g[fk], ticks)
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
                    mk = globals().get("MARK", {}).get(n)
                    if mk is not None and el > mk and isinstance(a, dict) and a.get("seen_pos") is not None and a["seen_pos"] < 1.5 and fresh[n][j] is None:
                        fresh[n][j] = round(el - mk, 2)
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
            if n in globals().get("MARK", {}):
                print(f"      {who} fresh after the lone messages began: {fresh[n][j]}")
        sys.stdout.flush()

main()
