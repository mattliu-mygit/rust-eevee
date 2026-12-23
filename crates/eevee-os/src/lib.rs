//! The operating-system plumbing eevee's crates and the products share: starting child processes
//! under one lock ([`spawn`]), running one with a time limit and stopping it with everything it
//! started ([`process`]), writing a file whole ([`fs`]), and finding a program's state folder
//! ([`dirs`]). It depends on no other eevee crate, so every one of them, and every product, can
//! use it.

pub mod dirs;
pub mod fs;
pub mod process;
pub mod spawn;
