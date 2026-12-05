//! Local JSON-RPC front for devnet clients (MM, oracle keeper, probes). sendTransaction goes straight to the current and next
//! leaders over QUIC (TPU), so a send never waits on the public RPC's per-IP limit; every other method is forwarded to the
//! rate-gated proxy. Usage: tpu_relay [listen 127.0.0.1:8897] [upstream 127.0.0.1:8898] [ws wss://api.devnet.solana.com] [fanout slots 8]
//! The async TPU client runs on its own multi-threaded runtime: the QUIC connections and the leader schedule keep being driven
//! between sends (the blocking client only advanced them inside a send, so its leader list went stale and sends were lost).
//! fanout 8 slots = the current leader and the next one (4 slots each); at 200 ms slots that covers the next 1.6 s.
use std::{io::{BufRead, BufReader, Write}, net::{TcpListener, TcpStream}, sync::{atomic::{AtomicU64, Ordering::Relaxed}, Arc}, thread};
use base64::Engine;
use serde_json::{json, Value};
use solana_client::{nonblocking::{rpc_client::RpcClient, tpu_client::TpuClient}, tpu_client::TpuClientConfig};

type Sender = Arc<dyn Fn(Vec<u8>) -> bool + Send + Sync>;

fn main() -> anyhow::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    let arg = |i: usize, d: &str| a.get(i).cloned().unwrap_or_else(|| d.to_string());
    let (listen, up, ws) = (arg(1, "127.0.0.1:8897"), arg(2, "127.0.0.1:8898"), arg(3, "wss://api.devnet.solana.com"));
    let fanout: u64 = arg(4, "8").parse()?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build()?;
    let rpc = Arc::new(RpcClient::new(format!("http://{up}")));
    let tpu = Arc::new(rt.block_on(TpuClient::new("tpu_relay", rpc, &ws, TpuClientConfig { fanout_slots: fanout }))?);
    let (h, ok, bad) = (rt.handle().clone(), Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    let send: Sender = Arc::new(move |b| {
        let t = tpu.clone();
        let r = h.block_on(async move { t.try_send_wire_transaction(b).await });
        let n = if r.is_ok() { ok.fetch_add(1, Relaxed) + 1 } else { bad.fetch_add(1, Relaxed); ok.load(Relaxed) };
        if let Err(e) = &r { eprintln!("tpu_relay: send failed: {e}"); }
        if n % 200 == 1 && r.is_ok() { eprintln!("tpu_relay: sent {n}, failed {}", bad.load(Relaxed)); }
        r.is_ok()
    });
    eprintln!("tpu_relay: {listen} -> leaders (QUIC, fanout {fanout} slots), reads -> {up}");
    for s in TcpListener::bind(&listen)?.incoming() {
        let (s, send, up) = (s?, send.clone(), up.clone());
        thread::spawn(move || { if let Err(e) = serve(s, &send, &up) { eprintln!("tpu_relay: {e}"); } });
    }
    Ok(())
}

fn serve(mut s: TcpStream, send: &Sender, up: &str) -> anyhow::Result<()> {
    let body = read_http(&mut BufReader::new(s.try_clone()?))?;
    let v: Value = serde_json::from_slice(&body)?;
    let out = match (v["method"].as_str(), v["params"][0].as_str()) {
        (Some("sendTransaction"), Some(tx)) => {
            let raw = if v["params"][1]["encoding"] == "base64" { base64::engine::general_purpose::STANDARD.decode(tx)? } else { bs58::decode(tx).into_vec()? };
            // wire format: shortvec signature count (one byte below 128), then the signatures; the first is the id
            let sig = bs58::encode(raw.get(1..65).ok_or_else(|| anyhow::anyhow!("short tx"))?).into_string();
            if send(raw) { serde_json::to_vec(&json!({"jsonrpc": "2.0", "id": v["id"], "result": sig}))? } else { forward(up, &body)? }
        }
        _ => forward(up, &body)?,
    };
    write!(s, "HTTP/1.0 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n", out.len())?;
    s.write_all(&out)?;
    Ok(())
}

fn read_http(r: &mut impl BufRead) -> anyhow::Result<Vec<u8>> {
    let (mut len, mut line) = (0usize, String::new());
    loop {
        line.clear();
        if r.read_line(&mut line)? == 0 || line == "\r\n" { break; }
        if let Some(x) = line.to_ascii_lowercase().strip_prefix("content-length:") { len = x.trim().parse()?; }
    }
    let mut body = vec![0; len];
    r.read_exact(&mut body)?;
    Ok(body)
}

fn forward(up: &str, body: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut c = TcpStream::connect(up)?;
    write!(c, "POST / HTTP/1.0\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n", body.len())?;
    c.write_all(body)?;
    read_http(&mut BufReader::new(c))
}
