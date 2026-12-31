import subprocess, time, os, sys, hashlib

FF = sys.argv[1]
LACX = os.path.join("..", "target", "release", "lacx.exe")
if not os.path.exists(LACX):
    LACX = os.path.join("..", "target", "release", "lacx")

files = ["music3s-stereo.wav", "music12s-mono.wav", "speech30s.wav", "quiet10s.wav",
         "noise10s.wav", "silence10s.wav", "music3s-stereo-24bit.wav", "long120s-stereo.wav"]


def best_ms(cmd, n=3):
    best = None
    for _ in range(n):
        t0 = time.perf_counter()
        r = subprocess.run(cmd, capture_output=True)
        t1 = time.perf_counter()
        if r.returncode != 0:
            raise SystemExit(f"FAILED: {cmd}\n{r.stderr.decode(errors='replace')}")
        ms = (t1 - t0) * 1000
        best = ms if best is None else min(best, ms)
    return best


def pcm(path):
    b = open(path, "rb").read()
    i = b.index(b"data")
    return hashlib.sha256(b[i + 8:]).hexdigest()


print("| File | WAV bytes | lacx bytes | lacx ratio | FLAC-5 ratio | lacx vs FLAC-5 | FLAC-8 ratio | lacx vs FLAC-8 | lacx enc/dec ms | FLAC-5 enc/dec ms | exact |")
print("|---|---|---|---|---|---|---|---|---|---|---|")
for f in files:
    s1 = os.path.getsize(f)
    lacx_out = f + ".lacx"
    enc = best_ms([LACX, "encode", "--preset", "default", f, lacx_out])
    dec = best_ms([LACX, "decode", lacx_out, lacx_out + ".dec.wav"])
    v = subprocess.run([LACX, "verify", lacx_out], capture_output=True)
    exact = v.returncode == 0
    s_lacx = os.path.getsize(lacx_out)
    r5 = r8 = 0.0
    t5 = 0.0
    for label in ["5", "8"]:
        o = f + "." + label + ".flac"
        t = best_ms([FF, "-f", "-s", "-" + label, "-o", o, f])
        r = os.path.getsize(o) / s1
        if label == "5":
            r5, t5 = r, t
        else:
            r8 = r
    exact = exact and pcm(f) == pcm(lacx_out + ".dec.wav")
    print(f"| {f} | {s1} | {s_lacx} | {s_lacx/s1:.4f} | {r5:.4f} | {(1-s_lacx/(r5*s1))*100:.2f}% | "
          f"{r8:.4f} | {(1-s_lacx/(r8*s1))*100:.2f}% | {enc:.0f}/{dec:.0f} | {t5:.0f}/- | {exact} |")
