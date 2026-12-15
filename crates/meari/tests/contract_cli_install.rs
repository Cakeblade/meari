//! Contract tests for `meari install` and `meari uninstall` (docs/plans/M6.md "M6-d 설계" d-01,
//! Y9, Y10, M6-0 measurements; docs/data-spec.md §5 state folder): on Windows they write and
//! remove the logon autostart value, the notification source key, and its icon; on Linux the
//! systemd user unit. The fake host plays the registry and the running executable, so the tests
//! never touch the real registry or home folder. One Windows test drives the real registry
//! adapter under a throwaway `HKCU\Software\Classes\Meari.Test.<random>` key.
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(dead_code, reason = "the other command-line tests share this setup")]
mod cli_support;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use meari::{EXIT_ERROR, EXIT_OK};
use meari_storage::memory::InMemoryObjectStore;

use cli_support::{Device, Output, TestResult};

fn expect_ok(output: &Output, what: &str) -> TestResult {
    if output.code != EXIT_OK {
        return Err(format!("{what} failed: {output:?}").into());
    }
    Ok(())
}

fn path_text(path: &Path) -> TestResult<&str> {
    Ok(path.to_str().ok_or("non-UTF-8 path")?)
}

/// A folder holding a fake `meari` executable (and, when asked, the tray beside it).
fn binaries(with_tray: bool) -> TestResult<(tempfile::TempDir, PathBuf)> {
    let dir = tempfile::tempdir()?;
    let suffix = std::env::consts::EXE_SUFFIX;
    let exe = dir.path().join(format!("meari{suffix}"));
    std::fs::write(&exe, b"")?;
    if with_tray {
        std::fs::write(dir.path().join(format!("meari-tray{suffix}")), b"")?;
    }
    Ok((dir, exe))
}

