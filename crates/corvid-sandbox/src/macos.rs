use std::fmt::Write as _;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::{
    SandboxEnforceMode, SandboxFallback, SandboxPolicy, SandboxProfile, SandboxStatus,
    SandboxedChild, configure_base_command,
};

const SANDBOX_EXEC_PATH: &str = "/usr/bin/sandbox-exec";

fn escape_sbpl_string(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' | '\r' | '\0' => {}
            _ => out.push(ch),
        }
    }
    out
}

fn canonical_or_orig(path: &Path) -> std::path::PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn build_sbpl_profile(policy: &SandboxPolicy) -> String {
    let install_dir = canonical_or_orig(&policy.install_dir);
    let runtime_dir = canonical_or_orig(&policy.runtime_dir);
    let plugin_data_dir = canonical_or_orig(&policy.plugin_data_dir);
    let canonical_exe = canonical_or_orig(&policy.executable_path);
    let mut sbpl = String::from(
        "(version 1)\n\
         (deny default)\n\
         (allow process-fork)\n\
         (allow process-info-pidinfo (target self))\n\
         (allow process-info-dirtycontrol (target self))\n\
         (allow process-info-setcontrol (target self))\n\
         (allow sysctl-read)\n\
         (allow file-read-metadata)\n\
         (allow signal (target self))\n\
         (allow mach-lookup\n\
           (global-name \"com.apple.system.logger\")\n\
           (global-name \"com.apple.system.notification_center\")\n\
           (global-name \"com.apple.CoreServices.coreservicesd\"))\n",
    );
    let _ = writeln!(
        sbpl,
        "(allow process-exec\n  (literal \"{}\")\n  (literal \"{}\")\n  (subpath \"{}\")\n  (subpath \"/bin\")\n  (subpath \"/usr/bin\")\n  (subpath \"/sbin\")\n  (subpath \"/usr/sbin\"))",
        escape_sbpl_string(&canonical_exe),
        escape_sbpl_string(&policy.executable_path),
        escape_sbpl_string(&install_dir)
    );

    if policy.profile == SandboxProfile::UiSurface {
        sbpl.push_str(
            "(allow process-info*)\n\
             (allow ipc-posix-shm-read-data)\n\
             (allow mach-lookup\n\
               (global-name \"com.apple.SecurityServer\")\n\
               (global-name \"com.apple.windowserver.active\")\n\
               (global-name \"com.apple.dock.server\")\n\
               (global-name \"com.apple.fonts\")\n\
               (global-name \"com.apple.FontObjectsServer\")\n\
               (global-name \"com.apple.pasteboard.1\")\n\
               (global-name \"com.apple.tccd.system\")\n\
               (global-name \"com.apple.CARenderServer\")\n\
               (global-name \"com.apple.MTLCompilerService\")\n\
               (global-name \"com.apple.CoreDisplay.master\")\n\
               (global-name \"com.apple.windowserver.session\")\n\
               (global-name \"com.apple.cfprefsd.daemon\")\n\
               (global-name \"com.apple.cfprefsd.agent\")\n\
               (global-name \"com.apple.coreservices.launchservicesd\")\n\
               (global-name \"com.apple.lsd.mapdb\")\n\
               (global-name \"com.apple.distributed_notifications@Uv3\")\n\
               (global-name \"com.apple.iconservices\")\n\
               (global-name \"com.apple.tsm.uiserver\")\n\
               (global-name \"com.apple.usernoted.client\")\n\
               (global-name \"com.apple.hiservices-xpcservice\"))\n\
             (allow iokit-open)\n\
             (allow user-preference-read)\n",
        );
    }

    sbpl.push_str(
        "(allow file-read*\n\
           (subpath \"/System\")\n\
           (subpath \"/usr\")\n\
           (subpath \"/Library\")\n\
           (subpath \"/bin\")\n\
           (subpath \"/sbin\")\n\
           (subpath \"/private/var/db\")\n\
           (subpath \"/dev\")\n",
    );

    let mut ro_paths = vec![
        install_dir.clone(),
        runtime_dir.clone(),
        plugin_data_dir.clone(),
    ];
    if let Some(parent) = policy.executable_path.parent() {
        ro_paths.push(canonical_or_orig(parent));
        if parent.file_name().is_some_and(|n| n == "MacOS")
            && let Some(contents) = parent
                .parent()
                .filter(|c| c.file_name().is_some_and(|n| n == "Contents"))
            && let Some(bundle) = contents.parent().filter(|b| {
                b.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("app"))
            })
        {
            ro_paths.push(canonical_or_orig(bundle));
        }
    }
    for p in &policy.extra_ro_dirs {
        ro_paths.push(canonical_or_orig(p));
    }
    for p in &policy.extra_rw_dirs {
        ro_paths.push(canonical_or_orig(p));
    }
    for p in ro_paths {
        let _ = writeln!(sbpl, "  (subpath \"{}\")", escape_sbpl_string(&p));
    }
    let mut ancestor_seen = std::collections::BTreeSet::new();
    for base in [
        &policy.runtime_dir,
        &runtime_dir,
        &policy.plugin_data_dir,
        &plugin_data_dir,
    ]
    .into_iter()
    .chain(policy.extra_rw_dirs.iter())
    {
        for p in [base.clone(), canonical_or_orig(base)] {
            for anc in p.ancestors().skip(1) {
                if !anc.as_os_str().is_empty() && ancestor_seen.insert(anc.to_path_buf()) {
                    let _ = writeln!(sbpl, "  (literal \"{}\")", escape_sbpl_string(anc));
                }
            }
        }
    }
    sbpl.push_str(")\n");

    sbpl.push_str(
        "(allow file-write*\n\
           (literal \"/dev/null\")\n\
           (literal \"/dev/zero\")\n",
    );
    let _ = writeln!(
        sbpl,
        "  (subpath \"{}\")",
        escape_sbpl_string(&plugin_data_dir)
    );
    for p in &policy.extra_rw_dirs {
        let p = canonical_or_orig(p);
        let _ = writeln!(sbpl, "  (subpath \"{}\")", escape_sbpl_string(&p));
    }
    sbpl.push_str(")\n");

    // Allow local Unix domain socket IPC only to ExtensionHost runtime & explicit RW dirs, deny all IP networking.
    sbpl.push_str("(allow network-outbound\n");
    let _ = writeln!(
        sbpl,
        "  (remote unix-socket (subpath \"{}\"))",
        escape_sbpl_string(&runtime_dir)
    );
    for p in &policy.extra_rw_dirs {
        let p = canonical_or_orig(p);
        let _ = writeln!(
            sbpl,
            "  (remote unix-socket (subpath \"{}\"))",
            escape_sbpl_string(&p)
        );
    }
    sbpl.push_str(
        ")\n\
         (deny network-outbound (remote ip))\n\
         (deny network-inbound (local ip))\n",
    );

    sbpl
}

