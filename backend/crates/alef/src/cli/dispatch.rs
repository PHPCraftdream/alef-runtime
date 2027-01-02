// SPDX-License-Identifier: MIT OR Apache-2.0
//! Command dispatch: the subcommands that answer and exit, then the run path.
use super::app_run::{self, run_directory, run_package, ResolvedRun};
use super::failure::{install_failure, Failure};
use super::DEFAULT_ICON;
use alef_launch::{
    application::{
        source::{self, ApplicationSource, LoadFailure},
        window as trust_window,
    },
    args::{parse_args, Command, USAGE},
    consent::{runtime_home, store},
    permissions, relaunch, runtimes,
};
use alef_runtime::mark;
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

#[path = "../../apps/window.rs"]
mod apps_window;
#[path = "../consent/window.rs"]
mod consent_window;
#[path = "../../apps/settings.rs"]
mod settings_window;

#[cfg(feature = "e2e")]
const HOOKS_NOTICE: &str = "this build carries the end-to-end hooks";
#[cfg(feature = "e2e")]
fn hooks_notice(mode: Option<&str>) -> Option<&'static str> {
    (mode == Some("1")).then_some(HOOKS_NOTICE)
}
#[cfg(feature = "e2e")]
pub(crate) fn warn_end_to_end_build() {
    if let Some(notice) = hooks_notice(std::env::var("ALEF_E2E").ok().as_deref()) {
        eprintln!("{notice}");
    }
}
#[cfg(all(test, feature = "e2e"))]
#[test]
fn the_notice_of_the_hooks_is_given_only_in_an_end_to_end_run() {
    assert_eq!(
        hooks_notice(Some("1")),
        Some("this build carries the end-to-end hooks")
    );
    assert_eq!(hooks_notice(Some("0")), None);
    assert_eq!(hooks_notice(None), None);
}

#[cfg(not(feature = "e2e"))]
pub(crate) fn warn_end_to_end_build() {}

pub(crate) fn install_tls() -> Result<(), Failure> {
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .map_err(|_| Failure::Runtime("Failed to configure the Servo TLS provider".to_owned()))
}

