use meari_core::builtin::{ExclusionRule, MAX_EXCLUSION_RULES};
use meari_core::index::IndexError;
use rusqlite::{Connection, Transaction, params};

use super::{backend, require_vault};

pub(super) fn list(conn: &Connection, vault_id: &str) -> Result<Vec<String>, IndexError> {
    require_vault(conn, vault_id)?;
    let mut statement = conn
        .prepare(
            "SELECT pattern FROM vault_exclusions
             WHERE vault_id = ?1
             ORDER BY pattern COLLATE BINARY ASC",
        )
        .map_err(backend)?;
    let mut rows = statement.query([vault_id]).map_err(backend)?;
    let mut patterns = Vec::new();
    while let Some(row) = rows.next().map_err(backend)? {
        patterns.push(row.get(0).map_err(backend)?);
    }
    Ok(patterns)
}

pub(super) fn add(
    transaction: &Transaction<'_>,
    vault_id: &str,
    rule: &ExclusionRule,
) -> Result<(), IndexError> {
    require_vault(transaction, vault_id)?;
    add_in_tx(transaction, vault_id, rule.as_str())
}

pub(super) fn add_in_tx(
    transaction: &Transaction<'_>,
    vault_id: &str,
    canonical_pattern: &str,
) -> Result<(), IndexError> {
    let exists: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM vault_exclusions WHERE vault_id = ?1 AND pattern = ?2)",
            params![vault_id, canonical_pattern],
            |row| row.get(0),
        )
        .map_err(backend)?;
    if exists {
        return Ok(());
    }

    let count: i64 = transaction
        .query_row(
            "SELECT COUNT(*) FROM vault_exclusions WHERE vault_id = ?1",
            [vault_id],
            |row| row.get(0),
        )
        .map_err(backend)?;
    let count = usize::try_from(count)
        .map_err(|error| IndexError::Backend(format!("exclusion count out of range: {error}")))?;
    if count >= MAX_EXCLUSION_RULES {
        return Err(IndexError::ExclusionLimitExceeded {
            vault_id: vault_id.to_owned(),
            limit: MAX_EXCLUSION_RULES,
        });
    }

    transaction
        .execute(
            "INSERT INTO vault_exclusions (vault_id, pattern) VALUES (?1, ?2)",
            params![vault_id, canonical_pattern],
        )
        .map_err(backend)?;
    // Bump filter_gen so any in-flight sync round using the prior filter drops stale local_hash
    // caches when committing its batch.
    bump_filter_gen(transaction, vault_id)
}

pub(super) fn remove(
    transaction: &Transaction<'_>,
    vault_id: &str,
    rule: &ExclusionRule,
) -> Result<(), IndexError> {
    require_vault(transaction, vault_id)?;
    let deleted = transaction
        .execute(
            "DELETE FROM vault_exclusions WHERE vault_id = ?1 AND pattern = ?2",
            params![vault_id, rule.as_str()],
        )
        .map_err(backend)?;
    if deleted == 0 {
        return Ok(());
    }
    bump_filter_gen(transaction, vault_id)?;
    // Clear local_hash for entries matched by the removed rule so the next scan re-hashes them
    // instead of trusting cached hashes from while the rule was active.
    invalidate_matching_hashes(transaction, vault_id, rule)
}

fn invalidate_matching_hashes(
    transaction: &Transaction<'_>,
    vault_id: &str,
    rule: &ExclusionRule,
) -> Result<(), IndexError> {
    let mut matching = Vec::new();
    {
        let mut select = transaction
            .prepare(
                "SELECT parent_dir, name FROM entries
                 WHERE vault_id = ?1 AND local_hash IS NOT NULL",
            )
            .map_err(backend)?;
        let mut rows = select.query([vault_id]).map_err(backend)?;
        while let Some(row) = rows.next().map_err(backend)? {
            let parent_dir: String = row.get(0).map_err(backend)?;
            let name: String = row.get(1).map_err(backend)?;
            if rule.matches(&parent_dir, &name) {
                matching.push((parent_dir, name));
            }
        }
    }
    if matching.is_empty() {
        return Ok(());
    }
    let mut update = transaction
        .prepare(
            "UPDATE entries SET local_hash = NULL
             WHERE vault_id = ?1 AND parent_dir = ?2 AND name = ?3",
        )
        .map_err(backend)?;
    for (parent_dir, name) in matching {
        update
            .execute(params![vault_id, parent_dir, name])
            .map_err(backend)?;
    }
    Ok(())
}

pub(super) fn set_filter_preset(
    transaction: &Transaction<'_>,
    vault_id: &str,
    enabled: bool,
) -> Result<(), IndexError> {
    let current: i64 = match transaction.query_row(
        "SELECT filter_preset FROM vaults WHERE vault_id = ?1",
        [vault_id],
        |row| row.get(0),
    ) {
        Ok(value) => value,
        Err(rusqlite::Error::QueryReturnedNoRows) => {
            return Err(IndexError::VaultNotFound(vault_id.to_owned()));
        }
        Err(error) => return Err(backend(error)),
    };
    let was_enabled = match current {
        0 => false,
        1 => true,
        value => {
            return Err(IndexError::Backend(format!(
                "invalid filter_preset value: {value}"
            )));
        }
    };
    if was_enabled == enabled {
        return Ok(());
    }
    transaction
        .execute(
            "UPDATE vaults SET filter_preset = ?2 WHERE vault_id = ?1",
            params![vault_id, i64::from(enabled)],
        )
        .map_err(backend)?;
    bump_filter_gen(transaction, vault_id)?;
    if was_enabled && !enabled {
        // Disabling the built-in filter can expose previously ignored files, so invalidate all
        // cached local_hash values for this vault to force a clean re-hash.
        transaction
            .execute(
                "UPDATE entries SET local_hash = NULL
                 WHERE vault_id = ?1 AND local_hash IS NOT NULL",
                [vault_id],
            )
            .map_err(backend)?;
    }
    Ok(())
}

fn bump_filter_gen(transaction: &Transaction<'_>, vault_id: &str) -> Result<(), IndexError> {
    transaction
        .execute(
            "UPDATE vaults SET filter_gen = filter_gen + 1 WHERE vault_id = ?1",
            [vault_id],
        )
        .map_err(backend)?;
    Ok(())
}
