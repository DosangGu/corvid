mod native {
    use std::future::Future;
    use std::path::Path;

    use anyhow::Result;
    use compio::runtime::{JoinHandle, Runtime, spawn};
    use corvid_async::oneshot;
    use futures_util::FutureExt;
    use futures_util::stream::{FuturesUnordered, StreamExt};

    pub(crate) struct PeerTasks(FuturesUnordered<JoinHandle<Result<()>>>);

    impl PeerTasks {
        pub(crate) fn new() -> Self {
            Self(FuturesUnordered::new())
        }

        pub(crate) fn is_empty(&self) -> bool {
            self.0.is_empty()
        }

        pub(crate) fn len(&self) -> usize {
            self.0.len()
        }

        pub(crate) fn spawn(&mut self, task: impl Future<Output = Result<()>> + 'static) {
            self.0.push(spawn(task));
        }

        pub(crate) async fn join_next(&mut self) -> Option<()> {
            self.0.next().await.map(drop)
        }

        pub(crate) fn try_join_next(&mut self) -> Option<()> {
            self.0.next().now_or_never().flatten().map(drop)
        }

        pub(crate) async fn shutdown(&mut self) {
            // Cancellation must finish before terminal handoff releases state.
            let pending: FuturesUnordered<_> = std::mem::take(&mut self.0)
                .into_iter()
                .map(JoinHandle::cancel)
                .collect();
            pending.for_each(|_| async {}).await;
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) async fn run(
        runtime_path: &Path,
        state_path: &Path,
        autostarted: bool,
        shutdown: impl Future<Output = ()>,
    ) -> Result<()> {
        run_with_options(
            runtime_path,
            state_path,
            autostarted,
            crate::AutoRestorePolicy::from_env(),
            crate::ColdSnapshotBootOverride::from_env(),
            shutdown,
        )
        .await
    }

    pub(crate) async fn run_with_options(
        runtime_path: &Path,
        state_path: &Path,
        autostarted: bool,
        auto_restore: crate::AutoRestorePolicy,
        cold_snapshots: crate::ColdSnapshotBootOverride,
        shutdown: impl Future<Output = ()>,
    ) -> Result<()> {
        let runtime_path = runtime_path.to_owned();
        let state_path = state_path.to_owned();
        let (stop, stopped) = oneshot::channel::<()>();

        let (send_result, result) = oneshot::channel();
        std::thread::Builder::new()
            .name("corvid-daemon".into())
            .spawn(move || {
                let result = Runtime::new()
                    .map_err(anyhow::Error::from)
                    .and_then(|executor| {
                        let result = executor.block_on(crate::run_native_with_options(
                            &runtime_path,
                            &state_path,
                            autostarted,
                            auto_restore,
                            cold_snapshots,
                            async move {
                                let _ = stopped.await;
                            },
                        ));
                        #[cfg(windows)]
                        drain_cancelled_iocp(&executor);
                        result
                    });
                let _ = send_result.send(result);
            })?;
        let mut result = result;
        corvid_async::select! {
            result = &mut result => result?,
            () = shutdown => {
                drop(stop);
                result.await?
            }
        }
    }

    #[cfg(windows)]
    fn drain_cancelled_iocp(executor: &Runtime) {
        // On Windows IOCP, dropping a pending overlapped future issues
        // CancelIoEx, but the kernel-owned RawOp (holding SharedFd pipe
        // handles) is only reclaimed when Driver::poll dequeues the
        // cancellation completion packet. Tick scheduled cancellations and
        // briefly poll IOCP so server pipe handles close promptly on shutdown.
        executor.enter(|| {
            while executor.run() {}
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(50);
            while std::time::Instant::now() < deadline {
                executor.poll_with(Some(std::time::Duration::from_millis(5)));
                while executor.run() {}
            }
        });
    }
}

pub(crate) use native::PeerTasks;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use native::run;
#[cfg(windows)]
pub(crate) use native::run_with_options;

use anyhow::Result;
use std::future::Future;

use compio::runtime::{JoinHandle, spawn as spawn_task, spawn_blocking};

pub(crate) use compio::time;
pub(crate) use std::time::Instant;

pub(crate) struct Task(JoinHandle<()>);

impl Task {
    pub(crate) fn detach(self) {
        self.0.detach();
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.0.is_finished()
    }

    pub(crate) async fn finish(self) -> Result<()> {
        join_result(self.0).await
    }

    pub(crate) async fn cancel(self) {
        let _ = self.0.cancel().await;
    }
}

pub(crate) fn spawn(task: impl Future<Output = ()> + 'static) -> Task {
    Task(spawn_task(task))
}

pub(crate) fn spawn_worker(work: impl FnOnce() + Send + 'static) -> Task {
    Task(spawn_blocking(work))
}

pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T> {
    join_result(spawn_blocking(work)).await
}

async fn join_result<T>(task: JoinHandle<T>) -> Result<T> {
    task.await
        .map_err(|error| anyhow::anyhow!(error.to_string()))
}

#[cfg(test)]
pub(crate) use compio::runtime::spawn as spawn_test;