/// Runs the application; the result is the exit code the application asked for.
pub(crate) async fn launch(arguments: Vec<OsString>) -> Result<u8, Failure> {
    let process_args = arguments.clone();
    alef_runtime::keep_shaders_in(runtime_home().join("cache").join("shaders"));
    match parse_args(arguments).map_err(Failure::Usage)? {
        Command::Help => {
            println!("{USAGE}");
            return Ok(0);
        }
        Command::Permissions(command) => {
            print!(
                "{}",
                permissions::run(&command, &store()).map_err(Failure::Usage)?
            );
            return Ok(0);
        }
        Command::Ai(command) => {
            print!("{}", permissions::run_ai(&command).map_err(Failure::Usage)?);
            return Ok(0);
        }
        Command::Runtime(command) => {
            print!(
                "{}",
                runtimes::command::run(&command).map_err(Failure::runtime_store)?
            );
            return Ok(0);
        }
        Command::Consent { request, answer } => {
            install_tls()?;
            consent_window::run(&request, &answer, DEFAULT_ICON.to_vec())
                .await
                .map_err(Failure::Runtime)?;
            return Ok(0);
        }
        Command::Trust { request, answer } => {
            install_tls()?;
            trust_window::run(&request, &answer, DEFAULT_ICON.to_vec())
                .await
                .map_err(Failure::Runtime)?;
            return Ok(0);
        }
        Command::Install {
            package,
            trust_key,
            allow_unsigned,
        } => {
            let message = alef_launch::install::install(&package, trust_key, allow_unsigned)
                .await
                .map_err(|e| install_failure(e))?;
            println!("{message}");
            return Ok(0);
        }
        Command::Uninstall { id, purge_data } => {
            alef_launch::install::uninstall(&id, purge_data).map_err(install_failure)?;
            return Ok(0);
        }
        Command::Apps { json } => {
            println!(
                "{}",
                alef_launch::install::apps(json).map_err(install_failure)?
            );
            return Ok(0);
        }
        Command::AppsUi => {
            install_tls()?;
            apps_window::run(DEFAULT_ICON.to_vec())
                .await
                .map_err(Failure::Runtime)?;
            return Ok(0);
        }
        Command::Settings { json } => {
            println!(
                "{}",
                settings_window::print_current(json).map_err(Failure::Usage)?
            );
            return Ok(0);
        }
        Command::SettingsSet { code } => {
            println!(
                "{}",
                settings_window::settings_set_line(&code).map_err(Failure::Usage)?
            );
            return Ok(0);
        }
        Command::SettingsUi => {
            install_tls()?;
            settings_window::run(DEFAULT_ICON.to_vec())
                .await
                .map_err(Failure::Runtime)?;
            return Ok(0);
        }
        Command::AppsExport { app, archive } => {
            let (identity, data_dir) = app_data_dir(Path::new(&app)).map_err(Failure::Usage)?;
            let stats =
                alef_launch::apps::data::export_app_data(&data_dir, &identity.app_id, &archive)
                    .map_err(Failure::Usage)?;
            println!(
                "Exported {} files ({} bytes) to {}",
                stats.files,
                stats.bytes,
                archive.display()
            );
            return Ok(0);
        }
        Command::AppsImport {
            app,
            archive,
            confirm_red,
            json,
        } => {
            if !confirm_red {
                return Err(Failure::Usage(
                    "import replaces app data; pass --confirm-red to proceed".into(),
                ));
            }
            let (identity, data_dir) = app_data_dir(Path::new(&app)).map_err(Failure::Usage)?;
            let stats = alef_launch::apps::data::import_app_data(&identity, &data_dir, &archive)
                .map_err(Failure::Usage)?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "files": stats.files,
                        "bytes": stats.bytes,
                        "backup": stats.backup.as_deref().map(|p| p.display().to_string()),
                    })
                );
            } else {
                println!(
                    "Imported {} files ({} bytes) from {}",
                    stats.files,
                    stats.bytes,
                    archive.display()
                );
                if let Some(backup) = &stats.backup {
                    println!("Previous data kept in {}", backup.display());
                }
            }
            return Ok(0);
        }
        Command::Control(command) => {
            let base = super::warm::endpoint::session_base();
            let printed = alef_launch::control::client::run(&base, command)
                .map_err(|error| Failure::Runtime(format!("CONTROL_FAILED: {error}")))?;
            if !printed.is_empty() {
                println!("{printed}");
            }
            return Ok(0);
        }
        Command::Broker { no_tray } => {
            return super::warm::broker::run_broker(no_tray);
        }
        Command::WarmSpare {
            kind,
            spare_id,
            endpoint,
        } => {
            return super::warm::spare::run_spare(kind, spare_id, endpoint).await;
        }
        Command::Warm { command, json } => {
            return super::warm::control::warm_command(command, json);
        }
        Command::Run(launch) => {
            mark("args-parsed");
            // The warm attempt comes before the cold path and never changes it: a proven
            // decline falls through to the unchanged cold run below.
            if may_try_warm(relaunch::replaces_pid()) {
                if let Some(code) = super::warm::try_run_warm(&process_args, &launch)? {
                    return Ok(code);
                }
            }
            return run_cold(process_args, launch).await;
        }
    }
}

/// A process that replaces another (update or `app.relaunch`) must run cold so `prepare_app`
/// waits for the predecessor to release its single-instance claim; a warm spare started earlier
/// never saw `ALEF_UPDATE_REPLACES_PID`.
fn may_try_warm(replaces_pid: u32) -> bool {
    replaces_pid == 0
}

/// The cold run path, unchanged by the warm attempt that may have preceded it.
async fn run_cold(
    process_args: Vec<OsString>,
    launch: alef_launch::args::Launch,
) -> Result<u8, Failure> {
    match resolve_run(process_args, launch).await? {
        ResolvedRun::Exit(code) => Ok(code),
        ResolvedRun::Run(run) => {
            let prepared = match app_run::prepare_app(run).await? {
                Ok(prepared) => prepared,
                Err(code) => return Ok(code),
            };
            let (result, finish) = app_run::cold_loop(prepared);
            app_run::finish_app(finish, result).await
        }
    }
}

