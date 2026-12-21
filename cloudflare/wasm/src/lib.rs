//! `tern-wasm` — pure-Rust WebAssembly engine for the browser edition of tern.
//!
//! All workspace, tool execution, provider request building, SSE stream
//! parsing, checkpointing, ZIP export, and session persistence logic runs
//! entirely in pure Rust with zero OS or async-runtime dependencies so it
//! compiles cleanly to `wasm32-unknown-unknown`.

#![forbid(unsafe_code)]

pub mod agent;
pub mod protocol;
pub mod theme;
pub mod tools;
pub mod vfs;

#[cfg(target_arch = "wasm32")]
pub mod wasm;

pub use agent::TernEngine;
