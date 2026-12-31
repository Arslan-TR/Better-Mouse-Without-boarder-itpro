//! Send files to a running instance:
//! `cargo run -p mwb-share --example send -- <own pem> <addr:port> <peer fingerprint> <path>...`

use mwb_share::{Identity, Sender};
use std::sync::Arc;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [pem, addr, peer, paths @ ..] = args.as_slice() else {
        return Err("usage: send <own pem> <addr:port> <peer fingerprint> <path>...".into());
    };
    let identity = Identity::from_pem(&std::fs::read_to_string(pem)?)?;
    let trusted = peer.clone();
    let sender = Sender::new(&identity, Arc::new(move |fp: &str| fp == trusted))?;
    let paths = paths.iter().map(Into::into).collect();
    sender
        .send_files(addr.parse()?, Some(peer), paths, true, |_, _, _| {})
        .await?;
    println!("sent");
    Ok(())
}
