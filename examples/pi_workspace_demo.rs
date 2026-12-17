//! Build a pi role directory from an OpenClaw four-file workspace and print the resulting tree.
//!
//! Usage:
//!   cargo run --example pi_workspace_demo -- <workspaces_dir> <agent> <pi_root>

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process;

use digital_avatar_rust::claw::pi_workspace;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.len() != 3 {
        eprintln!("Usage: pi_workspace_demo <workspaces_dir> <agent> <pi_root>");
        process::exit(2);
    }
    let workspaces = PathBuf::from(&args[0]);
    let agent = &args[1];
    let pi_root = PathBuf::from(&args[2]);

    let target = match pi_workspace::build(&workspaces, agent, &pi_root) {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("pi_workspace::build failed: {err}");
            process::exit(1);
        }
    };

    println!("{}", target.display());
    let mut entries: Vec<_> = fs::read_dir(&target)
        .expect("read target dir")
        .map(|e| e.expect("entry"))
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        let meta = entry.metadata().expect("metadata");
        if meta.is_dir() {
            println!("{name}/");
        } else {
            println!("{name}  ({} bytes)", meta.len());
        }
    }
}
