// Self-healing liveness supervisor for enginexyz runtime daemons.
// Detects silent stalls (stale oracle outputs, unpriced markets, frozen quote ladders,
// unresponsive HTTP/RPC sockets) in addition to hard process exits.
// Zero external dependencies; std-only.

use std::collections::HashMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DEFAULT_INTERVAL_S: u64 = 15;
const DEFAULT_STRIKES: u32 = 2;
const BASE_COOLDOWN_S: u64 = 45;
const MAX_COOLDOWN_S: u64 = 300;
const HEALTHY_RESET_S: u64 = 600;
const MAX_RESTARTS_PER_HOUR: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    None,
    Cooldown(u64),
    CircuitOpen,
    Restart,
}

#[derive(Debug, Clone)]
pub struct UnitState {
    pub strikes: u32,
    pub cooldown_s: u64,
    pub last_restart: u64,
    pub healthy_since: u64,
    pub total_restarts: u64,
    pub restarts_1h: Vec<u64>,
}

impl UnitState {
    pub fn new(now: u64) -> Self {
        Self {
            strikes: 0,
            cooldown_s: BASE_COOLDOWN_S,
            last_restart: 0,
            healthy_since: now,
            total_restarts: 0,
            restarts_1h: Vec::new(),
        }
    }

    pub fn evaluate(&mut self, ok: bool, now: u64, strikes_limit: u32) -> Action {
        self.restarts_1h.retain(|&t| now.saturating_sub(t) < 3600);
        if ok {
            self.strikes = 0;
            if now.saturating_sub(self.healthy_since) >= HEALTHY_RESET_S {
                self.cooldown_s = BASE_COOLDOWN_S;
            }
            return Action::None;
        }

        self.strikes += 1;
        self.healthy_since = now;
        if self.strikes < strikes_limit {
            return Action::None;
        }
        if self.restarts_1h.len() >= MAX_RESTARTS_PER_HOUR {
            return Action::CircuitOpen;
        }
        let elapsed = now.saturating_sub(self.last_restart);
        if self.last_restart > 0 && elapsed < self.cooldown_s {
            return Action::Cooldown(self.cooldown_s - elapsed);
        }

        self.last_restart = now;
        self.restarts_1h.push(now);
        self.total_restarts += 1;
        self.strikes = 0;
        self.cooldown_s = (self.cooldown_s * 2).min(MAX_COOLDOWN_S);
        Action::Restart
    }
}

fn now_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn unit_active(unit: &str) -> bool {
    Command::new("systemctl")
        .args(["is-active", "--quiet", unit])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn restart_unit(unit: &str) -> bool {
    Command::new("systemctl")
        .args(["restart", unit])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn tcp_alive(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_secs(2)).is_ok()
}

fn http_get_body(port: u16, path: &str) -> Result<String, &'static str> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).map_err(|_| "connect")?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\nUser-Agent: enginexyz-wd\r\n\r\n",
        path, port
    );
    s.write_all(req.as_bytes()).map_err(|_| "write")?;
    let mut buf = Vec::with_capacity(4096);
    let _ = s.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    if !text.starts_with("HTTP/1.1 200") && !text.starts_with("HTTP/1.0 200") {
        return Err("non_200");
    }
    Ok(text.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("").to_owned())
}

fn file_fresh(path: &str, max_age_s: u64) -> Result<u64, &'static str> {
    let md = fs::metadata(Path::new(path)).map_err(|_| "missing")?;
    let mt = md.modified().map_err(|_| "mtime")?;
    let age = SystemTime::now().duration_since(mt).map(|d| d.as_secs()).unwrap_or(0);
    if age > max_age_s {
        return Err("stale");
    }
    Ok(age)
}

struct Target {
    unit: &'static str,
    probe: fn() -> (bool, String),
}

fn probe_oracle() -> (bool, String) {
    if !unit_active("everytick-oracle-dry.service") {
        return (false, "inactive".into());
    }
    match http_get_body(8787, "/prices") {
        Ok(b) if b.len() > 2048 => (true, format!("ok bytes={}", b.len())),
        Ok(_) => (false, "empty_prices".into()),
        Err(e) => (false, format!("http_{e}")),
    }
}

fn probe_keeper() -> (bool, String) {
    if !unit_active("et-live-keeper.service") {
        return (false, "inactive".into());
    }
    match (
        file_fresh("/run/etpx/tradfi_composite.json", 25),
        file_fresh("/run/etpx/et_fair.json", 30),
    ) {
        (Ok(a), Ok(b)) => (true, format!("ok comp={a}s fair={b}s")),
        (Err(e), _) => (false, format!("composite_{e}")),
        (_, Err(e)) => (false, format!("fair_{e}")),
    }
}

fn probe_hlmm() -> (bool, String) {
    if !unit_active("et-hlmm.service") {
        return (false, "inactive".into());
    }
    match file_fresh("/run/etpx/hl_mids.json", 35) {
        Ok(a) => (true, format!("ok mids={a}s")),
        Err(e) => (false, format!("mids_{e}")),
    }
}

fn probe_txsend() -> (bool, String) {
    if !unit_active("et-txsend2.service") {
        return (false, "inactive".into());
    }
    if tcp_alive(8897) {
        (true, "ok :8897".into())
    } else {
        (false, "port_8897_closed".into())
    }
}

