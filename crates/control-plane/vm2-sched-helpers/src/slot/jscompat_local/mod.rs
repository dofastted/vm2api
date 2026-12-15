//! JavaScript-semantics helpers local to this crate (`JSON.stringify` /
//! `JSON.parse` byte compatibility, `Number#toString`, `path.posix`,
//! `Date#toISOString`). Per the architecture design (§3.1, §7.2) these move
//! into the shared `vm2-jscompat` crate when the branches are merged; keep this
//! module free of slot-specific logic so the move is mechanical.

pub mod json;
pub mod path;
pub mod time;
