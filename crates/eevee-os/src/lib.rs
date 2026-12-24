//! The operating-system plumbing eevee's crates and the products share: starting child processes
//! under one lock ([`spawn`]), running one with a time limit and stopping it with everything it
//! started ([`process`]), stopping on a signal ([`signals`]), the lock one running copy of a
//! program holds ([`run_lock`]), writing a file whole ([`fs`]), changing a settings file while
//! keeping what a person wrote in it ([`settings`]), finding a program's state and cache folders
//! ([`dirs`]), and telling that an agent started this process ([`agent`]). It depends on no other
//! eevee crate, so every one of them, and every product, can use it.

pub mod agent;
pub mod dirs;
pub mod fs;
pub mod process;
pub mod run_lock;
pub mod settings;
pub mod signals;
pub mod spawn;
