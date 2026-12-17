//! SPV / chain-storage lifecycle: wiring the wallet backend, starting and
//! stopping chain sync, and clearing per-network SPV and database state.

use super::*;

impl AppContext {
    /// Delete the cached chain-sync data (headers, filters, blocks, masternode
    /// state, peers) for this network so the next connection re-syncs from
    /// scratch.
    ///
    /// Only the upstream `dash-spv` `DiskStorageManager` files under the
    /// per-network SPV directory are removed; the wallet databases (which live
    /// outside that directory) and the shielded commitment tree are left
    /// intact — clearing the chain cache must never touch funds or secrets. The
    /// "Clear SPV Data" control is enabled only while sync is stopped, so the
    /// `DiskStorageManager` has released its file lock and the deletes do not
    /// race a live writer. A missing directory (never synced) is success.
    pub fn clear_spv_data(&self) -> Result<(), TaskError> {
        clear_spv_chain_storage(&self.data_dir, self.network)
    }

    pub async fn clear_network_database(self: &Arc<Self>) -> Result<(), TaskError> {
        let backend = self
            .wallet_backend()
            .map_err(|_| TaskError::WalletDataClearUnavailable)?;

        // Exclude storage preparation and FinishUnwire for the whole wipe.
        // Lock order: `prepare_gate` -> `shielded_lifecycle` -> `identity_record_lock`.
        let prepare_gate = self
            .try_lock_prepare_gate()
            .map_err(|_| TaskError::WalletDataClearShieldedBusy { source: None })?;
        if self.migration_status().state().is_in_progress() {
            return Err(TaskError::WalletDataClearShieldedBusy { source: None });
        }

        // Exclude wallet unlocks, create/import saves, imported-key imports,
        // hydration eager seed re-stores, upstream registrations, bootstraps,
        // shielded binds, payments and lazy legacy secret re-wraps for the whole
        // wipe. Upstream's admission covers only the shielded reset.
        let _shielded_exclusion = backend.try_exclude_shielded_operations()?;
        #[cfg(test)]
        backend.clear_test_pause_point().await;

        // Reset the upstream shielded coordinator first (it quiesces its sync
        // loop and empties the per-network store). On any failure stop before
        // deleting anything: upstream requires its caller to keep its own data
        // when the reset fails, and a failed reset may have run part-way.
        if let Err(error) = backend.clear_shielded(self.data_dir()).await {
            tracing::warn!(%error, "Clear Database stopped: the shielded reset failed");
            return Err(error);
        }

        // F60: permanently delete every wallet's secret-bearing state so the
        // "delete all local data" promise holds — wallets must NOT rehydrate
        // on next launch and encrypted seeds must NOT persist. Clear the
        // persisted state (seed-envelope vault, wallet-meta + single-key
        // sidecars, shielded notes, session cache) BEFORE the in-memory maps
        // below, so a mid-failure crash cannot strand current state. The
        // pre-update database remains a read-only recovery artifact. The
        // upstream (watch-only) persistor rows have no seed; they are removed
        // after the identity keys below and before the shielded exclusion
        // ends, and a failure is reported.
        let ClearAllOutcome {
            upstream_ids,
            hd_seed_hashes,
            failures: wallet_failures,
        } = backend.forget_all_wallets_local();
        let mut failures: Vec<TaskError> = wallet_failures;
        // D4d: drain the DashPay k/v sidecar. The Global-scoped overlays
        // (blocked / rejected markers, timestamps, reverse address map)
        // share the `det:dashpay:` prefix and come out in one sweep. The
        // per-contact private memos and address-index cursors now live in
        // each owner's `DetScope::Identity` scope (Wave 2 promotion), which
        // the Global sweep cannot reach — so fan the per-owner clear out
        // over the identity index.
        let kv = backend.kv();
        match kv.list(DetScope::Global, Some("det:dashpay:")) {
            Ok(keys) => {
                for k in keys {
                    if let Err(source) = kv.delete(DetScope::Global, &k) {
                        tracing::warn!(key = %k, error = ?source, "DashPay sidecar delete failed");
                        failures.push(TaskError::DashpaySidecarStorage { source });
                    }
                }
            }
            Err(source) => {
                tracing::warn!(error = ?source, "DashPay sidecar listing failed");
                failures.push(TaskError::DashpaySidecarStorage { source });
            }
        }
        let mut identity_keys_cleared = true;
        match self.local_identity_ids() {
            Ok(owners) => {
                for owner in owners {
                    if let Err(e) = backend.dashpay_clear_owner_overlays(&owner) {
                        tracing::warn!(
                            owner = %owner,
                            "DashPay per-owner overlay clear failed: {e:?}"
                        );
                        failures.push(e);
                    }
                    // Wipe each identity's vault keys and det:identity:* records too —
                    // Tier-1 keyless identity keys (incl. masternode voting/owner/payout)
                    // are plaintext-recoverable, so a full wipe must remove them as well.
                    if let Err(e) =
                        self.delete_local_qualified_identity_gated(&owner, &prepare_gate)
                    {
                        tracing::warn!(
                            owner = %owner,
                            "Identity private-key wipe failed during clear: {e:?}"
                        );
                        identity_keys_cleared = false;
                        failures.push(e);
                    }
                }
            }
            Err(e) => {
                // A listing failure skips every per-identity key wipe, so it must
                // surface as an incomplete clear — never a silent success that
                // leaves identity private keys on disk.
                tracing::warn!("Identity index listing for DashPay clear failed: {e:?}");
                identity_keys_cleared = false;
                failures.push(e);
            }
        }

        // Removing a wallet cascades to the identities it owns and drops their
        // stored records, the only list of their vault keys, so it runs after
        // the key wipe above. When that wipe did not complete, the wallets stay
        // so the records do: the clear is incomplete, and clearing again finds
        // every key. Every wallet the upstream manager holds is removed, so a
        // wallet kept by an earlier incomplete clear goes too.
        if identity_keys_cleared {
            let mut wallet_ids: std::collections::BTreeSet<_> = upstream_ids.into_iter().collect();
            wallet_ids.extend(backend.upstream_wallet_ids().await);
            for wallet_id in wallet_ids {
                if let Err(error) = backend.remove_upstream_wallet(&wallet_id).await {
                    tracing::warn!(%error, "Upstream wallet removal failed during clear");
                    failures.push(error);
                }
            }
        } else {
            tracing::warn!(
                "Upstream wallets kept after an incomplete identity key wipe; clear again after a restart"
            );
        }

        // Unlink DET's two retired legacy shielded files. The unlinks are
        // synchronous and scoped strictly to THIS network's spv directory.
        // A failure here must not skip the steps below: upgrade backups hold the
        // wallet data being cleared, so record it and keep going.
        if let Err(error) = cleanup_legacy_shielded_files(&self.data_dir, self.network) {
            tracing::warn!(?error, "Legacy shielded file removal failed during clear");
            failures.push(error);
        }

        if let Err(error) = self.remove_upgrade_backups() {
            tracing::warn!(?error, "Upgrade backup removal failed during clear");
            failures.push(error);
        }

        self.wallet_context().clear();
        self.clear_wallet_search_notices();
        // The per-wallet deletes above ran while the wallets were still loaded,
        // so a warm in flight could write an entry back; none can from here on.
        failures.extend(backend.forget_auth_pubkey_caches(&hd_seed_hashes));

        self.has_wallet.store(false, Ordering::Relaxed);

        // Any secret-bearing delete that failed above means data may survive on
        // disk, so never report a clean wipe. The in-memory maps are still
        // cleared; the typed error tells the user to restart and retry.
        if !failures.is_empty() {
            let failed = failures.len();
            let first_error = Box::new(failures.into_iter().next().expect("failures is non-empty"));
            return Err(TaskError::WalletDataClearIncomplete {
                failed,
                first_error,
            });
        }

        Ok(())
    }

