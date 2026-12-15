//! Contract tests for `meari vault remote` (docs/modules/frontend/interface.md §5② "원격 볼트
//! 목록", §1; docs/plans/M6.md "M6-b 설계" b-01a): the vaults in the bucket, read straight from
//! the remote without a daemon, joined with this device's registrations.
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(dead_code, reason = "the other command-line tests share this setup")]
mod cli_support;

use std::sync::Arc;

use meari::{EXIT_ERROR, EXIT_OK};
use meari_core::index::RemoteIdentity;
use meari_core::storage::ObjectStore as _;
use meari_storage::memory::InMemoryObjectStore;

use cli_support::{BUCKET, Device, ENDPOINT, Output, TestResult, VAULT, normalized, path_str};

fn header() -> String {
    let remote = RemoteIdentity::new(ENDPOINT, BUCKET);
    format!("bucket {} at {}", remote.bucket(), remote.endpoint())
}

fn expect_ok(output: &Output) -> TestResult {
    if output.code != EXIT_OK {
        return Err(format!("the command failed: {output:?}").into());
    }
    Ok(())
}

/// Registers vault `id` on `device`'s vault folder with one file and syncs it to the bucket.
async fn publish(device: &Device, id: &str) -> TestResult {
    device.write(&format!("{id}.txt"), id.as_bytes())?;
    expect_ok(
        &device
            .run(&["vault", "add", id, path_str(device.vault_dir())?])
            .await?,
    )?;
    expect_ok(&device.run(&["sync", id]).await?)
}

/// `UTC YYYY-MM-DD HH:MM`.
fn is_minute(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 16
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            4 | 7 => *byte == b'-',
            10 => *byte == b' ',
            13 => *byte == b':',
            _ => byte.is_ascii_digit(),
        })
}

#[tokio::test]
async fn vaults_show_their_time_size_and_this_devices_folder() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let ours = Device::new("pc-a", &store)?;
    publish(&ours, VAULT).await?;
    let theirs = Device::new("pc-b", &store)?;
    publish(&theirs, "notes").await?;
    let objects = store.list("vaults/").await?;

    let output = ours.run(&["vault", "remote"]).await?;
    expect_ok(&output)?;
    let mut lines = output.stdout.lines();
    assert_eq!(lines.next(), Some(header().as_str()), "{output:?}");
    let rows: Vec<Vec<&str>> = lines.map(|line| line.split('\t').collect()).collect();
    let ids: Vec<&str> = rows.iter().filter_map(|row| row.first().copied()).collect();
    assert_eq!(ids, ["notes", VAULT], "{output:?}");
    let our_path = normalized(ours.vault_dir())?;
    for row in &rows {
        let [id, modified, size, path] = row.as_slice() else {
            return Err(format!("not four columns: {row:?}").into());
        };
        let object = objects
            .iter()
            .find(|object| object.key == format!("vaults/{id}/manifest"))
            .ok_or("listed vault without its manifest object")?;
        assert!(is_minute(modified), "{modified}");
        assert_eq!(*size, object.size.to_string(), "{id}");
        let expected = if *id == VAULT { our_path.as_str() } else { "-" };
        assert_eq!(*path, expected, "{id}");
    }
    Ok(())
}

#[tokio::test]
async fn an_empty_bucket_says_so_under_the_header() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;

    let output = device.run(&["vault", "remote"]).await?;
    expect_ok(&output)?;
    assert_eq!(
        output.stdout,
        format!("{}\nno vaults in the bucket\n", header())
    );
    Ok(())
}

#[tokio::test]
async fn a_new_device_without_a_state_database_lists_the_bucket() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let other = Device::new("pc-b", &store)?;
    publish(&other, VAULT).await?;
    let fresh = Device::new("pc-a", &store)?;

    let output = fresh.run(&["vault", "remote"]).await?;
    expect_ok(&output)?;
    let row = output
        .stdout
        .lines()
        .nth(1)
        .ok_or("no vault row")?
        .split('\t')
        .collect::<Vec<_>>();
    assert_eq!(row.first(), Some(&VAULT));
    assert_eq!(row.last(), Some(&"-"), "nothing is registered here");
    assert!(
        !fresh.state_dir().join("state.db").exists(),
        "listing creates no state database"
    );
    Ok(())
}

#[tokio::test]
async fn missing_remote_settings_are_an_error() -> TestResult {
    let store = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("pc-a", &store)?;

    let output = device
        .run_with(&[("MEARI_S3_BUCKET", None)], &["vault", "remote"])
        .await?;
    assert_eq!(output.code, EXIT_ERROR, "{output:?}");
    assert!(output.stderr.contains("MEARI_S3_BUCKET"), "{output:?}");
    assert!(output.opened.is_empty(), "no store was opened");
    Ok(())
}
