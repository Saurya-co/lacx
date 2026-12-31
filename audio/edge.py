import numpy as np, wave, struct, os, subprocess, hashlib
LACX="/home/user/lacx-repo/target/release/lacx"

def wav_pcm(name, data, rate=44100, bits=16, fmt_tag=1, ext=False, extra_chunks=()):
    # data: (frames, ch) int
    ch = data.shape[1]
    width = bits//8
    raw = bytearray()
    for row in data:
        for v in row:
            raw += int(v).to_bytes(width, 'little', signed=True)
    chunks=bytearray()
    for cid, body in extra_chunks:
        chunks += cid + struct.pack('<I', len(body)) + body + (b'\x00' if len(body)%2 else b'')
    if ext:
        # WAVE_FORMAT_EXTENSIBLE
        fmt = struct.pack('<HHIIHH', 0xFFFE, ch, rate, rate*ch*width, ch*width, bits)
        fmt += struct.pack('<HHI', 22, bits, 0)
        guid_tail = struct.pack('<H', 0) + b'\x00\x00\x00\x00\x10\x00\x80\x00\x00\xaa\x00\x38\x9b\x71'
        fmt += guid_tail[:14]
        fmtsize=len(fmt)
    else:
        fmt = struct.pack('<HHIIHH', fmt_tag, ch, rate, rate*ch*width, ch*width, bits)
        fmtsize=len(fmt)
    body = b'WAVE' + b'fmt ' + struct.pack('<I', fmtsize) + fmt + bytes(chunks) + b'data' + struct.pack('<I', len(raw)) + bytes(raw)
    if len(raw)%2: body += b'\x00'
    out = b'RIFF' + struct.pack('<I', len(body)) + body
    open(name,'wb').write(out)
    return len(out)

def run(*a):
    return subprocess.run([LACX,*a],capture_output=True,text=True)

rng=np.random.default_rng(7)
def tone(n, ch, bits=16, rate=44100):
    t=np.arange(n)/rate
    amp = 32767 if bits==16 else 8388607
    out=np.zeros((n,ch),dtype=np.int64)
    for c in range(ch):
        s=np.sin(2*np.pi*(220+40*c)*t)+0.3*np.sin(2*np.pi*(660+10*c)*t)
        out[:,c]=np.round(s*amp*0.5).astype(np.int64)
    return out

cases={}
# 1 empty
cases['empty_mono16'] = wav_pcm('e_empty.wav', np.zeros((0,1),dtype=np.int64))
# 2 odd frame count 24-bit mono (data odd bytes)
cases['odd24_mono'] = wav_pcm('e_odd24.wav', tone(1001,1,bits=24), bits=24)
# 3 6 channels
cases['6ch'] = wav_pcm('e_6ch.wav', tone(5000,6))
# 4 32 channels
cases['32ch'] = wav_pcm('e_32ch.wav', tone(400,32))
# 5 extensible 24-bit
cases['ext24'] = wav_pcm('e_ext24.wav', tone(2000,2,bits=24), bits=24, ext=True)
# 6 extensible 16-bit
cases['ext16'] = wav_pcm('e_ext16.wav', tone(2000,2), ext=True)
# 7 LIST chunk before data
cases['list_chunk'] = wav_pcm('e_list.wav', tone(2000,2), extra_chunks=[(b'LIST', b'INFOINAM\x08\x00\x00\x00test\x00\x00')])
# 8 8-bit
cases['8bit'] = wav_pcm('e_8bit.wav', np.zeros((100,1),dtype=np.int64), bits=8)
# 9 float32 tag=3
cases['float32'] = wav_pcm('e_float.wav', np.zeros((100,1),dtype=np.int64), bits=32, fmt_tag=3)
# 10 32-bit int
cases['32bit_int'] = wav_pcm('e_32int.wav', np.zeros((100,1),dtype=np.int64), bits=32, fmt_tag=1)

for k,f in [('empty_mono16','e_empty.wav'),('odd24_mono','e_odd24.wav'),('6ch','e_6ch.wav'),('32ch','e_32ch.wav'),
            ('ext24','e_ext24.wav'),('ext16','e_ext16.wav'),('list_chunk','e_list.wav'),('8bit','e_8bit.wav'),
            ('float32','e_float.wav'),('32bit_int','e_32int.wav')]:
    r=run('encode',f,f+'.lacx')
    status = "ENC_OK" if r.returncode==0 else f"ENC_ERR rc={r.returncode}"
    msg=(r.stderr or r.stdout).strip().replace('\n',' | ')[:90]
    if r.returncode==0:
        d=run('decode',f+'.lacx',f+'.dec.wav')
        v=run('verify',f+'.lacx')
        exact=''
        if d.returncode==0:
            a=open(f,'rb').read(); b=open(f+'.dec.wav','rb').read()
            # compare PCM payload only (WAV header may be normalized)
            exact = 'PCM_EXACT' if a[a.index(b'data')+8:]==b[b.index(b'data')+8:] else 'PCM_DIFF'
        sz=os.path.getsize(f+'.lacx') if os.path.exists(f+'.lacx') else 0
        print(f"{k:14s} {status:8s} size={sz:8d} ratio={sz/os.path.getsize(f):.3f} decode_rc={d.returncode} {exact} verify={v.stdout.strip()[:50]}")
    else:
        print(f"{k:14s} {status:8s} {msg}")
