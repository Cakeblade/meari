use std::io;
use std::time::Duration;

use meari_core::storage::{ETag, StorageError, WriteCondition};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt as _;

use super::{GcError, GcRun, GcSkip, GcTrigger, RunError, put_bytes};

const LEASE_KEY: &str = "gc/lease";
const LEASE_FORMAT: u32 = 1;
const MAX_LEASE_BYTES: u64 = 64 * 1024;

#[derive(Deserialize, Serialize)]
struct Lease {
    format: u32,
    state: LeaseState,
    holder: String,
    acquired_at_ms: i64,
    duration_ms: i64,
    last_completed_at_ms: Option<i64>,
    last_completed_by: Option<String>,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum LeaseState {
    Running,
    Idle,
}

pub(super) struct HeldLease {
    lease: Lease,
    etag: ETag,
}

pub(super) enum LeaseAcquisition {
    Acquired(HeldLease),
    Skipped(GcSkip),
}

enum LeaseRead {
    Missing,
    Unknown,
    Known(Lease, ETag),
}

impl GcRun<'_> {
    pub(super) async fn acquire_lease(
        &self,
        trigger: GcTrigger,
    ) -> Result<LeaseAcquisition, RunError> {
        let now = self.time.remote_now_ms;
        let mut lease = Lease {
            format: LEASE_FORMAT,
            state: LeaseState::Running,
            holder: self.options.device_name.clone(),
            acquired_at_ms: now,
            duration_ms: self.options.lease_ms,
            last_completed_at_ms: None,
            last_completed_by: None,
        };
        let condition = match self.read_lease().await? {
            LeaseRead::Missing => WriteCondition::IfNotExists,
            LeaseRead::Unknown => return Ok(LeaseAcquisition::Skipped(GcSkip::UnknownLease)),
            LeaseRead::Known(previous, etag) => {
                if let Some(reason) = self.lease_skip(&previous, trigger) {
                    return Ok(LeaseAcquisition::Skipped(reason));
                }
                lease.last_completed_at_ms = previous.last_completed_at_ms;
                lease.last_completed_by = previous.last_completed_by;
                WriteCondition::IfMatch(etag)
            }
        };
        self.control.check_cancelled()?;
        match self.write_lease(&lease, condition).await {
            Ok(etag) => Ok(LeaseAcquisition::Acquired(HeldLease { lease, etag })),
            Err(error) => {
                self.control.check_cancelled()?;
                if matches!(error, GcError::Storage(StorageError::PreconditionFailed)) {
                    Ok(LeaseAcquisition::Skipped(GcSkip::LeaseContended))
                } else {
                    Err(error.into())
                }
            }
        }
    }

    async fn read_lease(&self) -> Result<LeaseRead, RunError> {
        let (meta, body) = match self
            .control
            .wait(self.collector.store.get_stream(LEASE_KEY))
            .await?
        {
            Ok(object) => object,
            Err(StorageError::NotFound) => return Ok(LeaseRead::Missing),
            Err(error) => return Err(GcError::from(error).into()),
        };
        if meta.size > MAX_LEASE_BYTES {
            return Ok(LeaseRead::Unknown);
        }
        let mut bytes = Vec::new();
        let size = self
            .control
            .wait(body.take(MAX_LEASE_BYTES + 1).read_to_end(&mut bytes))
            .await?
            .map_err(GcError::from)?;
        if u64::try_from(size).unwrap_or(u64::MAX) > MAX_LEASE_BYTES {
            return Ok(LeaseRead::Unknown);
        }
        let Ok(lease) = serde_json::from_slice::<Lease>(&bytes) else {
            return Ok(LeaseRead::Unknown);
        };
        if lease.format != LEASE_FORMAT || lease.duration_ms <= 0 {
            return Ok(LeaseRead::Unknown);
        }
        Ok(LeaseRead::Known(lease, meta.etag))
    }

    fn lease_skip(&self, lease: &Lease, trigger: GcTrigger) -> Option<GcSkip> {
        let now = i128::from(self.time.remote_now_ms);
        if lease.state == LeaseState::Running
            && now < i128::from(lease.acquired_at_ms) + i128::from(lease.duration_ms)
        {
            return Some(GcSkip::LeaseHeld {
                holder: lease.holder.clone(),
            });
        }
        if trigger == GcTrigger::Scheduled
            && let Some(last_completed_at_ms) = lease.last_completed_at_ms
            && now < i128::from(last_completed_at_ms) + i128::from(self.options.cooldown_ms)
        {
            return Some(GcSkip::Cooldown {
                last_completed_at_ms,
            });
        }
        None
    }

    pub(super) async fn still_holds_lease(&self, held: &HeldLease) -> Result<bool, RunError> {
        let meta = self
            .control
            .wait(self.collector.store.head(LEASE_KEY))
            .await?
            .map_err(GcError::from)?;
        Ok(meta.is_some_and(|meta| meta.etag == held.etag))
    }

    pub(super) fn lease_expiring(&self, now: Duration) -> bool {
        let usable_ms =
            i128::from(self.options.lease_ms) - i128::from(self.options.lease_margin_ms);
        self.time.local.elapsed_ms(now) >= usable_ms
    }

    pub(super) async fn release_lease(
        &self,
        held: HeldLease,
        completed: bool,
    ) -> Result<(), GcError> {
        let HeldLease { mut lease, etag } = held;
        lease.state = LeaseState::Idle;
        if completed {
            lease.last_completed_at_ms = Some(self.time.remote_now_ms);
            lease.last_completed_by = Some(self.options.device_name.clone());
        }
        match self
            .write_lease(&lease, WriteCondition::IfMatch(etag))
            .await
        {
            Ok(_) | Err(GcError::Storage(StorageError::PreconditionFailed)) => Ok(()),
            Err(error) => Err(error),
        }
    }

    async fn write_lease(&self, lease: &Lease, condition: WriteCondition) -> Result<ETag, GcError> {
        let bytes = serde_json::to_vec(lease).map_err(io::Error::other)?;
        put_bytes(self.collector.store.as_ref(), LEASE_KEY, bytes, condition).await
    }
}
