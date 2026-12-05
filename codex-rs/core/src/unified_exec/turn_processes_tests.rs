use super::*;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn turn_reap_timeout_fences_late_launches() {
    let processes = Arc::new(TurnProcesses::default());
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
    TurnProcesses::default().reap().await.unwrap();
}