/// Resolves the application the user named by path or installed id into its identity and data
/// directory: the same resolution the runtime does (`<base>/alef-packages/<token>` for a
/// package, `<base>/<id>` for a directory; `ALEF_APP_HOME` wins, else the OS local data base).
fn app_data_dir(app: &Path) -> Result<(alef_core::security::consent::Identity, PathBuf), String> {
    use alef_launch::apps::{data::identity_dirs, AppsIndex};
    let home = alef_launch::consent::runtime_home();
    let description = AppsIndex::new(&home, &alef_launch::consent::store()).describe(app)?;
    let identity = description.identity;
    let (data_dir, _, _) = identity_dirs(&identity)?;
    Ok((identity, data_dir))
}

/// Resolves the launch target into the shared pipeline input, or an exit a relaunch
/// decision already produced. Exactly the order the cold path always had. Also the
/// entry of the warm spare: it re-resolves the client's argv in its own process.
pub(crate) async fn resolve_run(
    process_args: Vec<OsString>,
    launch: alef_launch::args::Launch,
) -> Result<ResolvedRun, Failure> {
    if let alef_launch::install::RunTarget::Id(id) =
        alef_launch::install::run_target(&launch.target, launch.positional)
    {
        return run_installed(&id, launch, process_args).await;
    }
    #[cfg(feature = "e2e")]
    if alef_launch::install::print_run_target_hook(&launch.target) {
        return Ok(ResolvedRun::Exit(0));
    }
    let loaded = match source::load(&launch.target) {
        Ok(loaded) => loaded,
        Err(failure) => {
            return match load_failure_exit(failure, &process_args).await {
                Ok(code) => Ok(ResolvedRun::Exit(code)),
                Err(failure) => Err(failure),
            };
        }
    };
    match loaded {
        ApplicationSource::Directory { dir } => {
            launch.check(false).map_err(Failure::Usage)?;
            app_run::run_directory(process_args, launch, dir).await
        }
        ApplicationSource::Package(prepared) => {
            launch.check(true).map_err(Failure::Usage)?;
            app_run::run_package(process_args, launch, prepared).await
        }
    }
}

/// Directory source runtime compatibility check. The relaunched child receives
/// `process_args` verbatim: `--devtools[=PORT]` is already carried there when the user gave
/// it (retained with `--dev-url`, absent otherwise), and appending a synthesized flag could
/// land after a URL (parser refuses) or after `--` (silently becomes an app argument).
pub(crate) async fn relaunch_directory(
    requirement: &str,
    process_args: &[OsString],
) -> Result<u8, Failure> {
    match relaunch::runtime::attempt(requirement, process_args).await {
        Ok(code) => Ok(code),
        Err(relaunch::runtime::AttemptFailure::Incompatible(detail)) => {
            Err(Failure::Usage(format!("RUNTIME_INCOMPATIBLE: {detail}")))
        }
        Err(relaunch::runtime::AttemptFailure::Start(reason)) => Err(Failure::Runtime(format!(
            "RUNTIME_RELAUNCH_FAILED: {reason}"
        ))),
    }
}

/// A failed load: the runtime relaunch decision comes before the diagnostic (the same
/// rule the package path follows).
async fn load_failure_exit(failure: LoadFailure, process_args: &[OsString]) -> Result<u8, Failure> {
    if let Some(requirement) = failure.runtime_requirement.clone() {
        // The relaunch decision comes before the diagnostic; an impossible relaunch
        // falls back to the original failure with its category and exit code.
        match relaunch::runtime::attempt(&requirement, process_args).await {
            Ok(code) => return Ok(code),
            Err(relaunch::runtime::AttemptFailure::Incompatible(_)) => {}
            Err(relaunch::runtime::AttemptFailure::Start(reason)) => {
                return Err(Failure::Runtime(format!(
                    "RUNTIME_RELAUNCH_FAILED: {reason}"
                )));
            }
        }
    }
    Err(Failure::load(failure))
}

