//! The server binary: wires everything; `nephos serve` with NEPHOS_ROLE=all|api|worker.

fn main() {
    println!("nephos {}", env!("CARGO_PKG_VERSION"));
}
