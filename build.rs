use std::path::{Path, PathBuf};
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|s| !s.is_empty())
}

fn main() {
    if let Some(sha) = git(&["rev-parse", "HEAD"]) {
        println!("cargo:rustc-env=TJ_GIT_SHA={sha}");
    } else {
        println!("cargo:rustc-env=TJ_GIT_SHA=");
    }

    let Some(git_dir) = git(&["rev-parse", "--git-dir"]).map(PathBuf::from) else {
        return;
    };
    let head = git_dir.join("HEAD");
    if head.exists() {
        println!("cargo:rerun-if-changed={}", head.display());
        if let Ok(contents) = std::fs::read_to_string(&head)
            && let Some(reference) = contents.trim().strip_prefix("ref:")
        {
            let reference = reference.trim();
            let ref_path = git(&["rev-parse", "--git-path", reference])
                .map(PathBuf::from)
                .unwrap_or_else(|| git_dir.join(reference));
            if ref_path.exists() {
                println!("cargo:rerun-if-changed={}", ref_path.display());
            }
        }
    }
    let packed = git(&["rev-parse", "--git-path", "packed-refs"])
        .map(PathBuf::from)
        .unwrap_or_else(|| git_dir.join("packed-refs"));
    if Path::new(&packed).exists() {
        println!("cargo:rerun-if-changed={}", packed.display());
    }
}