/// The `alef run <ID>` path: the recorded package through the same pipeline as a path.
async fn run_installed(
    id: &str,
    launch: alef_launch::args::Launch,
    process_args: Vec<OsString>,
) -> Result<ResolvedRun, Failure> {
    let mut resolved = None;
    let loaded = alef_launch::install::run_id(id, &mut |path| {
        resolved = Some(path.to_owned());
        source::load(path)
    });
    // The end-to-end hook reports the package the record resolved to, without starting it.
    if let Some(path) = resolved {
        #[cfg(feature = "e2e")]
        if alef_launch::install::print_run_target_hook(&path) {
            return Ok(ResolvedRun::Exit(0));
        }
        #[cfg(not(feature = "e2e"))]
        drop(path);
    }
    let loaded = match loaded {
        Ok(loaded) => loaded,
        Err(alef_launch::install::RunLaunchFailure::Resolve(error)) => {
            return Err(install_failure(error));
        }
        Err(alef_launch::install::RunLaunchFailure::Load(failure)) => {
            return match load_failure_exit(failure, &process_args).await {
                Ok(code) => Ok(ResolvedRun::Exit(code)),
                Err(failure) => Err(failure),
            };
        }
    };
    match loaded {
        ApplicationSource::Directory { dir } => {
            launch.check(false).map_err(Failure::Usage)?;
            app_run::run_directory(process_args, launch, dir).await
        }
        ApplicationSource::Package(prepared) => {
            launch.check(true).map_err(Failure::Usage)?;
            app_run::run_package(process_args, launch, prepared).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_trust_and_consent_subcommands_reach_their_windows_without_touching_a_source() {
        let trust = parse_args(["trust", "in", "out"].map(OsString::from)).unwrap();
        assert!(matches!(
            trust,
            Command::Trust {
                request: _,
                answer: _
            }
        ));
        let consent = parse_args(["consent", "in", "out"].map(OsString::from)).unwrap();
        assert!(matches!(
            consent,
            Command::Consent {
                request: _,
                answer: _
            }
        ));
    }

    #[test]
    fn a_replacement_process_never_tries_the_warm_path() {
        assert!(!may_try_warm(42));
        assert!(may_try_warm(0));
    }

    #[test]
    fn identity_dirs_use_authority_token_for_packages_and_id_for_directories() {
        use alef_core::security::{authority::Authority, consent::Identity};
        use alef_launch::apps::data::identity_dirs;

        let dir_id = Identity {
            app_id: "org.example.dir".into(),
            signer: Some("dir:/tmp/app".into()),
        };
        let (dir_data, _, _) = identity_dirs(&dir_id).unwrap();
        assert_eq!(
            dir_data.file_name().and_then(|n| n.to_str()),
            Some("org.example.dir")
        );
        assert!(!dir_data.to_string_lossy().contains("alef-packages"));

        let fp_a = "a".repeat(64);
        let pkg_a = Identity {
            app_id: "org.example.pkg".into(),
            signer: Some(format!("pkg-signed:{fp_a}")),
        };
        let token_a = Authority::SignedPackage { fingerprint: fp_a }
            .package_token("org.example.pkg")
            .unwrap();
        let (pkg_a_data, _, _) = identity_dirs(&pkg_a).unwrap();
        assert_eq!(
            pkg_a_data
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str()),
            Some("alef-packages")
        );
        assert_eq!(
            pkg_a_data.file_name().and_then(|n| n.to_str()),
            Some(token_a.as_str())
        );

        let fp_b = "b".repeat(64);
        let pkg_b = Identity {
            app_id: "org.example.pkg".into(),
            signer: Some(format!("pkg-signed:{fp_b}")),
        };
        let (pkg_b_data, _, _) = identity_dirs(&pkg_b).unwrap();
        assert_ne!(pkg_a_data, pkg_b_data);
        assert_ne!(
            pkg_a_data.file_name().and_then(|n| n.to_str()),
            Some("org.example.pkg")
        );

        let digest = "c".repeat(64);
        let unsigned = Identity {
            app_id: "org.example.pkg".into(),
            signer: Some(format!("pkg-unsigned:{digest}")),
        };
        let token_u = Authority::UnsignedPackage {
            archive_digest: digest,
        }
        .package_token("org.example.pkg")
        .unwrap();
        let (u_data, _, _) = identity_dirs(&unsigned).unwrap();
        assert_eq!(
            u_data.file_name().and_then(|n| n.to_str()),
            Some(token_u.as_str())
        );
    }
}
