use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::Notify;

use super::{UnifiedExecError, UnifiedExecProcess};

const REAP_TIMEOUT: Duration = Duration::from_secs(1);

type LaunchResult = Result<Arc<UnifiedExecProcess>, UnifiedExecError>;

#[derive(Default)]
pub(crate) struct TurnProcesses {
    launches: Mutex<Launches>,
    changed: Notify,
}

#[derive(Default)]
struct Launches {
    fenced: bool,
    starting: usize,
    processes: Vec<Arc<UnifiedExecProcess>>,
    uncertain: bool,
}

struct PendingLaunch {
    turn: Arc<TurnProcesses>,
    recorded: bool,
}

impl Drop for PendingLaunch {
    fn drop(&mut self) {
        let mut launches = self.turn.lock();
        launches.starting -= 1;
        launches.uncertain |= !self.recorded;
        drop(launches);
        self.turn.changed.notify_waiters();
    }
}

impl std::fmt::Debug for TurnProcesses {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnProcesses").finish_non_exhaustive()
    }
}

impl TurnProcesses {
    fn lock(&self) -> MutexGuard<'_, Launches> {
        self.launches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn fence(&self) {
        self.lock().fenced = true;
    }

    pub(crate) async fn launch(
        self: &Arc<Self>,
        cancellation: tokio_util::sync::CancellationToken,
        local_executor: bool,
        spawn: impl Future<Output = Result<UnifiedExecProcess, UnifiedExecError>> + Send + 'static,
    ) -> LaunchResult {
        {
            let mut launches = self.lock();
            if launches.fenced || cancellation.is_cancelled() {
                return Err(UnifiedExecError::create_process(
                    "turn is being interrupted".to_owned(),
                ));
            }
            launches.starting += 1;
        }
        let mut pending = PendingLaunch {
            turn: Arc::clone(self),
            recorded: false,
        };
        // The turn task may be aborted while the kernel starts its child.
        // This task retains custody through spawn and hands it to the barrier.
        tokio::spawn(async move {
            let result = spawn.await.map(Arc::new);
            let fenced = {
                let mut launches = pending.turn.lock();
                match &result {
                    Ok(process) => {
                        launches
                            .processes
                            .retain(|previous| !previous.confirmed_exit());
                        launches.processes.push(Arc::clone(process));
                        // The remote protocol reports process exit without
                        // identifying the executor's process-tree containment.
                        launches.uncertain |= !local_executor;
                    }
                    Err(
                        UnifiedExecError::CreateProcess { .. }
                        | UnifiedExecError::ProcessFailed { .. },
                    ) => {
                        launches.uncertain = true;
                    }
                    Err(_) => {}
                }
                launches.fenced
            };
            pending.recorded = true;
            // An in-flight launch may finish after the barrier's deadline.
            // Leave its own termination running even if publication is held.
            if fenced && let Ok(process) = &result {
                process.terminate_confirmed().await?;
            }
            drop(pending);
            result
        })
        .await
        .map_err(|error| UnifiedExecError::create_process(error.to_string()))?
    }

    pub(crate) async fn reap(&self) -> Result<(), UnifiedExecError> {
        self.reap_with_deadline(REAP_TIMEOUT).await
    }

    async fn snapshot_after_spawns(&self) -> (Vec<Arc<UnifiedExecProcess>>, bool) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let launches = self.lock();
                if launches.starting == 0 {
                    return (launches.processes.clone(), launches.uncertain);
                }
            }
            changed.await;
        }
    }

    async fn reap_with_deadline(&self, timeout: Duration) -> Result<(), UnifiedExecError> {
        self.fence();
        tokio::time::timeout(timeout, async {
            let (processes, uncertain) = self.snapshot_after_spawns().await;
            let mut results = futures::stream::FuturesUnordered::new();
            for process in &processes {
                results.push(process.terminate_confirmed());
            }
            use futures::StreamExt as _;
            let mut error = uncertain.then(|| {
                UnifiedExecError::process_failed(
                    "tool process-tree finality is unconfirmed".to_owned(),
                )
            });
            while let Some(result) = results.next().await {
                if let Err(failure) = result {
                    error.get_or_insert(failure);
                }
            }
            if let Some(error) = error {
                return Err(error);
            }
            self.lock().processes.clear();
            Ok(())
        })
        .await
        .map_err(|_| {
            UnifiedExecError::process_failed(
                "turn tool processes did not exit before the cancellation deadline".to_owned(),
            )
        })?
    }
}

#[cfg(test)]
#[path = "turn_processes_tests.rs"]
mod tests;
