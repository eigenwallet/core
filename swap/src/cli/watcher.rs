use super::advance_refund;
use super::cancel_and_refund::AliceAlreadyRedeemed;
use super::api::SwapLock;
use super::api::tauri_bindings::{BackgroundRefundProgress, TauriBackgroundProgress, TauriEmitter};
use crate::cli::api::tauri_bindings::TauriHandle;
use crate::protocol::bob::BobState;
use crate::protocol::{Database, State};
use anyhow::{Context, Result};
use bitcoin_wallet::Wallet;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use swap_core::bitcoin::ExpiredTimelocks;
use uuid::Uuid;

/// A long running task which watches for changes to timelocks and balance
#[derive(Clone)]
pub struct Watcher {
    wallet: Arc<Wallet>,
    database: Arc<dyn Database + Send + Sync>,
    tauri: Option<TauriHandle>,
    swap_lock: Arc<SwapLock>,
    /// This saves for every running swap the last known timelock status
    cached_timelocks: HashMap<Uuid, Option<ExpiredTimelocks>>,
    /// Swaps whose Bitcoin Alice has redeemed.
    /// The watcher cannot cancel or refund them. The user must resume them to claim the Monero.
    alice_redeemed: HashSet<Uuid>,
}

impl Watcher {
    /// How often to check for changes (in seconds)
    const CHECK_INTERVAL: u64 = 30;

    /// Create a new Watcher
    pub fn new(
        wallet: Arc<Wallet>,
        database: Arc<dyn Database + Send + Sync>,
        tauri: Option<TauriHandle>,
        swap_lock: Arc<SwapLock>,
    ) -> Self {
        Self {
            wallet,
            database,
            cached_timelocks: HashMap::new(),
            alice_redeemed: HashSet::new(),
            tauri,
            swap_lock,
        }
    }

    /// Start running the watcher event loop.
    /// Should be done in a new task using [`tokio::spawn`].
    pub async fn run(mut self) {
        // Note: since this is a daemon, we have to gracefully handle errors
        // (which in our case means logging the error message and trying again later)
        loop {
            tokio::time::sleep(Duration::from_secs(Watcher::CHECK_INTERVAL)).await;

            match self.do_work().await {
                Ok(()) => (),
                Err(error) => {
                    tracing::warn!(error = %format!("{error:#}"), "Watcher daemon encountered error, retrying later")
                }
            }
        }
    }

