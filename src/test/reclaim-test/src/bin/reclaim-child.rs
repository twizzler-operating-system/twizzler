//! Touches `--mib` MiB of heap in 64 MiB chunks, frees and retakes half of it, and exits holding
//! the rest.

const CHUNK: usize = 64 << 20;

fn fill(i: usize) -> Vec<u8> {
    vec![(i as u8) | 1; CHUNK]
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mib: usize = args
        .iter()
        .position(|a| a == "--mib")
        .and_then(|i| args.get(i + 1)?.parse().ok())
        .unwrap_or(1024);
    let n = (mib << 20) / CHUNK;
    let mut chunks: Vec<Vec<u8>> = (0..n).map(fill).collect();
    for i in (0..n).step_by(2) {
        chunks[i] = Vec::new();
    }
    for i in (0..n).step_by(2) {
        chunks[i] = fill(i);
    }
    let sum: usize = chunks.iter().map(|c| c[c.len() - 1] as usize).sum();
    println!("reclaim-child: touched {} MiB ({sum})", n * CHUNK >> 20);
}
