use std::time::Instant;

use meari_core::storage::ETag;

use crate::daemon::outcome::{ErrorClass, RoundOutcome};

use super::{SeenManifest, VaultScheduler, deadline, doubled};

impl VaultScheduler {
    /// Apply the round outcome and schedule the next poll and safety scan.
    pub fn round_finished(&mut self, now: Instant, outcome: RoundOutcome) {
        self.running = false;
        self.safety_base = now;
        self.safety_at = deadline(now, self.safety_interval);
        match outcome {
            RoundOutcome::Completed { etag, retry_soon } => {
                self.mark_seen(etag);
                self.judged_at = None;
                self.drop_approval();
                self.schedule_retry_soon(now, retry_soon);
                self.deferrals.clear_inactive();
            }
            RoundOutcome::NeedsApproval { etag, token } => {
                self.mark_seen(etag);
                self.judged_at = Some(now);
                if self.accept_token.as_deref() != Some(token.as_str()) {
                    self.drop_approval();
                }
            }
            RoundOutcome::Failed(error) => self.schedule_failure(now, error),
            RoundOutcome::LockBusy => {
                self.error_retry_at = Some(deadline(now, self.config.lock_busy_retry));
            }
        }
        self.poll_at = deadline(now, self.poll_interval);
    }

    fn mark_seen(&mut self, etag: Option<ETag>) {
        self.seen_manifest = SeenManifest::Seen(etag);
        self.error_retry_at = None;
        self.transient_interval = self.config.transient_initial;
        // The round read the manifest, so the remote answers again.
        self.poll_interval = self.config.poll_interval;
    }

    fn schedule_retry_soon(&mut self, now: Instant, retry_soon: bool) {
        if retry_soon {
            self.retry_at = Some(deadline(now, self.retry_soon_interval));
            self.retry_soon_interval =
                doubled(self.retry_soon_interval, self.config.retry_soon_max);
        } else {
            self.retry_at = None;
            self.retry_soon_interval = self.config.retry_soon_initial;
        }
    }

    fn schedule_failure(&mut self, now: Instant, error: ErrorClass) {
        match error {
            ErrorClass::Transient => {
                self.error_retry_at = Some(deadline(now, self.transient_interval));
                self.transient_interval =
                    doubled(self.transient_interval, self.config.transient_max);
            }
            ErrorClass::VaultConfig => {
                self.error_retry_at = Some(deadline(now, self.config.vault_config_retry));
            }
            ErrorClass::FileChanging(key) => {
                self.deferrals.defer(now, key, &self.config);
                self.retry_at = Some(now);
            }
            ErrorClass::Cancelled | ErrorClass::VaultRemoved => {}
        }
    }
}
