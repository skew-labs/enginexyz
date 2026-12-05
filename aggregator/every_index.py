"""Parse indices.toml (simple subset) -> {id: {"name","divisor","units":{market:units}}}."""
import re
def load(p="/data/et/everytick/ops/oracle-node/config/indices.toml"):
    out = {}; cur = None
    for ln in open(p):
        ln = ln.split("#")[0].strip()
        if ln == "[[index]]": cur = {"units": {}}; continue
        if ln == "[[index.constituent]]": continue
        m = re.match(r"(\w+)\s*=\s*(.+)", ln)
        if not m or cur is None: continue
        k, v = m.group(1), m.group(2).strip().strip("\"")
        if k == "id": out[v] = cur
        elif k in ("name",): cur[k] = v
        elif k in ("divisor", "base_level"): cur[k] = float(v)
        elif k == "market": cur["_m"] = v
        elif k == "units": cur["units"][cur.pop("_m")] = float(v)
    return out