    /// Prepare this network's storage (idempotent) and then start chain sync.
    ///
    /// With [`Self::start_spv_while`] — the same sequence, which the GUI calls
    /// so a Disconnect can overrule it — this is the single chokepoint for
    /// "start SPV" across every entry path: GUI boot auto-start, the manual
    /// Connect button, MCP/CLI standalone boot, and the post-network-switch
    /// restart. Chain sync is a *continuation* of a
    /// completed [`Self::prepare_storage`] — a data dependency inside one
    /// function, not a timing coincidence — so neither the historical
    /// `WalletBackendNotYetWired` fast-fail race nor a start that outruns the
    /// legacy drain is reachable from any of them.
    ///
    /// Both steps are idempotent: storage is prepared at most once per context
    /// (later calls return after observing its completion latch) and the
    /// upstream run loop is spawned at most once (guarded by the backend's start
    /// latch). Chain sync runs asynchronously — progress and success arrive via
    /// the `EventBridge`.
    ///
    /// On failure the SPV connection indicator is flipped to
    /// [`SpvStatus::Error`] before the error is returned, so every caller — GUI
    /// boot auto-start, the manual Connect button, the network-switch restart,
    /// and the MCP/headless path — gets a consistent error state on the
    /// indicator without each having to remember to set it. GUI callers may
    /// additionally show a banner; headless callers need no egui context for
    /// the indicator flip, which is what this method owns.
    pub async fn ensure_wallet_backend_and_start_spv(
        self: &Arc<Self>,
        sender: crate::utils::egui_mpsc::SenderAsync<crate::backend_task::TaskResult>,
    ) -> Result<(), TaskError> {
        self.start_spv_while(sender, || true).await.map(|_| ())
    }

