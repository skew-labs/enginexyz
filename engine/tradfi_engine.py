"""
Solator Institutional TradFi Perpetual Futures Engine Core (/opt/solator/lib/tradfi_engine.py)

Provides:
1. DST-aware global exchange session calendars (NYSE/NASDAQ ET, CME Globex ET, KRX KST, TSE JST incl. lunch, TWSE CST, FX 24x5).
2. US / global major market holiday detection (routes weekday holidays into synthetic discovery regime).
3. Opening-Auction Gap Guard (first 5 minutes after cash open -> 2.2x spread, 0.45x clip).
4. Asset-class microstructure profiles (FX 50x, Index Futures, Commodities/Energy, US/Asian Equities, 3x Leveraged / High-Beta Isolated-Only).
5. Stateful Outlier / Bad-Print Circuit Breaker (rejects unconfirmed single-tick odd-lot spikes).
6. 6-tier TradFi JIT risk classification + live telemetry summary.
"""
import datetime
import time
from typing import Dict, Tuple

try:
    from zoneinfo import ZoneInfo
except Exception:
    ZoneInfo = None  # type: ignore

def _tz(name: str, fallback_hours: int):
    if ZoneInfo is not None:
        try:
            return ZoneInfo(name)
        except Exception:
            pass
    return datetime.timezone(datetime.timedelta(hours=fallback_hours))

TZ_ET = _tz("America/New_York", -5)
TZ_KST = _tz("Asia/Seoul", 9)
TZ_JST = _tz("Asia/Tokyo", 9)
TZ_CST = _tz("Asia/Taipei", 8)

# Major NYSE/CME fixed & 2026 observed weekday holidays (YYYY-MM-DD)
US_HOLIDAYS = {
    "2026-01-01", "2026-01-19", "2026-02-16", "2026-04-03", "2026-05-25",
    "2026-06-19", "2026-07-03", "2026-09-07", "2026-11-26", "2026-12-25",
    "2027-01-01", "2027-01-18", "2027-02-15", "2027-03-26", "2027-05-31",
    "2027-06-18", "2027-07-05", "2027-09-06", "2027-11-25", "2027-12-24",
}

FX_BASES = {"EUR", "GBP", "JPY", "CHF", "AUD", "CAD", "NZD", "KRW", "DXI", "DXY"}
CME_INDEX_BASES = {"US30", "US2K", "SP500", "QQQ", "NDX", "RUT", "DJI", "VIX", "UST10Y", "TLT", "XYZ100"}
CME_COMMOD_BASES = {
    "GOLD", "SILVER", "CL", "USOIL", "BRENTOIL", "NATGAS", "COPPER",
    "PLATINUM", "PALLADIUM", "HO", "URANIUM", "ALUMINIUM", "TIN",
}
VOLATILE_ENERGY_BASES = {"NATGAS", "HO"}
KRX_BASES = {"KR200", "SMSN", "SKHX", "HYUNDAI", "EWY"}
TSE_BASES = {"JP225", "SOFTBANK", "EWJ"}
TWSE_BASES = {"TWI", "EWT"}
HIGHBETA_ISO_BASES = {"TQQQ", "SOXS", "GME", "SMCI", "WULF", "SMSN", "HYUNDAI", "SOFTBANK"}

# 6-Tier TradFi-Specialized JIT Risk Policy
TRADFI_TIER_POLICY = {
    "A": {"name": "crypto_major",        "max_order_usd": 25_000.0, "inv_max_usd": 25_000.0, "safety_mult": 1.20},
    "B": {"name": "crypto_alt",          "max_order_usd":  8_000.0, "inv_max_usd":  8_000.0, "safety_mult": 1.25},
    "F": {"name": "fx_50x",              "max_order_usd": 25_000.0, "inv_max_usd": 25_000.0, "safety_mult": 1.18},
    "I": {"name": "index_futures",       "max_order_usd": 20_000.0, "inv_max_usd": 20_000.0, "safety_mult": 1.20},
    "C": {"name": "tradfi_regular",      "max_order_usd": 14_000.0, "inv_max_usd": 14_000.0, "safety_mult": 1.22},
    "E": {"name": "tradfi_extended",     "max_order_usd":  8_000.0, "inv_max_usd":  8_000.0, "safety_mult": 1.30},
    "H": {"name": "tradfi_highbeta_iso", "max_order_usd":  5_000.0, "inv_max_usd":  5_000.0, "safety_mult": 1.40},
    "D": {"name": "tradfi_closed_synth", "max_order_usd":  4_000.0, "inv_max_usd":  4_000.0, "safety_mult": 1.45},
}

