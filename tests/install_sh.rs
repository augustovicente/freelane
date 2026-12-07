//! The root `install.sh` against a fake release directory: no network.

use std::path::{Path, PathBuf};
use std::process::Command;

fn target_triple() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("linux", "aarch64") => "aarch64-unknown-linux-gnu",
        ("linux", "x86_64") => "x86_64-unknown-linux-gnu",
        other => panic!("install_sh test does not know {other:?}"),
    }
}

fn workspace() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn temp_dir(tag: &str) -> PathBuf {
    let directory = workspace()
        .join("target")
        .join("test-tmp")
        .join(format!("install-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).expect("temp dir");
    directory
}

fn sha256(path: &Path) -> String {
    for command in ["sha256sum", "shasum"] {
        let mut process = Command::new(command);
        if command == "shasum" {
            process.arg("-a").arg("256");
        }
        if let Ok(output) = process.arg(path).output() {
            if output.status.success() {
                return String::from_utf8_lossy(&output.stdout)
                    .split_whitespace()
                    .next()
                    .expect("hash")
                    .to_owned();
            }
        }
    }
    panic!("no sha256 tool available");
}

#[test]
fn installs_a_checksummed_fake_release_and_refuses_unknown_platforms() {
    let root = temp_dir("release");
    let release = root.join("release");
    let package = root.join("package");
    let install_dir = root.join("bin");
    std::fs::create_dir_all(&release).expect("release");
    std::fs::create_dir_all(package.join("lanemux")).expect("package");
    std::fs::create_dir_all(&install_dir).expect("install");
    std::fs::copy(
        env!("CARGO_BIN_EXE_lanemux"),
        package.join("lanemux").join("lanemux"),
    )
    .expect("copy binary");
    #[cfg(target_os = "macos")]
    {
        std::fs::write(
            package.join("lanemux").join("lanemux-apple"),
            "#!/bin/sh\nexit 0\n",
        )
        .expect("helper binary");
    }

    let archive = release.join(format!("lanemux-{}.tar.xz", target_triple()));
    let tar = Command::new("tar")
        .arg("-cJf")
        .arg(&archive)
        .arg("-C")
        .arg(&package)
        .arg("lanemux")
        .status()
        .expect("tar");
    assert!(tar.success(), "tar failed");
    let checksum = format!(
        "{}  {}\n",
        sha256(&archive),
        archive.file_name().unwrap().to_string_lossy()
    );
    std::fs::write(
        release.join(format!("lanemux-{}.tar.xz.sha256", target_triple())),
        checksum,
    )
    .expect("checksum");

    let output = Command::new("sh")
        .arg(workspace().join("install.sh"))
        .env("LANEMUX_RELEASE_BASE", &release)
        .env("LANEMUX_VERSION", "v0.1.0")
        .env("LANEMUX_INSTALL_DIR", &install_dir)
        .output()
        .expect("run install.sh");
    assert!(
        output.status.success(),
        "install failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(install_dir.join("lanemux").is_file());
    #[cfg(target_os = "macos")]
    assert!(install_dir.join("lanemux-apple").is_file());
    let version = Command::new(install_dir.join("lanemux"))
        .arg("--version")
        .output()
        .expect("installed binary");
    assert!(version.status.success());
    assert!(String::from_utf8_lossy(&version.stdout).contains("lanemux"));

    let unknown = Command::new("sh")
        .arg(workspace().join("install.sh"))
        .env("LANEMUX_OS", "Plan9")
        .env("LANEMUX_ARCH", "arm64")
        .output()
        .expect("unknown platform");
    assert!(!unknown.status.success());
    assert!(
        String::from_utf8_lossy(&unknown.stderr).contains("unsupported platform"),
        "{}",
        String::from_utf8_lossy(&unknown.stderr)
    );
}
