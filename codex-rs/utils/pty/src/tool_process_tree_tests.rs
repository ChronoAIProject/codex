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
