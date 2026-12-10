use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};
use corvid_protocol::ProtocolFault;
use uuid::Uuid;

use crate::{UpgradeTarget, daemon_missing, host, ping};

pub(super) async fn daemon_ready(runtime: &Path) -> Result<bool> {
    match ping(runtime).await {
        Ok(()) => Ok(true),
        Err(error) if daemon_missing(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

pub(super) async fn daemon_needs_upgrade(runtime: &Path) -> Result<bool> {
    match daemon_ready(runtime).await {
        Ok(running) => Ok(running),
        Err(error)
            if error
                .downcast_ref::<ProtocolFault>()
                .is_some_and(|fault| fault.code == "ProtocolMismatch") =>
        {
            Ok(true)
        }
        Err(error) => Err(error),
    }
}

pub(super) async fn verify_replacement(
    runtime: &Path,
    target: Option<&UpgradeTarget>,
) -> Result<()> {
    if let Some(target) = target {
        let replacement = host(runtime).await?;
        ensure!(
            replacement.host_id == target.host_id
                && replacement.server_epoch != target.server_epoch,
            "replacement daemon did not reopen the previous host state"
        );
    }
    Ok(())
}

pub(super) fn validate_staged_binary(
    staged: &Path,
    install_dir: &Path,
    prefix: &str,
) -> Result<()> {
    ensure!(
        staged.parent() == Some(install_dir)
            && staged
                .file_name()
                .is_some_and(|name| name.as_encoded_bytes().starts_with(prefix.as_bytes())),
        "the managed upgrade must run from a staged Corvid binary"
    );
    Ok(())
}

pub(super) fn validated_legacy_binary_in(
    legacy_root: &Path,
    file_name: &str,
    open_private_dir: impl FnOnce(&Path) -> Result<()>,
) -> Option<PathBuf> {
    open_private_dir(legacy_root).ok()?;
    let candidate = legacy_root.join(file_name);
    let meta = fs::symlink_metadata(&candidate).ok()?;
    (meta.is_file() && !meta.file_type().is_symlink()).then_some(candidate)
}

pub(super) trait ManagedUpgradeOps {
    fn stop_for_upgrade(
        &mut self,
        expected_host: Option<Uuid>,
    ) -> impl Future<Output = Result<Option<UpgradeTarget>>>;
    fn publish_staged(&mut self) -> impl Future<Output = Result<()>>;
    fn start_new(&mut self, target: Option<&UpgradeTarget>) -> impl Future<Output = Result<()>>;
    fn rollback(&mut self) -> impl Future<Output = Result<()>>;
    fn restart_previous(
        &mut self,
        target: Option<&UpgradeTarget>,
    ) -> impl Future<Output = Result<()>>;
    fn verify(&mut self, target: Option<&UpgradeTarget>) -> impl Future<Output = Result<()>>;
}

pub(super) async fn run_managed_upgrade<O: ManagedUpgradeOps>(
    ops: &mut O,
    expected_host: Option<Uuid>,
    state_dir: &Path,
) -> Result<()> {
    let target = ops.stop_for_upgrade(expected_host).await?;
    if target.is_none()
        && let Some(host_id) = expected_host
    {
        ensure!(
            super::identity::stored_host_id(state_dir)? == Some(host_id),
            ProtocolFault::new(
                "HostMismatch",
                "SSH alias points to a different Corvid host"
            )
        );
    }
    ops.publish_staged().await?;
    if let Err(error) = ops.start_new(target.as_ref()).await {
        ops.rollback().await?;
        ops.restart_previous(target.as_ref()).await?;
        return Err(error);
    }
    ops.verify(target.as_ref()).await
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use anyhow::{Result, bail};
    use uuid::Uuid;

    use super::{
        ManagedUpgradeOps, run_managed_upgrade, validate_staged_binary, validated_legacy_binary_in,
    };
    use crate::UpgradeTarget;

    #[derive(Default)]
    struct MockOps {
        target: Option<UpgradeTarget>,
        fail_start: bool,
        events: Vec<&'static str>,
    }

    impl ManagedUpgradeOps for MockOps {
        async fn stop_for_upgrade(
            &mut self,
            _expected_host: Option<Uuid>,
        ) -> Result<Option<UpgradeTarget>> {
            self.events.push("stop");
            Ok(self.target.take())
        }

        async fn publish_staged(&mut self) -> Result<()> {
            self.events.push("publish");
            Ok(())
        }

        async fn start_new(&mut self, _target: Option<&UpgradeTarget>) -> Result<()> {
            self.events.push("start");
            if self.fail_start {
                bail!("start failed");
            }
            Ok(())
        }

        async fn rollback(&mut self) -> Result<()> {
            self.events.push("rollback");
            Ok(())
        }

        async fn restart_previous(&mut self, _target: Option<&UpgradeTarget>) -> Result<()> {
            self.events.push("restart_previous");
            Ok(())
        }

        async fn verify(&mut self, _target: Option<&UpgradeTarget>) -> Result<()> {
            self.events.push("verify");
            Ok(())
        }
    }

    fn write_host_identity(state_dir: &std::path::Path, host_id: Uuid) {
        let bytes = super::super::identity::encode(host_id).unwrap();
        #[cfg(unix)]
        {
            let dir = corvid_protocol::unix::RuntimeDir::create_all(state_dir).unwrap();
            dir.replace_private_file(super::super::identity::FILE_NAME, &bytes)
                .unwrap();
        }
        #[cfg(windows)]
        {
            let dir = corvid_protocol::windows::StateDirectory::create_all(state_dir).unwrap();
            dir.replace_private_file(super::super::identity::FILE_NAME, &bytes)
                .unwrap();
        }
    }

    #[compio::test]
    async fn managed_upgrade_happy_path_runs_stop_publish_start_verify() {
        let dir = tempfile::tempdir().unwrap();
        let mut ops = MockOps {
            target: Some(UpgradeTarget {
                host_id: Uuid::new_v4().to_string(),
                server_epoch: Uuid::new_v4().to_string(),
                state_directory: dir.path().to_path_buf(),
            }),
            ..MockOps::default()
        };
        run_managed_upgrade(&mut ops, None, dir.path())
            .await
            .unwrap();
        assert_eq!(ops.events, vec!["stop", "publish", "start", "verify"]);
    }

    #[compio::test]
    async fn managed_upgrade_rejects_host_mismatch_when_stopped() {
        let dir = tempfile::tempdir_in(std::env::home_dir().unwrap()).unwrap();
        let state = dir.path().join("state");
        write_host_identity(&state, Uuid::new_v4());
        let mut ops = MockOps::default();
        let err = run_managed_upgrade(&mut ops, Some(Uuid::new_v4()), &state)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("different Corvid host"),
            "unexpected error: {err:#}"
        );
        assert_eq!(ops.events, vec!["stop"]);
    }

    #[compio::test]
    async fn managed_upgrade_rolls_back_and_restarts_previous_on_start_failure() {
        let dir = tempfile::tempdir().unwrap();
        let mut ops = MockOps {
            fail_start: true,
            ..MockOps::default()
        };
        let err = run_managed_upgrade(&mut ops, None, dir.path())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("start failed"));
        assert_eq!(
            ops.events,
            vec!["stop", "publish", "start", "rollback", "restart_previous"]
        );
    }

    #[test]
    fn validate_staged_and_legacy_binary_checks_paths() {
        let dir = tempfile::tempdir().unwrap();
        let staged = dir.path().join(".corvidd.123");
        assert!(validate_staged_binary(&staged, dir.path(), ".corvidd.").is_ok());
        assert!(
            validate_staged_binary(&dir.path().join("corvidd"), dir.path(), ".corvidd.").is_err()
        );

        let legacy = dir.path().join("corvid");
        std::fs::write(&legacy, b"bin").unwrap();
        assert_eq!(
            validated_legacy_binary_in(dir.path(), "corvid", |_| Ok(())),
            Some(legacy)
        );
        assert_eq!(
            validated_legacy_binary_in(dir.path(), "corvid", |_| bail!("bad perms")),
            None::<PathBuf>
        );
    }
}
