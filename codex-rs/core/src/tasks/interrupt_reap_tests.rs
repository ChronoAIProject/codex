use super::tests::PendingTask;
use crate::session::tests::make_session_and_context_with_rx;
use codex_protocol::error::CodexErr;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn turn_reap_timeout_withholds_both_interrupted_terminals() {
    use codex_protocol::protocol::{EventMsg, TurnAbortReason};
    use tokio::sync::oneshot;

    for task_reports_interruption in [false, true] {
        let (session, turn, events) = make_session_and_context_with_rx().await;
        session
            .spawn_task(Arc::clone(&turn), Vec::new(), PendingTask)
            .await;
        let (entered, running) = oneshot::channel();
        let (release, blocked) = oneshot::channel::<()>();
        let tools = Arc::clone(&turn.tool_processes);
        let launching = tokio::spawn(async move {
            tools
                .launch(
                    CancellationToken::new(),
                    /*local_executor*/ true,
                    async move {
                        entered.send(()).unwrap();
                        blocked.await.unwrap();
                        Err(crate::unified_exec::UnifiedExecError::create_process(
                            "test launch did not settle".into(),
                        ))
                    },
                )
                .await
        });
        running.await.unwrap();

        if task_reports_interruption {
            session
                .on_task_finished(Arc::clone(&turn), Err(CodexErr::TurnAborted))
                .await;
        } else {
            assert!(
                session
                    .abort_turn_if_active(&turn.sub_id, TurnAbortReason::Interrupted, None)
                    .await
            );
        }
        while let Ok(event) = events.try_recv() {
            assert!(!matches!(
                event.msg,
                EventMsg::TurnAborted(_) | EventMsg::TurnComplete(_) | EventMsg::ExactStopSealed(_)
            ));
        }
        release.send(()).unwrap();
        assert!(launching.await.unwrap().is_err());
    }
}
