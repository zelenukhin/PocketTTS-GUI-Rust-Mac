import subprocess, sys, threading, os, time
t = float(sys.argv[1]); cmd = sys.argv[2:]
p = subprocess.Popen(cmd)
def kill():
    time.sleep(t)
    if p.poll() is None:
        p.kill(); print(f"\n[timeout-runner] TIMEOUT after {t}s (killed)", flush=True)
threading.Thread(target=kill, daemon=True).start()
rc = p.wait()
print(f"[timeout-runner] exit={rc}", flush=True)
sys.exit(rc)