    /// [`Self::ensure_wallet_backend_and_start_spv`] for a start the user can
    /// overrule while it is on its way — see [`WalletBackend::start_while`]
    /// for when `still_wanted` is read.
    ///
    /// Returns whether chain sync is started; `Ok(false)` means the start was
    /// overruled and stood down.
    pub async fn start_spv_while(
        self: &Arc<Self>,
        sender: crate::utils::egui_mpsc::SenderAsync<crate::backend_task::TaskResult>,
        still_wanted: impl Fn() -> bool + Send + Sync,
    ) -> Result<bool, TaskError> {
        if let Err(e) = self.prepare_storage(sender).await {
            self.mark_spv_error(&e);
            return Err(e);
        }
        let backend = self.wallet_backend()?;
        // The start can fail while initializing SPV networking, disk storage,
        // or the client; surface that through both the indicator and result.
        backend
            .start_while(still_wanted)
            .await
            .inspect_err(|e| self.mark_spv_error(e))
    }

    /// Flip the SPV connection indicator to [`SpvStatus::Error`] and record the
    /// failure detail. Safe in every context (GUI and headless) — it touches
    /// only `ConnectionStatus` atomics, never an egui context.
    fn mark_spv_error(&self, error: &TaskError) {
        tracing::error!(error = %error, "Failed to start chain sync");
        self.connection_status
            .set_spv_last_error(Some(format!("{error}")));
        self.connection_status.set_spv_status(SpvStatus::Error);
        self.connection_status.refresh_state();
    }

