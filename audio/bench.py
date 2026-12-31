import subprocess, time, os, json, hashlib
LACX="/home/user/lacx-repo/target/release/lacx"
files=["music3s-stereo.wav","music12s-mono.wav","speech30s.wav","noise10s.wav","silence10s.wav","quiet10s.wav","music3s-stereo-24bit.wav"]
rows=[]
for f in files:
    wav=open(f,'rb').read(); frames_bytes=wav[44:]
    for p in ["fast","default","best"]:
        out=f"{f[:-4]}.{p}.lacx"
        t0=time.perf_counter(); r=subprocess.run([LACX,"encode","--preset",p,f,out],capture_output=True,text=True); t1=time.perf_counter()
        if r.returncode!=0: print("ENC FAIL",f,p,r.stderr); continue
        dec=f"{f[:-4]}.{p}.dec.wav"
        t2=time.perf_counter(); r2=subprocess.run([LACX,"decode",out,dec],capture_output=True,text=True); t3=time.perf_counter()
        if r2.returncode!=0: print("DEC FAIL",f,p,r2.stderr); continue
        v=subprocess.run([LACX,"verify",out],capture_output=True,text=True)
        dwav=open(dec,'rb').read()[44:]
        exact = hashlib.sha256(frames_bytes).hexdigest()==hashlib.sha256(dwav).hexdigest()
        s1=len(wav); s2=os.path.getsize(out)
        rows.append(dict(file=f,preset=p,wav=s1,bytes=s2,ratio=round(s2/s1,4),
            enc_ms=round((t1-t0)*1000),dec_ms=round((t3-t2)*1000),exact=exact,verify=v.stdout.strip()[:40]))
        print(f"{f:30s} {p:8s} {s1:9d} {s2:9d} {s2/s1:7.4f} enc={round((t1-t0)*1000):6d}ms dec={round((t3-t2)*1000):5d}ms exact={exact}")
json.dump(rows,open("bench.json","w"),indent=1)
