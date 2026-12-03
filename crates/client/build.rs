// Inside the crate: cargo refuses to package a crate whose build script lies outside it, and
// release-plz packages every workspace crate to compare a release tag.
#[path = "../build_version.rs"]
mod build_version;

fn main() {
    build_version::install_version(env!("CARGO_PKG_VERSION").into());
}