    /// Stop chain sync IN PLACE, keeping the wired wallet backend so the next
    /// Connect restarts the SAME instance.
    ///
    /// This is the disconnect counterpart to
    /// [`Self::ensure_wallet_backend_and_start_spv`] and the single chokepoint
    /// for "stop SPV". The sequence is:
    ///
    /// 1. Flip the SPV indicator to [`SpvStatus::Stopping`] so the UI shows
    ///    "Disconnecting…" immediately, before the async teardown runs.
    /// 2. Stop the backend IN PLACE ([`WalletBackend::stop_in_place`]): stop the
    ///    upstream chain-sync run loop and quiesce the three coordinators, but
    ///    KEEP the `WalletBackend` (and its `Arc<SqlitePersister>`) wired in the
    ///    AppContext slot, re-arming the one-shot start latch and coordinator
    ///    gate so the same instance can restart. The backend is NOT shut down or
    ///    unwired here.
    /// 3. Flip the indicator to [`SpvStatus::Stopped`] and clear the live peer
    ///    count, sync progress, and last error; re-arm the quorum gate and the
    ///    one-shot identity-sweep flag; then recompute the overall state — which
    ///    lands on `Disconnected` now that SPV is inactive.
    ///
    /// Restart-in-place is deliberate: because the persister DB is never closed
    /// and reopened, the next same-network Connect fast-paths on the populated
    /// slot and restarts on the re-armed latch, so a reconnect cannot hit
    /// `WalletStorageError::AlreadyOpen` — impossible by construction, no release
    /// barrier needed. Full teardown ([`WalletBackend::shutdown`], which quiesces
    /// the coordinators so the persister can drop) is reserved for context
    /// retirement or application exit. A GUI network switch keeps the outgoing
    /// context cached and forgets its secrets. GUI app-close first drains tracked
    /// tasks, then shuts down all retained backends; if tasks time out, it forgets
    /// secrets without racing those tasks with destructive wallet teardown.
    ///
    /// Idempotent: a call with no wired backend still settles the indicator on
    /// `Stopped`/`Disconnected`. The teardown is async (upstream `stop_in_place`
    /// is async), so GUI callers dispatch this via `AppAction::StopSpv` rather
    /// than blocking the frame loop. That dispatch claims the stop synchronously
    /// with
    /// [`ConnectionStatus::begin_spv_stop`](crate::context::connection_status::ConnectionStatus::begin_spv_stop)
    /// (button disables on the click frame, second click deduped); the redundant
    /// `Stopping` flip here keeps direct callers self-contained.
    pub async fn stop_spv(self: &Arc<Self>) {
        self.connection_status.set_spv_status(SpvStatus::Stopping);
        self.connection_status.refresh_state();

        // Restart-in-place disconnect: keep the `WalletBackend` (and its
        // `Arc<SqlitePersister>`) wired in the AppContext slot — do NOT unwire
        // or drop it. `stop_in_place` stops the SPV run loop and
        // quiesces the three coordinators while leaving the backend + persister
        // alive, and re-arms the start latch + coordinator gate so the next
        // same-network Connect restarts on the SAME instance (the reconnect
        // reuses it via `ensure_wallet_backend`'s populated-slot fast path).
        // See this method's doc comment for why the reconnect cannot hit
        // `WalletStorageError::AlreadyOpen`.
        //
        // Restart-in-place runtime safety: all three upstream coordinators clear
        // their cancel slot under a `background_generation` guard, so a rapid
        // reconnect cannot leak an uncancellable / duplicate sync loop.
        //
        // TODO(dash-spv#824): restart-in-place fully recreates the upstream DashSpvClient
        // in SpvRuntime::run(), opening a reinit window. A block arriving at tip during
        // that window can freeze dash-spv's filter committed_height one block below
        // permanently → is_synced() stuck false → UI stuck on "Syncing…". Upstream bug:
        // dashpay/rust-dashcore#824; DET's reconnect is the trigger. DET-side mitigations:
        // quiesce header/block intake until filter init completes, or add a stall watchdog.
        if let Ok(backend) = self.wallet_backend() {
            backend.stop_in_place().await;
        }

        self.connection_status.set_spv_status(SpvStatus::Stopped);
        self.connection_status.set_spv_connected_peers(0);
        self.connection_status.set_spv_sync_progress(None);
        self.connection_status.set_spv_last_error(None);
        // Re-arm the quorum gate so the next reconnect re-syncs the masternode
        // list on the same backend instance (`stop_in_place` keeps the backend
        // wired). Leaving the flag set would let early proof calls through
        // before quorums exist again, re-triggering the DAPI self-ban storm.
        self.connection_status.set_masternodes_ready(false);
        // Re-arm the automatic identity sweep so it runs once per session.
        self.identity_autodiscovery_fired
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.connection_status.refresh_state();
    }

    /// Stop chain sync on a network that is not the active one.
    ///
    /// The same in-place stop as [`Self::stop_spv`], minus the indicator
    /// updates: the connection status is shared between networks and reports the
    /// active one.
    pub async fn stop_background_spv(self: &Arc<Self>) {
        if let Ok(backend) = self.wallet_backend() {
            backend.stop_in_place().await;
        }
        self.identity_autodiscovery_fired
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
}
