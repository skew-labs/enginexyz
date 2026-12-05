"""AWS MM supervisor (DEVNET): rpc_proxy + one devnet_mm per config in /opt/everytick/mm/cfg. Restarts exited bots. No secrets logged."""

import glob, os, subprocess, sys, time

D = "/opt/everytick/mm"
L = "/var/log/everytick"
os.makedirs(L, exist_ok=True)
subprocess.Popen([sys.executable, D + "/rpc_proxy.py", "18999"])
time.sleep(1)
bots = {}
while True:
    for c in sorted(glob.glob(D + "/cfg/mm_*.txt")):
        s = os.path.basename(c)[3:-4]
        b = bots.get(s)
        if b is None or b.poll() is not None:
            if b is not None:
                print("restart", s, b.returncode, flush=True)
            bots[s] = subprocess.Popen(
                [D + "/devnet_mm", c], stdout=open(f"{L}/mm_{s}.log", "a"), stderr=subprocess.STDOUT
            )
            time.sleep(2)
    print("bots running", sum(1 for b in bots.values() if b.poll() is None), flush=True)
    time.sleep(60)