/// The settings `meari install` looks for in the state folder.
fn write_settings(device: &Device) -> TestResult {
    std::fs::write(
        device.state_dir().join("config.toml"),
        format!(
            "device_name = \"pc-a\"\n\n[remote]\nendpoint = \"{}\"\nbucket = \"{}\"\n",
            cli_support::ENDPOINT,
            cli_support::BUCKET
        ),
    )?;
    let credentials = device.state_dir().join("credentials");
    std::fs::write(
        &credentials,
        "access_key_id = \"key\"\nsecret_access_key = \"secret\"\n",
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&credentials, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[cfg(windows)]
mod windows {
    use std::os::windows::process::CommandExt as _;
    use std::process::Command;

    use meari::{Host as _, RegistryValue, SystemHost, UserRegistry as _};

    use super::*;
    use crate::cli_support::{FakeRegistry, Input, run_meari_input, state_args, sync_vars};

    const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const APPROVED: &str =
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
    const AUMID: &str = r"Software\Classes\AppUserModelId\Meari.Tray";

    fn string(registry: &FakeRegistry, key: &str, name: &str) -> TestResult<Option<String>> {
        Ok(match registry.get(key, name)? {
            Some(RegistryValue::String(text)) => Some(text),
            Some(other) => return Err(format!("{key}\\{name} is not a string: {other:?}").into()),
            None => None,
        })
    }

    /// `"<tray>" --start-daemon --state-dir "<state>"` for a state folder without a trailing
    /// backslash.
    fn run_value(bin: &Path, state: &Path) -> TestResult<String> {
        Ok(format!(
            "\"{}\" --start-daemon --state-dir \"{}\"",
            path_text(&bin.join("meari-tray.exe"))?,
            path_text(state)?
        ))
    }

    fn icon_bytes() -> TestResult<Vec<u8>> {
        Ok(std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/meari-icon.png"),
        )?)
    }

    async fn install(device: &Device, exe: &Path) -> TestResult<Output> {
        device.run_installed(&[], &["install"], exe).await
    }

    #[tokio::test]
    async fn install_writes_the_autostart_and_the_notification_source() -> TestResult {
        let store = Arc::new(InMemoryObjectStore::new());
        let device = Device::new("pc-a", &store)?;
        write_settings(&device)?;
        let (bin, exe) = binaries(true)?;

        let output = install(&device, &exe).await?;
        expect_ok(&output, "install")?;
        let registry = &device.registry;
        assert_eq!(
            string(registry, RUN, "Meari")?,
            Some(run_value(bin.path(), device.state_dir())?)
        );
        assert_eq!(
            string(registry, AUMID, "DisplayName")?.as_deref(),
            Some("Meari")
        );
        let icon = device.state_dir().join("meari.png");
        assert_eq!(
            string(registry, AUMID, "IconUri")?.as_deref(),
            Some(path_text(&icon)?)
        );
        assert_eq!(
            string(registry, AUMID, "IconBackgroundColor")?.as_deref(),
            Some("0")
        );
        assert_eq!(
            std::fs::read(&icon)?,
            icon_bytes()?,
            "the icon is the shipped PNG"
        );
        assert_eq!(
            registry.get(APPROVED, "Meari")?,
            None,
            "no startup-app record is made"
        );
        assert!(
            output.stdout.contains("meari-tray"),
            "how to start now: {output:?}"
        );
        assert!(
            output.stdout.contains("Unregister-ScheduledTask"),
            "the fixed note about old tasks: {output:?}"
        );
        assert!(
            !output.stdout.contains("meari setup"),
            "settings are complete: {output:?}"
        );

        // Again: the same values, quietly.
        let before = registry.dump();
        let again = install(&device, &exe).await?;
        expect_ok(&again, "install again")?;
        assert_eq!(registry.dump(), before);
        assert!(!again.stdout.contains("previous"), "{again:?}");
        Ok(())
    }

    #[tokio::test]
    async fn installing_for_another_state_folder_replaces_and_names_the_old_command() -> TestResult
    {
        let store = Arc::new(InMemoryObjectStore::new());
        let first = Device::new("pc-a", &store)?;
        let mut second = Device::new("pc-a", &store)?;
        second.registry = Arc::clone(&first.registry);
        let (bin, exe) = binaries(true)?;

        expect_ok(&install(&first, &exe).await?, "first install")?;
        let replaced = install(&second, &exe).await?;
        expect_ok(&replaced, "second install")?;
        assert_eq!(
            string(&second.registry, RUN, "Meari")?,
            Some(run_value(bin.path(), second.state_dir())?)
        );
        assert!(
            replaced.stdout.contains("previous")
                && replaced.stdout.contains(path_text(first.state_dir())?),
            "the old command line is named: {replaced:?}"
        );

        // Uninstalling from the second folder also removes the first folder's icon, which the
        // registration pointed to before.
        install(&first, &exe).await?;
        expect_ok(
            &second.run_installed(&[], &["uninstall"], &exe).await?,
            "uninstall",
        )?;
        assert!(
            !first.state_dir().join("meari.png").exists(),
            "no orphaned icon"
        );
        Ok(())
    }

    /// `meari --state-dir <dir> install` with a fresh registry, returning the Run value.
    async fn run_value_for(state: &str, extra_vars: &[(&str, &str)]) -> TestResult<Option<String>> {
        let store = Arc::new(InMemoryObjectStore::new());
        let registry = FakeRegistry::new();
        let (_bin, exe) = binaries(true)?;
        let mut vars = sync_vars("pc-a");
        for (name, value) in extra_vars {
            vars.insert((*name).to_owned(), (*value).into());
        }
        let argv = if state.is_empty() {
            vec!["meari".into(), "install".into()]
        } else {
            state_args(Path::new(state), &["install"])
        };
        let input = Input {
            registry: Some(Arc::clone(&registry)),
            exe: Some(exe),
            ..Input::default()
        };
        let output = run_meari_input(&store, vars, argv, input).await?;
        expect_ok(&output, &format!("install for {state:?}"))?;
        string(&registry, RUN, "Meari")
    }

    /// What `meari config` shows as the state folder when the binary gets this raw command line.
    fn state_dir_of_raw(arguments: &str) -> TestResult<String> {
        let output = Command::new(env!("CARGO_BIN_EXE_meari"))
            .raw_arg(arguments)
            .arg("config")
            .output()?;
        let stdout = String::from_utf8(output.stdout)?;
        stdout
            .lines()
            .find_map(|line| line.strip_prefix("state_dir = "))
            .map(str::to_owned)
            .ok_or_else(|| format!("no state_dir in {stdout:?}").into())
    }

    #[tokio::test]
    async fn the_state_folder_survives_the_command_line_quoting() -> TestResult {
        let root = tempfile::tempdir()?;
        let root_text = path_text(root.path())?;
        let cases = [
            format!(r"{root_text}\with space"),
            format!(r"{root_text}\trailing backslash\"),
            format!(r"{root_text}\한글 폴더"),
        ];
        for state in cases {
            std::fs::create_dir_all(&state)?;
            let value = run_value_for(&state, &[]).await?.ok_or("no Run value")?;
            let arguments = value
                .split_once(" --start-daemon ")
                .map(|(_, rest)| rest)
                .ok_or_else(|| format!("no --start-daemon in {value}"))?;
            let through_windows = state_dir_of_raw(arguments)?;
            let direct = Command::new(env!("CARGO_BIN_EXE_meari"))
                .arg("--state-dir")
                .arg(&state)
                .arg("config")
                .output()?;
            let direct = String::from_utf8(direct.stdout)?;
            let direct = direct
                .lines()
                .find_map(|line| line.strip_prefix("state_dir = "))
                .ok_or("no state_dir")?;
            assert_eq!(through_windows, direct, "{state:?} through {value:?}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn the_default_state_folder_is_left_out_and_others_are_named() -> TestResult {
        let local = tempfile::tempdir()?;
        let local_text = path_text(local.path())?;
        let default = run_value_for("", &[("LOCALAPPDATA", local_text)])
            .await?
            .ok_or("no Run value")?;
        assert!(
            default.ends_with("\" --start-daemon"),
            "no --state-dir: {default}"
        );

        let chosen = local.path().join("chosen");
        std::fs::create_dir_all(&chosen)?;
        let from_env = run_value_for(
            "",
            &[
                ("LOCALAPPDATA", local_text),
                ("MEARI_STATE_DIR", path_text(&chosen)?),
            ],
        )
        .await?
        .ok_or("no Run value")?;
        assert!(
            from_env.ends_with(&format!("--state-dir \"{}\"", path_text(&chosen)?)),
            "MEARI_STATE_DIR is written out: {from_env}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_startup_app_switched_off_is_left_off() -> TestResult {
        let store = Arc::new(InMemoryObjectStore::new());
        let (_bin, exe) = binaries(true)?;
        for (record, off) in [
            (vec![0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], true),
            (vec![0x07, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], true),
            (vec![0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], false),
            (vec![0x06, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], false),
            (Vec::new(), false),
        ] {
            let device = Device::new("pc-a", &store)?;
            write_settings(&device)?;
            let value = RegistryValue::Binary(record.clone());
            device.registry.set(APPROVED, "Meari", &value)?;
            let output = install(&device, &exe).await?;
            expect_ok(&output, &format!("install with {record:02x?}"))?;
            assert_eq!(
                device.registry.get(APPROVED, "Meari")?,
                Some(value),
                "untouched"
            );
            assert!(
                string(&device.registry, RUN, "Meari")?.is_some(),
                "Run is written"
            );
            assert_eq!(
                output.stdout.contains("Startup apps"),
                off,
                "{record:02x?}: {output:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn without_the_tray_beside_meari_nothing_is_written() -> TestResult {
        let store = Arc::new(InMemoryObjectStore::new());
        let device = Device::new("pc-a", &store)?;
        let (_bin, exe) = binaries(false)?;
        let output = install(&device, &exe).await?;
        assert_eq!(output.code, EXIT_ERROR, "{output:?}");
        assert!(output.stderr.contains("meari-tray"), "{output:?}");
        assert!(device.registry.dump().is_empty(), "nothing in the registry");
        assert!(!device.state_dir().join("meari.png").exists());
        Ok(())
    }

    #[tokio::test]
    async fn uninstall_removes_only_what_meari_wrote() -> TestResult {
        let store = Arc::new(InMemoryObjectStore::new());
        let device = Device::new("pc-a", &store)?;
        let (_bin, exe) = binaries(true)?;
        let other = RegistryValue::String(r#""C:\Other\other.exe" --quiet"#.to_owned());
        device.registry.set(RUN, "OtherApp", &other)?;
        let sibling = r"Software\Classes\AppUserModelId\Meari.Tray2";
        device.registry.set(
            sibling,
            "DisplayName",
            &RegistryValue::String("Other".to_owned()),
        )?;
        expect_ok(&install(&device, &exe).await?, "install")?;
        device.registry.set(
            APPROVED,
            "Meari",
            &RegistryValue::Binary(vec![0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
        )?;

        for round in 0..2 {
            let output = device.run_installed(&[], &["uninstall"], &exe).await?;
            expect_ok(&output, &format!("uninstall {round}"))?;
            assert_eq!(device.registry.get(RUN, "Meari")?, None);
            assert_eq!(device.registry.get(APPROVED, "Meari")?, None);
            assert!(!device.registry.key_exists(AUMID), "the source key is gone");
            assert!(!device.state_dir().join("meari.png").exists());
            assert_eq!(device.registry.get(RUN, "OtherApp")?, Some(other.clone()));
            assert!(device.registry.key_exists(sibling), "Meari.Tray2 stays");
        }
        Ok(())
    }

    #[tokio::test]
    async fn settings_are_checked_from_the_files_by_install_only() -> TestResult {
        let store = Arc::new(InMemoryObjectStore::new());
        let device = Device::new("pc-a", &store)?;
        let (_bin, exe) = binaries(true)?;

        // Every variable is set (sync_vars), but a logon start would not see the shell's.
        let output = install(&device, &exe).await?;
        expect_ok(&output, "install without setting files")?;
        assert!(output.stdout.contains("meari setup"), "{output:?}");

        let uninstalled = device.run_installed(&[], &["uninstall"], &exe).await?;
        expect_ok(&uninstalled, "uninstall")?;

        std::fs::write(device.state_dir().join("config.toml"), "not toml\n")?;
        let broken = install(&device, &exe).await?;
        assert_eq!(broken.code, EXIT_ERROR, "{broken:?}");
        assert!(
            device.registry.dump().is_empty(),
            "nothing written: {:?}",
            device.registry.dump()
        );
        expect_ok(
            &device.run_installed(&[], &["uninstall"], &exe).await?,
            "uninstall with a broken config.toml",
        )?;
        Ok(())
    }

    /// Deletes the throwaway test key however the test ends.
    struct TestKey(String);

    impl Drop for TestKey {
        fn drop(&mut self) {
            if let Some(registry) = SystemHost.user_registry() {
                registry.delete_key(&self.0).ok();
            }
        }
    }

    #[test]
    fn the_real_registry_adapter_treats_missing_keys_and_values_as_absent() -> TestResult {
        let host = SystemHost;
        let registry = host.user_registry().ok_or("no registry on Windows")?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let guard = TestKey(format!(
            r"Software\Classes\Meari.Test.{}.{stamp}",
            std::process::id()
        ));
        let key = guard.0.as_str();
        let child = format!(r"{key}\Child");

        assert_eq!(registry.get(key, "Missing")?, None, "missing key");
        registry.delete_value(key, "Missing")?;
        registry.delete_key(key)?;

        let text = RegistryValue::String("Meari".to_owned());
        let bytes = RegistryValue::Binary(vec![0x03, 0, 1]);
        registry.set(&child, "Text", &text)?;
        registry.set(key, "Bytes", &bytes)?;
        assert_eq!(registry.get(&child, "Text")?, Some(text));
        assert!(
            registry.get(&child.to_uppercase(), "TEXT")?.is_some(),
            "case-insensitive"
        );
        assert_eq!(registry.get(key, "Bytes")?, Some(bytes));
        assert_eq!(registry.get(key, "Missing")?, None, "missing value");

        registry.delete_value(key, "Bytes")?;
        registry.delete_value(key, "Bytes")?;
        assert_eq!(registry.get(key, "Bytes")?, None);
        registry.delete_key(key)?;
        assert_eq!(registry.get(&child, "Text")?, None, "the subtree is gone");
        registry.delete_key(key)?;
        assert!(
            registry.delete_key("").is_err(),
            "HKCU itself is never deleted"
        );
        Ok(())
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    const MARKER: &str = "# Written by meari install; meari uninstall removes this file.";

    fn unit_in(config: &Path) -> PathBuf {
        config.join("systemd").join("user").join("meari.service")
    }

    /// Runs with `HOME` and `XDG_CONFIG_HOME` set as given.
    async fn run(
        device: &Device,
        args: &[&str],
        exe: &Path,
        home: &Path,
        xdg: Option<&str>,
    ) -> TestResult<Output> {
        let home = path_text(home)?;
        device
            .run_installed(&[("HOME", Some(home)), ("XDG_CONFIG_HOME", xdg)], args, exe)
            .await
    }

    /// A systemd double-quoted word: `\`, `"`, `%`, and `$` escaped.
    fn quoted(text: &str) -> String {
        let escaped = text
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%")
            .replace('$', "$$");
        format!("\"{escaped}\"")
    }

    #[tokio::test]
    async fn install_writes_a_marked_user_unit() -> TestResult {
        let store = Arc::new(InMemoryObjectStore::new());
        let device = Device::new("pc-a", &store)?;
        write_settings(&device)?;
        let home = tempfile::tempdir()?;
        let (_bin, exe) = binaries(false)?;

        let output = run(&device, &["install"], &exe, home.path(), None).await?;
        expect_ok(&output, "install")?;
        let unit = unit_in(&home.path().join(".config"));
        let text = std::fs::read_to_string(&unit)?;
        assert_eq!(text.lines().next(), Some(MARKER), "{text}");
        let exec = format!(
            "ExecStart={} --state-dir {} daemon",
            quoted(path_text(&exe)?),
            quoted(path_text(device.state_dir())?)
        );
        assert!(text.lines().any(|line| line == exec), "{exec} in\n{text}");
        for line in [
            "Environment=MALLOC_ARENA_MAX=2",
            "Environment=MALLOC_MMAP_THRESHOLD_=131072",
            "Environment=MALLOC_TRIM_THRESHOLD_=131072",
            "WantedBy=default.target",
        ] {
            assert!(
                text.lines().any(|unit_line| unit_line == line),
                "{line} in\n{text}"
            );
        }
        assert!(!text.contains("EnvironmentFile"), "{text}");
        assert_eq!(
            std::fs::metadata(&unit)?.permissions().mode() & 0o777,
            0o644
        );
        assert!(
            output
                .stdout
                .contains("systemctl --user enable --now meari"),
            "{output:?}"
        );

        // Again with another state folder: replaced, the old command line named.
        let other = Device::new("pc-a", &store)?;
        let replaced = run(&other, &["install"], &exe, home.path(), None).await?;
        expect_ok(&replaced, "install for another state folder")?;
        assert!(
            replaced.stdout.contains("previous")
                && replaced.stdout.contains(path_text(device.state_dir())?),
            "{replaced:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn xdg_config_home_is_used_only_when_absolute() -> TestResult {
        let store = Arc::new(InMemoryObjectStore::new());
        let device = Device::new("pc-a", &store)?;
        let home = tempfile::tempdir()?;
        let xdg = tempfile::tempdir()?;
        let (_bin, exe) = binaries(false)?;

        let absolute = run(
            &device,
            &["install"],
            &exe,
            home.path(),
            Some(path_text(xdg.path())?),
        )
        .await?;
        expect_ok(&absolute, "install with XDG_CONFIG_HOME")?;
        assert!(unit_in(xdg.path()).exists());

        let relative = run(
            &device,
            &["install"],
            &exe,
            home.path(),
            Some("relative/config"),
        )
        .await?;
        expect_ok(&relative, "install with a relative XDG_CONFIG_HOME")?;
        assert!(unit_in(&home.path().join(".config")).exists());
        Ok(())
    }

    #[tokio::test]
    async fn paths_are_escaped_for_systemd_or_refused() -> TestResult {
        let store = Arc::new(InMemoryObjectStore::new());
        let home = tempfile::tempdir()?;
        let root = tempfile::tempdir()?;
        let (_bin, exe) = binaries(false)?;
        let unit = unit_in(&home.path().join(".config"));

        let odd = root.path().join("a b").join("$x%y\"z\\w");
        std::fs::create_dir_all(&odd)?;
        let argv_state = path_text(&odd)?;
        let installed = cli_support::run_meari_input(
            &store,
            {
                let mut vars = cli_support::sync_vars("pc-a");
                vars.insert("HOME".to_owned(), path_text(home.path())?.into());
                vars
            },
            cli_support::state_args(&odd, &["install"]),
            cli_support::Input {
                registry: None,
                exe: Some(exe.clone()),
                ..cli_support::Input::default()
            },
        )
        .await?;
        expect_ok(&installed, "install with an odd state folder")?;
        let text = std::fs::read_to_string(&unit)?;
        assert!(
            text.contains(&format!("--state-dir {} daemon", quoted(argv_state))),
            "{text}"
        );

        // A line break in the state folder, and `$` in the executable path, are refused.
        std::fs::remove_file(&unit)?;
        let broken = root.path().join("line\nbreak");
        std::fs::create_dir_all(&broken)?;
        let (dollar_bin, _) = binaries(false)?;
        let dollar_dir = dollar_bin.path().join("$bin");
        std::fs::create_dir_all(&dollar_dir)?;
        let dollar_exe = dollar_dir.join("meari");
        std::fs::write(&dollar_exe, b"")?;
        for (state, exe) in [(&broken, &exe), (&odd, &dollar_exe)] {
            let mut vars = cli_support::sync_vars("pc-a");
            vars.insert("HOME".to_owned(), path_text(home.path())?.into());
            let refused = cli_support::run_meari_input(
                &store,
                vars,
                cli_support::state_args(state, &["install"]),
                cli_support::Input {
                    exe: Some(exe.clone()),
                    ..cli_support::Input::default()
                },
            )
            .await?;
            assert_eq!(refused.code, EXIT_ERROR, "{state:?} {exe:?}: {refused:?}");
            assert!(!unit.exists(), "no unit for {state:?} {exe:?}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn units_meari_did_not_write_are_left_alone() -> TestResult {
        let store = Arc::new(InMemoryObjectStore::new());
        let device = Device::new("pc-a", &store)?;
        let home = tempfile::tempdir()?;
        let (_bin, exe) = binaries(false)?;
        let unit = unit_in(&home.path().join(".config"));
        let dir = unit.parent().ok_or("no unit folder")?;
        std::fs::create_dir_all(dir)?;

        // A unit the user wrote.
        let own = "[Service]\nExecStart=/usr/bin/meari daemon\n";
        std::fs::write(&unit, own)?;
        for args in [&["install"][..], &["uninstall"][..]] {
            let output = run(&device, args, &exe, home.path(), None).await?;
            assert_eq!(output.code, EXIT_ERROR, "{args:?}: {output:?}");
            assert_eq!(std::fs::read_to_string(&unit)?, own, "{args:?} left it");
        }

        // A masked unit (a link to /dev/null).
        std::fs::remove_file(&unit)?;
        std::os::unix::fs::symlink("/dev/null", &unit)?;
        for args in [&["install"][..], &["uninstall"][..]] {
            let output = run(&device, args, &exe, home.path(), None).await?;
            assert_eq!(output.code, EXIT_ERROR, "{args:?}: {output:?}");
            assert!(
                std::fs::symlink_metadata(&unit)?.file_type().is_symlink(),
                "{args:?} left the link"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn uninstall_removes_the_marked_unit_even_with_broken_settings() -> TestResult {
        let store = Arc::new(InMemoryObjectStore::new());
        let device = Device::new("pc-a", &store)?;
        let home = tempfile::tempdir()?;
        let (_bin, exe) = binaries(false)?;
        expect_ok(
            &run(&device, &["install"], &exe, home.path(), None).await?,
            "install",
        )?;
        std::fs::write(device.state_dir().join("config.toml"), "not toml\n")?;

        for round in 0..2 {
            let output = run(&device, &["uninstall"], &exe, home.path(), None).await?;
            expect_ok(&output, &format!("uninstall {round}"))?;
            assert!(!unit_in(&home.path().join(".config")).exists());
            assert!(
                output
                    .stdout
                    .contains("systemctl --user disable --now meari"),
                "how to stop the running unit: {output:?}"
            );
        }
        Ok(())
    }
}
