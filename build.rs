use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let so = out.join("libhandoff_shim.so");
    let cc = env::var("CC").unwrap_or_else(|_| "cc".to_string());
    let status = Command::new(&cc)
        .args(["-shared", "-fPIC", "-O2", "-Wall", "-Wextra", "-o"])
        .arg(&so)
        .arg("shim/handoff_shim.c")
        .arg("-ldl")
        .status()
        .expect("failed to run C compiler");
    if !status.success() {
        panic!("building shim failed");
    }
    println!("cargo:rerun-if-changed=shim/handoff_shim.c");
    println!("cargo:rerun-if-env-changed=CC");
}
