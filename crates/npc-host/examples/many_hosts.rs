//! Quanto custa hospedar vários servidores no mesmo PC: liga N hosts (numa pasta temporária)
//! e conecta o dono em cada um, como o app faz. Depois fica parado para medir a memória.
//! `cargo run --release -p npc-host --example many_hosts -- 10`

use std::time::{Duration, Instant};

use npc_common::Identity;
use npc_common::client::Session;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let n: usize = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(5);
    let tmp = tempfile::tempdir()?;
    let owner = Identity::generate();
    let mut hosts = vec![];
    let mut sessions = vec![];
    let t = Instant::now();
    for i in 0..n {
        let dir = tmp.path().join(format!("h{i}"));
        npc_host::init(&dir, &format!("Servidor {i}"), "", &owner.public_key()).await?;
        let started = Instant::now();
        let r = npc_host::start_on_free_port(&dir, 0).await?;
        let start_ms = started.elapsed().as_millis();
        let invite = npc_host::invite("127.0.0.1", r.local_addr.port(), "", r.fingerprint);
        sessions.push(Session::connect(&invite, &owner, "Dono").await?);
        println!("servidor {i}: porta {} (ligou em {start_ms} ms)", r.local_addr.port());
        hosts.push(r);
    }
    println!("{n} servidores ligados e conectados em {:?}; pid {}", t.elapsed(), std::process::id());
    println!("PRONTO");
    tokio::time::sleep(Duration::from_secs(20)).await;
    drop(sessions);
    for h in hosts {
        h.shutdown().await;
    }
    Ok(())
}
