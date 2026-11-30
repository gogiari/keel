use keel_js::{create_base_snapshot, extend_snapshot};
use std::path::PathBuf;
use std::time::Instant;

fn main() {
    let mut args = std::env::args().skip(1);
    let mut out_path: Option<PathBuf> = None;
    let mut vendor_path: Option<PathBuf> = None;
    let mut base_in_path: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--out" | "-o" => out_path = args.next().map(PathBuf::from),
            "--vendor" => vendor_path = args.next().map(PathBuf::from),
            "--base" => base_in_path = args.next().map(PathBuf::from),
            "--help" | "-h" => {
                eprintln!(
                    "Usage: keel_snapshot --out <snapshot.bin> [--vendor <vendor.js>] [--base <base.snapshot>]"
                );
                return;
            }
            other => {
                eprintln!("Unknown argument: {other}");
                std::process::exit(2);
            }
        }
    }

    let Some(out_path) = out_path else {
        eprintln!(
            "Missing --out <path>. Usage: keel_snapshot --out <snapshot.bin> [--vendor <vendor.js>]"
        );
        std::process::exit(2);
    };

    let t0 = Instant::now();
    let base_blob = match base_in_path {
        Some(ref p) => std::fs::read(p).unwrap_or_else(|e| {
            eprintln!("Failed to read base snapshot {}: {e}", p.display());
            std::process::exit(1);
        }),
        None => create_base_snapshot().unwrap_or_else(|e| {
            eprintln!("Failed to create base DOM snapshot: {e}");
            std::process::exit(1);
        }),
    };

    let final_blob = match vendor_path {
        Some(ref vp) => {
            let code = std::fs::read_to_string(vp).unwrap_or_else(|e| {
                eprintln!("Failed to read vendor script {}: {e}", vp.display());
                std::process::exit(1);
            });
            extend_snapshot(base_blob, &code, &vp.to_string_lossy()).unwrap_or_else(|e| {
                eprintln!("Failed to extend snapshot with {}: {e}", vp.display());
                std::process::exit(1);
            })
        }
        None => base_blob,
    };

    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    std::fs::write(&out_path, &final_blob).unwrap_or_else(|e| {
        eprintln!("Failed to write {}: {e}", out_path.display());
        std::process::exit(1);
    });

    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!(
        "[keel_snapshot] wrote {} ({:.1} KB) in {:.1} ms",
        out_path.display(),
        final_blob.len() as f64 / 1024.0,
        ms
    );
}
