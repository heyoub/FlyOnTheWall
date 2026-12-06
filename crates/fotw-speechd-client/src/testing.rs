//! Test support for crates that drive `fotw-speechd-fake` (feature `testing`).

use serde_json::Value;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// The path to `fotw-speechd-fake`, up to date with its source.
///
/// Tests in dependent crates build the fixture once per process and use the
/// reported executable path. The fixture runs as a separate process and only
/// shares the wire protocol, so it always builds with the `dev` profile.
///
/// With `FOTW_SPEECHD_FAKE_BIN` set, that prebuilt fake is used instead, made
/// absolute, without invoking a build. This also works for test archives run
/// without the source checkout. On Windows it must name the `.exe`. Whoever
/// sets it is responsible for the fake matching the tests.
///
/// # Panics
/// If `FOTW_SPEECHD_FAKE_BIN` names no file (or, on Windows, no `.exe`), or
/// if the build fails or does not report an existing fixture executable.
pub fn fake_helper() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        if let Some(prebuilt) = std::env::var_os("FOTW_SPEECHD_FAKE_BIN") {
            return prebuilt_fake(prebuilt, cfg!(windows));
        }
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let output = Command::new(cargo)
            .args([
                "build",
                "--quiet",
                "--profile",
                "dev",
                "--message-format=json-render-diagnostics",
                "-p",
                "fotw-speechd-client",
                "--bin",
                "fotw-speechd-fake",
            ])
            .stderr(Stdio::inherit())
            .output()
            .unwrap_or_else(|error| panic!("could not start the fixture build: {error}"));
        assert!(
            output.status.success(),
            "could not build fotw-speechd-fake: {}",
            output.status
        );
        let Some(path) = reported_fixture(&output.stdout, env!("FOTW_SPEECHD_BUILD_TARGET")) else {
            panic!("build did not report a fotw-speechd-fake executable");
        };
        assert!(path.is_file(), "no fake helper at {}", path.display());
        path
    })
    .clone()
}

/// The fixture executable in cargo's JSON build messages.
///
/// When cargo is configured to build several targets, it reports one fixture
/// per target, and the test binary can only run the one built for its own
/// target.
fn reported_fixture(stdout: &[u8], target: &str) -> Option<PathBuf> {
    let fixtures: Vec<PathBuf> = stdout
        .split(|&byte| byte == b'\n')
        .filter_map(|line| {
            let message = serde_json::from_slice::<Value>(line).ok()?;
            if message.get("reason")?.as_str()? == "compiler-artifact"
                && message.pointer("/target/name")?.as_str()? == "fotw-speechd-fake"
                && message.pointer("/target/kind/0")?.as_str()? == "bin"
            {
                return message.get("executable")?.as_str().map(PathBuf::from);
            }
            None
        })
        .collect();
    if let [only] = fixtures.as_slice() {
        return Some(only.clone());
    }
    // Cargo puts each explicitly requested target's output under a directory
    // named for its target triple.
    fixtures
        .into_iter()
        .find(|path| path.components().any(|part| part.as_os_str() == target))
}

/// The `FOTW_SPEECHD_FAKE_BIN` override, checked to be the file that will run.
fn prebuilt_fake(prebuilt: std::ffi::OsString, windows: bool) -> PathBuf {
    // Absolute, so a bare name is not looked up on PATH when spawned.
    let path = std::path::absolute(PathBuf::from(prebuilt))
        .expect("FOTW_SPEECHD_FAKE_BIN as an absolute path");
    // Windows runs `<path>.exe` in place of an extensionless path when that
    // exists, so the file checked below would not be the one spawned.
    assert!(
        !windows
            || path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("exe")),
        "FOTW_SPEECHD_FAKE_BIN must name an .exe on Windows: {}",
        path.display()
    );
    assert!(
        path.is_file(),
        "FOTW_SPEECHD_FAKE_BIN names no file: {}",
        path.display()
    );
    path
}

#[cfg(test)]
mod tests {
    use super::{prebuilt_fake, reported_fixture};
    use std::path::{Path, PathBuf};

    /// A fresh directory per test, removed when the test ends.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(test: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("fotw-prebuilt-fake-{}-{test}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self, name: &str) -> PathBuf {
            let file = self.0.join(name);
            std::fs::write(&file, b"").unwrap();
            file
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    #[should_panic(expected = "must name an .exe")]
    fn on_windows_a_prebuilt_fake_without_exe_is_refused() {
        // Were `fotw-speechd-fake.exe` beside it, Windows would run that.
        let scratch = Scratch::new("without-exe");
        prebuilt_fake(scratch.file("fotw-speechd-fake").into(), true);
    }

    #[test]
    fn on_windows_a_prebuilt_fake_exe_is_used_as_named() {
        let scratch = Scratch::new("exe");
        let file = scratch.file("Fotw-Speechd-Fake.EXE");
        assert_eq!(prebuilt_fake(file.clone().into(), true), file);
    }

    #[test]
    fn elsewhere_an_extensionless_prebuilt_fake_is_used_as_named() {
        let scratch = Scratch::new("extensionless");
        let file = scratch.file("fotw-speechd-fake");
        assert_eq!(prebuilt_fake(file.clone().into(), false), file);
    }

    #[test]
    #[should_panic(expected = "names no file")]
    fn a_missing_prebuilt_fake_is_refused() {
        let scratch = Scratch::new("missing");
        prebuilt_fake(scratch.path().join("fotw-speechd-fake.exe").into(), true);
    }

    fn artifact(executable: &str) -> String {
        serde_json::json!({
            "reason": "compiler-artifact",
            "target": { "name": "fotw-speechd-fake", "kind": ["bin"] },
            "executable": executable,
        })
        .to_string()
    }

    #[test]
    fn the_fixture_built_for_this_target_is_chosen_when_cargo_builds_several() {
        let stdout = [
            artifact("/t/aarch64-pc-windows-msvc/debug/fotw-speechd-fake.exe"),
            artifact("/t/x86_64-pc-windows-msvc/debug/fotw-speechd-fake.exe"),
        ]
        .join("\n");
        assert_eq!(
            reported_fixture(stdout.as_bytes(), "x86_64-pc-windows-msvc"),
            Some(PathBuf::from(
                "/t/x86_64-pc-windows-msvc/debug/fotw-speechd-fake.exe"
            ))
        );
    }

    #[test]
    fn a_single_reported_fixture_is_used_without_a_target_directory() {
        let stdout = format!(
            "{}\n{}",
            serde_json::json!({ "reason": "build-finished", "success": true }),
            artifact("/t/debug/fotw-speechd-fake")
        );
        assert_eq!(
            reported_fixture(stdout.as_bytes(), "x86_64-unknown-linux-gnu"),
            Some(PathBuf::from("/t/debug/fotw-speechd-fake"))
        );
    }
}