    /// This function performs the actual work and get's called every [`Watcher::CHECK_INTERVAL`]
    /// seconds.
    ///
    /// Splitting the content of the loop like this allows better error handling.
    async fn do_work(&mut self) -> Result<()> {
        // Fetch the current Bitcoin balance
        let new_balance = self
            .wallet
            .balance_split()
            .await
            .context("Failed to fetch Bitcoin balance, retrying later")?;

        // Emit a balance update event
        self.tauri.emit_balance_update_event(new_balance);

        // Fetch current transactions and timelocks
        let current_swaps = self
            .get_current_swaps()
            .await
            .context("Failed to fetch current transactions, retrying later")?;

        // Check for changes for every current swap
        for (swap_id, state) in current_swaps {
            // Determine if the timelock has expired for the current swap.
            // We intentionally do not skip swaps with a None timelock status, as this represents a valid state.
            // When a swap reaches its final state, the timelock becomes irrelevant, but it is still important to explicitly send None
            // This indicates that the timelock no longer needs to be displayed in the GUI
            let new_timelock_status = state
                .expired_timelocks(self.wallet.clone())
                .await
                .context("Failed to check timelock status")?;

            // Check if the status changed
            if let Some(old_status) = self.cached_timelocks.get(&swap_id) {
                // And send a tauri event if it did
                if *old_status != new_timelock_status {
                    self.tauri
                        .emit_timelock_change_event(swap_id, new_timelock_status);
                }
            } else {
                // If this is the first time we see this swap, send a tauri event, too
                self.tauri
                    .emit_timelock_change_event(swap_id, new_timelock_status);
            }

            // Insert new status
            self.cached_timelocks.insert(swap_id, new_timelock_status);

            // If the swap has to be refunded, do it in the background. A refund or
            // reclaim we published is recorded once final, whatever the timelocks say
            if matches!(
                new_timelock_status,
                Some(ExpiredTimelocks::Cancel { .. }) | Some(ExpiredTimelocks::RemainingRefund)
            ) || matches!(
                state,
                BobState::BtcRefundPublished(_)
                    | BobState::BtcPartialRefundPublished(_)
                    | BobState::BtcReclaimPublished(_)
            ) {
                // If the swap is already refunded, we can skip the refund
                if matches!(
                    state,
                    BobState::BtcRefunded(_)
                        | BobState::BtcWithheld(_)
                        | BobState::BtcMercyPublished(_)
                        | BobState::BtcMercyConfirmed(_)
                        | BobState::BtcReclaimConfirmed(_)
                ) {
                    continue;
                }

                if self.alice_redeemed.contains(&swap_id) {
                    continue;
                }

                // If the swap is already running, we can skip the refund
                // The refund will be handled by the state machine
                if let Some(current_swap_id) = self.swap_lock.get_current_swap_id().await {
                    if current_swap_id == swap_id {
                        continue;
                    }
                }

                // Nothing to do until our cancel, refund or reclaim is final, so leave
                // the swap lock free meanwhile
                if self
                    .awaits_confirmation(&state)
                    .await
                    .context("Failed to check whether a refund step awaits confirmation")?
                {
                    continue;
                }

                if let Err(e) = self.swap_lock.acquire_swap_lock(swap_id).await {
                    tracing::error!(%e, %swap_id, "Watcher failed to refund a swap in the background because another swap is already running");
                    continue;
                }

                let background_process_handle =
                    self.tauri.new_background_process_with_initial_progress(
                        TauriBackgroundProgress::BackgroundRefund,
                        BackgroundRefundProgress { swap_id },
                    );

                // Takes one step only: the next one follows on a later pass
                match advance_refund(swap_id, self.wallet.clone(), self.database.clone()).await {
                    Err(e)
                        if e.downcast_ref::<AliceAlreadyRedeemed>()
                            .is_some() =>
                    {
                        tracing::info!(%swap_id, "Alice redeemed the Bitcoin of this swap, the watcher does not refund it. Resume the swap to claim the Monero");
                        self.alice_redeemed.insert(swap_id);
                    }
                    Err(e) => {
                        tracing::error!(%e, %swap_id, "Watcher failed to refund a swap in the background");

                        // TODO: Emit snackbar error here
                    }
                    Ok(state) => {
                        tracing::info!(%swap_id, %state, "Watcher advanced the refund of a swap in the background");
                    }
                }

                background_process_handle.finish();

                // We have to release the swap lock when we are done
                self.swap_lock.release_swap_lock().await?;
            }
        }

        Ok(())
    }

    /// Whether the cancel, refund or reclaim we published has been seen but is not final yet.
    async fn awaits_confirmation(&self, state: &BobState) -> Result<bool> {
        let status = match state {
            BobState::BtcCancelPublished(state6) => {
                self.wallet
                    .status_of_script(&state6.construct_tx_cancel()?)
                    .await?
            }
            BobState::BtcRefundPublished(state6) | BobState::BtcPartialRefundPublished(state6) => {
                let (refund_tx, _) = state6.construct_best_bitcoin_refund_tx()?;
                self.wallet.status_of_script(&refund_tx).await?
            }
            BobState::BtcReclaimPublished(state6) => {
                self.wallet
                    .status_of_script(&state6.signed_amnesty_transaction()?)
                    .await?
            }
            _ => return Ok(false),
        };
        Ok(status.has_been_seen()
            && !status.is_confirmed_with(self.wallet.finality_confirmations()))
    }

    /// Helper function for fetching the current list of swaps
    async fn get_current_swaps(&self) -> Result<Vec<(Uuid, BobState)>> {
        Ok(self
            .database
            .all()
            .await?
            .into_iter()
            // Filter for BobState
            .filter_map(|(_, uuid, state)| match state {
                State::Bob(bob_state) => Some((uuid, bob_state)),
                _ => None,
            })
            .collect())
    }
}
