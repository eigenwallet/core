use crate::cli::SwapEventLoopHandle;
use crate::cli::api::tauri_bindings::LockBitcoinDetails;
use crate::cli::api::tauri_bindings::{TauriEmitter, TauriHandle, TauriSwapProgressEvent};
use crate::common::retry;
use crate::monero;
use crate::monero::MoneroAddressPool;
use crate::network::cooperative_xmr_redeem_after_punish::Response::{Fullfilled, Rejected};
use crate::network::swap_setup::bob::NewSwap;
use crate::protocol::bob::apollo::{self, Apollo, ApolloEncryptionKey, ApolloManagerHandle};
use crate::protocol::bob::common::{
    InfallibleVerifyXmrLockTransaction, InfallibleXmrRedeemable, RecvTransferProof,
    WaitForBtcRedeem, WaitForIncomingXmrLockTransaction, WaitForXmrLockTransactionConfirmation,
    XmrLockTransactionValidity, XmrRedeemable, infallible_wait_for_monero_tx_confirmation,
    keep_bitcoin_tx_published,
};
use crate::protocol::bob::*;
use crate::protocol::{Database, bob};
use anyhow::{Context as AnyContext, Result};
use bitcoin_wallet::Watchable;
use monero_interface::PublishTransaction;
use std::sync::Arc;
use std::time::Duration;
use swap_core::bitcoin::ExpiredTimelocks;
use swap_core::monero::BlockHeight;
use swap_env::env;
use time::OffsetDateTime;
use tokio::select;
use uuid::Uuid;

const PRE_BTC_LOCK_APPROVAL_TIMEOUT_SECS: u64 = 90;

/// Budget for fetching the Monero height and building the Apollo transaction before the approval.
const PRE_BTC_LOCK_PREPARATION_TIMEOUT: Duration = Duration::from_secs(60);

// Alice keeps the swap setup open while we prepare and the user decides.
// The remainder is left for committing the setup.
const _: () = assert!(
    PRE_BTC_LOCK_PREPARATION_TIMEOUT.as_secs() + PRE_BTC_LOCK_APPROVAL_TIMEOUT_SECS + 30
        <= swap_p2p::defaults::SWAP_SETUP_DECISION_TIMEOUT.as_secs()
);

/// How often we re-publish the Monero redeem transaction while waiting for it to confirm.
/// The daemon may forget about the transaction (e.g. after a restart) before it is mined.
const XMR_REDEEM_REPUBLISH_INTERVAL: Duration = Duration::from_secs(60);

/// How often we check that our Bitcoin refund is still in the mempool while waiting for it to confirm.
const BTC_REFUND_REPUBLISH_INTERVAL: Duration = Duration::from_secs(60);

/// How often we manually check for tx_redeem while also waiting on the wallet subscription.
const BTC_REDEEM_FORCE_LOOKUP_INTERVAL_SECS: u64 = 120;

/// Checks whether Alice redeemed the Bitcoin and, if so, finds the Monero lock transaction.
///
/// A swap recovered from an Apollo transaction has no transfer proof.
/// This function scans for the lock transaction with the keys that `TxRedeem` reveals.
///
/// Returns `None` if `TxRedeem` is not on chain or `state` cannot construct it.
async fn check_for_tx_redeem_and_xmr_lock(
    state: &bob::State6,
    bitcoin_wallet: &dyn bitcoin_wallet::BitcoinWallet,
    monero_wallet: &monero::Wallets,
) -> Result<Option<bob::State5>> {
    let Some(s_a) = state.check_for_tx_redeem(bitcoin_wallet).await? else {
        return Ok(None);
    };

    tracing::info!("Alice redeemed the Bitcoin, scanning for the Monero lock transaction");

    let (public_spend_key, private_view_key) = state.xmr_view_keys(&s_a);
    let lock_tx_hash = monero_wallet
        .wait_for_incoming_transfer(
            public_spend_key,
            private_view_key,
            state.xmr,
            state.monero_wallet_restore_blockheight,
        )
        .await
        .context("Failed to find the Monero lock transaction after Alice redeemed the Bitcoin")?;

    Ok(Some(state.redeemed(
        s_a,
        monero::TransferProofMaybeWithTxKey::new_without_tx_key(lock_tx_hash),
    )))
}

/// Polls until Alice's redeem is on chain, then returns the result of [`check_for_tx_redeem_and_xmr_lock`].
/// Logs errors and retries on the next poll.
/// Checks once right away, so a redeem that is already on chain is found without delay.
async fn wait_for_tx_redeem_and_xmr_lock(
    state: &bob::State6,
    bitcoin_wallet: &dyn bitcoin_wallet::BitcoinWallet,
    monero_wallet: &monero::Wallets,
) -> bob::State5 {
    loop {
        match check_for_tx_redeem_and_xmr_lock(state, bitcoin_wallet, monero_wallet).await {
            Ok(Some(state5)) => return state5,
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, "Failed to check for tx_redeem, will retry");
            }
        }

        tokio::time::sleep(Duration::from_secs(BTC_REDEEM_FORCE_LOOKUP_INTERVAL_SECS)).await;
    }
}

/// Identifies states that have already processed the transfer proof.
/// This is used to be able to acknowledge the transfer proof multiple times (if it was already processed).
/// This is necessary because sometimes our acknowledgement might not reach Alice.
pub fn has_already_processed_transfer_proof(state: &BobState) -> bool {
    // This match statement MUST match all states which Bob can enter after receiving the transfer proof.
    // We do not match any of the cancel / refund states because in those, the swap cannot be successful anymore.
    matches!(
        state,
        |BobState::XmrLockTransactionSeen { .. }| BobState::XmrLocked(..)
            | BobState::EncSigReadyToBeSent { .. }
            | BobState::EncSigSent { .. }
            | BobState::BtcRedeemed(..)
            | BobState::XmrRedeemConstructed { .. }
            | BobState::XmrRedeemPublished { .. }
            | BobState::XmrRedeemed { .. }
    )
}

// Identifies states that should be run at most once before exiting.
// This is used to prevent infinite retry loops while still allowing manual resumption.
//
// Currently, this applies to the BtcPunished state:
// - We want to attempt recovery via cooperative XMR redeem once.
// - If unsuccessful, we exit to avoid an infinite retry loop.
// - The swap can still be manually resumed later and retried if desired.
//
// The same is true for the BtcWithheld.
pub fn is_run_at_most_once(state: &BobState) -> bool {
    matches!(
        state,
        BobState::BtcPunished { .. } | BobState::BtcWithheld(..)
    )
}

#[allow(clippy::too_many_arguments)]
pub async fn run(swap: bob::Swap) -> Result<BobState> {
    run_until(swap, is_swap_complete).await
}

pub async fn run_until(
    mut swap: bob::Swap,
    is_target_state: fn(&BobState) -> bool,
) -> Result<BobState> {
    run_swap_until(&mut swap, is_target_state).await
}

/// Like [`run_until`], but keeps the swap so the caller can continue with it,
/// e.g. to decide on the swap setup itself.
pub async fn run_swap_until(
    swap: &mut bob::Swap,
    is_target_state: fn(&BobState) -> bool,
) -> Result<BobState> {
    let mut current_state = swap.state.clone();
    if current_state.is_at_or_past_btc_locked() {
        swap.event_loop_handle.allow_wormhole_dials();
    }

    // A finished swap stays in its final state. Without the completion check,
    // the loop never ends for a target state that the swap already passed.
    while !is_target_state(&current_state) && !is_swap_complete(&current_state) {
        let next_state = advance_state(
            swap.id,
            current_state.clone(),
            &mut swap.event_loop_handle,
            swap.db.clone(),
            swap.bitcoin_wallet.clone(),
            swap.monero_wallet.clone(),
            swap.monero_receive_pool.clone(),
            &swap.apollo_encryption_key,
            &swap.secret_keys,
            swap.apollo.as_ref(),
            swap.event_emitter.clone(),
            swap.env_config,
        )
        .await?;

        retry(
            "Persisting latest Bob state",
            || {
                let db = swap.db.clone();
                let swap_id = swap.id;
                let state = next_state.clone();

                async move {
                    db.insert_latest_state(swap_id, state.into())
                        .await
                        .map_err(backoff::Error::transient)
                }
            },
            None,
            None,
        )
        .await
        .expect("we never stop retrying to persist the latest Bob state");

        if matches!(next_state, BobState::BtcLocked { .. }) {
            swap.event_loop_handle.allow_wormhole_dials();
        }

        if is_run_at_most_once(&current_state) && next_state == current_state {
            break;
        }

        current_state = next_state;
    }

    swap.state = current_state.clone();

    Ok(current_state)
}

