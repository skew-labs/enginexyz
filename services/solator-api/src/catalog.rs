use crate::types::MarketMeta;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

fn is_tradfi_tab(tab: &str) -> bool {
    matches!(tab, "Stocks" | "Indices" | "Commodities" | "FX")
}

fn categorize(coin: &str, dex: &str) -> &'static str {
    if matches!(coin, "EUR" | "GBP" | "JPY" | "KRW" | "DXY" | "DXI") {
        return "FX";
    }
    if matches!(
        coin,
        "ALUMINIUM" | "BRENTOIL" | "CL" | "COPPER" | "CORN" | "GAS" | "GOLD" | "HO" | "NATGAS"
            | "OIL" | "PALLADIUM" | "PLATINUM" | "SILVER" | "SOY" | "USOIL" | "WHEAT" | "WTI"
            | "TTF" | "URANIUM"
    ) {
        return "Commodities";
    }
    if matches!(
        coin,
        "SP500" | "US30" | "US2K" | "TWI" | "US500" | "USA500" | "USA100" | "USTECH"
            | "SMALL2000" | "JP225" | "JPN225" | "KR200" | "NIFTY" | "IBOV" | "MAG7"
            | "SEMI" | "SEMIS" | "BIOTECH" | "DEFENSE" | "ENERGY" | "USENERGY"
            | "INFOTECH" | "NUCLEAR" | "ROBOT" | "GLDMINE" | "VIX" | "VOL" | "BVIV"
            | "10Y" | "2Y" | "30Y" | "USBOND" | "GOLDJM" | "SILVERJM"
    ) {
        return "Indices";
    }
    if dex.is_empty()
        || matches!(
            coin,
            "WIF" | "POPCAT" | "FARTCOIN" | "TRUMP" | "PENGU" | "PUMP" | "kBONK" | "BOME"
                | "MEW" | "MOODENG" | "PIPPIN" | "PNUT" | "USELESS" | "ACT" | "ALCH" | "AVAAI"
                | "BAN" | "CHILLGUY" | "GRIFFAIN" | "JELLYJELLY" | "MELANIA" | "ARC" | "GOAT"
                | "ZEREBRO" | "SWARMS"
        )
    {
        return "Crypto";
    }
    "Stocks"
}

pub fn default_phx_alias(base: &str) -> String {
    match base {
        "CL" => "WTIOIL".into(),
        "EUR" => "EURUSD".into(),
        "GBP" => "GBPUSD".into(),
        "JPY" => "USDJPY".into(),
        "SP500" => "SPY".into(),
        "SKHX" => "SKHY".into(),
        _ => base.to_string(),
    }
}

