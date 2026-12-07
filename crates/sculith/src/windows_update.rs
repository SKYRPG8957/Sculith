use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, IsTerminal, Read},
    path::{Path, PathBuf},
    process::{self, Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const CHECK: &str = include_str!("../../../tools/windows/check-update.ps1");
const UPDATE: &str = include_str!("../../../tools/windows/update.ps1");
const APPLY: &str = include_str!("../../../tools/windows/apply-launch-update.ps1");
const UPDATE_PREPARED: i32 = 17;
const UPDATE_SKIPPED: i32 = 18;

pub enum UpdateOutcome {
    Skipped,
    Checked,
    Restarting,
}

fn interactive_console() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

pub fn disabled_by_environment() -> bool {
    env::var_os("SCULITH_NO_UPDATE").is_some()
}

pub fn set_launch_directory() -> io::Result<()> {
    if interactive_console() && env::args_os().nth(1).is_none() {
        let executable = env::current_exe()?;
        let directory = executable
            .parent()
            .ok_or_else(|| io::Error::other("could not locate the Sculith executable directory"))?;
        env::set_current_dir(directory)?;
    }
    Ok(())
}

fn is_normal_launch(mut args: impl Iterator<Item = OsString>) -> bool {
    args.next()
        .is_none_or(|arg| arg == "run" && args.next().is_none())
}

pub fn schedule_update(directory: &Path, enabled: bool) -> io::Result<UpdateOutcome> {
    if !cfg!(target_arch = "x86_64")
        || !enabled
        || !is_normal_launch(env::args_os().skip(1))
        || disabled_by_environment()
        || !interactive_console()
    {
        return Ok(UpdateOutcome::Skipped);
    }

    let executable = directory.join("sculith.exe");
    if !executable.is_file()
        || fs::canonicalize(executable)? != fs::canonicalize(env::current_exe()?)?
    {
        return Ok(UpdateOutcome::Skipped);
    }

    let windows = env::var_os("SystemRoot")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| io::Error::other("could not locate Windows PowerShell"))?;
    let powershell = windows.join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let work = tempfile::Builder::new()
        .prefix("sculith-update-")
        .tempdir()?;
    for (name, script) in [
        ("check-update.ps1", CHECK),
        ("update.ps1", UPDATE),
        ("apply-launch-update.ps1", APPLY),
    ] {
        fs::write(work.path().join(name), script)?;
    }

    let status = Command::new(&powershell)
        .current_dir(directory)
        .env_remove("PSModulePath")
        .args([
            "-NoLogo",
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(work.path().join("check-update.ps1"))
        .arg("-ServerDirectory")
        .arg(directory)
        .arg("-InstalledRevision")
        .arg(sculith_core::SOURCE_REVISION)
        .arg("-OriginalProcessId")
        .arg(process::id().to_string())
        .status()?;
    match status.code() {
        Some(UPDATE_SKIPPED) => Ok(UpdateOutcome::Skipped),
        Some(0) => Ok(UpdateOutcome::Checked),
        Some(UPDATE_PREPARED) => {
            let mut handoff = String::new();
            fs::File::open(work.path().join("handoff.txt"))?
                .take(513)
                .read_to_string(&mut handoff)?;
            if handoff.len() > 512 {
                return Err(io::Error::other("invalid Sculith update handoff"));
            }
            let staged = directory.join(
                staged_executable_name(&handoff)
                    .ok_or_else(|| io::Error::other("missing staged Sculith executable"))?,
            );
            let mut apply = match Command::new(&powershell)
                .current_dir(directory)
                .env_remove("PSModulePath")
                .stdin(Stdio::null())
                .args([
                    "-NoLogo",
                    "-NoProfile",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                ])
                .arg(work.path().join("apply-launch-update.ps1"))
                .arg("-ServerDirectory")
                .arg(directory)
                .arg("-OriginalProcessId")
                .arg(process::id().to_string())
                .spawn()
            {
                Ok(child) => child,
                Err(error) => {
                    let _ = fs::remove_file(staged);
                    return Err(error);
                }
            };
            if let Err(error) = wait_until_ready(&mut apply, &work.path().join("ready.txt")) {
                let _ = apply.kill();
                let _ = apply.wait();
                let _ = fs::remove_file(staged);
                return Err(error);
            }

            // The helper cleans up its own scripts after the installed process exits.
            let _ = work.keep();
            Ok(UpdateOutcome::Restarting)
        }
        _ => Err(io::Error::other(format!(
            "update check exited with {status}"
        ))),
    }
}

fn wait_until_ready(helper: &mut Child, ready: &Path) -> io::Result<()> {
    let started = Instant::now();
    loop {
        if let Some(status) = helper.try_wait()? {
            return Err(io::Error::other(format!(
                "update helper exited with {status}"
            )));
        }
        let mut receipt = Vec::new();
        match fs::File::open(ready) {
            Ok(file) => {
                file.take(6).read_to_end(&mut receipt)?;
                if receipt == b"ready" {
                    return Ok(());
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        if started.elapsed() >= Duration::from_secs(5) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the update helper did not acknowledge the startup handoff",
            ));
        }
        thread::sleep(Duration::from_millis(40));
    }
}

fn staged_executable_name(handoff: &str) -> Option<&str> {
    let name = handoff.lines().next()?;
    let id = name
        .strip_prefix(".sculith-update-")?
        .strip_suffix(".exe")?;
    (id.len() == 32
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
    .then_some(name)
}

#[cfg(test)]
mod tests {
    use super::{is_normal_launch, staged_executable_name};
    use std::ffi::OsString;

    #[test]
    fn only_same_directory_executable_names_are_accepted_for_handoff() {
        let name = ".sculith-update-0123456789abcdef0123456789abcdef.exe";
        assert_eq!(
            staged_executable_name(&format!("{name}\r\n123\r\n")),
            Some(name)
        );
        assert_eq!(staged_executable_name(&format!("../{name}")), None);
        assert_eq!(staged_executable_name("sculith.exe"), None);
    }

    #[test]
    fn startup_update_requires_normal_launch_arguments() {
        let normal = |args: &[&str]| is_normal_launch(args.iter().copied().map(OsString::from));
        assert!(normal(&[]));
        assert!(normal(&["run"]));
        for args in [
            &["--offline"][..],
            &["run", "--offline"],
            &["--check"],
            &["check"],
            &["--init-server-properties"],
            &["--build-revision"],
            &["--import-bedrock-terrain", "source", "destination"],
        ] {
            assert!(!normal(args));
        }
    }
}