// TODO: We have a lot of nested retry logic here which is not very nice.
// We retry inside the EventLoop and we also retry inside the state machine.
#[allow(clippy::too_many_arguments)]
async fn advance_state(
    swap_id: Uuid,
    state: BobState,
    event_loop_handle: &mut SwapEventLoopHandle,
    db: Arc<dyn Database + Send + Sync>,
    bitcoin_wallet: Arc<dyn BitcoinWallet>,
    monero_wallet: Arc<monero::Wallets>,
    monero_receive_pool: MoneroAddressPool,
    apollo_encryption_key: &ApolloEncryptionKey,
    secret_keys: &swap_machine::bob::SwapSecretKeys,
    apollo: Option<&ApolloManagerHandle>,
    event_emitter: Option<TauriHandle>,
    env_config: env::Config,
) -> Result<BobState> {
    if let Some(substate) = state.substate() {
        tracing::debug!(%state, %substate, "Advancing state");
    } else {
        tracing::debug!(%state, "Advancing state");
    }

    Ok(match state {
        BobState::Started {
            btc_amount,
            change_address,
            tx_lock_fee,
            tx_apollo_fee,
            accepted_quote_terms,
        } => {
            // Verify the Monero daemon RPC is reachable before starting the swap.
            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::CheckingMoneroNodeConnectivity,
            );
            retry(
                "Monero daemon RPC health check",
                || async {
                    monero_wallet
                        .rpc_health_check()
                        .await
                        .map_err(backoff::Error::transient)
                },
                Duration::from_secs(45),
                None,
            )
            .await
            .context("Monero daemon RPC health check failed; cannot start swap")?;

            let rate = bitcoin::SwapFeeRate::from_estimate(bitcoin_wallet.swap_fee_rate().await?)?;
            let fee_limits = swap_machine::common::swap_fee_limits(rate, btc_amount)?;
            // Emit an event to tauri that we are negotiating with the maker to lock the Bitcoin
            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::SwapSetupInflight {
                    btc_lock_amount: btc_amount,
                },
            );

            let state2 = event_loop_handle
                .setup_swap(NewSwap {
                    swap_id,
                    secret_keys: secret_keys.clone(),
                    btc: btc_amount,
                    tx_lock_fee,
                    fee_limits,
                    tx_apollo_fee,
                    bitcoin_refund_address: change_address,
                    accepted_quote_terms,
                })
                .await?;

            tracing::info!(%swap_id, "Starting new swap");

            BobState::SwapSetupCompleted(
                state2.with_quoted_price(accepted_quote_terms.map(|terms| terms.quoted_price)),
            )
        }
        BobState::SwapSetupCompleted(state2) => {
            // Alice only persists the swap once we commit to it through the open swap setup.
            // After a restart the setup is gone, and Alice has released the swap.
            if !event_loop_handle.has_pending_swap_setup() {
                tracing::warn!("The swap setup with Alice is no longer open. Aborting the swap.");
                return Ok(BobState::SafelyAborted);
            }

            // Alice and Bob have exchanged all necessary signatures
            let xmr_receive_amount = state2.xmr;
            let quoted_price = state2.quoted_price;
            let btc_amnesty_amount = state2
                .btc_amnesty_amount
                .context("btc_amnesty_amount missing")?;

            // Sign the Bitcoin lock transaction
            let (state3, tx_lock) = state2.lock_btc().await?;
            let signed_tx = bitcoin_wallet
                .sign_and_finalize(tx_lock.clone().into())
                .await
                .context("Failed to sign Bitcoin lock transaction")?;

            let btc_network_fee = tx_lock.fee().context("Failed to get fee")?;
            let btc_lock_amount = signed_tx
                .output
                .first()
                .context("Failed to get lock amount")?
                .value;

            let apollo_enabled = state3.tx_lock.has_apollo_output();
            let details = LockBitcoinDetails {
                btc_lock_amount,
                btc_network_fee,
                btc_amnesty_amount,
                xmr_receive_amount,
                monero_receive_pool: monero_receive_pool.clone(),
                swap_id,
                has_full_refund_signature: state3.refund_signatures.has_full_refund_encsig(),
                btc_apollo_fee: apollo_enabled
                    .then(|| state3.tx_lock.tx_apollo_fee())
                    .transpose()?,
                quoted_price,
            };

            // Prepare the Apollo transaction before the approval and before we commit to Alice.
            // Alice learns about the swap only when we can also lock. The signed lock transaction exists here.
            let prepared = tokio::time::timeout(PRE_BTC_LOCK_PREPARATION_TIMEOUT, async {
                // Record the current monero wallet block height so we don't have to scan from
                // block 0 once we create the redeem wallet.
                // This has to be done **before** the Bitcoin is locked in order to ensure that
                // if Bob goes offline the recorded wallet-height is correct.
                // If we only record this later, it can happen that Bob publishes the Bitcoin
                // transaction, goes offline, while offline Alice publishes Monero.
                // If the Monero transaction gets confirmed before Bob comes online again then
                // Bob would record a wallet-height that is past the lock transaction height,
                // which can lead to the wallet not detect the transaction.
                let monero_wallet_restore_blockheight = retry(
                    "Fetch current Monero blockheight",
                    || async {
                        monero_wallet
                            .direct_rpc_block_height()
                            .await
                            .map_err(backoff::Error::transient)
                    },
                    PRE_BTC_LOCK_PREPARATION_TIMEOUT,
                    None,
                )
                .await
                .context("Failed to fetch current Monero blockheight")?;

                tracing::debug!(
                    %monero_wallet_restore_blockheight,
                    "Recording monero wallet restore blockheight",
                );

                let monero_wallet_restore_blockheight = BlockHeight {
                    height: monero_wallet_restore_blockheight,
                };
                if !apollo_enabled {
                    return Ok((monero_wallet_restore_blockheight, None));
                }
                let payload = Apollo::new(
                    swap_id,
                    db.get_peer_id(swap_id).await?,
                    monero_wallet_restore_blockheight,
                    monero_receive_pool,
                    &state3,
                    secret_keys,
                )?
                .encrypt(apollo_encryption_key)
                .context("Failed to prepare Apollo before locking Bitcoin")?;

                // The wallet does not know the lock transaction yet.
                // A failure to build the Apollo transaction leaves no unconfirmed transaction behind.
                let apollo_vout = state3.tx_lock.apollo_output_vout()?;
                let apollo_tx = apollo::build_tx_apollo(
                    bitcoin_wallet.as_ref(),
                    &signed_tx,
                    apollo_vout,
                    payload,
                )
                .await
                .context("Failed to construct Apollo before locking Bitcoin")?;

                Ok::<_, anyhow::Error>((monero_wallet_restore_blockheight, Some(apollo_tx)))
            })
            .await
            .context("Timed out preparing the swap before the approval")
            .and_then(|prepared| prepared);
            let (monero_wallet_restore_blockheight, apollo_tx) = match prepared {
                Ok(prepared) => prepared,
                Err(error) => {
                    if let Err(abort_error) = event_loop_handle.abort_swap_setup().await {
                        tracing::warn!(
                            ?abort_error,
                            "Failed to tell Alice that we cannot continue the swap"
                        );
                    }
                    return Err(error);
                }
            };

            // We request approval before publishing the Bitcoin lock transaction,
            // as the exchange rate determined at this step might be different
            // from the one we previously displayed to the user.
            let approval_result = event_emitter
                .request_bitcoin_approval(details, PRE_BTC_LOCK_APPROVAL_TIMEOUT_SECS)
                .await;

            match approval_result {
                Ok(true) => {
                    // Emit this event only after the approval. The GUI shows the approval
                    // on the setup page, so the page must not change while the approval is pending.
                    event_emitter.emit_swap_progress_event(
                        swap_id,
                        TauriSwapProgressEvent::RetrievingMoneroBlockheight,
                    );

                    // Without the confirmation, Alice might not know the swap
                    // and could not refund it early. We would then have to wait for the cancel timelock.
                    if let Err(error) = event_loop_handle.commit_swap_setup().await {
                        tracing::warn!(
                            ?error,
                            "Alice did not confirm the swap. We will not lock the Bitcoin."
                        );
                        return Ok(BobState::SafelyAborted);
                    }

                    // Alice gives up on the swap if the lock transaction is not in the
                    // mempool within `bitcoin_lock_mempool_timeout` after she persisted it.
                    // Half of it leaves a margin for propagation and clock differences.
                    let publish_deadline = (OffsetDateTime::now_utc()
                        + env_config.bitcoin_lock_mempool_timeout / 2)
                        .unix_timestamp();

                    BobState::BtcLockReadyToPublish {
                        btc_lock_tx_signed: signed_tx,
                        apollo_tx,
                        state3,
                        monero_wallet_restore_blockheight,
                        publish_deadline: Some(publish_deadline),
                        broadcast_attempted: false,
                    }
                }
                Ok(false) => {
                    tracing::warn!("User denied or timed out on swap offer approval");
                    if let Err(error) = event_loop_handle.abort_swap_setup().await {
                        tracing::warn!(?error, "Failed to tell Alice that we declined the swap");
                    }

                    BobState::SafelyAborted
                }
                Err(err) => {
                    tracing::warn!(%err, "Failed to get user approval for swap offer. Assuming swap was aborted.");
                    if let Err(error) = event_loop_handle.abort_swap_setup().await {
                        tracing::warn!(?error, "Failed to tell Alice that we declined the swap");
                    }

                    BobState::SafelyAborted
                }
            }
        }
        // User has approved the swap
        // Bitcoin lock transaction has been signed
        // Monero restore height has been recorded
        BobState::BtcLockReadyToPublish {
            btc_lock_tx_signed,
            apollo_tx,
            state3,
            monero_wallet_restore_blockheight,
            publish_deadline,
            broadcast_attempted: false,
        } => {
            if publish_deadline
                .is_some_and(|deadline| OffsetDateTime::now_utc().unix_timestamp() > deadline)
            {
                tracing::warn!(
                    "Too late to publish the Bitcoin lock transaction, Alice no longer waits for it. It was never broadcast, so we abort the swap."
                );
                return Ok(BobState::SafelyAborted);
            }

            // Saved before we broadcast. From then on the lock transaction might be
            // public, so we can no longer abort the swap.
            BobState::BtcLockReadyToPublish {
                btc_lock_tx_signed,
                apollo_tx,
                state3,
                monero_wallet_restore_blockheight,
                publish_deadline,
                broadcast_attempted: true,
            }
        }
        BobState::BtcLockReadyToPublish {
            btc_lock_tx_signed,
            apollo_tx,
            state3,
            monero_wallet_restore_blockheight,
            broadcast_attempted: true,
            ..
        } => {
            event_emitter
                .emit_swap_progress_event(swap_id, TauriSwapProgressEvent::BtcLockPublishInflight);

            // Save the progress row before the lock transaction can become public.
            // A resumed swap finds the progress row that it saved before the crash.
            // If `apollo_tx` is `None`, the swap has no Apollo and proceeds without a backup.
            if let Some(apollo_tx) = &apollo_tx {
                apollo::persist_constructed_apollo(db.as_ref(), swap_id, apollo_tx).await?;
                // Nothing else may spend the Apollo output. Otherwise the Apollo transaction becomes invalid.
                bitcoin_wallet.reserve_outpoints(vec![apollo_tx.input[0].previous_output]);
            }

            retry(
                "Publish Bitcoin lock transaction",
                || async {
                    bitcoin_wallet
                        .ensure_broadcasted(btc_lock_tx_signed.clone(), "lock")
                        .await
                        .map_err(backoff::Error::transient)?;

                    Ok(())
                },
                Duration::from_secs(5 * 60),
                None,
            )
            .await
            .context("Failed to publish Bitcoin lock transaction")?;

            // Wake the manager after the broadcast, so its first pass finds the lock transaction.
            // If the broadcast failed but still reached the network, the next poll finds the row.
            if let Some(apollo) = apollo {
                apollo.wake();
            }

            BobState::BtcLocked {
                state3,
                monero_wallet_restore_blockheight,
            }
        }
        BobState::BtcLocked {
            state3,
            monero_wallet_restore_blockheight,
        } => {
            tracing::info!("Waiting for Alice to lock Monero");

            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::BtcLockTxInMempool {
                    btc_lock_txid: state3.tx_lock_id(),
                    btc_lock_confirmations: None,
                },
            );

            let (tx_early_refund_status, tx_lock_status): (
                bitcoin_wallet::Subscription,
                bitcoin_wallet::Subscription,
            ) = tokio::join!(
                bitcoin_wallet.subscribe_to(Box::new(state3.construct_tx_early_refund())),
                bitcoin_wallet.subscribe_to(Box::new(state3.tx_lock.clone()))
            );

            // Check if we have already buffered the XMR transfer proof
            if let Some(transfer_proof) = db
                .get_buffered_transfer_proof(swap_id)
                .await
                .context("Failed to get buffered transfer proof")?
            {
                tracing::debug!(txid = %transfer_proof.tx_hash(), "Found buffered transfer proof");

                return Ok(BobState::XmrLockTransactionCandidate {
                    state: state3,
                    lock_transfer_proof: transfer_proof.into(),
                    monero_wallet_restore_blockheight,
                });
            }

            let cancel_timelock_expires = tx_lock_status.wait_until(|status| {
                // Emit a tauri event on new confirmations
                // TODO: Extract this into some helper function?
                match status {
                    bitcoin_wallet::primitives::ScriptStatus::Confirmed(confirmed) => {
                        event_emitter.emit_swap_progress_event(
                            swap_id,
                            TauriSwapProgressEvent::BtcLockTxInMempool {
                                btc_lock_txid: state3.tx_lock_id(),
                                btc_lock_confirmations: Some(u64::from(confirmed.confirmations())),
                            },
                        );
                    }
                    bitcoin_wallet::primitives::ScriptStatus::InMempool => {
                        event_emitter.emit_swap_progress_event(
                            swap_id,
                            TauriSwapProgressEvent::BtcLockTxInMempool {
                                btc_lock_txid: state3.tx_lock_id(),
                                btc_lock_confirmations: Some(0),
                            },
                        );
                    }
                    bitcoin_wallet::primitives::ScriptStatus::Unseen
                    | bitcoin_wallet::primitives::ScriptStatus::Retrying => {
                        event_emitter.emit_swap_progress_event(
                            swap_id,
                            TauriSwapProgressEvent::BtcLockTxInMempool {
                                btc_lock_txid: state3.tx_lock_id(),
                                btc_lock_confirmations: None,
                            },
                        );
                    }
                }

                // Stop when the cancel timelock expires
                status.is_confirmed_with(state3.cancel_timelock)
            });

            let wait_for_incoming_xmr_lock_transaction = state3
                .wait_for_incoming_xmr_lock_transaction(
                    &monero_wallet,
                    swap_id,
                    monero_wallet_restore_blockheight,
                );

            // Alice can redeem while we have lost the state of a swap recovered from an Apollo transaction.
            // In that case we claim the Monero at once and do not wait for the cancel timelock.
            // This runs as a branch, so a failing lookup never blocks the other branches.
            let state6 = state3.cancel(monero_wallet_restore_blockheight);
            let wait_for_tx_redeem =
                wait_for_tx_redeem_and_xmr_lock(&state6, &*bitcoin_wallet, &monero_wallet);

            // Wait until any of these things happens:
            // - Alice redeems the Bitcoin
            // - We see the early refund transaction published by Alice
            // - Alice sends us the XMR transfer proof
            // - We detect the incoming Monero lock transaction on the view only wallet
            // - Cancel timelock expires
            select! {
                state5 = wait_for_tx_redeem => {
                    BobState::BtcRedeemed(state5)
                },
                // Wait for Alice to publish the early refund transaction
                _ = tx_early_refund_status.wait_until_seen() => {
                    BobState::BtcEarlyRefundPublished(state3.cancel(monero_wallet_restore_blockheight))
                },
                // Wait for Alice to send us the transfer proof for the Monero she locked
                transfer_proof = state3.infallible_recv_transfer_proof(event_loop_handle) => {
                    tracing::info!(transfer_proof = ?transfer_proof, "Received Monero transfer proof from Alice");

                    BobState::XmrLockTransactionCandidate {
                        state: state3,
                        lock_transfer_proof: transfer_proof.into(),
                        monero_wallet_restore_blockheight
                    }
                },
                // Wait for Monero lock to be scanned
                incoming_xmr_lock_transaction = wait_for_incoming_xmr_lock_transaction => {
                    tracing::info!(txid = %incoming_xmr_lock_transaction, "Identified Monero lock transaction candidate during block scanning");

                    let lock_transfer_proof = monero::TransferProofMaybeWithTxKey::new_without_tx_key(incoming_xmr_lock_transaction);

                    BobState::XmrLockTransactionCandidate {
                        state: state3,
                        lock_transfer_proof,
                        monero_wallet_restore_blockheight
                    }
                },
                // Wait for the cancel timelock to expire
                result = cancel_timelock_expires => {
                    result?;
                    tracing::info!("Alice took too long to lock Monero, cancelling the swap");

                    let state4 = state3.cancel(monero_wallet_restore_blockheight);
                    BobState::CancelTimelockExpired(state4)
                },
            }
        }
        BobState::XmrLockTransactionCandidate {
            state,
            lock_transfer_proof,
            monero_wallet_restore_blockheight,
        } => {
            tracing::debug!(transfer_proof = %lock_transfer_proof.tx_hash(), "Validating Monero lock transaction candidate");

            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::VerifyingXmrLockTx {
                    xmr_lock_txid: lock_transfer_proof.tx_hash(),
                },
            );

            let (tx_early_refund_status, tx_lock_status): (
                bitcoin_wallet::Subscription,
                bitcoin_wallet::Subscription,
            ) = tokio::join!(
                bitcoin_wallet.subscribe_to(Box::new(state.construct_tx_early_refund())),
                bitcoin_wallet.subscribe_to(Box::new(state.tx_lock.clone()))
            );

            let xmr_lock_transaction_verification =
                state.clone().infallible_verify_xmr_lock_transaction(
                    monero_wallet.clone(),
                    lock_transfer_proof.tx_hash(),
                );

            select! {
                // Wait until we have verified the Monero lock transaction candidate
                validity = xmr_lock_transaction_verification => {
                    if let XmrLockTransactionValidity::Valid { hermes_amount } = validity {
                        tracing::info!(txid = %lock_transfer_proof.tx_hash(), "Monero lock transaction is valid");

                        return Ok(BobState::XmrLockTransactionSeen {
                            state,
                            lock_transfer_proof,
                            monero_wallet_restore_blockheight,
                            hermes_amount,
                        });
                    } else {
                        tracing::warn!(txid = %lock_transfer_proof.tx_hash(), "Monero lock transaction is invalid. It does not transfer the correct amount of Monero to the correct address.");

                        // TODO: We loose the transfer proof here.
                        // We might need it later on in case of a cooperative Monero redeem after punish.
                        // Currently Alice will transmit us the xmr_lock_txid during the cooperative redeem.
                        // but it'd still be good not to lose this.
                        return Ok(BobState::WaitingForCancelTimelockExpiration {
                            state: state.clone(),
                            monero_wallet_restore_blockheight,
                        });
                    }
                }
                // Wait for the cancel timelock to expire
                result = tx_lock_status.wait_until_confirmed_with(state.cancel_timelock) => {
                    result?;
                    BobState::CancelTimelockExpired(state.cancel(monero_wallet_restore_blockheight))
                },
                // Wait for Alice to publish the early refund transaction
                // We could have an incorrect candidate.
                // Alice might publish the early refund transaction while we are verifying the candidate
                _ = tx_early_refund_status.wait_until_seen() => {
                    BobState::BtcEarlyRefundPublished(state.cancel(monero_wallet_restore_blockheight))
                },
            }
        }
        BobState::XmrLockTransactionSeen {
            state,
            lock_transfer_proof,
            monero_wallet_restore_blockheight,
            hermes_amount,
        } => {
            tracing::info!(txid = %lock_transfer_proof.tx_hash(), "Waiting for Monero lock transaction to be fully confirmed");

            // Emit initial event showing transaction
            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::XmrLockTxInMempool {
                    xmr_lock_txid: lock_transfer_proof.tx_hash(),
                    xmr_lock_tx_confirmations: None,
                    xmr_lock_tx_target_confirmations: env_config
                        .monero_double_spend_safe_confirmations,
                },
            );

            let (tx_lock_status, tx_early_refund_status): (
                bitcoin_wallet::Subscription,
                bitcoin_wallet::Subscription,
            ) = tokio::join!(
                bitcoin_wallet.subscribe_to(Box::new(state.tx_lock.clone())),
                bitcoin_wallet.subscribe_to(Box::new(state.construct_tx_early_refund()))
            );

            let event_emitter_for_callback = event_emitter.clone();

            let wait_for_confirmation = state.infallible_wait_for_xmr_lock_confirmation(
                &*monero_wallet,
                lock_transfer_proof.tx_hash(),
                env_config.monero_double_spend_safe_confirmations,
                Some(
                    move |(
                        xmr_lock_txid,
                        xmr_lock_tx_confirmations,
                        xmr_lock_tx_target_confirmations,
                    )| {
                        event_emitter_for_callback.emit_swap_progress_event(
                            swap_id,
                            TauriSwapProgressEvent::XmrLockTxInMempool {
                                xmr_lock_txid,
                                xmr_lock_tx_confirmations: Some(xmr_lock_tx_confirmations),
                                xmr_lock_tx_target_confirmations,
                            },
                        );
                    },
                ),
            );

            select! {
                // Wait for the Monero lock transaction to be fully confirmed
                _ = wait_for_confirmation => {
                    BobState::XmrLocked(
                        state.xmr_locked(monero_wallet_restore_blockheight, lock_transfer_proof.clone(), hermes_amount)
                    )
                }
                // Wait for the cancel timelock to expire
                result = tx_lock_status.wait_until_confirmed_with(state.cancel_timelock) => {
                    result?;
                    BobState::CancelTimelockExpired(state.cancel(monero_wallet_restore_blockheight))
                },
                // Wait for Alice to publish the early refund transaction
                // There is really no reason at all for Alice to ever do an early refund
                // after she has locked her Monero because she won't be able to refund her
                // Monero without our Bitcoin refund transaction
                // However, theoretically it's possible so we check for it
                _ = tx_early_refund_status.wait_until_seen() => {
                    BobState::BtcEarlyRefundPublished(state.cancel(monero_wallet_restore_blockheight))
                },
            }
        }
        BobState::XmrLocked(state) => {
            tracing::info!(
                "Monero lock transaction is fully confirmed. Sending encrypted signature to Alice to allow her to redeem the Bitcoin."
            );

            BobState::EncSigReadyToBeSent {
                state,
                hermes: HermesProgress::None,
                p2p_sent: false,
            }
        }
        BobState::EncSigReadyToBeSent {
            state,
            hermes,
            p2p_sent,
        } => {
            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::InflightEncSig {
                    p2p_sent,
                    hermes: (&hermes).into(),
                },
            );

            // If we sent the encrypted signature over both channels successfully, we are done
            if let (HermesProgress::Confirmed(hermes_tx), true) = (&hermes, p2p_sent) {
                return Ok(BobState::EncSigSent {
                    state,
                    hermes_tx: Some(hermes_tx.clone()),
                });
            }

            // If we sent the encrypted signature over p2p but the Hermes channel is not sufficiently funded, we are done
            if p2p_sent && !state.hermes_funding_sufficient() {
                return Ok(BobState::EncSigSent {
                    state,
                    hermes_tx: None,
                });
            }

            let (tx_lock_status, tx_early_refund_status): (
                bitcoin_wallet::Subscription,
                bitcoin_wallet::Subscription,
            ) = tokio::join!(
                bitcoin_wallet.subscribe_to(Box::new(state.tx_lock.clone())),
                bitcoin_wallet.subscribe_to(Box::new(state.construct_tx_early_refund()))
            );

            select! {
                // Advance the on-chain Hermes channel.
                next_hermes = advance_hermes(&monero_wallet, swap_id, &state, &env_config, &hermes), if state.hermes_funding_sufficient() => {
                    BobState::EncSigReadyToBeSent {
                        state: state.clone(),
                        hermes: next_hermes,
                        p2p_sent,
                    }
                },
                // Send the encrypted signature over p2p.
                _ = event_loop_handle.send_encrypted_signature(state.tx_redeem_encsig()), if !p2p_sent => {
                    tracing::info!("Sent encrypted signature over p2p");

                    BobState::EncSigReadyToBeSent {
                        state: state.clone(),
                        hermes: hermes.clone(),
                        p2p_sent: true,
                    }
                },
                state5 = state.infallible_wait_for_btc_redeem(&*bitcoin_wallet, BTC_REDEEM_FORCE_LOOKUP_INTERVAL_SECS) => {
                    BobState::BtcRedeemed(state5)
                },
                result = tx_lock_status.wait_until_confirmed_with(state.cancel_timelock) => {
                    result?;

                    // Before we go into `CancelTimelockExpired` (where we cannot check for tx_redeem anymore),
                    // explicitly check for the existence of the redeem transaction.
                    let bitcoin_wallet_for_retry = bitcoin_wallet.clone();
                    let redeem_state = retry(
                        "Checking for Bitcoin redeem transaction before canceling after encrypted signature started",
                        || {
                            let bitcoin_wallet = bitcoin_wallet_for_retry.clone();
                            let state_for_attempt = state.clone();

                            async move {
                                let redeem_state = state_for_attempt
                                    .check_for_tx_redeem(&*bitcoin_wallet)
                                    .await
                                    .context("Failed to check for existence of tx_redeem before canceling after encrypted signature started")
                                    .map_err(backoff::Error::transient)?;

                                Ok::<_, backoff::Error<anyhow::Error>>(redeem_state)
                            }
                        },
                        None,
                        None,
                    )
                    .await?;

                    if let Some(state5) = redeem_state {
                        BobState::BtcRedeemed(state5)
                    } else {
                        BobState::CancelTimelockExpired(state.clone().cancel())
                    }
                }
                _ = tx_early_refund_status.wait_until_seen() => {
                    BobState::BtcEarlyRefundPublished(state.clone().cancel())
                },
            }
        }
        BobState::EncSigSent { state, hermes_tx } => {
            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::EncryptedSignatureSent {
                    hermes_used: hermes_tx.is_some(),
                },
            );

            let bitcoin_wallet_for_retry = bitcoin_wallet.clone();

            // TODO: Extract into an infallible trait in ./common.rs
            let redeem_state = retry(
                "Checking for Bitcoin redeem transaction after sending encrypted signature",
                || {
                    let bitcoin_wallet = bitcoin_wallet_for_retry.clone();
                    let state_for_attempt = state.clone();

                    async move {
                        // We need to make sure that Alice did not publish the redeem transaction while we were offline
                        // Even if the cancel timelock expired, if Alice published the redeem transaction while we were away we cannot miss it
                        // If we do we cannot refund and will never be able to leave the "CancelTimelockExpired" state
                        let redeem_state = state_for_attempt
                            .check_for_tx_redeem(&*bitcoin_wallet)
                            .await
                            .context("Failed to check for existence of tx_redeem after sending encrypted signature")
                            .map_err(backoff::Error::transient)?;

                        Ok::<_, backoff::Error<anyhow::Error>>(redeem_state)
                    }
                },
                None,
                None,
            )
            .await?;

            // It is important that we check for tx_redeem BEFORE checking for the timelock
            // because we do not want to race tx_refund against tx_redeem and we prefer
            // successful redeem over a refund
            if let Some(state5) = redeem_state {
                return Ok(BobState::BtcRedeemed(state5));
            }

            let (tx_lock_status, tx_early_refund_status): (
                bitcoin_wallet::Subscription,
                bitcoin_wallet::Subscription,
            ) = tokio::join!(
                bitcoin_wallet.subscribe_to(Box::new(state.tx_lock.clone())),
                bitcoin_wallet.subscribe_to(Box::new(state.construct_tx_early_refund()))
            );

            select! {
                state5 = state.infallible_wait_for_btc_redeem(&*bitcoin_wallet, BTC_REDEEM_FORCE_LOOKUP_INTERVAL_SECS) => {
                    BobState::BtcRedeemed(state5)
                },
                // Wait for the cancel timelock to expire
                result = tx_lock_status.wait_until_confirmed_with(state.cancel_timelock) => {
                    result?;
                    BobState::CancelTimelockExpired(state.cancel())
                }
                // Wait for Alice to publish the early refund transaction
                // There is really no reason at all for Alice to ever refund the Bitcoin
                // after she has locked her Monero because she won't be able to refund her
                // Monero without our Bitcoin refund transaction
                // However, theoretically it's possible so we check for it
                _ = tx_early_refund_status.wait_until_seen() => {
                    BobState::BtcEarlyRefundPublished(state.cancel())
                },
            }
        }
        BobState::BtcRedeemed(state) => {
            // Now we wait for the full 10 confirmations on the Monero lock transaction
            // because we simply cannot spend it otherwise
            let event_emitter_for_callback = event_emitter.clone();

            state
                .infallible_wait_for_xmr_lock_confirmation(
                    &*monero_wallet,
                    state.lock_transfer_proof.tx_hash(),
                    env_config.monero_finality_confirmations,
                    Some(
                        move |(
                            xmr_lock_txid,
                            xmr_lock_tx_confirmations,
                            xmr_lock_tx_target_confirmations,
                        )| {
                            event_emitter_for_callback.emit_swap_progress_event(
                                swap_id,
                                TauriSwapProgressEvent::WaitingForXmrConfirmationsBeforeRedeem {
                                    xmr_lock_txid,
                                    xmr_lock_tx_confirmations,
                                    xmr_lock_tx_target_confirmations,
                                },
                            );
                        },
                    ),
                )
                .await
                .context("Failed to wait for Monero lock transaction to be confirmed")?;

            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::ConstructingMoneroRedeem,
            );

            let xmr_redeem_tx = state
                .infallible_construct_xmr_redeem_transaction(
                    &*monero_wallet,
                    swap_id,
                    monero_receive_pool.clone(),
                )
                .await;

            BobState::XmrRedeemConstructed {
                state,
                xmr_redeem_tx,
            }
        }
        BobState::XmrRedeemConstructed {
            state,
            xmr_redeem_tx,
        } => {
            let xmr_redeem_tx_hash = monero::TxHash::from_tx(&xmr_redeem_tx);

            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::PublishingMoneroRedeem {
                    xmr_redeem_tx_hex: hex::encode(xmr_redeem_tx.serialize()),
                },
            );

            let already_swept = retry(
                "Publishing Monero redeem transaction",
                || async {
                    let is_present = monero_wallet
                        .is_transaction_present(&xmr_redeem_tx_hash)
                        .await
                        .context("Failed to check whether Monero redeem transaction is already present on chain")
                        .map_err(backoff::Error::transient)?;

                    if is_present {
                        tracing::info!(%swap_id, %xmr_redeem_tx_hash, "Monero redeem transaction is already present on chain, skipping publish");
                        return Ok(false);
                    }

                    let Err(publish_error) = monero_wallet
                        .rpc_client()
                        .await
                        .map_err(backoff::Error::transient)?
                        .publish_transaction(&xmr_redeem_tx)
                        .await
                    else {
                        return Ok(false);
                    };

                    // The daemon returns no typed double-spend error, so we check the chain.
                    // A different confirmed transaction that spent the lock output means
                    // the Monero is already swept, for example by an earlier run of this swap.
                    if monero_wallet
                        .has_confirmed_double_spent(
                            &xmr_redeem_tx,
                            state.monero_wallet_restore_blockheight,
                            env_config.monero_finality_confirmations,
                        )
                        .await
                        .context("Failed to check whether the Monero lock output was already swept")
                        .map_err(backoff::Error::transient)?
                    {
                        return Ok(true);
                    }

                    Err(backoff::Error::transient(
                        anyhow::Error::from(publish_error)
                            .context("Failed to publish Monero redeem transaction"),
                    ))
                },
                None,
                None,
            )
            .await
            .context("Failed to publish Monero redeem transaction")?;

            if already_swept {
                tracing::warn!(%swap_id, "Monero lock output was already swept by a confirmed transaction, treating swap as redeemed");

                // The sweeping transaction is not ours, so no transaction IDs exist to show.
                event_emitter.emit_swap_progress_event(
                    swap_id,
                    TauriSwapProgressEvent::XmrRedeemed {
                        xmr_redeem_txids: vec![],
                        xmr_receive_pool: monero_receive_pool.clone(),
                    },
                );

                return Ok(BobState::XmrRedeemed {
                    tx_lock_id: state.tx_lock_id(),
                });
            }

            tracing::info!(%swap_id, %xmr_redeem_tx_hash, "Published Monero redeem transaction");

            BobState::XmrRedeemPublished {
                state,
                xmr_redeem_tx,
            }
        }
        BobState::XmrRedeemPublished {
            state,
            xmr_redeem_tx,
        } => {
            let xmr_redeem_tx_hash = monero::TxHash::from_tx(&xmr_redeem_tx);

            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::XmrRedeemPublished {
                    xmr_redeem_txids: vec![xmr_redeem_tx_hash.clone()],
                    xmr_receive_pool: monero_receive_pool.clone(),
                    xmr_redeem_tx_hex: hex::encode(xmr_redeem_tx.serialize()),
                },
            );

            infallible_wait_for_monero_tx_confirmation(
                &monero_wallet,
                swap_id,
                "redeem",
                &xmr_redeem_tx,
                1,
                XMR_REDEEM_REPUBLISH_INTERVAL,
            )
            .await;

            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::XmrRedeemed {
                    xmr_redeem_txids: vec![xmr_redeem_tx_hash],
                    xmr_receive_pool: monero_receive_pool.clone(),
                },
            );

            BobState::XmrRedeemed {
                tx_lock_id: state.tx_lock_id(),
            }
        }
        BobState::WaitingForCancelTimelockExpiration {
            state,
            monero_wallet_restore_blockheight,
        } => {
            tracing::info!("Waiting for cancel timelock to expire");

            // TODO: Also emit the confirmations and target here?
            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::WaitingForCancelTimelockExpiration,
            );

            let (tx_lock_status, tx_early_refund_status): (
                bitcoin_wallet::Subscription,
                bitcoin_wallet::Subscription,
            ) = tokio::join!(
                bitcoin_wallet.subscribe_to(Box::new(state.tx_lock.clone())),
                bitcoin_wallet.subscribe_to(Box::new(state.construct_tx_early_refund()))
            );

            select! {
                // Wait for the cancel timelock to expire
                result = tx_lock_status.wait_until_confirmed_with(state.cancel_timelock) => {
                    result?;
                    BobState::CancelTimelockExpired(state.cancel(monero_wallet_restore_blockheight))
                }
                // Wait for Alice to publish the early refund transaction
                _ = tx_early_refund_status.wait_until_seen() => {
                    BobState::BtcEarlyRefundPublished(state.cancel(monero_wallet_restore_blockheight))
                },
            }
        }
        BobState::CancelTimelockExpired(state6) => {
            event_emitter
                .emit_swap_progress_event(swap_id, TauriSwapProgressEvent::CancelTimelockExpired);

            let bitcoin_wallet_for_retry = bitcoin_wallet.clone();
            let monero_wallet_for_retry = monero_wallet.clone();
            let state6_for_retry = state6.clone();
            retry(
                "Check for tx_redeem, tx_early_refund and tx_cancel then publish tx_cancel if necessary",
                || {
                    let bitcoin_wallet = bitcoin_wallet_for_retry.clone();
                    let monero_wallet = monero_wallet_for_retry.clone();
                    let state6 = state6_for_retry.clone();
                    async move {

                    // First we check if tx_redeem is present on the chain
                    //
                    // Alice can redeem a swap recovered from an Apollo transaction while we have lost our state.
                    // A state saved before the redeem fields existed cannot construct `TxRedeem`.
                    // See `State6::check_for_tx_redeem`.
                    if let Some(state5) = check_for_tx_redeem_and_xmr_lock(&state6, &*bitcoin_wallet, &monero_wallet).await.context("Failed to check for existence of tx_redeem before cancelling").map_err(backoff::Error::transient)? {
                        return Ok(BobState::BtcRedeemed(state5));
                    }

                    // TODO: Do these in parallel to speed up

                    // Check if tx_early_refund is present on the chain, if it is then there 
                    if state6.check_for_tx_early_refund(&*bitcoin_wallet).await.context("Failed to check for existence of tx_early_refund before cancelling").map_err(backoff::Error::transient)?.is_some() {
                        return Ok(BobState::BtcEarlyRefundPublished(state6.clone()));
                    }

                    // Then we check if tx_cancel is present on the chain
                    if state6.check_for_tx_cancel(&*bitcoin_wallet).await.context("Failed to check for existence of tx_cancel before cancelling").map_err(backoff::Error::transient)?.is_some() {
                        return Ok(BobState::BtcCancelPublished(state6.clone()));
                    }

                    // If none of the above are present, we publish tx_cancel
                    state6.submit_tx_cancel(&*bitcoin_wallet).await.context("Failed to submit tx_cancel after ensuring both tx_early_refund and tx_cancel are not present").map_err(backoff::Error::transient)?;

                    Ok(BobState::BtcCancelPublished(state6))
                    }
                },
                None,
                None,
            )
            .await
            .expect("we never stop retrying to check for tx_redeem, tx_early_refund and tx_cancel then publishing tx_cancel if necessary")
        }
        BobState::BtcCancelPublished(state) => {
            // Alice can redeem before we publish `tx_cancel`, for example in a swap recovered from an Apollo transaction.
            let bitcoin_wallet_for_retry = bitcoin_wallet.clone();
            let monero_wallet_for_retry = monero_wallet.clone();
            let state_for_retry = state.clone();
            let redeem_state = retry(
                "Checking for Bitcoin redeem transaction after tx_cancel was published",
                || {
                    let bitcoin_wallet = bitcoin_wallet_for_retry.clone();
                    let monero_wallet = monero_wallet_for_retry.clone();
                    let state = state_for_retry.clone();

                    async move {
                        check_for_tx_redeem_and_xmr_lock(&state, &*bitcoin_wallet, &monero_wallet)
                            .await
                            .context("Failed to check for existence of tx_redeem after tx_cancel was published")
                            .map_err(backoff::Error::transient)
                    }
                },
                None,
                None,
            )
            .await?;

            if let Some(state5) = redeem_state {
                return Ok(BobState::BtcRedeemed(state5));
            }

            let btc_cancel_txid = state.construct_tx_cancel()?.txid();
            let tx_early_refund = state.construct_tx_early_refund();
            let tx_early_refund_txid = tx_early_refund.txid();
            let btc_finality_confirmations = env_config.bitcoin_finality_confirmations;

            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::BtcCancelPublished {
                    btc_cancel_txid,
                    btc_cancel_confirmations: 0,
                    btc_cancel_target_confirmations: btc_finality_confirmations,
                },
            );

            let tx_cancel_for_sub = state.construct_tx_cancel()?;
            let (tx_cancel_sub, tx_early_refund_sub): (
                bitcoin_wallet::Subscription,
                bitcoin_wallet::Subscription,
            ) = tokio::join!(
                bitcoin_wallet.subscribe_to(Box::new(tx_cancel_for_sub)),
                bitcoin_wallet.subscribe_to(Box::new(tx_early_refund)),
            );

            let tx_cancel_confirmed = tx_cancel_sub.wait_until(|status| {
                let bitcoin_wallet::primitives::ScriptStatus::Confirmed(confirmed) = status else {
                    return false;
                };
                event_emitter.emit_swap_progress_event(
                    swap_id,
                    TauriSwapProgressEvent::BtcCancelPublished {
                        btc_cancel_txid,
                        btc_cancel_confirmations: confirmed.confirmations(),
                        btc_cancel_target_confirmations: btc_finality_confirmations,
                    },
                );
                confirmed.meets_target(btc_finality_confirmations)
            });

            // TxCancel and TxEarlyRefund spend the same UTXO (TxLock output).
            // We wait for whichever confirms first.
            select! {
                _ = tx_cancel_confirmed => {
                    event_emitter.emit_swap_progress_event(
                        swap_id,
                        TauriSwapProgressEvent::BtcCancelled { btc_cancel_txid },
                    );

                    BobState::BtcCancelled(state)
                },
                _ = tx_early_refund_sub.wait_until_final() => {
                    tracing::info!(%tx_early_refund_txid, "Alice refunded us our Bitcoin early while waiting for TxCancel confirmation");

                    BobState::BtcEarlyRefunded(state)
                },
                // Alice can redeem after the check above, when `tx_cancel` and `tx_redeem` race.
                state5 = wait_for_tx_redeem_and_xmr_lock(&state, &*bitcoin_wallet, &monero_wallet) => {
                    BobState::BtcRedeemed(state5)
                },
            }
        }
        BobState::BtcCancelled(state) => {
            let btc_cancel_txid = state.construct_tx_cancel()?.txid();

            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::BtcCancelled { btc_cancel_txid },
            );

            let bitcoin_wallet_for_retry = bitcoin_wallet.clone();
            let state_for_retry = state.clone();

            retry(
                "Check timelocks and try to refund",
                || {
                    let bitcoin_wallet = bitcoin_wallet_for_retry.clone();
                    let state = state_for_retry.clone();
                    async move {
                        match state.expired_timelock(&*bitcoin_wallet).await.map_err(backoff::Error::transient)? {
                            ExpiredTimelocks::None { .. } => {
                                return Err(backoff::Error::transient(anyhow::anyhow!(
                                    "Wallet status does not yet show the cancel timelock expired"
                                )))
                            }
                            ExpiredTimelocks::Punish => {
                                let tx_punish = state.construct_tx_punish().map_err(backoff::Error::transient)?;
                                let punish_txid = tx_punish.id();

                                if bitcoin_wallet.get_raw_transaction(punish_txid).await.map_err(backoff::Error::transient)?.is_some() {
                                    tracing::info!(%punish_txid, "Punish timelock expired and punish transaction has been found on the chain");
                                    return Ok(BobState::BtcPunished { tx_lock_id: state.tx_lock_id(), state });
                                }

                                tracing::debug!("Punish timelock expired but punish tx not found, attempting refund");
                            }
                            ExpiredTimelocks::Cancel { .. } => {
                                tracing::debug!("Cancel timelock expired, attempting refund");
                            }
                            ExpiredTimelocks::WaitingForRemainingRefund { .. } =>
                                return Ok(BobState::WaitingForReclaimTimelockExpiration(state)),
                            // Weird edge case: PartialRefund has been published without our knowledge
                            ExpiredTimelocks::RemainingRefund =>
                                return Ok(BobState::BtcPartiallyRefunded(state)),
                        }

                        // Attempt to refund. Reachable from both Cancel and Punish (if tx_punish has not yet been published).
                        let (tx_refund, refund_type) = state.construct_best_bitcoin_refund_tx().context("Couldn't construct best Bitcoin refund transaction").map_err(backoff::Error::transient)?;
                        bitcoin_wallet.ensure_broadcasted(tx_refund, &refund_type.to_string()).await.map_err(|e| backoff::Error::transient(e.context("Couldn't publish best refund transaction")))?;

                        let next_state = match refund_type {
                            RefundType::Full => BobState::BtcRefundPublished(state),
                            RefundType::Partial { .. } => BobState::BtcPartialRefundPublished(state)
                        };

                        Ok(next_state)
                    }
                },
                None,
                None,
            )
            .await
            .context("Failed to check timelocks and refund Bitcoin")?
        }
        BobState::BtcRefundPublished(state) => {
            let signed_tx_refund = state.signed_full_refund_transaction()?;

            // Emit a Tauri event
            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::BtcRefundPublished {
                    btc_refund_txid: signed_tx_refund.compute_txid(),
                },
            );

            // Watch for the refund transaction to be confirmed by its txid
            let tx_refund = state.construct_tx_refund()?;
            let tx_early_refund = state.construct_tx_early_refund();

            let (tx_refund_status, tx_early_refund_status): (
                bitcoin_wallet::Subscription,
                bitcoin_wallet::Subscription,
            ) = tokio::join!(
                bitcoin_wallet.subscribe_to(Box::new(tx_refund.clone())),
                bitcoin_wallet.subscribe_to(Box::new(tx_early_refund.clone())),
            );

            // Either of these two refund transactions could have been published
            // They are mutually exclusive since they spend the same UTXO
            // We wait for either of them to be confirmed, then transition into
            // BtcRefunded state with the txid of the confirmed transaction
            select! {
                // Wait for the refund transaction to be confirmed
                _ = tx_refund_status.wait_until_final() => {
                    let tx_refund_txid = tx_refund.txid();

                    event_emitter.emit_swap_progress_event(
                        swap_id,
                        TauriSwapProgressEvent::BtcRefunded { btc_refund_txid: tx_refund_txid },
                    );

                    BobState::BtcRefunded(state)
                },
                // Wait for the early refund transaction to be confirmed
                _ = tx_early_refund_status.wait_until_final() => {
                    let tx_early_refund_txid = tx_early_refund.txid();

                    tracing::info!(%tx_early_refund_txid, "Alice refunded us our Bitcoin early");

                    event_emitter.emit_swap_progress_event(
                        swap_id,
                        TauriSwapProgressEvent::BtcRefunded { btc_refund_txid: tx_early_refund_txid },
                    );

                    BobState::BtcEarlyRefunded(state)
                },
                infallible = keep_bitcoin_tx_published(&*bitcoin_wallet, swap_id, "full btc refund", signed_tx_refund, BTC_REFUND_REPUBLISH_INTERVAL) => match infallible {},
            }
        }
        BobState::BtcEarlyRefundPublished(state) => {
            let tx_early_refund_tx = state.construct_tx_early_refund();
            let tx_early_refund_txid = tx_early_refund_tx.txid();

            tracing::info!(%tx_early_refund_txid, "Alice has refunded us our Bitcoin early");

            // Emit Tauri event
            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::BtcEarlyRefundPublished {
                    btc_early_refund_txid: tx_early_refund_txid,
                },
            );

            // Wait for confirmations
            let (tx_lock_status, tx_early_refund_status): (
                bitcoin_wallet::Subscription,
                bitcoin_wallet::Subscription,
            ) = tokio::join!(
                bitcoin_wallet.subscribe_to(Box::new(state.tx_lock.clone())),
                bitcoin_wallet.subscribe_to(Box::new(tx_early_refund_tx.clone())),
            );

            select! {
                // The early refund transaction has been published but we cannot guarantee
                // that it will be confirmed before the cancel timelock expires
                result = tx_early_refund_status.wait_until_final() => {
                    result?;

                    event_emitter.emit_swap_progress_event(
                        swap_id,
                        TauriSwapProgressEvent::BtcRefunded { btc_refund_txid: tx_early_refund_txid },
                    );

                    BobState::BtcEarlyRefunded(state)
                },
                // We cannot guarantee that tx_early_refund will be confirmed before the cancel timelock expires
                // Once it expires we will also publish the cancel and refund transactions
                // We will then race to see which one (tx_early_refund or tx_refund) is confirmed first
                // Both transactions refund the Bitcoin to our refund address
                _ = tx_lock_status.wait_until_confirmed_with(state.cancel_timelock) => {
                    BobState::CancelTimelockExpired(state)
                },
            }
        }
        BobState::BtcPartialRefundPublished(state) => {
            // 1. Emit a Tauri event
            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::BtcPartialRefundPublished {
                    btc_partial_refund_txid: state.construct_tx_partial_refund()?.txid(),
                    btc_lock_amount: state.tx_lock.lock_amount(),
                    btc_amnesty_amount: state.btc_amnesty_amount.unwrap_or(bitcoin::Amount::ZERO),
                },
            );

            // TxEarlyRefund might still get published+confirmed before the PartialRefund gets confirmed
            // 2. Wait for either refund transaction to be confirmed

            let tx_partial_refund = state.construct_tx_partial_refund()?;
            let signed_tx_partial_refund = state.signed_partial_refund_transaction()?;
            let tx_early_refund = state.construct_tx_early_refund();

            let (tx_partial_refund_status, tx_early_refund_status) = tokio::join!(
                bitcoin_wallet.subscribe_to(Box::new(tx_partial_refund.clone())),
                bitcoin_wallet.subscribe_to(Box::new(tx_early_refund.clone())),
            );

            select! {
                _ = tx_partial_refund_status.wait_until_final() => {
                    tracing::info!("TxPartialRefund has been confirmed");
                    BobState::BtcPartiallyRefunded(state)
                }
                _ = tx_early_refund_status.wait_until_final() => {
                    tracing::info!("TxEarlyRefund has been confirmed");
                    BobState::BtcEarlyRefunded(state)
                }
                infallible = keep_bitcoin_tx_published(&*bitcoin_wallet, swap_id, "partial btc refund", signed_tx_partial_refund, BTC_REFUND_REPUBLISH_INTERVAL) => match infallible {},
            }
        }
        BobState::BtcPartiallyRefunded(state) => {
            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::BtcPartiallyRefunded {
                    btc_partial_refund_txid: state.construct_tx_partial_refund()?.txid(),
                    btc_lock_amount: state.tx_lock.lock_amount(),
                    btc_amnesty_amount: state.btc_amnesty_amount.unwrap_or(bitcoin::Amount::ZERO),
                },
            );

            // Transition to waiting state where we race remaining_refund_timelock
            // against Alice potentially publishing TxWithhold
            BobState::WaitingForReclaimTimelockExpiration(state)
        }
        BobState::BtcRefunded(state) => {
            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::BtcRefunded {
                    btc_refund_txid: state.signed_full_refund_transaction()?.compute_txid(),
                },
            );

            BobState::BtcRefunded(state)
        }
        BobState::BtcReclaimPublished(state) => {
            // Here we just wait for the amnesty transaction to be confirmed
            let tx_amnesty = state
                .construct_tx_amnesty()
                .context("Couldn't construct Bitcoin amnesty transaction")?;

            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::BtcAmnestyPublished {
                    btc_amnesty_txid: tx_amnesty.txid(),
                    btc_lock_amount: state.tx_lock.lock_amount(),
                    btc_amnesty_amount: state.btc_amnesty_amount.unwrap_or(bitcoin::Amount::ZERO),
                },
            );

            let subscription = bitcoin_wallet
                .subscribe_to(Box::new(tx_amnesty.clone()))
                .await;

            retry(
                "Waiting for Bitcoin amnesty transaction to be published by Alice",
                || async {
                    subscription
                        .clone()
                        .wait_until_final()
                        .await
                        .context("Failed to wait for Bitcoin amnesty transaction to be confirmed")
                        .map_err(backoff::Error::transient)?;

                    event_emitter.emit_swap_progress_event(
                        swap_id,
                        TauriSwapProgressEvent::BtcAmnestyReceived {
                            btc_amnesty_txid: state.construct_tx_amnesty()?.txid(),
                            btc_lock_amount: state.tx_lock.lock_amount(),
                            btc_amnesty_amount: state
                                .btc_amnesty_amount
                                .unwrap_or(bitcoin::Amount::ZERO),
                        },
                    );

                    Ok(BobState::BtcReclaimConfirmed(state.clone()))
                },
                None,
                None,
            )
            .await
            .context("Failed to wait for Bitcoin amnesty transaction to be confirmed")?
        }
        BobState::BtcPunished {
            state,
            tx_lock_id: _,
        } => {
            tracing::info!("You have been punished for not refunding in time");
            event_emitter.emit_swap_progress_event(swap_id, TauriSwapProgressEvent::BtcPunished);
            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::AttemptingCooperativeRedeem,
            );

            tracing::info!("Attempting to cooperatively redeem XMR after being punished");
            let response = event_loop_handle.request_cooperative_xmr_redeem().await;

            match response {
                Ok(Fullfilled {
                    s_a,
                    lock_transfer_proof,
                    ..
                }) => {
                    tracing::info!(
                        "Alice has accepted our request to cooperatively redeem the XMR"
                    );

                    let state5 =
                        match state.attempt_cooperative_redeem(s_a, lock_transfer_proof.into()) {
                            Ok(state5) => state5,
                            Err(error) => {
                                event_emitter.emit_swap_progress_event(
                                    swap_id,
                                    TauriSwapProgressEvent::CooperativeRedeemRejected {
                                        reason: error.to_string(),
                                    },
                                );

                                return Err(error).context(
                                    "Alice revealed an invalid key for cooperative XMR redeem",
                                );
                            }
                        };

                    // TODO: Extract this into an infallible function with a trait
                    // TODO: This is duplicated in the transition from BtcRedeemed to XmrRedeemed
                    // TODO: We should transition into BtcRedeemed here. We should rename BtcRedeemed to something like "XmrRedeemable"
                    let event_emitter_for_callback = event_emitter.clone();

                    state5
                        .infallible_wait_for_xmr_lock_confirmation(
                            &*monero_wallet,
                            state5.lock_transfer_proof.tx_hash(),
                            10,
                            Some(
                                move |(
                                    xmr_lock_txid,
                                    xmr_lock_tx_confirmations,
                                    xmr_lock_tx_target_confirmations,
                                )| {
                                    event_emitter_for_callback.emit_swap_progress_event(
                                    swap_id,
                                    TauriSwapProgressEvent::WaitingForXmrConfirmationsBeforeRedeem {
                                        xmr_lock_txid,
                                        xmr_lock_tx_confirmations,
                                        xmr_lock_tx_target_confirmations,
                                    },
                                );
                                },
                            ),
                        )
                        .await
                        .context("Failed to wait for Monero lock transaction to be confirmed")?;

                    match retry(
                        "Constructing Monero redeem transaction",
                        || async {
                            state5
                                .clone()
                                .construct_xmr_redeem_transaction(
                                    &monero_wallet,
                                    swap_id,
                                    monero_receive_pool.clone(),
                                )
                                .await
                                .map_err(backoff::Error::transient)
                        },
                        // TODO: Once we validate the key, make this infallible
                        Some(Duration::from_secs(5 * 60)),
                        None,
                    )
                    .await
                    .context("Failed to construct Monero redeem transaction")
                    {
                        Ok(xmr_redeem_tx) => {
                            return Ok(BobState::XmrRedeemConstructed {
                                state: state5,
                                xmr_redeem_tx,
                            });
                        }
                        Err(error) => {
                            event_emitter.emit_swap_progress_event(
                                swap_id,
                                TauriSwapProgressEvent::CooperativeRedeemRejected {
                                    reason: error.to_string(),
                                },
                            );

                            let err: std::result::Result<_, anyhow::Error> =
                                Err(error).context("Failed to redeem XMR with revealed XMR key");

                            return err;
                        }
                    }
                }
                Ok(Rejected { reason, .. }) => {
                    let err = Err(reason.clone())
                        .context("Alice rejected our request for cooperative XMR redeem");

                    event_emitter.emit_swap_progress_event(
                        swap_id,
                        TauriSwapProgressEvent::CooperativeRedeemRejected {
                            reason: reason.to_string(),
                        },
                    );

                    tracing::error!(
                        %reason,
                        "Alice rejected our request for cooperative XMR redeem"
                    );

                    return err;
                }
                Err(error) => {
                    tracing::error!(
                        %error,
                        "Failed to request cooperative XMR redeem from Alice"
                    );

                    event_emitter.emit_swap_progress_event(
                        swap_id,
                        TauriSwapProgressEvent::CooperativeRedeemRejected {
                            reason: error.to_string(),
                        },
                    );

                    return Err(error)
                        .context("Failed to request cooperative XMR redeem from Alice");
                }
            };
        }
        BobState::BtcEarlyRefunded(state) => {
            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::BtcEarlyRefunded {
                    btc_early_refund_txid: state.construct_tx_early_refund().txid(),
                },
            );
            BobState::BtcEarlyRefunded(state)
        }
        BobState::BtcReclaimConfirmed(state) => {
            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::BtcAmnestyReceived {
                    btc_amnesty_txid: state.construct_tx_amnesty()?.txid(),
                    btc_lock_amount: state.tx_lock.lock_amount(),
                    btc_amnesty_amount: state.btc_amnesty_amount.unwrap_or(bitcoin::Amount::ZERO),
                },
            );
            BobState::BtcReclaimConfirmed(state)
        }
        BobState::WaitingForReclaimTimelockExpiration(state) => {
            // Race between:
            // - Remaining refund timelock expiring (so we can publish TxReclaim)
            // - Alice publishing TxWithhold
            let tx_partial_refund = state.construct_tx_partial_refund()?;

            let remaining_refund_timelock = state.remaining_refund_timelock.context(
                "Can't wait for remaining refund timelock because remaining_refund_timelock is missing",
            )?;

            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::WaitingForEarnestDepositTimelockExpiration {
                    btc_partial_refund_txid: tx_partial_refund.txid(),
                    btc_lock_amount: state.tx_lock.lock_amount(),
                    btc_amnesty_amount: state.btc_amnesty_amount.unwrap_or(bitcoin::Amount::ZERO),
                    target_blocks: remaining_refund_timelock.into(),
                    blocks_until_expiry: remaining_refund_timelock.into(),
                },
            );

            retry("Wait for reclaim timelock expiration", || {
                let state = state.clone();
                let bitcoin_wallet = bitcoin_wallet.clone();
                let event_emitter = event_emitter.clone();
                let tx_partial_refund = tx_partial_refund.clone();

                async move {
                    let tx_withhold = state.construct_tx_withhold()
                        .map_err(backoff::Error::transient)?;

                    let (tx_partial_refund_status, tx_withhold_status) = tokio::join!(
                        bitcoin_wallet.subscribe_to(Box::new(tx_partial_refund.clone())),
                        bitcoin_wallet.subscribe_to(Box::new(tx_withhold)),
                    );

                    // Emit a tauri event everytime the TxPartialRefund status changes so we can
                    // show an estimate when we will be able to claim the remaining bitcoin
                    let timelock_expired_future = tx_partial_refund_status.wait_until(|status| {
                        event_emitter.emit_swap_progress_event(
                            swap_id,
                            TauriSwapProgressEvent::WaitingForEarnestDepositTimelockExpiration {
                                btc_partial_refund_txid: tx_partial_refund.txid(),
                                btc_lock_amount: state.tx_lock.lock_amount(),
                                btc_amnesty_amount: state.btc_amnesty_amount.unwrap_or(bitcoin::Amount::ZERO),
                                target_blocks: remaining_refund_timelock.into(),
                                blocks_until_expiry: status.blocks_left_until(remaining_refund_timelock),
                            },
                        );

                        status.is_confirmed_with(remaining_refund_timelock.0)
                    });

                    select! {
                        // Wait for remaining_refund_timelock confirmations on tx_partial_refund
                        result = timelock_expired_future => {
                            result.map_err(backoff::Error::transient)?;
                            tracing::info!("Remaining refund timelock expired, can now publish TxReclaim");
                            Ok(BobState::ReclaimTimelockExpired(state))
                        }
                        // Watch for Alice publishing TxWithhold
                        _ = tx_withhold_status.wait_until_seen() => {
                            tracing::info!("Alice published TxWithhold, amnesty output is being burnt");
                            Ok(BobState::BtcWithholdPublished(state))
                        }
                    }
                }
            }, None, None).await?
        }
        BobState::ReclaimTimelockExpired(state) => {
            retry("Reclaim anti-spam deposit", || {
                let state = state.clone();
                let bitcoin_wallet = bitcoin_wallet.clone();

                async move {
                    // First check if TxWithhold was seen (we may have missed it while offline)
                    let tx_withhold = state.construct_tx_withhold()
                        .map_err(backoff::Error::transient)?;
                    let tx_withhold_status = bitcoin_wallet.status_of_script(&tx_withhold).await.map_err(backoff::Error::transient)?;

                    if tx_withhold_status.has_been_seen() {
                        tracing::info!("TxWithhold was already published, transitioning to BtcWithholdPublished");
                        return Ok(BobState::BtcWithholdPublished(state));
                    }

                    // TxWithhold not published, we can publish TxReclaim
                    // Alice always sends the amnesty signature in swap setup
                    let transaction = state.signed_amnesty_transaction()
                        .context("Couldn't construct Bitcoin amnesty transaction")
                        .map_err(backoff::Error::transient)?;
                    bitcoin_wallet.ensure_broadcasted(transaction, "reclaim")
                        .await
                        .context("Couldn't ensure broadcast of Bitcoin amnesty transaction")
                        .map_err(backoff::Error::transient)?;

                    Ok(BobState::BtcReclaimPublished(state))
                }
            }, None, None).await?
        }
        BobState::BtcWithholdPublished(state) => {
            // Wait for TxWithhold confirmation
            let tx_withhold = state.construct_tx_withhold()?;
            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::BtcWithholdPublished {
                    btc_withhold_txid: tx_withhold.txid(),
                    btc_lock_amount: state.tx_lock.lock_amount(),
                    btc_amnesty_amount: state.btc_amnesty_amount.unwrap_or(bitcoin::Amount::ZERO),
                },
            );

            retry(
                "Wait for TxWithhold confirmation",
                || {
                    let state = state.clone();
                    let bitcoin_wallet = bitcoin_wallet.clone();

                    async move {
                        let tx_withhold = state
                            .construct_tx_withhold()
                            .map_err(backoff::Error::transient)?;
                        let subscription = bitcoin_wallet.subscribe_to(Box::new(tx_withhold)).await;

                        subscription
                            .wait_until_final()
                            .await
                            .context("Failed to wait for TxWithhold confirmation")
                            .map_err(backoff::Error::transient)?;

                        tracing::info!("TxWithhold confirmed, amnesty output is burnt");
                        Ok(BobState::BtcWithheld(state))
                    }
                },
                None,
                None,
            )
            .await?
        }
        BobState::BtcWithheld(state) => {
            // Watch for Alice publishing TxMercy
            // Alice may grant mercy after withholding our refund
            // However, we don't expect Alice to publish the tx at once, if at all.
            // Thus we only check once, and then stop the swap.
            // User's can still manually resume the swap to check again.
            let tx_withhold = state.construct_tx_withhold()?;
            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::BtcWithheld {
                    btc_withhold_txid: tx_withhold.txid(),
                    btc_lock_amount: state.tx_lock.lock_amount(),
                    btc_amnesty_amount: state.btc_amnesty_amount.unwrap_or(bitcoin::Amount::ZERO),
                },
            );

            let tx_mercy = state.construct_tx_mercy()?;

            let mercy_status = bitcoin_wallet
                .status_of_script(&tx_mercy)
                .await
                .context("Failed to check TxMercy status")?;

            if mercy_status.has_been_seen() {
                BobState::BtcMercyPublished(state)
            } else {
                BobState::BtcWithheld(state)
            }
        }
        BobState::BtcMercyPublished(state) => {
            // Wait for TxMercy confirmation
            let tx_mercy = state.construct_tx_mercy()?;
            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::BtcMercyPublished {
                    btc_mercy_txid: tx_mercy.txid(),
                    btc_lock_amount: state.tx_lock.lock_amount(),
                    btc_amnesty_amount: state.btc_amnesty_amount.unwrap_or(bitcoin::Amount::ZERO),
                },
            );

            retry(
                "Wait for TxMercy confirmation",
                || {
                    let state = state.clone();
                    let bitcoin_wallet = bitcoin_wallet.clone();

                    async move {
                        let tx_mercy = state
                            .construct_tx_mercy()
                            .map_err(backoff::Error::transient)?;
                        let subscription = bitcoin_wallet.subscribe_to(Box::new(tx_mercy)).await;

                        subscription
                            .wait_until_final()
                            .await
                            .context("Failed to wait for TxMercy confirmation")
                            .map_err(backoff::Error::transient)?;

                        tracing::info!("TxMercy confirmed, received withheld funds back");
                        Ok(BobState::BtcMercyConfirmed(state))
                    }
                },
                None,
                None,
            )
            .await?
        }
        BobState::BtcMercyConfirmed(state) => {
            // Terminal state - we received the withheld funds back
            let tx_mercy = state.construct_tx_mercy()?;
            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::BtcMercyConfirmed {
                    btc_mercy_txid: tx_mercy.txid(),
                    btc_lock_amount: state.tx_lock.lock_amount(),
                    btc_amnesty_amount: state.btc_amnesty_amount.unwrap_or(bitcoin::Amount::ZERO),
                },
            );
            BobState::BtcMercyConfirmed(state)
        }
        BobState::SafelyAborted => BobState::SafelyAborted,
        BobState::XmrRedeemed { tx_lock_id } => {
            event_emitter.emit_swap_progress_event(
                swap_id,
                TauriSwapProgressEvent::XmrRedeemed {
                    // We don't have the txids of the redeem transaction here, so we can't emit them
                    // We return an empty array instead
                    xmr_redeem_txids: vec![],
                    xmr_receive_pool: monero_receive_pool.clone(),
                },
            );
            BobState::XmrRedeemed { tx_lock_id }
        }
    })
}