def norm_base(symbol: str) -> str:
    return (symbol or "").replace("-USDC", "").replace("xyz:", "").strip().upper()

def tradfi_venue_regime(base: str = "") -> Tuple[str, float, float, float]:
    """
    Return (mode_name, spread_mult, floor_half_bps, size_mult) tailored per global TradFi venue
    with exact DST-aware local hours, holidays, Tokyo lunch break, opening-auction gap guard,
    and high-beta isolated-only volatility multipliers.
    """
    b = norm_base(base)
    now_utc = datetime.datetime.now(datetime.timezone.utc)
    et = now_utc.astimezone(TZ_ET)
    et_wd = et.weekday()  # 0=Mon .. 6=Sun
    et_mins = et.hour * 60 + et.minute
    et_date = et.strftime("%Y-%m-%d")

    vol_mult = 1.25 if b in HIGHBETA_ISO_BASES else (1.20 if b in VOLATILE_ENERGY_BASES else 1.0)
    cap_mult = 0.60 if b in HIGHBETA_ISO_BASES else 1.0

    # 1. FX 24x5 (Sun 17:00 ET -> Fri 17:00 ET, 50x leverage tight interbank spreads)
    if b in FX_BASES:
        fx_open = (et_wd < 4) or (et_wd == 4 and et_mins < 17 * 60) or (et_wd == 6 and et_mins >= 17 * 60)
        if not fx_open:
            return ("fx_weekend", 1.35, 3.5, 0.72)
        if et_wd == 6 and 17 * 60 <= et_mins < 17 * 60 + 5:
            return ("fx_open_auction", 1.45, 4.0, 0.65)
        return ("fx_24x5", 1.0, 1.0, 1.0)

    # 2. CME Globex Index Futures & Commodities (Sun 18:00 ET -> Fri 17:00 ET, daily 17:00-18:00 ET halt)
    if b in CME_INDEX_BASES or b in CME_COMMOD_BASES:
        is_idx = b in CME_INDEX_BASES
        is_metal = b in {"GOLD", "SILVER"}
        base_floor = 1.2 if (is_idx or is_metal) else 2.2
        wknd_floor = 3.0 if (is_idx or is_metal) else 5.0
        if et_wd == 5 or (et_wd == 6 and et_mins < 18 * 60) or (et_wd == 4 and et_mins >= 17 * 60):
            return ("cme_weekend", 1.35 * vol_mult, wknd_floor * vol_mult, 0.72 * cap_mult)
        if et_date in US_HOLIDAYS and et_mins >= 13 * 60:
            return ("cme_holiday", 1.35 * vol_mult, wknd_floor * vol_mult, 0.72 * cap_mult)
        if 17 * 60 <= et_mins < 18 * 60:
            return ("cme_halt", 1.30 * vol_mult, (base_floor + 2.0) * vol_mult, 0.80 * cap_mult)
        if 18 * 60 <= et_mins < 18 * 60 + 5:
            return ("cme_open_auction", 1.45 * vol_mult, (base_floor + 3.0) * vol_mult, 0.65 * cap_mult)
        return ("cme_globex", 1.0 * vol_mult, base_floor * vol_mult, 1.0 * cap_mult)

    # 3. KRX Korean Equities / KOSPI200 (09:00-15:30 KST + 09:00-09:05 opening auction)
    if b in KRX_BASES:
        kst = now_utc.astimezone(TZ_KST)
        wd, mins = kst.weekday(), kst.hour * 60 + kst.minute
        if wd >= 5:
            return ("krx_weekend", 1.35 * vol_mult, 4.0 * vol_mult, 0.68 * cap_mult)
        if 9 * 60 <= mins < 9 * 60 + 5:
            return ("krx_open_auction", 1.50 * vol_mult, 5.0 * vol_mult, 0.60 * cap_mult)
        if 9 * 60 + 5 <= mins <= 15 * 60 + 30:
            return ("krx_regular", 1.0 * vol_mult, 1.6 * vol_mult, 1.0 * cap_mult)
        return ("krx_offhours", 1.25 * vol_mult, 2.8 * vol_mult, 0.80 * cap_mult)

    # 4. TSE Japanese Equities / Nikkei 225 (09:00-11:30 & 12:30-15:30 JST, lunch break, opening auction)
    if b in TSE_BASES:
        jst = now_utc.astimezone(TZ_JST)
        wd, mins = jst.weekday(), jst.hour * 60 + jst.minute
        if wd >= 5:
            return ("tse_weekend", 1.35 * vol_mult, 4.0 * vol_mult, 0.68 * cap_mult)
        if 9 * 60 <= mins < 9 * 60 + 5:
            return ("tse_open_auction", 1.50 * vol_mult, 5.0 * vol_mult, 0.60 * cap_mult)
        if 11 * 60 + 30 <= mins < 12 * 60 + 30:
            return ("tse_lunch", 1.20 * vol_mult, 2.5 * vol_mult, 0.85 * cap_mult)
        if (9 * 60 + 5 <= mins < 11 * 60 + 30) or (12 * 60 + 30 <= mins <= 15 * 60 + 30):
            return ("tse_regular", 1.0 * vol_mult, 1.6 * vol_mult, 1.0 * cap_mult)
        return ("tse_offhours", 1.25 * vol_mult, 2.8 * vol_mult, 0.80 * cap_mult)

    # 5. TWSE Taiwan Index (09:00-13:30 CST + opening auction)
    if b in TWSE_BASES:
        cst = now_utc.astimezone(TZ_CST)
        wd, mins = cst.weekday(), cst.hour * 60 + cst.minute
        if wd >= 5:
            return ("twse_weekend", 1.35 * vol_mult, 3.8 * vol_mult, 0.68 * cap_mult)
        if 9 * 60 <= mins < 9 * 60 + 5:
            return ("twse_open_auction", 1.50 * vol_mult, 5.0 * vol_mult, 0.60 * cap_mult)
        if 9 * 60 + 5 <= mins <= 13 * 60 + 30:
            return ("twse_regular", 1.0 * vol_mult, 1.5 * vol_mult, 1.0 * cap_mult)
        return ("twse_offhours", 1.25 * vol_mult, 2.8 * vol_mult, 0.80 * cap_mult)

    # 6. US Equities & Sector ETFs (NYSE/NASDAQ ET: Pre 04:00-09:30, Open Auction 09:30-09:35, Regular 09:35-16:00, After 16:00-20:00)
    if et_wd >= 5:
        return ("us_weekend", 1.35 * vol_mult, 4.0 * vol_mult, 0.68 * cap_mult)
    if et_date in US_HOLIDAYS:
        return ("us_holiday", 1.35 * vol_mult, 4.0 * vol_mult, 0.68 * cap_mult)
    if 9 * 60 + 30 <= et_mins < 9 * 60 + 35:
        return ("us_open_auction", 1.50 * vol_mult, 5.0 * vol_mult, 0.60 * cap_mult)
    if 9 * 60 + 35 <= et_mins <= 16 * 60:
        return ("us_regular", 1.0 * vol_mult, 1.5 * vol_mult, 1.0 * cap_mult)
    if (4 * 60 <= et_mins < 9 * 60 + 30) or (16 * 60 < et_mins <= 20 * 60):
        return ("us_extended", 1.6 * vol_mult, 12.0 * vol_mult, 0.70 * cap_mult)
    return ("us_overnight", 2.5 * vol_mult, 20.0 * vol_mult, 0.50 * cap_mult)


