//! Gives the program its icon, its manifest and what Explorer says about it, and remembers
//! which commit and source folder this build came from so updates can rebuild from the fork.
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().and_then(|p| p.parent()).map(PathBuf::from).unwrap_or_default();
    // Rebuild this script (and the commit it stamps into the binary) when main moves.
    for f in ["HEAD", "refs/heads/main", "packed-refs"] {
        println!("cargo:rerun-if-changed={}", root.join(".git").join(f).display());
    }
    let commit = Command::new("git")
        .current_dir(&root)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    println!("cargo:rustc-env=SMOOTH_BUILD_COMMIT={commit}");
    println!("cargo:rustc-env=SMOOTH_REPO_DIR={}", root.display());

    println!("cargo:rerun-if-changed=res");
    let mut r = winresource::WindowsResource::new();
    r.set_icon("res/smooth.ico")
        .set_manifest_file("res/smooth.manifest")
        .set("ProductName", "Smooth")
        .set("FileDescription", "Smooth")
        .set("CompanyName", "Smooth contributors")
        .set("OriginalFilename", "smooth.exe")
        .set("InternalName", "smooth")
        .set("LegalCopyright", "Smooth contributors, GPL-3.0");
    if let Err(e) = r.compile() {
        // The program works without it, for those who build without the resource compiler.
        println!("cargo:warning=no icon: {e}");
    }
}