/// Loads TradFi market definitions from configured `MARKETS_JSON` and `STATE_JSON` manifests.
pub fn load_markets_from_disk(
    markets_json_path: &str,
    state_json_path: &str,
    phx_live_by_sym: &HashMap<String, Value>,
) -> Vec<MarketMeta> {
    let Ok(m_raw) = std::fs::read_to_string(markets_json_path) else {
        return Vec::new();
    };
    let Ok(rows) = serde_json::from_str::<Vec<Value>>(&m_raw) else {
        return Vec::new();
    };
    let Ok(st_raw) = std::fs::read_to_string(state_json_path) else {
        return Vec::new();
    };
    let Ok(st_val) = serde_json::from_str::<Value>(&st_raw) else {
        return Vec::new();
    };

    let mut by_name: HashMap<String, Value> = HashMap::new();
    for r in rows {
        if let Some(name) = r.get("name").and_then(|v| v.as_str()) {
            by_name.insert(name.to_string(), r);
        }
    }

    let excluded_down: HashSet<&str> = ["BIRD", "CRYPTO4", "XYZ100"].into_iter().collect();
    let Some(mkts_obj) = st_val.get("markets").and_then(|v| v.as_object()) else {
        return Vec::new();
    };

    let mut seen_names: HashSet<String> = HashSet::new();
    let mut seen_phx: HashSet<String> = HashSet::new();
    let mut items: Vec<(u64, MarketMeta)> = Vec::new();
    for (name, e) in mkts_obj {
        let done = e.get("done").and_then(|v| v.as_u64()).unwrap_or(0);
        if done == 0 {
            continue;
        }
        let Some(accs) = e.get("accounts") else {
            continue;
        };
        let market_pk = accs.get("market").and_then(|v| v.as_str()).unwrap_or("");
        if market_pk.is_empty() {
            continue;
        }
        let tk = e
            .get("ticker")
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| name.split(':').next_back().unwrap_or(name))
            .to_string();
        if excluded_down.contains(tk.as_str()) {
            continue;
        }

        let row = by_name
            .get(name)
            .or_else(|| by_name.get(&format!("xyz:{}", tk)))
            .or_else(|| by_name.get(&tk));

        let dex = row
            .and_then(|r| r.get("dex").and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_string();
        let tab = categorize(&tk, &dex).to_string();
        if !is_tradfi_tab(&tab) {
            continue;
        }

        let px_div = e
            .get("px_div")
            .and_then(|v| v.as_u64())
            .or_else(|| {
                row.and_then(|r| {
                    r.get("devnet")
                        .and_then(|d| d.get("px_div").and_then(|v| v.as_u64()))
                })
            })
            .unwrap_or(10_000);
        let imr_bps = e.get("imr_bps").and_then(|v| v.as_u64()).unwrap_or(1000);
        let max_lev = (((10_000.0 / (imr_bps.max(1) as f64)) + 0.005).floor() as u32).max(1);
        let dp = row
            .and_then(|r| r.get("pxDecimals").and_then(|v| v.as_u64()))
            .map(|x| x as u32)
            .unwrap_or_else(|| if px_div >= 10_000 { 2 } else { 5 });
        let sz_decimals = row
            .and_then(|r| r.get("szDecimals").and_then(|v| v.as_u64()))
            .map(|x| x as u32)
            .unwrap_or(0);
        let isolated = row
            .and_then(|r| r.get("isolatedOnly").and_then(|v| v.as_bool()))
            .unwrap_or(false);

        let phx_alias = default_phx_alias(&tk);
        let phx_row = phx_live_by_sym.get(&phx_alias.to_uppercase());

        let (exec_venue, phoenix_symbol, final_lev, final_dp, final_tick, final_sz_dec, taker_fee, maker_fee, logo) =
            if let Some(pr) = phx_row {
                let p_lev = pr
                    .get("maxLeverage")
                    .and_then(|v| v.as_u64())
                    .map(|x| x as u32)
                    .unwrap_or(max_lev);
                let p_dp = pr
                    .get("dp")
                    .and_then(|v| v.as_u64())
                    .map(|x| x as u32)
                    .unwrap_or(dp);
                let p_tick = pr
                    .get("tick")
                    .and_then(|v| v.as_f64())
                    .filter(|&x| x > 0.0)
                    .unwrap_or(px_div as f64 / 1e8);
                let p_sz = pr
                    .get("baseLotsDecimals")
                    .and_then(|v| v.as_u64())
                    .map(|x| x as u32)
                    .unwrap_or(sz_decimals);
                let tf = pr.get("takerFee").and_then(|v| v.as_f64());
                let mf = pr.get("makerFee").and_then(|v| v.as_f64());
                let lg = pr.get("logo").and_then(|v| v.as_str()).map(|s| s.to_string());
                (
                    "phoenix".to_string(),
                    Some(phx_alias),
                    p_lev,
                    p_dp,
                    p_tick,
                    p_sz,
                    tf,
                    mf,
                    lg,
                )
            } else {
                (
                    "solator".to_string(),
                    None,
                    max_lev,
                    dp,
                    px_div as f64 / 1e8,
                    sz_decimals,
                    Some(0.0005),
                    Some(0.0),
                    None,
                )
            };

        let idx = e.get("idx").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let seq = e.get("seq").and_then(|v| v.as_u64()).unwrap_or(idx as u64);

        seen_names.insert(tk.to_uppercase());
        if let Some(ref ps) = phoenix_symbol {
            seen_phx.insert(ps.to_uppercase());
        }

        items.push((
            seq,
            MarketMeta {
                name: tk.clone(),
                symbol: format!("{}-USDC", tk),
                sz_decimals: final_sz_dec,
                max_leverage: final_lev,
                only_isolated: if isolated { Some(true) } else { None },
                category: tab,
                dp: final_dp,
                tick_usd: final_tick,
                collateral_decimals: 6,
                exec_venue,
                phoenix_symbol,
                market_pubkey: market_pk.to_string(),
                oracle_pubkey: accs.get("agg").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                fast_pubkey: accs.get("fast").and_then(|v| v.as_str()).map(|s| s.to_string()),
                market_idx: idx,
                px_div,
                logo,
                market_ref: name.to_string(),
                taker_fee,
                maker_fee,
            },
        ));
    }

    let mut phx_keys: Vec<String> = phx_live_by_sym.keys().cloned().collect();
    phx_keys.sort();
    for (p_idx, sym_up) in phx_keys.into_iter().enumerate() {
        let Some(pr) = phx_live_by_sym.get(&sym_up) else {
            continue;
        };
        let cat = pr
            .get("category")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if !is_tradfi_tab(&cat) {
            continue;
        }
        if excluded_down.contains(sym_up.as_str())
            || seen_names.contains(&sym_up)
            || seen_phx.contains(&sym_up)
        {
            continue;
        }
        let sym = pr
            .get("symbol")
            .and_then(|v| v.as_str())
            .unwrap_or(&sym_up)
            .to_string();
        let row = by_name
            .get(&format!("xyz:{}", sym))
            .or_else(|| by_name.get(&sym));
        let p_lev = pr
            .get("maxLeverage")
            .and_then(|v| v.as_u64())
            .map(|x| x as u32)
            .or_else(|| row.and_then(|r| r.get("maxLeverage").and_then(|v| v.as_u64())).map(|x| x as u32))
            .unwrap_or(10);
        let p_dp = pr
            .get("dp")
            .and_then(|v| v.as_u64())
            .map(|x| x as u32)
            .or_else(|| row.and_then(|r| r.get("pxDecimals").and_then(|v| v.as_u64())).map(|x| x as u32))
            .unwrap_or(2);
        let p_tick = pr
            .get("tick")
            .and_then(|v| v.as_f64())
            .filter(|&x| x > 0.0)
            .unwrap_or_else(|| 10f64.powi(-(p_dp as i32)));
        let p_sz = pr
            .get("baseLotsDecimals")
            .and_then(|v| v.as_u64())
            .map(|x| x as u32)
            .or_else(|| row.and_then(|r| r.get("szDecimals").and_then(|v| v.as_u64())).map(|x| x as u32))
            .unwrap_or(2);
        let isolated = row
            .and_then(|r| r.get("isolatedOnly").and_then(|v| v.as_bool()))
            .unwrap_or(false);
        let tf = pr.get("takerFee").and_then(|v| v.as_f64());
        let mf = pr.get("makerFee").and_then(|v| v.as_f64());
        let lg = pr.get("logo").and_then(|v| v.as_str()).map(|s| s.to_string());

        items.push((
            10_000 + p_idx as u64,
            MarketMeta {
                name: sym.clone(),
                symbol: format!("{}-USDC", sym),
                sz_decimals: p_sz,
                max_leverage: p_lev,
                only_isolated: if isolated { Some(true) } else { None },
                category: cat,
                dp: p_dp,
                tick_usd: p_tick,
                collateral_decimals: 6,
                exec_venue: "phoenix".to_string(),
                phoenix_symbol: Some(sym.clone()),
                market_pubkey: String::new(),
                oracle_pubkey: String::new(),
                fast_pubkey: None,
                market_idx: 10_000 + p_idx,
                px_div: 10_000,
                logo: lg,
                market_ref: format!("xyz:{}", sym),
                taker_fee: tf,
                maker_fee: mf,
            },
        ));
    }

    items.sort_by_key(|(seq, _)| *seq);
    items.into_iter().map(|(_, m)| m).collect()
}