/// Construct the Hermes transaction: spends the funding output Alice attached
/// to the lock transaction, with the encrypted signature embedded in tx_extra.
///
/// Retries indefinitely on transient errors.
/// How often we re-publish the Hermes transaction while waiting for it to
/// confirm, in case the daemon forgot about it before it was mined.
const HERMES_REPUBLISH_INTERVAL: Duration = Duration::from_secs(120);

/// Bounded retry for the network sub-requests inside a single Hermes-tx
/// construction, so a brief blip recovers locally instead of bubbling up to
/// [`advance_hermes`] and redoing the funding-output wait and block scan.
const HERMES_CONSTRUCT_INNER_RETRY: Duration = Duration::from_secs(45);

async fn construct_hermes_tx(
    monero_wallet: &monero::Wallets,
    state: &State4,
    env_config: &env::Config,
) -> Result<monero_oxide_wallet::transaction::Transaction> {
    let message = crate::protocol::hermes::encode_encrypted_signature(&state.tx_redeem_encsig())
        .context("Failed to encode the encrypted signature into a Hermes message")?;
    let lock_tx_hash = state.lock_transfer_proof().tx_hash();

    // The funding output only becomes spendable once the lock transaction is
    // fully confirmed.
    monero_wallet
        .wait_until_confirmed(
            &lock_tx_hash,
            env_config.monero_finality_confirmations,
            None::<fn((monero::TxHash, u64, u64))>,
        )
        .await
        .context("Failed to wait for the Hermes funding output to become spendable")?;

    let data = message.to_arbitrary_data(
        zeroize::Zeroizing::new(state.private_view_key().0.scalar),
        &mut rand::rngs::OsRng,
    );

    let inner_retry = backoff::ExponentialBackoffBuilder::new()
        .with_max_elapsed_time(Some(HERMES_CONSTRUCT_INNER_RETRY))
        .build();

    monero_wallet
        .construct_data_tx(
            &lock_tx_hash,
            state.hermes_wallet_spend_key(),
            state.private_view_key(),
            state.hermes_wallet_address(env_config.monero_network),
            data,
            Some(inner_retry),
        )
        .await
        .context("Failed to construct the Hermes data transaction")
}

