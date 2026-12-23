//! Regenerate or verify Xolotl's generated user reference pages, published
//! definition copies, and downloadable examples.
//!
//! Run through `scripts/docs-gen.sh` (write) or `scripts/docs-gen.sh --check`.

#[path = "../tests/common/docs_gen.rs"]
mod docs_gen;

use std::path::Path;

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--check") => {
            let problems = docs_gen::check_all(root);
            if !problems.is_empty() {
                for p in &problems {
                    eprintln!("drift: {p}");
                }
                std::process::exit(1);
            }
            println!("generated docs and definitions are up to date");
        }
        Some("--write") | None => {
            docs_gen::write_all(root);
            println!("regenerated docs, definitions, and examples");
        }
        Some(other) => {
            eprintln!("usage: gen_docs [--write|--check] (unknown arg: {other})");
            std::process::exit(2);
        }
    }
}
