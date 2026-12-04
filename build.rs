//! 构建期采集 Git 短 SHA1 供 `# Server` (`aikv_git_sha1`) 使用.

use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=.git/HEAD");
    let sha = Command::new("git")
        .args(["rev-parse", "--short=8", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "00000000".to_string());
    println!("cargo:rustc-env=AIKV_GIT_SHA1={sha}");
}
