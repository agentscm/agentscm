#[path = "crates/build_version.rs"]
mod build_version;

fn main() {
    build_version::install_version(env!("CARGO_PKG_VERSION").into());
}
