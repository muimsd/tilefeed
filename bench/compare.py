"""Compare two MBTiles by decoded tile content, ignoring feature order.

    python3 bench/compare.py a.mbtiles b.mbtiles [--zoom Z] [--features]

`--zoom` compares one zoom level only (say the max zoom, where thinning keeps
every feature). `--features` compares which features (id, type, properties)
each tile holds, not their geometry: the memory backend clips geometry to
the tile and its buffer, the native one doesn't.
"""
import gzip, sqlite3, sys
from collections import Counter

def varint(b, i):
    r = s = 0
    while True:
        c = b[i]; i += 1; r |= (c & 0x7f) << s; s += 7
        if c < 0x80: return r, i

def fields(b):
    i = 0
    while i < len(b):
        k, i = varint(b, i); f, w = k >> 3, k & 7
        if w == 0: v, i = varint(b, i)
        elif w == 2:
            n, i = varint(b, i); v = b[i:i+n]; i += n
        elif w == 5: v = b[i:i+4]; i += 4
        elif w == 1: v = b[i:i+8]; i += 8
        else: raise ValueError(w)
        yield f, v

def packed(b):
    out, i = [], 0
    while i < len(b):
        v, i = varint(b, i); out.append(v)
    return tuple(out)

FEATURES_ONLY = False

def canon(data):
    if data[:2] == b'\x1f\x8b': data = gzip.decompress(data)
    layers = {}
    for f, v in fields(data):
        if f != 3: continue
        name, feats, keys, vals = None, [], [], []
        for lf, lv in fields(v):
            if lf == 1: name = lv
            elif lf == 2: feats.append(lv)
            elif lf == 3: keys.append(lv)
            elif lf == 4: vals.append(lv)
        out = Counter()
        for ft in feats:
            fid, tags, typ, geom = None, (), None, ()
            for ff, fv in fields(ft):
                if ff == 1: fid = fv
                elif ff == 2: tags = packed(fv)
                elif ff == 3: typ = fv
                elif ff == 4: geom = packed(fv)
            props = tuple(sorted((keys[tags[j]], vals[tags[j+1]]) for j in range(0, len(tags), 2)))
            out[(fid, typ, None if FEATURES_ONLY else geom, props)] += 1
        layers[name] = out
    return layers

args = sys.argv[1:]
if "--features" in args:
    FEATURES_ONLY = True
    args.remove("--features")
zoom = None
if "--zoom" in args:
    i = args.index("--zoom")
    zoom = int(args[i + 1])
    del args[i:i + 2]
a, b = (sqlite3.connect(p) for p in args[:2])
q = "SELECT zoom_level, tile_column, tile_row, tile_data FROM tiles"
if zoom is not None:
    q += f" WHERE zoom_level = {zoom}"
ta = {r[:3]: r[3] for r in a.execute(q)}
tb = {r[:3]: r[3] for r in b.execute(q)}
same = diff = 0
for k in ta.keys() | tb.keys():
    if k in ta and k in tb and canon(ta[k]) == canon(tb[k]): same += 1
    else:
        diff += 1
        if diff <= 3: print("differs:", k)
print(f"{same} tiles identical in content, {diff} differ")
