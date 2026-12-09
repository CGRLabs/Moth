//! Moth entry point. The first milestone exposes a headless download command
//! so the engine can be proven before any UI exists.

fn main() {
    println!("moth {}", env!("CARGO_PKG_VERSION"));
}