def tradfi_tier_for_base(base: str, crypto_majors: set, crypto_all: set) -> str:
    b = norm_base(base)
    if b in crypto_majors:
        return "A"
    if b in crypto_all:
        return "B"
    if b in HIGHBETA_ISO_BASES:
        mode = tradfi_venue_regime(b)[0]
        return "H" if ("regular" in mode or "extended" in mode) else "D"
    mode = tradfi_venue_regime(b)[0]
    if mode == "fx_24x5":
        return "F"
    if b in CME_INDEX_BASES and mode == "cme_globex":
        return "I"
    if mode in ("cme_globex", "krx_regular", "tse_regular", "twse_regular", "us_regular"):
        return "C"
    if mode in ("us_extended", "tse_lunch"):
        return "E"
    return "D"


class TradFiPriceGuard:
    """Stateful single-tick outlier / bad-print circuit breaker for TradFi synthetic feeds."""
    def __init__(self):
        self._last: Dict[str, Tuple[float, float]] = {}
        self._pending: Dict[str, Tuple[float, float]] = {}
        self.reject_count = 0

    def max_jump_pct(self, base: str) -> float:
        b = norm_base(base)
        if b in FX_BASES or b in CME_INDEX_BASES:
            return 0.035
        if b in HIGHBETA_ISO_BASES:
            return 0.080
        return 0.050

    def filter(self, base: str, px: float) -> float:
        if not (px and px > 0):
            return px
        b = norm_base(base)
        now = time.time()
        prev = self._last.get(b)
        if prev is None or (now - prev[1]) > 180.0:
            self._last[b] = (px, now)
            self._pending.pop(b, None)
            return px
        prev_px = prev[0]
        jump = abs(px - prev_px) / max(prev_px, 1e-12)
        lim = self.max_jump_pct(b)
        if jump <= lim:
            self._last[b] = (px, now)
            self._pending.pop(b, None)
            return px
        # Require 2-tick confirmation (>= 1.5s apart) before accepting large TradFi gap move
        pend = self._pending.get(b)
        if pend and (now - pend[1]) >= 1.5 and abs(px - pend[0]) / max(pend[0], 1e-12) <= lim * 0.5:
            self._last[b] = (px, now)
            self._pending.pop(b, None)
            return px
        if pend is None:
            self._pending[b] = (px, now)
        self.reject_count += 1
        # Soft clamp to prev_px +/- 50% of limit during unconfirmed single-tick spike
        sign = 1.0 if px > prev_px else -1.0
        return prev_px * (1.0 + sign * lim * 0.5)


