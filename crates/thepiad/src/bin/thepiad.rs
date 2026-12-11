//! `thepiad`: the Thepia communications-hub daemon entry point (WORK-0047).
//!
//! The daemon's entire `main` lives in the library ([`thepiad::run`]) so `the`'s bin and the host
//! overlay (the `cli` binary) build the **same** daemon rather than forking its `main` (WORK-0046 thin
//! crate; WORK-0094 "cli ships thepiad"). This bin is deliberately a one-line delegation.

fn main() {
    thepiad::run();
}
