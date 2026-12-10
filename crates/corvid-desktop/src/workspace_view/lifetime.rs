use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use corvid_async::watch;

use crate::terminal_session::{Destination, Job, ParkedConnections};

#[derive(Clone, Default)]
pub struct Lifetime(Rc<RefCell<WindowConnections>>);

#[derive(Default)]
struct WindowConnections {
    active: Option<Job>,
    preparing: Option<Job>,
    direct: HashMap<Destination, Job>,
    shutdown: Option<watch::Receiver<()>>,
    retiring: Vec<Job>,
    parked: ParkedConnections,
}

impl Lifetime {
    pub(super) fn parked(&self) -> ParkedConnections {
        self.0.borrow().parked.clone()
    }

    pub(super) fn insert_direct(&self, destination: Destination, job: Job) {
        let key = destination.with_daemon_mode(false);
        self.prune_direct();
        let previous = self.0.borrow_mut().direct.insert(key, job);
        if let Some(old) = previous {
            self.discard_job(old);
        }
    }

    pub(super) fn retire_active(&self, park: bool) {
        let mut connections = self.0.borrow_mut();
        connections.retiring.retain(|old| !old.finished());
        if let Some(mut old) = connections.active.take() {
            old.stop(park);
            connections.retiring.push(old);
        }
    }

    pub(super) fn direct_finished(&self, destination: &Destination) -> bool {
        let key = destination.with_daemon_mode(false);
        self.0.borrow().direct.get(&key).is_none_or(Job::finished)
    }

    pub(super) fn prune_direct(&self) {
        let finished: Vec<Job> = {
            let mut connections = self.0.borrow_mut();
            let done: Vec<Destination> = connections
                .direct
                .iter()
                .filter_map(|(dest, job)| job.finished().then_some(dest.clone()))
                .collect();
            done.into_iter()
                .filter_map(|dest| connections.direct.remove(&dest))
                .collect()
        };
        for job in finished {
            job.join();
        }
    }

    pub(super) fn replace(&self, job: Job, park_previous: bool) {
        let mut connections = self.0.borrow_mut();
        connections.retiring.retain(|old| !old.finished());
        if let Some(mut old) = connections.active.replace(job) {
            old.stop(park_previous);
            connections.retiring.push(old);
        }
    }

    pub(super) fn retirement_done(&self) -> bool {
        let connections = self.0.borrow();
        connections.shutdown.is_none() && connections.retiring.iter().all(Job::finished)
    }

    pub(super) fn available(&self) -> bool {
        let connections = self.0.borrow();
        self.retirement_done()
            && connections.preparing.is_none()
            && connections.active.as_ref().is_none_or(Job::finished)
    }

    pub(crate) fn stop_active(&self) {
        self.retire(false);
        let mut connections = self.0.borrow_mut();
        if let Some(job) = connections.preparing.as_mut() {
            job.stop(false);
        }
    }

    pub(super) fn stop_direct(&self, destination: &Destination) -> bool {
        let key = destination.with_daemon_mode(false);
        let mut connections = self.0.borrow_mut();
        connections.retiring.retain(|old| !old.finished());
        let Some(mut job) = connections.direct.remove(&key) else {
            return false;
        };
        job.stop(false);
        connections.retiring.push(job);
        true
    }

    pub(crate) fn stop(&self) {
        self.stop_active();
        let mut connections = self.0.borrow_mut();
        for job in connections.direct.values_mut() {
            job.stop(false);
        }
    }

    pub(super) fn retire(&self, park: bool) {
        if let Some(job) = self.0.borrow_mut().active.as_mut() {
            job.stop(park);
        }
    }

    pub(super) fn stage(&self, job: Job) {
        self.0.borrow_mut().preparing = Some(job);
    }

    pub(super) fn take_staged(&self) -> Option<Job> {
        self.0.borrow_mut().preparing.take()
    }

    pub(super) fn discard_staged(&self) {
        if let Some(job) = self.take_staged() {
            self.discard_job(job);
        }
    }

    pub(super) fn discard_job(&self, mut job: Job) {
        job.stop(false);
        self.0.borrow_mut().retiring.push(job);
    }

    pub fn start_shutdown(&self, after: impl FnOnce() + Send + 'static) -> watch::Receiver<()> {
        self.stop();
        let mut connections = self.0.borrow_mut();
        if let Some(shutdown) = &connections.shutdown {
            return shutdown.clone();
        }

        let active = connections.active.take();
        let preparing = connections.preparing.take();
        let direct = std::mem::take(&mut connections.direct);
        let retiring = std::mem::take(&mut connections.retiring);
        let parked = std::mem::take(&mut connections.parked);
        let (finished, shutdown) = watch::channel(());
        connections.shutdown = Some(shutdown.clone());
        std::thread::spawn(move || {
            for job in active
                .into_iter()
                .chain(preparing)
                .chain(direct.into_values())
                .chain(retiring)
            {
                job.join();
            }
            parked.clear();
            after();
            drop(finished);
        });
        shutdown
    }

