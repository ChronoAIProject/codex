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
    reaping_registered: bool,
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

    pub(crate) fn fence(self: &Arc<Self>) {
        let registered = {
            let mut launches = self.lock();
            if launches.fenced {
                return;
            }
            launches.fenced = true;
            if launches.processes.is_empty() {
                return;
            }
            launches.reaping_registered = true;
            launches.processes.clone()
        };
        let turn = Arc::clone(self);
        // Registration and fencing share the lock. This task owns the trees
        // already registered, and each later registration reaps its own tree.
        // Keep cleanup alive if the interrupt waiter times out or is dropped.
        tokio::spawn(async move {
            futures::future::join_all(registered.into_iter().map(|process| async move {
                if let Err(error) = process.terminate_confirmed().await {
                    tracing::warn!(%error, "registered turn tool cleanup is unconfirmed");
                }
            }))
            .await;
            turn.lock().reaping_registered = false;
            turn.changed.notify_waiters();
        });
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

    pub(crate) async fn reap(self: &Arc<Self>) -> Result<(), UnifiedExecError> {
        self.reap_with_deadline(REAP_TIMEOUT).await
    }

    async fn wait_for_reaps(&self) -> Result<(), UnifiedExecError> {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let mut launches = self.lock();
                if launches.starting == 0 && !launches.reaping_registered {
                    if launches.uncertain
                        || launches
                            .processes
                            .iter()
                            .any(|process| !process.confirmed_exit())
                    {
                        return Err(UnifiedExecError::process_failed(
                            "tool process-tree finality is unconfirmed".to_owned(),
                        ));
                    }
                    launches.processes.clear();
                    return Ok(());
                }
            }
            changed.await;
        }
    }

    async fn reap_with_deadline(
        self: &Arc<Self>,
        timeout: Duration,
    ) -> Result<(), UnifiedExecError> {
        self.fence();
        tokio::time::timeout(timeout, self.wait_for_reaps())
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
