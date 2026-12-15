use std::collections::HashMap;

use meari_core::api::RemoteVaultDto;
use meari_core::index::{RemoteIdentity, VaultRecord};
use meari_core::model::parse_manifest_object_key;
use meari_core::storage::ObjectInfo;

/// Joins one `list("vaults/")` with this device's registrations (frontend §5②).
pub(crate) fn remote_vaults(
    objects: &[ObjectInfo],
    local: &[VaultRecord],
    remote: &RemoteIdentity,
) -> Vec<RemoteVaultDto> {
    let local_paths: HashMap<&str, &str> = local
        .iter()
        .filter(|vault| vault.remote == *remote)
        .map(|vault| (vault.vault_id.as_str(), vault.local_path.as_str()))
        .collect();
    let mut vaults: Vec<_> = objects
        .iter()
        .filter_map(|object| {
            let vault_id = parse_manifest_object_key(&object.key)?;
            Some(RemoteVaultDto {
                vault_id: vault_id.to_owned(),
                manifest_size: object.size,
                last_modified_ms: object.last_modified_ms,
                local_path: local_paths.get(vault_id).copied().map(str::to_owned),
            })
        })
        .collect();
    vaults.sort_by(|left, right| left.vault_id.cmp(&right.vault_id));
    vaults
}