/// Publish the Hermes transaction, skipping the publish if it is already
/// present on chain (e.g. after a restart).
async fn publish_hermes_tx(
    monero_wallet: &monero::Wallets,
    hermes_tx: &monero_oxide_wallet::transaction::Transaction,
) -> Result<()> {
    let hermes_tx_hash = monero::TxHash::from_tx(hermes_tx);

    if monero_wallet
        .is_transaction_present(&hermes_tx_hash)
        .await
        .context("Failed to check whether the Hermes transaction is already present on chain")?
    {
        return Ok(());
    }

    monero_wallet
        .rpc_client()
        .await
        .context("Failed to acquire Monero RPC client")?
        .publish_transaction(hermes_tx)
        .await
        .context("Failed to publish the Hermes transaction")?;

    tracing::info!(%hermes_tx_hash, "Published encrypted signature via Hermes");

    Ok(())
}

/// Advance the on-chain Hermes channel by one step:
/// `Constructing` → `Constructed` → `Published` → `Confirmed`. Once `Confirmed`
/// nothing remains, so this never resolves; the `EncSigReadyToBeSent` arm exits
/// via its join check once p2p has also sent.
///
/// This is the single retry boundary for the Hermes channel: every step retries
/// indefinitely here, so a transient Monero error never bails the swap. The
/// `Published` step waits for confirmation while re-broadcasting periodically,
/// so a tx that dropped from the mempool gets rebroadcast.
async fn advance_hermes(
    monero_wallet: &monero::Wallets,
    swap_id: Uuid,
    state: &State4,
    env_config: &env::Config,
    hermes: &HermesProgress,
) -> HermesProgress {
    retry(
        "Advancing the Hermes channel",
        || async {
            match hermes {
                HermesProgress::None => Ok(HermesProgress::Constructing),
                HermesProgress::Constructing => {
                    let hermes_tx = construct_hermes_tx(monero_wallet, state, env_config)
                        .await
                        .map_err(backoff::Error::transient)?;
                    Ok(HermesProgress::Constructed(hermes_tx))
                }
                HermesProgress::Constructed(hermes_tx) => {
                    publish_hermes_tx(monero_wallet, hermes_tx)
                        .await
                        .map_err(backoff::Error::transient)?;
                    Ok(HermesProgress::Published(hermes_tx.clone()))
                }
                HermesProgress::Published(hermes_tx) => {
                    infallible_wait_for_monero_tx_confirmation(
                        monero_wallet,
                        swap_id,
                        "hermes",
                        hermes_tx,
                        1,
                        HERMES_REPUBLISH_INTERVAL,
                    )
                    .await;
                    Ok(HermesProgress::Confirmed(hermes_tx.clone()))
                }
                HermesProgress::Confirmed(_) => {
                    std::future::pending::<Result<HermesProgress, backoff::Error<anyhow::Error>>>()
                        .await
                }
            }
        },
        None,
        Duration::from_secs(60),
    )
    .await
    .expect("we never stop retrying to advance the Hermes channel")
}
