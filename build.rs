use std::path::Path;
use std::process::Command;

const NET_NAME: &str = "blaze.nnue";
const NET_URL: &str = "https://huggingface.co/datasets/ShamSujith/blaze_nnue/resolve/main/blaze_(768x8b)x256x16x16x1.nnue";
const NET_SHA256: &str = "c1cb7c2fcafe226744e3894ac1e31dae81631c7f633a242acdd552fd5ad2a433";

fn compute_sha256(path: &Path) -> Option<String> {
    if cfg!(windows) {
        let out = Command::new("certutil")
            .args(["-hashfile"])
            .arg(path)
            .arg("SHA256")
            .output()
            .ok()?;

        if !out.status.success() {
            return None;
        }

        // certutil output:
        // SHA256 hash of blaze.nnue:
        // <64-char hex hash>
        // CertUtil: -hashfile command completed successfully.
        let stdout = String::from_utf8_lossy(&out.stdout);
        stdout
            .lines()
            .nth(1)
            .map(|line| line.trim().replace(' ', "").to_lowercase())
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
        stdout
            .split_whitespace()
            .next()
            .map(|h| h.to_lowercase())
    }
}

fn sha256_matches(path: &Path, expected: &str) -> bool {
    compute_sha256(path)
        .map(|actual| actual.eq_ignore_ascii_case(expected))
        .unwrap_or(false)
}

fn download_net(path: &Path) {
    println!("cargo:warning=Downloading {NET_NAME} from {NET_URL}...");
    let status = Command::new("curl")
        .args(["-fL", "--retry", "3", "-o"])
        .arg(path)
        .arg(NET_URL)
        .status()
        .expect("Failed to run curl. Is curl installed?");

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
        println!("cargo:warning={NET_NAME} SHA-256 mismatch, re-downloading...");
    }
    download_net(net_path);

    if !sha256_matches(net_path, NET_SHA256) {
        let _ = std::fs::remove_file(net_path);
        panic!(
            "SHA-256 mismatch for downloaded {NET_NAME}! Expected {NET_SHA256}."
        );
    }
}
