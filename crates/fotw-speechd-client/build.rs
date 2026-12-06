//! Records the target this crate is built for, so the fixture lookup in
//! `testing` can pick the fake helper built for that same target.

fn main() {
    let target = std::env::var("TARGET").expect("cargo sets TARGET for build scripts");
    println!("cargo:rustc-env=FOTW_SPEECHD_BUILD_TARGET={target}");
}
