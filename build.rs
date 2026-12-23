use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::process::Command;

const NET_NAME: &str = "blaze.nnue";
const NET_URL: &str = "https://huggingface.co/datasets/ShamSujith/blaze_nnue/resolve/main/blaze_(768x16b)x1024x8b.nnue";
const NET_SHA256: &str = "ad6bb8e4bacdbbe81d2c70436ab4f1ae8a84cb7370fc72fd2166d5b6375be472";

/// Opens the terminal directly, bypassing Cargo's output capture.
fn tty() -> Option<File> {
    let name = if cfg!(windows) { "CONOUT$" } else { "/dev/tty" };
    OpenOptions::new().write(true).open(name).ok()
}

/// Prints immediately if there's a terminal, otherwise as a Cargo warning.
fn log(msg: &str) {
    match tty() {
        // \r\x1b[K clears Cargo's progress line before printing
        Some(mut t) => {
            let _ = writeln!(t, "\r\x1b[K{msg}");
        }
        None => println!("cargo:warning={msg}"),
    }
}

fn compute_sha256(path: &Path) -> Option<String> {
    if cfg!(windows) {
        let out =
            Command::new("certutil").args(["-hashfile"]).arg(path).arg("SHA256").output().ok()?;

        if !out.status.success() {
            return None;
        }

        // certutil output:
        // SHA256 hash of blaze.nnue:
        // <64-char hex hash>
        // CertUtil: -hashfile command completed successfully.
        let stdout = String::from_utf8_lossy(&out.stdout);
        stdout.lines().nth(1).map(|line| line.trim().replace(' ', "").to_lowercase())
    } else {
        let out = Command::new("sha256sum")
            .arg(path)
            .output()
            .or_else(|_| Command::new("shasum").args(["-a", "256"]).arg(path).output())
            .ok()?;

        if !out.status.success() {
            return None;
        }

        let stdout = String::from_utf8_lossy(&out.stdout);
        stdout.split_whitespace().next().map(|h| h.to_lowercase())
    }
}

fn sha256_matches(path: &Path, expected: &str) -> bool {
    compute_sha256(path).map(|actual| actual.eq_ignore_ascii_case(expected)).unwrap_or(false)
}

fn download_net(path: &Path) {
    log(&format!("Downloading {NET_NAME} from {NET_URL}..."));

    let mut cmd = Command::new("curl");
    cmd.args(["-fL", "--retry", "3", "-o"]).arg(path).arg(NET_URL);

    // show a live progress bar if there's a terminal
    if let Some(t) = tty() {
        cmd.arg("--progress-bar").stderr(t);
    }

    let status = cmd.status().expect("Failed to run curl. Is curl installed?");

    if !status.success() {
        let _ = std::fs::remove_file(path);
        panic!("Failed to download {NET_NAME} from {NET_URL}");
    }
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={NET_NAME}");

    let net_path = Path::new(NET_NAME);

    if net_path.exists() && sha256_matches(net_path, NET_SHA256) {
        return;
    }

    if net_path.exists() {
        log(&format!("{NET_NAME} SHA-256 mismatch, re-downloading..."));
    }
    download_net(net_path);

    if !sha256_matches(net_path, NET_SHA256) {
        let _ = std::fs::remove_file(net_path);
        panic!("SHA-256 mismatch for downloaded {NET_NAME}! Expected {NET_SHA256}.");
    }
}
