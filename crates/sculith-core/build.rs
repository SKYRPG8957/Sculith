use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    process::Command,
};

fn git(arguments: &[&str]) -> Option<String> {
    let output = Command::new("git").args(arguments).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn git_path(name: &str) -> Option<PathBuf> {
    git(&["rev-parse", "--git-path", name]).map(PathBuf::from)
}

fn watch_revision(out: &mut impl Write) -> io::Result<()> {
    // A worktree has its own HEAD but shares the branch refs with the main checkout.
    // Watching a missing file forces Cargo to rebuild the engine on every invocation.
    if let Some(head) = git_path("HEAD").filter(|path| path.is_file()) {
        writeln!(out, "cargo::rerun-if-changed={}", head.display())?;
    }
    if let Some(branch) = git(&["symbolic-ref", "--quiet", "HEAD"]).and_then(|name| git_path(&name))
    {
        if !branch.is_file()
            && let Some(packed) = git_path("packed-refs").filter(|path| path.is_file())
        {
            writeln!(out, "cargo::rerun-if-changed={}", packed.display())?;
        }
        // A commit to a packed branch recreates its loose ref.
        if let Some(path) = branch.ancestors().find(|path| path.exists()) {
            writeln!(out, "cargo::rerun-if-changed={}", path.display())?;
        }
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "cargo::rerun-if-changed=build.rs")?;
    writeln!(out, "cargo::rerun-if-env-changed=SCULITH_WORKSPACE_ROOT")?;
    // Release source archives can be unpacked inside another repository.
    let (short, full) = if Path::new("../../.git").exists() {
        watch_revision(&mut out)?;
        (
            git(&["rev-parse", "--short=7", "HEAD"]),
            git(&["rev-parse", "HEAD"]),
        )
    } else {
        (None, None)
    };
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let compiler = Command::new(rustc)
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok());
    let version = compiler
        .as_deref()
        .and_then(|s| s.trim().strip_prefix("rustc "))
        .unwrap_or("unknown");
    writeln!(
        out,
        "cargo::rustc-env=GIT_HASH={}",
        short.as_deref().unwrap_or("unknown")
    )?;
    writeln!(
        out,
        "cargo::rustc-env=GIT_HASH_FULL={}",
        full.as_deref().unwrap_or("unknown")
    )?;
    writeln!(out, "cargo::rustc-env=RUSTC_VERSION={version}")
}
