//! Utiliser le moteur de pannes de Virtum depuis un programme Rust.
//!
//! Ajoute 200 ms de latence à une VM pendant qu'on mesure le temps d'un `ping` lancé
//! dedans, puis lève la panne. La VM doit tourner (`virtum run`, `virtum up`).
//!
//!     cargo run --example chaos_api -- <vm> <ip à joindre>
//!     cargo run --example chaos_api -- web 10.42.0.20

use anyhow::{bail, Result};
use virtum::chaos::{self, fault, Scope};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [vm, peer] = args.as_slice() else {
        bail!("usage: chaos_api <vm> <ip>");
    };
    let target = chaos::resolve(vm).await?;
    let ping = ["ping", "-c", "3", "-q", peer.as_str()];

    let before = chaos::exec(&target, &ping, None).await?;
    println!("before:\n{}", before.stdout.trim());

    let applied = chaos::apply(&target, fault::latency("200ms", None, vec![])?).await?;
    println!("applied {} ({})", applied.id, applied.fault.kind());

    let report = chaos::status(&Scope::Targets(vec![(target.clone(), None)])).await?;
    for f in &report.faults {
        println!("  {} {} {:?}", f.id(), f.stored.fault.kind(), f.presence);
    }
    let during = chaos::exec(&target, &ping, None).await;

    // Toujours lever, même si la mesure a échoué.
    let lifted = chaos::lift(&[applied]).await?;
    println!("lifted {} fault(s)", lifted.healed.len());

    println!("during:\n{}", during?.stdout.trim());
    Ok(())
}
