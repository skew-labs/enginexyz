use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarketMeta {
    pub name: String,
    pub symbol: String,
    pub sz_decimals: u32,
    pub max_leverage: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub only_isolated: Option<bool>,
    pub category: String,
    pub dp: u32,
    pub tick_usd: f64,
    pub collateral_decimals: u32,
    pub exec_venue: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phoenix_symbol: Option<String>,
    pub market_pubkey: String,
    pub oracle_pubkey: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fast_pubkey: Option<String>,
    pub market_idx: usize,
    pub px_div: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logo: Option<String>,
    pub market_ref: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub taker_fee: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maker_fee: Option<f64>,
}

impl MarketMeta {
    pub fn lot_size(&self) -> f64 {
        let base_unit = 10f64.powi(-(self.collateral_decimals as i32));
        let t = if self.tick_usd > 0.0 { self.tick_usd } else { 1e-4 };
        base_unit / t
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AssetCtx {
    pub funding: String,
    pub open_interest: String,
    pub prev_day_px: String,
    pub day_ntl_vlm: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub premium: Option<String>,
    pub oracle_px: String,
    pub mark_px: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mid_px: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub impact_pxs: Option<[String; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub day_base_vlm: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub day_high: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub day_low: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oracle_updated_at_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct L2Level {
    pub px: String,
    pub sz: String,
    pub n: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct L2BookSnapshot {
    pub coin: String,
    pub time: u64,
    pub levels: [Vec<L2Level>; 2],
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct HlTrade {
    pub coin: String,
    pub side: String,
    pub px: String,
    pub sz: String,
    pub time: u64,
    pub hash: String,
    pub tid: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[allow(non_snake_case)]
pub struct HlCandle {
    pub t: u64,
    pub T: u64,
    pub s: String,
    pub i: String,
    pub o: String,
    pub c: String,
    pub h: String,
    pub l: String,
    pub v: String,
    pub n: u64,
}

#[derive(Clone, Debug)]
pub struct CachedCandleSeries {
    pub fetched_at_ms: u64,
    pub is_hl_source: bool,
    pub is_phoenix_source: bool,
    pub bars: Vec<HlCandle>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
pub struct HealCandleRequest {
    #[serde(default)]
    pub coin: Option<String>,
    #[serde(default)]
    pub interval: Option<String>,
    #[serde(default)]
    pub all: Option<bool>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WsClientMsg {
    pub method: String,
    #[serde(default)]
    pub subscription: Option<WsSub>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq, Hash)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum WsSub {
    AllMids,
    L2Book {
        coin: String,
        #[serde(rename = "nSigFigs", default)]
        n_sig_figs: Option<u32>,
    },
    Trades {
        coin: String,
    },
    Candle {
        coin: String,
        interval: String,
    },
    ActiveAssetCtx {
        coin: String,
    },
    WebData2 {
        user: String,
    },
    OrderUpdates {
        user: String,
    },
}

#[derive(Clone, Debug)]
pub enum WsPushEvent {
    AllMids(HashMap<String, String>),
    L2Book { coin: String, book: L2BookSnapshot },
    Trades { coin: String, trades: Vec<HlTrade> },
    Candle { coin: String, interval: String, bar: HlCandle },
    ActiveAssetCtx { coin: String, ctx: AssetCtx },
}

#[derive(Debug, Deserialize)]
pub struct InfoRequest {
    #[serde(rename = "type")]
    pub req_type: String,
    #[serde(default)]
    pub coin: Option<String>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub window: Option<String>,
    #[serde(rename = "nSigFigs", default)]
    pub n_sig_figs: Option<u32>,
    #[serde(default)]
    pub req: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct ExchangeRequest {
    pub action: Value,
    #[serde(default)]
    pub nonce: Option<u64>,
    #[serde(default)]
    pub signature: Option<Value>,
}

pub fn fmt_px(v: f64, dp: u32) -> String {
    if !v.is_finite() || v <= 0.0 {
        return "0".to_string();
    }
    let d = dp.min(8) as usize;
    trim_trailing_zeros(format!("{:.1$}", v, d))
}

pub fn fmt_sz(v: f64, decimals: u32) -> String {
    if !v.is_finite() || v <= 0.0 {
        return "0".to_string();
    }
    let d = decimals.clamp(2, 8) as usize;
    trim_trailing_zeros(format!("{:.1$}", v, d))
}

fn trim_trailing_zeros(mut s: String) -> String {
    if s.contains('.') {
        while s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.pop();
        }
    }
    if s.is_empty() {
        "0".to_string()
    } else {
        s
    }
}

pub fn interval_to_secs(iv: &str) -> u64 {
    match iv.trim() {
        "1m" | "60" => 60,
        "5m" | "300" => 300,
        "15m" | "900" => 900,
        "30m" | "1800" => 1800,
        "1h" | "3600" => 3600,
        "4h" | "14400" => 14400,
        "1d" | "1D" | "86400" => 86400,
        other => other.parse::<u64>().ok().filter(|&x| x >= 60).unwrap_or(300),
    }
}

pub fn secs_to_interval(secs: u64) -> &'static str {
    match secs {
        60 => "1m",
        300 => "5m",
        900 => "15m",
        1800 => "30m",
        3600 => "1h",
        14400 => "4h",
        86400 => "1d",
        _ => "5m",
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn now_secs() -> u64 {
    now_ms() / 1000
}
