use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;

use meari_core::builtin::DefaultGcPlanner;
use meari_core::storage::ObjectStore;
use meari_engine::gc::{
    Collector, GcBlock, GcControl, GcError, GcMode, GcOptions, GcOutcome, GcReport, GcSkip, GcStop,
    GcTrigger, SystemGcClock,
};
use meari_storage::codec::EnvelopeManifestCodec;
use tokio_util::sync::CancellationToken;

use crate::args::Gc;
use crate::settings::{GcSettings, RemoteSettings, read_config};
use crate::{CommandResult, EXIT_ERROR, EXIT_OK, Host, ShutdownSignal, output_error, state};

pub(super) async fn run(
    host: &dyn Host,
    state_dir: Option<PathBuf>,
    input: &Gc,
    stdout: &mut dyn Write,
) -> CommandResult<u8> {
    let state_dir = state::resolve_dir(host, state_dir)?;
    let config = read_config(state_dir.as_deref()).await?.unwrap_or_default();
    let timing = GcSettings::resolve(&config, Some(&input.gc_timing));
    let (settings, device_name) = RemoteSettings::resolve(host, state_dir.as_deref(), config)
        .await?
        .sync_settings()?;
    let mut options = GcOptions::new(&device_name);
    options.retention_ms = i64::try_from(timing.retention.value.parsed.as_millis())
        .map_err(|_| "trash retention must fit in i64 milliseconds".to_owned())?;
    options.grace_ms = i64::try_from(timing.grace.value.parsed.as_millis())
        .map_err(|_| "GC grace must fit in i64 milliseconds".to_owned())?;
    let mode = if input.dry_run {
        GcMode::DryRun
    } else {
        GcMode::Run
    };
    let store = host
        .open_store(settings)
        .map_err(|error| format!("could not open remote store: {error}"))?;
    let report = run_until(&collector(store), &options, mode, host.shutdown_signal())
        .await
        .map_err(|error| error.to_string())?;
    write_report(stdout, mode, &report).map_err(|error| output_error(&error))
}

pub(super) fn collector(store: Arc<dyn ObjectStore>) -> Collector {
    Collector {
        store,
        codec: Arc::new(EnvelopeManifestCodec::default()),
        gc_planner: Arc::new(DefaultGcPlanner),
    }
}

async fn run_until(
    collector: &Collector,
    options: &GcOptions,
    mode: GcMode,
    shutdown_signal: ShutdownSignal,
) -> Result<GcReport, GcError> {
    let control = GcControl {
        cancel: CancellationToken::new(),
        clock: Arc::new(SystemGcClock::new()),
    };
    let running = collector.run_gc(options, GcTrigger::Forced, mode, &control);
    tokio::pin!(running);
    tokio::select! {
        biased;
        () = shutdown_signal => {
            control.cancel.cancel();
            // The run releases its lease before returning.
            running.await
        }
        result = &mut running => result,
    }
}

fn write_report(stdout: &mut dyn Write, mode: GcMode, report: &GcReport) -> io::Result<u8> {
    if mode == GcMode::DryRun {
        write!(stdout, "dry run: ")?;
    }
    let code = write_outcome(stdout, &report.outcome)?;
    let pruned = report.pruned.iter().map(|(_, count)| count).sum::<usize>();
    let trash_action = match mode {
        GcMode::Run => "removed",
        GcMode::DryRun => "to remove",
    };
    writeln!(stdout, "  manifests: {}", report.manifests)?;
    writeln!(stdout, "  trash entries {trash_action}: {pruned}")?;
    writeln!(stdout, "  blobs listed: {}", report.blobs_listed)?;
    match mode {
        GcMode::Run => {
            writeln!(
                stdout,
                "  deletable: {} blobs, {} bytes",
                report.deletable, report.deletable_bytes
            )?;
            writeln!(
                stdout,
                "  deleted: {} blobs, {} bytes",
                report.deleted, report.deleted_bytes
            )?;
        }
        GcMode::DryRun => writeln!(
            stdout,
            "  would delete: {} blobs, {} bytes",
            report.deletable, report.deletable_bytes
        )?,
    }
    if let GcOutcome::DeletionBlocked(blocks) = &report.outcome {
        for block in blocks {
            write_block(stdout, block)?;
        }
    }
    for vault in &report.prune_failed {
        writeln!(stdout, "  not pruned: {vault}")?;
    }
    Ok(code)
}

fn write_outcome(stdout: &mut dyn Write, outcome: &GcOutcome) -> io::Result<u8> {
    match outcome {
        GcOutcome::Completed => {
            writeln!(stdout, "completed")?;
            Ok(EXIT_OK)
        }
        GcOutcome::Skipped(reason) => {
            match reason {
                GcSkip::LeaseHeld { holder } => writeln!(stdout, "skipped: lease held by {holder}"),
                GcSkip::LeaseContended => writeln!(stdout, "skipped: lease contended"),
                GcSkip::Cooldown { .. } => writeln!(stdout, "skipped: cooldown"),
                GcSkip::UnknownLease => writeln!(stdout, "skipped: unknown lease format"),
            }?;
            Ok(EXIT_OK)
        }
        GcOutcome::DeletionBlocked(_) => {
            writeln!(stdout, "deletion blocked")?;
            Ok(EXIT_ERROR)
        }
        GcOutcome::Stopped(reason) => {
            let reason = match reason {
                GcStop::LeaseLost => "lease lost",
                GcStop::LeaseExpiring => "lease expiring",
                GcStop::ClockJump => "clock jump",
                GcStop::BatchTooSlow => "batch too slow",
                GcStop::Cancelled => "cancelled",
            };
            writeln!(stdout, "stopped: {reason}")?;
            Ok(EXIT_ERROR)
        }
    }
}

fn write_block(stdout: &mut dyn Write, block: &GcBlock) -> io::Result<()> {
    match block {
        GcBlock::UnknownKey(key) => writeln!(stdout, "  blocked: unknown key {key}"),
        GcBlock::UnreadableManifest {
            vault_id,
            transient,
        } => {
            let kind = if *transient { "transient" } else { "permanent" };
            writeln!(
                stdout,
                "  blocked: unreadable manifest of {vault_id} ({kind})"
            )
        }
    }
}
