import numpy as np, wave, os

rng = np.random.default_rng(1234)

def write_wav16(name, data, rate=44100):
    x = np.clip(data, -1.0, 1.0)
    pcm = np.round(x * 32767).astype(np.int16)
    with wave.open(name, 'wb') as w:
        w.setnchannels(pcm.shape[1]); w.setsampwidth(2); w.setframerate(rate)
        w.writeframes(pcm.tobytes())

def write_wav24(name, data, rate=48000):
    x = np.clip(data, -1.0, 1.0)
    pcm = np.round(x * 8388607).astype(np.int32)
    b = np.zeros((pcm.shape[0], pcm.shape[1], 3), dtype=np.uint8)
    v = pcm.reshape(pcm.shape[0], pcm.shape[1]).copy()
    b[...,0] = v & 0xFF; b[...,1] = (v >> 8) & 0xFF; b[...,2] = (v >> 16) & 0xFF
    with wave.open(name, 'wb') as w:
        w.setnchannels(pcm.shape[1]); w.setsampwidth(3); w.setframerate(rate)
        w.writeframes(b.tobytes())

def music(seconds, rate=44100, stereo=True):
    n = int(seconds*rate); t = np.arange(n)/rate
    sig = np.zeros(n)
    for f, amp in [(220.0,0.5),(277.18,0.35),(329.63,0.3),(440.0,0.15)]:
        vibr = 1 + 0.004*np.sin(2*np.pi*5.5*t)
        for h, ha in [(1,1.0),(2,0.5),(3,0.28),(4,0.14),(5,0.07)]:
            sig += amp*ha*np.sin(2*np.pi*f*h*t*vibr + rng.uniform(0,6.28))
    env = 0.55 + 0.35*np.sin(2*np.pi*0.7*t)
    sig = sig*env/4.0
    sig += rng.normal(0, 0.004, n)
    if stereo:
        left = sig
        right = 0.92*sig + 0.06*np.roll(sig, 23) + rng.normal(0,0.002,n)
        return np.stack([left, right], axis=1)
    return sig.reshape(-1,1)

def speechlike(seconds, rate=16000):
    n = int(seconds*rate); t = np.arange(n)/rate
    f0 = 120 + 25*np.sin(2*np.pi*0.8*t)
    phase = np.cumsum(f0/rate)*2*np.pi
    glot = np.sign(np.sin(phase))*0.3 + rng.normal(0,0.05,n)
    def movavg(x,k):
        c = np.cumsum(np.insert(x,0,0)); return (c[k:]-c[:-k])/k
    f1 = movavg(glot, int(rate/700)); f1 = np.pad(f1,(0,max(0,n-len(f1))))
    f2 = movavg(glot, int(rate/1800)); f2 = np.pad(f2,(0,max(0,n-len(f2))))
    amp = 0.4+0.6*np.abs(np.sin(2*np.pi*3.1*t + 0.5))
    out = (f1[:n]*0.8 + f2[:n]*0.5)*amp*0.5
    return np.stack([out, rng.normal(0,0.003,n)],axis=1)

def noise(seconds, rate=44100, amp=0.5):
    n=int(seconds*rate)
    return rng.normal(0, amp, (n,2))

def silence(seconds, rate=44100):
    return np.zeros((int(seconds*rate),2))

def quiet(seconds, rate=44100):
    n=int(seconds*rate); t=np.arange(n)/rate
    s = 0.003*np.sin(2*np.pi*440*t) + rng.normal(0,0.0005,n)
    return np.stack([s,s*0.9],axis=1)

write_wav16('music3s-stereo.wav', music(3))
write_wav16('music12s-mono.wav', music(12, stereo=False))
write_wav16('speech30s.wav', speechlike(30))
write_wav16('noise10s.wav', noise(10))
write_wav16('silence10s.wav', silence(10))
write_wav16('quiet10s.wav', quiet(10))
write_wav24('music3s-stereo-24bit.wav', music(3, rate=48000))
write_wav16('long120s-stereo.wav', music(120))
for f in sorted(os.listdir('.')):
    if f.endswith('.wav'): print(f, os.path.getsize(f))
