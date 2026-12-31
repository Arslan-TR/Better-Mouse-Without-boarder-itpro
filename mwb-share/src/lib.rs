//! Clipboard and file sharing side channel.
//!
//! Input events keep using lan-mouse's DTLS/UDP channel. Everything bulky
//! (text, images, files) goes over a separate TCP connection secured with
//! mutual TLS that is pinned to the same certificate fingerprints lan-mouse
//! already authorizes. One connection carries one message.

pub mod board;
pub mod engine;
pub mod paths;
pub mod receive;
pub mod send;
pub mod server;
pub mod tls;
pub mod wire;

pub use engine::{Engine, Peer, Settings, Transfer, TransferState, Update};
pub use receive::ShareEvent;
pub use send::Sender;
pub use server::ShareServer;
pub use tls::{Authorize, Identity};

#[cfg(test)]
mod tests;