pub fn spawn(policy: &SandboxPolicy) -> Result<SandboxedChild> {
    if !Path::new(SANDBOX_EXEC_PATH).exists() {
        if policy.fallback == SandboxFallback::FailClosed {
            bail!(
                "macOS sandbox-exec unavailable for untrusted plugin '{}'",
                policy.plugin_id
            );
        }
        let mut cmd = Command::new(&policy.executable_path);
        cmd.args(&policy.args);
        configure_base_command(&mut cmd, policy);
        unsafe {
            use std::os::unix::process::CommandExt;
            cmd.pre_exec(|| {
                let _ = libc::setpgid(0, 0);
                Ok(())
            });
        }
        let child = cmd.spawn()?;
        return Ok(SandboxedChild {
            child,
            status: SandboxStatus {
                mode: SandboxEnforceMode::Degraded,
                backend: "env-scrub-only".to_owned(),
                detail: Some("sandbox-exec binary not found".to_owned()),
            },
            reaped: false,
        });
    }

    let profile = build_sbpl_profile(policy);
    let mut cmd = Command::new(SANDBOX_EXEC_PATH);
    cmd.arg("-p")
        .arg(&profile)
        .arg("--")
        .arg(&policy.executable_path)
        .args(&policy.args);
    configure_base_command(&mut cmd, policy);
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            let _ = libc::setpgid(0, 0);
            Ok(())
        });
    }

    let child = cmd
        .spawn()
        .with_context(|| format!("spawning sandboxed plugin '{}'", policy.plugin_id))?;

    Ok(SandboxedChild {
        child,
        status: SandboxStatus {
            mode: SandboxEnforceMode::Enforced,
            backend: "seatbelt".to_owned(),
            detail: Some(match policy.profile {
                SandboxProfile::Strict => "Seatbelt strict profile".to_owned(),
                SandboxProfile::UiSurface => "Seatbelt ui-surface profile".to_owned(),
            }),
        },
        reaped: false,
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn sbpl_profile_allows_system_exec_dirs_and_denies_ip_network() {
        let policy = SandboxPolicy {
            plugin_id: "corvid.test".to_owned(),
            profile: SandboxProfile::Strict,
            fallback: SandboxFallback::FailClosed,
            executable_path: PathBuf::from("/tmp/plugins/test/run.sh"),
            args: Vec::new(),
            current_dir: None,
            install_dir: PathBuf::from("/tmp/plugins/test"),
            runtime_dir: PathBuf::from("/tmp/runtime"),
            plugin_data_dir: PathBuf::from("/tmp/plugin-data"),
            extra_ro_dirs: Vec::new(),
            extra_rw_dirs: Vec::new(),
            env: Vec::new(),
        };

        let profile = build_sbpl_profile(&policy);
        assert!(profile.contains("(allow process-exec"));
        assert!(profile.contains("(subpath \"/bin\")"));
        assert!(profile.contains("(subpath \"/usr/bin\")"));
        assert!(profile.contains("(deny network-outbound (remote ip))"));
    }

    #[test]
    fn sbpl_ui_surface_allows_plugin_data_ancestors_bundle_and_appkit_services() {
        let policy = SandboxPolicy {
            plugin_id: "corvid.agent-deck".to_owned(),
            profile: SandboxProfile::UiSurface,
            fallback: SandboxFallback::FailClosed,
            executable_path: PathBuf::from(
                "/tmp/Corvid Agent Deck.app/Contents/MacOS/corvid-agent-deck",
            ),
            args: Vec::new(),
            current_dir: None,
            install_dir: PathBuf::from("/tmp/Corvid.app/Contents/Resources/plugins/agent-deck"),
            runtime_dir: PathBuf::from("/tmp/r/ext"),
            plugin_data_dir: PathBuf::from("/tmp/r/plugin-data/corvid.agent-deck"),
            extra_ro_dirs: Vec::new(),
            extra_rw_dirs: Vec::new(),
            env: Vec::new(),
        };

        let profile = build_sbpl_profile(&policy);
        assert!(profile.contains("(literal \"/tmp/r/plugin-data\")"));
        assert!(profile.contains("(subpath \"/tmp/Corvid Agent Deck.app\")"));
        assert!(profile.contains("com.apple.cfprefsd.agent"));
        assert!(profile.contains("(allow ipc-posix-shm-read-data)"));
    }
}