PRICE_GUARD = TradFiPriceGuard()


def telemetry_snapshot() -> dict:
    return {
        "us": tradfi_venue_regime("COST")[0],
        "cmeIndex": tradfi_venue_regime("US30")[0],
        "cmeCommod": tradfi_venue_regime("BRENTOIL")[0],
        "fx": tradfi_venue_regime("DXI")[0],
        "krx": tradfi_venue_regime("SMSN")[0],
        "tse": tradfi_venue_regime("JP225")[0],
        "twse": tradfi_venue_regime("TWI")[0],
        "highBetaIso": tradfi_venue_regime("TQQQ")[0],
        "outlierRejects": PRICE_GUARD.reject_count,
        "isolatedTradfiAssets": sorted(HIGHBETA_ISO_BASES),
    }


def tradfi_discovery_bound(base: str, max_lev: float = 10.0) -> float:
    """Return trade.xyz-parity internal-session Discovery Bound (fraction, e.g. 0.035 = ±3.5%)."""
    b = norm_base(base)
    if b in FX_BASES:
        return 0.020
    if b in {"US30", "SP500", "TWI", "KR200", "JP225", "GOLD"}:
        return 0.035
    if b in {"US2K", "XYZ100", "QQQ", "SILVER"}:
        return 0.040
    if b in CME_COMMOD_BASES:
        return 0.050
    if max_lev and max_lev > 0:
        return max(0.025, min(0.10, 1.0 / float(max_lev)))
    return 0.080
