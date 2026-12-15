//! Contract tests for the remote vault listing of the JSON API (docs/modules/frontend/interface.md
//! §5② "원격 볼트 목록"; docs/plans/M6.md "M6-b 설계" b-01a): manifest keys under `vaults/`
//! joined with this device's registrations. Requests go straight into the router on real time.
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(dead_code, reason = "the other HTTP layer tests share this setup")]
mod web_support;

use axum::http::StatusCode;
use meari_core::api::{ApiErrorCode, RemoteVaultDto, RemoteVaultListResponse};
use meari_core::storage::ObjectStore as _;

use web_support::{
    Failure, Point, TestResult, Web, expect_error, expect_json, normalized, other_remote,
    trash_manifest,
};

const URI: &str = "/api/v1/remote-vaults";

async fn listing(web: &Web) -> TestResult<Vec<RemoteVaultDto>> {
    let response: RemoteVaultListResponse =
        expect_json(web.get(URI).await?, StatusCode::OK).await?;
    Ok(response.vaults)
}

#[tokio::test]
async fn only_manifest_keys_are_listed_in_id_order_with_their_size_and_time() -> TestResult {
    let web = Web::start()?;
    for id in ["papers", "archive", "notes"] {
        web.put_manifest(id, &trash_manifest(Vec::new())).await?;
    }
    // Keys that are not manifests of valid vault ids are left out.
    web.put_raw("vaults/index.json", b"{}".to_vec()).await?;
    web.put_raw("vaults/Bad/manifest", b"x".to_vec()).await?;
    web.put_raw("vaults/x/junk", b"x".to_vec()).await?;
    web.put_blob(b"some content").await?;
    let objects = web.store.list("vaults/").await?;

    let vaults = listing(&web).await?;
    let ids: Vec<&str> = vaults.iter().map(|vault| vault.vault_id.as_str()).collect();
    assert_eq!(ids, ["archive", "notes", "papers"]);
    for vault in &vaults {
        let key = format!("vaults/{}/manifest", vault.vault_id);
        let object = objects
            .iter()
            .find(|object| object.key == key)
            .ok_or("listed vault without its manifest object")?;
        assert_eq!(vault.manifest_size, object.size, "{key}");
        assert_eq!(vault.last_modified_ms, object.last_modified_ms, "{key}");
        assert_eq!(vault.local_path, None, "nothing is registered here");
    }
    Ok(())
}

#[tokio::test]
async fn only_vaults_registered_on_the_daemons_remote_show_their_path() -> TestResult {
    let web = Web::start()?;
    for id in ["papers", "notes", "photos"] {
        web.put_manifest(id, &trash_manifest(Vec::new())).await?;
    }
    let papers = web.vault("papers")?;
    let photos = web.folder("photos")?;
    web.register("photos", &photos, &other_remote())?;

    let vaults = listing(&web).await?;
    let paths: Vec<(&str, Option<&str>)> = vaults
        .iter()
        .map(|vault| (vault.vault_id.as_str(), vault.local_path.as_deref()))
        .collect();
    let papers = normalized(&papers)?;
    assert_eq!(
        paths,
        [
            ("notes", None),
            ("papers", Some(papers.as_str())),
            ("photos", None),
        ],
        "a vault registered on another remote is not this bucket's vault here"
    );
    Ok(())
}

#[tokio::test]
async fn an_empty_bucket_lists_nothing() -> TestResult {
    let web = Web::start()?;
    web.vault("papers")?;
    assert!(
        listing(&web).await?.is_empty(),
        "no manifests in the bucket"
    );
    Ok(())
}

#[tokio::test]
async fn a_failed_listing_says_whether_trying_again_can_help() -> TestResult {
    let web = Web::start()?;
    web.put_manifest("papers", &trash_manifest(Vec::new()))
        .await?;

    web.store.fail(Point::List, Some(Failure::Unauthorized))?;
    let error = expect_error(
        web.get(URI).await?,
        StatusCode::INTERNAL_SERVER_ERROR,
        ApiErrorCode::Internal,
    )
    .await?;
    assert!(!error.message.is_empty(), "the error says why");

    web.store.fail(Point::List, Some(Failure::Transient))?;
    let error = expect_error(
        web.get(URI).await?,
        StatusCode::SERVICE_UNAVAILABLE,
        ApiErrorCode::Unavailable,
    )
    .await?;
    assert!(!error.message.is_empty(), "the error says why");

    web.store.fail(Point::List, None)?;
    assert_eq!(listing(&web).await?.len(), 1, "it works again");
    Ok(())
}
