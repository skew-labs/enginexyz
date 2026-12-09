//! Slim Solator Candle Proxy: forwards all candleSnapshot queries to the configured
//! external chart service (`CHART_NODE_URL`).

use crate::state::EngineState;
use crate::types::{HlCandle, now_ms};
use std::sync::Arc;

async fn fetch_from_chart_node(
    st: &EngineState,
    coin: &str,
    iv_secs: u64,
    start_ms: Option<u64>,
    end_ms: Option<u64>,
    mode: &str,
) -> Option<Vec<HlCandle>> {
    let base = std::env::var("CHART_NODE_URL").unwrap_or_else(|_| "http://127.0.0.1:19500".to_string());
    let key = std::env::var("CHART_AUTH_KEY").unwrap_or_default();
    let mut url = format!(
        "{}/v1/candles?coin={}&interval={}&mode={}&limit=1500&format=hl",
        base.trim_end_matches('/'),
        coin,
        iv_secs,
        mode
    );
    if let Some(s) = start_ms {
        url.push_str(&format!("&from={}", s / 1000));
    }
    if let Some(e) = end_ms {
        url.push_str(&format!("&to={}", e / 1000));
    }
    let mut req = st.http.get(&url).timeout(std::time::Duration::from_secs(4));
    if !key.is_empty() {
        req = req.header("X-Solator-Chart-Key", key);
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bars = resp.json::<Vec<HlCandle>>().await.ok()?;
    if bars.is_empty() { None } else { Some(bars) }
}

pub async fn get_candle_snapshot(
    st: &EngineState,
    coin: &str,
    iv_secs: u64,
    start_ms: Option<u64>,
    end_ms: Option<u64>,
) -> Vec<HlCandle> {
    get_candle_snapshot_mode(st, coin, iv_secs, start_ms, end_ms, None).await
}

pub async fn get_candle_snapshot_mode(
    st: &EngineState,
    coin: &str,
    iv_secs: u64,
    start_ms: Option<u64>,
    end_ms: Option<u64>,
    price_type: Option<&str>,
) -> Vec<HlCandle> {
    let Some(meta) = st.coin_meta.get(coin).map(|x| x.clone()) else {
        return Vec::new();
    };
    let is_phx = meta.exec_venue == "phoenix";
    let mode = match price_type
        .unwrap_or(if is_phx { "last" } else { "mark" })
        .to_ascii_lowercase()
        .as_str()
    {
        "mark" => "mark",
        "index" | "oracle" => "index",
        "last" | "trade" => "last",
        _ => if is_phx { "last" } else { "mark" },
    };
    fetch_from_chart_node(st, coin, iv_secs, start_ms, end_ms, mode)
        .await
        .unwrap_or_default()
}

#[allow(dead_code)]
pub async fn heal_candle_cache(
    _st: &EngineState,
    _coin_opt: Option<&str>,
    _iv_opt: Option<&str>,
    _all: bool,
) -> serde_json::Value {
    serde_json::json!({ "ok": true, "delegated": "external-chart-service", "at": now_ms() })
}

pub fn spawn_hl_candle_refresher(_st: Arc<EngineState>) {
    // Live candle aggregation & WS push are delegated to the external chart service.
}