fn probe_rpc_proxy() -> (bool, String) {
    if !unit_active("et-rpc-proxy.service") {
        return (false, "inactive".into());
    }
    if tcp_alive(8898) {
        (true, "ok :8898".into())
    } else {
        (false, "port_8898_closed".into())
    }
}

fn probe_chart_bridge() -> (bool, String) {
    if !unit_active("solator-chart-bridge.service") {
        return (false, "inactive".into());
    }
    match http_get_body(19991, "/health") {
        Ok(b) if b.contains("\"ok\":true") => (true, "ok :19991".into()),
        Ok(_) => (false, "unhealthy".into()),
        Err(e) => (false, format!("http_{e}")),
    }
}

fn probe_ui() -> (bool, String) {
    if !unit_active("solator-ui.service") {
        return (false, "inactive".into());
    }
    match http_get_body(3200, "/api/phoenix/send?stats=1") {
        Ok(_) => (true, "ok :3200".into()),
        Err(e) => (false, format!("http_{e}")),
    }
}

fn append_log(log_path: &str, line: &str) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_path) {
        let _ = writeln!(f, "{line}");
    }
    println!("{line}");
}

fn main() {
    let interval_s: u64 = env::var("WATCHDOG_INTERVAL_S")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_INTERVAL_S);
    let strikes_limit: u32 = env::var("WATCHDOG_STRIKES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_STRIKES);
    let role = env::var("WATCHDOG_ROLE").unwrap_or_else(|_| "full".into());
    let log_path = env::var("WATCHDOG_LOG_PATH").unwrap_or_else(|_| "/var/log/enginexyz-watchdog.jsonl".into());

    let targets: Vec<Target> = if role == "edge-ui" {
        vec![Target { unit: "solator-ui.service", probe: probe_ui }]
    } else {
        vec![
            Target { unit: "everytick-oracle-dry.service", probe: probe_oracle },
            Target { unit: "et-live-keeper.service", probe: probe_keeper },
            Target { unit: "et-hlmm.service", probe: probe_hlmm },
            Target { unit: "et-txsend2.service", probe: probe_txsend },
            Target { unit: "et-rpc-proxy.service", probe: probe_rpc_proxy },
            Target { unit: "solator-chart-bridge.service", probe: probe_chart_bridge },
            Target { unit: "solator-ui.service", probe: probe_ui },
        ]
    };

    let mut states: HashMap<&'static str, UnitState> = HashMap::new();
    append_log(&log_path, &format!("{{\"ts\":{},\"event\":\"start\",\"role\":\"{role}\",\"targets\":{}}}", now_s(), targets.len()));

    loop {
        let ts = now_s();
        for t in &targets {
            let st = states.entry(t.unit).or_insert_with(|| UnitState::new(ts));
            let (ok, detail) = (t.probe)();
            match st.evaluate(ok, ts, strikes_limit) {
                Action::Restart => {
                    let restarted = restart_unit(t.unit);
                    append_log(
                        &log_path,
                        &format!(
                            "{{\"ts\":{ts},\"event\":\"auto_restart\",\"unit\":\"{}\",\"reason\":\"{detail}\",\"ok\":{restarted},\"next_cooldown_s\":{}}}",
                            t.unit, st.cooldown_s
                        ),
                    );
                }
                Action::CircuitOpen => {
                    append_log(
                        &log_path,
                        &format!("{{\"ts\":{ts},\"event\":\"circuit_open\",\"unit\":\"{}\",\"reason\":\"{detail}\"}}", t.unit),
                    );
                }
                Action::None | Action::Cooldown(_) => {}
            }
        }
        thread::sleep(Duration::from_secs(interval_s));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hysteresis_requires_two_strikes_then_backs_off() {
        let mut st = UnitState::new(1000);
        assert_eq!(st.evaluate(false, 1015, 2), Action::None);
        assert_eq!(st.evaluate(false, 1030, 2), Action::Restart);
        assert_eq!(st.cooldown_s, BASE_COOLDOWN_S * 2);
        // Immediate repeated failure hits cooldown rather than flapping
        assert_eq!(st.evaluate(false, 1045, 2), Action::None);
        assert_eq!(st.evaluate(false, 1060, 2), Action::Cooldown(60));
        // After cooldown elapses, restart fires again and doubles cooldown
        assert_eq!(st.evaluate(false, 1130, 2), Action::Restart);
        assert_eq!(st.cooldown_s, BASE_COOLDOWN_S * 4);
    }

    #[test]
    fn healthy_window_resets_cooldown_and_strikes() {
        let mut st = UnitState::new(1000);
        assert_eq!(st.evaluate(false, 1010, 2), Action::None);
        assert_eq!(st.evaluate(false, 1020, 2), Action::Restart);
        assert!(st.cooldown_s > BASE_COOLDOWN_S);
        assert_eq!(st.evaluate(true, 1050, 2), Action::None);
        assert_eq!(st.strikes, 0);
        assert_eq!(st.evaluate(true, 1050 + HEALTHY_RESET_S, 2), Action::None);
        assert_eq!(st.cooldown_s, BASE_COOLDOWN_S);
    }

    #[test]
    fn hourly_circuit_breaker_trips_at_cap() {
        let mut st = UnitState::new(10_000);
        let mut t = 10_000;
        for _ in 0..MAX_RESTARTS_PER_HOUR {
            assert_eq!(st.evaluate(false, t, 1), Action::Restart);
            t += MAX_COOLDOWN_S + 1;
        }
        assert_eq!(st.evaluate(false, t, 1), Action::CircuitOpen);
    }
}
