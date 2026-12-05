use super::*;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn turn_reap_timeout_fences_late_launches() {
    let processes = Arc::new(TurnProcesses::default());
    #[cfg(unix)]
    let live_process = {
        let process = processes
            .launch(
                CancellationToken::new(),
                /*local_executor*/ true,
                async {
                    let child = codex_utils_pty::spawn_pipe_process(
                        std::ffi::OsStr::new("/bin/sleep"),
                        &["60".to_owned()],
                        std::path::Path::new("."),
                        &std::collections::HashMap::new(),
                        /*arg0*/ &None,
                        &[],
                    )
                    .await
                    .map_err(|error| UnifiedExecError::create_process(error.to_string()))?;
                    UnifiedExecProcess::from_spawned(child, codex_sandboxing::SandboxType::None)
                        .await
                },
            )
            .await
            .unwrap();
        assert!(!process.confirmed_exit());
        process
    };
    let (entered, active) = oneshot::channel();
    let (release, wait_for_release) = oneshot::channel::<()>();
    let admitted = tokio::spawn({
        let processes = Arc::clone(&processes);
        async move {
            processes
                .launch(
                    CancellationToken::new(),
                    /*local_executor*/ true,
                    async move {
                        entered.send(()).unwrap();
                        wait_for_release.await.unwrap();
                        Err(UnifiedExecError::create_process(
                            "uncertain spawn fixture".to_owned(),
                        ))
                    },
                )
                .await
        }
    });
    active.await.unwrap();
    assert!(
        processes
            .reap_with_deadline(Duration::from_millis(10))
            .await
            .is_err()
    );
    #[cfg(unix)]
    tokio::time::timeout(Duration::from_secs(2), async {
        while !live_process.confirmed_exit() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the live tool must be reaped while the second launch remains blocked");
    release.send(()).unwrap();
    assert!(admitted.await.unwrap().is_err());
    assert!(processes.reap().await.is_err());
    assert!(
        processes
            .launch(
                CancellationToken::new(),
                /*local_executor*/ true,
                async { panic!("a fenced turn cannot spawn") }
            )
            .await
            .is_err()
    );
    Arc::<TurnProcesses>::default().reap().await.unwrap();
}
