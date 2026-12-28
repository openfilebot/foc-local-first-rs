//! CLI & benchmark harness. Usage:
//!   foc-cli piece-cid <file>            compute PieceCIDv2 of a file
//!   foc-cli verify <cid> <file>         verify a file against a PieceCIDv2
//!   foc-cli probe <cid> [--chain calibration|mainnet]   list serving SPs (needs network)
//!   foc-cli fetch <cid> <out> [--url <sp-base>]...      download + verify a piece

use foc_cache::config::{Config, FocChain, PieceRef};
use foc_cache::FocCache;
use std::io::Read;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let code = rt.block_on(async { run(&args).await });
    std::process::exit(code);
}

async fn run(args: &[String]) -> i32 {
    match args.get(1).map(|s| s.as_str()) {
        Some("piece-cid") => {
            let Some(path) = args.get(2) else { return usage() };
            let data = match read_file(path) {
                Ok(d) => d,
                Err(e) => { eprintln!("{e}"); return 1; }
            };
            println!("{}", foc_core::piece_cid::compute_piece_cid_v2(&data));
            0
        }
        Some("verify") => {
            let (Some(cid), Some(path)) = (args.get(2), args.get(3)) else { return usage() };
            let data = match read_file(path) {
                Ok(d) => d,
                Err(e) => { eprintln!("{e}"); return 1; }
            };
            match foc_core::piece_cid::verify_bytes(cid, &data) {
                Ok(()) => { println!("OK"); 0 }
                Err(e) => { eprintln!("FAIL: {e}"); 1 }
            }
        }
        Some("probe") => {
            let Some(cid) = args.get(2) else { return usage() };
            let chain = parse_chain(args);
            let cfg = Config::default();
            let cache = match FocCache::new(cfg) {
                Ok(c) => c,
                Err(e) => { eprintln!("{e}"); return 1; }
            };
            let providers = cache.registry().find_providers(chain, cid, 50).await;
            for p in &providers {
                println!("{} {}", p.id, p.service_url);
            }
            eprintln!("{} serving provider(s)", providers.len());
            0
        }
        Some("fetch") => {
            let (Some(cid), Some(out)) = (args.get(2), args.get(3)) else { return usage() };
            let mut urls: Vec<String> = Vec::new();
            let mut i = 4;
            while i < args.len() {
                if args[i] == "--url" {
                    if let Some(u) = args.get(i + 1) { urls.push(u.clone()); }
                    i += 2;
                } else { i += 1; }
            }
            let dir = std::env::temp_dir().join("foc-cli-cache");
            let cfg = Config::desktop_or_mobile(dir);
            let cache = match FocCache::new(cfg) {
                Ok(c) => c,
                Err(e) => { eprintln!("{e}"); return 1; }
            };
            let pref = PieceRef::new(cid.clone(), 0, urls);
            match cache.get(&pref).await {
                Ok(bytes) => {
                    if let Err(e) = std::fs::write(out, &bytes) { eprintln!("{e}"); return 1; }
                    println!("wrote {} bytes to {out}", bytes.len());
                    0
                }
                Err(e) => { eprintln!("fetch failed: {e}"); 1 }
            }
        }
        Some("bench") => {
            // foc-cli bench --piece <cid> [--chain calibration|mainnet] [--urls a,b]
            //               [--max-providers N] [--size N] [--sha256 HEX] [--out PATH]
            let opt = |name: &str| -> Option<String> {
                args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
            };
            let Some(piece) = opt("--piece") else {
                eprintln!("bench requires --piece <cid>");
                return 2;
            };
            let mut params = foc_cache::bench::BenchParams {
                piece_cid: piece,
                chain: parse_chain(args),
                urls: opt("--urls")
                    .map(|s| s.split(',').map(|u| u.trim().to_string()).filter(|u| !u.is_empty()).collect())
                    .unwrap_or_default(),
                expected_bytes: opt("--size").and_then(|s| s.parse().ok()).unwrap_or(0),
                expected_sha256: opt("--sha256"),
                ..Default::default()
            };
            if let Some(n) = opt("--max-providers").and_then(|s| s.parse().ok()) {
                params.max_providers = n;
            }
            match foc_cache::bench::run_benchmark(&params).await {
                Ok(report) => {
                    let json = serde_json::to_string_pretty(&report).unwrap_or_default();
                    // serde_json via foc-cache re-export path: fall back to stdout
                    if let Some(out) = opt("--out") {
                        if let Err(e) = std::fs::write(&out, &json) {
                            eprintln!("{e}");
                            return 1;
                        }
                        eprintln!("wrote bench report to {out}");
                    } else {
                        println!("{json}");
                    }
                    0
                }
                Err(e) => {
                    eprintln!("bench failed: {e}");
                    1
                }
            }
        }
        _ => usage(),
    }
}

fn parse_chain(args: &[String]) -> FocChain {
    if args.iter().any(|a| a == "calibration") {
        FocChain::Calibration
    } else {
        FocChain::Mainnet
    }
}

fn read_file(path: &str) -> Result<Vec<u8>, String> {
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).map_err(|e| e.to_string())?;
    Ok(buf)
}

fn usage() -> i32 {
    eprintln!("usage: foc-cli <piece-cid|verify|probe|fetch|bench> ...");
    2
}
