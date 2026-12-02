//! Código compartilhado entre o cliente (`npc-client`) e o servidor (`npc-host`).

pub mod client;
pub mod identity;
pub mod net;
pub mod protocol;

pub use identity::{Identity, PublicKey};
pub use net::Invite;
