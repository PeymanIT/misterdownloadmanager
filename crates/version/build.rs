fn main() {
    let version = std::env::var("CARGO_PKG_VERSION").expect("Cargo package version");
    let display = match version.split_once("+fork.") {
        Some((base, revision)) => format!("{base}.{revision}"),
        None => version,
    };
    println!("cargo:rustc-env=MDM_DISPLAY_VERSION={display}");
}
