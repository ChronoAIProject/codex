use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

use super::super::pipe::spawn_owned_tree;
use crate::SpawnedProcess;

async fn launch(script: &str, tty: bool) -> anyhow::Result<SpawnedProcess> {
    let args = ["-c".to_owned(), script.to_owned()];
    let env = HashMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]);
    let cwd = Path::new("/");
    if tty {
        return crate::spawn_pty_process(
            "/bin/sh",
            &args,
            cwd,
            &env,
            &None,
            crate::TerminalSize::default(),
            crate::ChildFds::ToolTree(&[]),
        )
        .await;
    }
    spawn_owned_tree(OsStr::new("/bin/sh"), &args, cwd, &env, &None, &[], false).await
}

async fn pids(process: &mut SpawnedProcess, count: usize) -> anyhow::Result<Vec<i32>> {
    tokio::time::timeout(Duration::from_secs(2), async {
        let mut output = Vec::new();
        while output.iter().filter(|&&value| value == b'\n').count() < count {
            output.extend(
                process
                    .stdout_rx
                    .recv()
                    .await
                    .ok_or_else(|| anyhow::anyhow!("tool PID report closed"))?,
            );
        }
        String::from_utf8(output)?
            .split_whitespace()
            .map(|pid| Ok(pid.parse()?))
            .collect()
    })
    .await?
}

#[tokio::test]
async fn owned_pipe_tree_reaps_descendants_in_another_session() -> anyhow::Result<()> {
    verify_tree_reap(false).await
}

#[tokio::test]
async fn owned_pty_tree_reaps_descendants_in_another_session() -> anyhow::Result<()> {
    verify_tree_reap(true).await
}

async fn verify_tree_reap(tty: bool) -> anyhow::Result<()> {
    let mut prior = launch("echo $$; exec sleep 30", tty).await?;
    let prior_pid = pids(&mut prior, 1).await?[0];
    let mut interrupted = launch(
        "trap '' TERM; echo $$; setsid sh -c 'echo $$; exec sleep 30' & wait",
        tty,
    )
    .await?;
    let identities = pids(&mut interrupted, 2).await?;
    assert_ne!(unsafe { libc::getpgid(identities[0]) }, unsafe {
        libc::getpgid(identities[1])
    });
    interrupted.session.request_terminate();
    let code = tokio::time::timeout(Duration::from_secs(2), interrupted.exit_rx).await??;
    assert_eq!(code, 128 + libc::SIGKILL);
    for pid in identities {
        assert!(
            !Path::new("/proc").join(pid.to_string()).exists(),
            "descendant {pid} must be reaped"
        );
    }
    assert!(
        Path::new("/proc").join(prior_pid.to_string()).exists(),
        "earlier tool must survive"
    );
    prior.session.request_terminate();
    assert!(tokio::time::timeout(Duration::from_secs(2), prior.exit_rx).await?? >= 0);
    Ok(())
}

#[test]
fn children_are_read_from_process_records() -> anyhow::Result<()> {
    use std::ffi::OsStr;
    use std::io::Write;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    use std::process::Stdio;

    // The kernel names a script's process after its file, so this child's
    // record carries the delimiters that surround the name field and a byte
    // that is not valid text.
    let directory = tempfile::tempdir()?;
    let name = b"a) 1 \xff (b";
    let script = directory.path().join(OsStr::from_bytes(name));
    std::fs::write(&script, "#!/bin/sh\nread _\n")?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    let mut named = Command::new(&script).stdin(Stdio::piped()).spawn()?;
    let mut plain = Command::new("/bin/sh")
        .args(["-c", "read _"])
        .stdin(Stdio::piped())
        .spawn()?;
    let ids = [named.id() as libc::pid_t, plain.id() as libc::pid_t];
    // The scan below is only a parsing check while that name is in the record.
    let record = std::fs::read(format!("/proc/{}/stat", named.id()))?;
    assert!(record.windows(name.len()).any(|bytes| bytes == name));

    let listed = super::children()?;
    assert!(ids.iter().all(|id| listed.contains(id)), "{listed:?}");
    assert!(!listed.contains(&(std::process::id() as libc::pid_t)));

    for child in [&mut named, &mut plain] {
        child.stdin.take().map(|mut input| input.write_all(b"\n"));
        child.wait()?;
    }
    let listed = super::children()?;
    assert!(ids.iter().all(|id| !listed.contains(id)), "{listed:?}");
    Ok(())
}