    pub(super) fn resume(&self) {
        self.0.borrow_mut().shutdown = None;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use corvid_client::SshAlias;

    use super::*;

    #[test]
    fn shutdown_tracks_preparing_sessions_and_retains_ownership_until_cleanup() {
        let lifetime = Lifetime::default();
        let (job, stopping, release) = Job::delayed_shutdown();
        lifetime.stage(job);
        let (removed, cleaned) = std::sync::mpsc::channel();

        let shutdown = lifetime.start_shutdown(move || removed.send(()).unwrap());
        let duplicate = lifetime.start_shutdown(|| panic!("shutdown cleanup runs once"));
        assert!(!stopping.recv_timeout(Duration::from_secs(5)).unwrap());
        assert!(!lifetime.available());
        assert!(cleaned.try_recv().is_err());
        assert!(!shutdown.has_changed().unwrap());
        assert!(!duplicate.has_changed().unwrap());

        release.send(()).unwrap();
        cleaned.recv_timeout(Duration::from_secs(5)).unwrap();
        corvid_async::task::block_on(crate::desktop_windows::wait_for_shutdown(vec![
            shutdown, duplicate,
        ]))
        .unwrap();
        lifetime.resume();
        assert!(lifetime.available());
    }

    #[test]
    fn direct_jobs_survive_active_retire_and_stop_on_shutdown() {
        let lifetime = Lifetime::default();
        let (direct_job, direct_stopping, direct_release) = Job::delayed_shutdown();
        lifetime.insert_direct(Destination::DirectLocal, direct_job);
        assert!(lifetime.available());
        assert!(!lifetime.direct_finished(&Destination::DirectLocal));

        let (daemon_job, daemon_stopping, daemon_release) = Job::delayed_shutdown();
        lifetime.replace(daemon_job, false);
        assert!(direct_stopping.try_recv().is_err());

        lifetime.retire_active(true);
        assert!(
            daemon_stopping
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
        );
        daemon_release.send(()).unwrap();
        assert!(direct_stopping.try_recv().is_err());

        lifetime.stop_active();
        assert!(direct_stopping.try_recv().is_err());
        assert!(!lifetime.direct_finished(&Destination::DirectLocal));

        let (removed, cleaned) = std::sync::mpsc::channel();
        let shutdown = lifetime.start_shutdown(move || removed.send(()).unwrap());
        assert!(
            !direct_stopping
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
        );
        assert!(cleaned.try_recv().is_err());

        direct_release.send(()).unwrap();
        cleaned.recv_timeout(Duration::from_secs(5)).unwrap();
        corvid_async::task::block_on(crate::desktop_windows::wait_for_shutdown(vec![shutdown]))
            .unwrap();
        lifetime.resume();
        assert!(lifetime.direct_finished(&Destination::DirectLocal));
        assert!(lifetime.available());
    }

    #[test]
    fn stop_direct_only_stops_target_machine_and_keeps_other_sessions_alive() {
        let lifetime = Lifetime::default();
        let work = Destination::DirectSsh(SshAlias::new("work".into()).unwrap());
        let (local_job, local_stopping, local_release) = Job::delayed_shutdown();
        let (work_job, work_stopping, work_release) = Job::delayed_shutdown();
        let (daemon_job, daemon_stopping, daemon_release) = Job::delayed_shutdown();
        lifetime.insert_direct(Destination::DirectLocal, local_job);
        lifetime.insert_direct(work.clone(), work_job);
        lifetime.replace(daemon_job, false);

        assert!(lifetime.stop_direct(&Destination::DirectLocal));
        assert!(!lifetime.stop_direct(&Destination::DirectLocal));
        assert!(!local_stopping.recv_timeout(Duration::from_secs(5)).unwrap());
        assert!(work_stopping.try_recv().is_err());
        assert!(daemon_stopping.try_recv().is_err());
        assert!(lifetime.direct_finished(&Destination::DirectLocal));
        assert!(!lifetime.direct_finished(&work));

        local_release.send(()).unwrap();
        let (removed, cleaned) = std::sync::mpsc::channel();
        let shutdown = lifetime.start_shutdown(move || removed.send(()).unwrap());
        work_release.send(()).unwrap();
        daemon_release.send(()).unwrap();
        cleaned.recv_timeout(Duration::from_secs(5)).unwrap();
        corvid_async::task::block_on(crate::desktop_windows::wait_for_shutdown(vec![shutdown]))
            .unwrap();
        lifetime.resume();
        assert!(lifetime.direct_finished(&work));
        assert!(lifetime.available());
    }
}
