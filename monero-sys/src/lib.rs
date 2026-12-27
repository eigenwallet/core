//! A wrapper around the Monero C++ API.
//!
//! This crate provides a safe wrapper around the Monero C++ API.
//! It is used to create and manage Monero wallets, and to interact with the
//! Monero network.
//!
//! The intended use is to create a [`WalletHandle`], which will create a dedicated thread
//! for the wallet being opened.
//!
//! The wallet thread will be running in the background, and the [`WalletHandle`] will
//! internally communicate with the wallet thread.

mod bridge;
pub mod database;

pub use bridge::wallet_listener;
pub use bridge::{TraceListener, WalletEventListener, WalletListenerBox};
pub use database::{Database, RecentWallet};
use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, Weak};
use std::{
    any::Any, cmp::Ordering, collections::HashMap, fmt::Display, future::Future, ops::Deref,
    pin::Pin, time::Duration,
};
use throttle::Throttle;

use anyhow::{Context, Result, anyhow, bail};
use backoff::{future::retry_notify, retry_notify as blocking_retry_notify};
use cxx::{CxxString, CxxVector, UniquePtr, let_cxx_string};
use serde::{Deserialize, Serialize};
use tokio::sync::{
    mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
    oneshot,
};
use url::Url;

use bridge::ffi::{self};
use typeshare::typeshare;
use uuid::Uuid;

/// Approval callback for transactions
/// The callback receives (txid, amount, fee) and returns whether to proceed with the transaction
pub type ApprovalCallback = Arc<
    dyn Fn(
            String,
            monero_oxide_ext::Amount,
            monero_oxide_ext::Amount,
        ) -> Pin<Box<dyn Future<Output = bool> + Send>>
        + Send
        + Sync,
>;

/// A handle which can communicate with the wallet thread via channels.
#[derive(Clone)]
pub struct WalletHandle {
    inner: Arc<WalletThread>,
}

/// The wallet thread of one wallet, and the channel to it.
///
/// `WalletHandle::open_with` starts one wallet thread for each wallet that it
/// opens. The name of the wallet thread is `wallet-<file name>`. The wallet
/// thread owns the C++ wallet and runs `Wallet::run`. All calls from Rust to
/// the C++ wallet run on the wallet thread.
///
/// All clones of a [`WalletHandle`] share this value. When the last
/// [`WalletHandle`] drops, `drop` runs on the thread that dropped it (usually a
/// tokio worker thread). `drop` closes the channel. Then `Wallet::run` closes the
/// C++ wallet, and the wallet thread stops. `drop` waits until the wallet thread
/// stops. On some threads, a new thread waits in place of `drop`. See
/// `CANNOT_JOIN_WALLET_THREAD`.
///
/// Without this wait, the process can exit while the wallet thread is in
/// `closeWallet`. Then the static destructors run during `closeWallet`, and the
/// process crashes.
struct WalletThread {
    /// The channel to the wallet thread. This field is `None` only during `drop`.
    call_sender: Option<UnboundedSender<Call>>,
    /// The join handle of the wallet thread.
    join_handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for WalletThread {
    fn drop(&mut self) {
        // Close the channel. Then `Wallet::run` closes the C++ wallet, and the
        // wallet thread stops.
        self.call_sender.take();

        let Some(join_handle) = self.join_handle.take() else {
            return;
        };

        // On some threads, a wait for the wallet thread never ends. See
        // `CANNOT_JOIN_WALLET_THREAD`. On these threads, a new thread waits for
        // the wallet thread, and this thread continues.
        if CANNOT_JOIN_WALLET_THREAD.get() {
            let result = std::thread::Builder::new()
                .name("wallet-join".to_owned())
                .spawn(move || join_wallet_thread(join_handle));

            if let Err(error) = result {
                tracing::error!(%error, "Failed to start a thread that waits for the wallet thread");
            }

            return;
        }

        join_wallet_thread(join_handle);
    }
}

thread_local! {
    /// `true` on the threads where `WalletThread::drop` must not wait for a
    /// wallet thread:
    /// - On a wallet thread. The wallet thread cannot wait for itself.
    /// - On a thread that ran a call from C++ into Rust: a listener callback or a
    ///   C++ log message. The C++ refresh thread makes these calls, and
    ///   `closeWallet` waits until the C++ refresh thread stops. Thus the wallet
    ///   thread cannot stop while a call from the C++ refresh thread waits for it.
    ///
    /// On these threads, a `wallet-join` thread waits for the wallet thread, and
    /// nothing waits for the `wallet-join` thread. Thus the process can exit while
    /// the wallet closes. To make sure that the wallet closes before the process
    /// exits, drop the last [`WalletHandle`] on a different thread, for example in
    /// a tokio task.
    ///
    /// The value never goes back to `false`. This is safe: Rust calls C++ only on
    /// the wallet threads and on threads that hold no [`WalletHandle`]. Thus the
    /// other threads that get the value are C++ threads, and they run Rust code
    /// only in calls from C++. Also, a `true` value can only stop `drop` from
    /// waiting. It cannot cause a deadlock.
    static CANNOT_JOIN_WALLET_THREAD: Cell<bool> = const { Cell::new(false) };
}

/// Call this at the start of each call from C++ into Rust. See
/// `CANNOT_JOIN_WALLET_THREAD`.
pub(crate) fn enter_cpp_callback() {
    CANNOT_JOIN_WALLET_THREAD.set(true);
}

/// Wait until the wallet thread stops. Log an error if it panicked.
fn join_wallet_thread(join_handle: std::thread::JoinHandle<()>) {
    let thread_name = join_handle.thread().name().unwrap_or("unnamed").to_owned();

    if let Err(panic_payload) = join_handle.join() {
        tracing::error!(
            thread = %thread_name,
            error = %panic_message(&*panic_payload),
            "Wallet thread panicked. The wallet is possibly not closed and not stored."
        );
    }
}

/// A reference to a wallet that does not keep the wallet open.
///
/// A listener on a wallet must hold this type, and not a [`WalletHandle`]. The
/// wallet thread owns its listeners. If a listener held a [`WalletHandle`], the
/// wallet thread would keep its own channel open, and the wallet would never close.
#[derive(Clone)]
pub struct WeakWalletHandle {
    inner: Weak<WalletThread>,
}

impl WeakWalletHandle {
    /// Get a [`WalletHandle`]. Returns `None` after the last [`WalletHandle`] dropped.
    pub fn upgrade(&self) -> Option<WalletHandle> {
        self.inner.upgrade().map(|inner| WalletHandle { inner })
    }
}

/// Get the message of a panic from its payload.
fn panic_message(panic_payload: &(dyn Any + Send)) -> &str {
    if let Some(error) = panic_payload.downcast_ref::<&str>() {
        error
    } else if let Some(error) = panic_payload.downcast_ref::<String>() {
        error.as_str()
    } else {
        "error message unavailable: couldn't parse panic payload"
    }
}

/// A wrapper around a wallet that can be used to call methods on it.
/// It must live in a single thread due to ffi constraints [1].
///
/// [1] The Monero codebase uses thread local storage and other mechanisms,
/// meaning that it's not safe to access the wallet from any thread other than
/// the one it was created on.
/// This goes for Wallet and WalletManager, meaning that each Wallet must be in its
/// WalletManager's thread (since you need a WalletManager to create a Wallet).
///
pub struct Wallet {
    wallet: FfiWallet,
    manager: WalletManager,
    call_receiver: UnboundedReceiver<Call>,
    pending_transactions: HashMap<Uuid, PendingTransactionHandle>,
}

/// A function call to be executed on the wallet and a channel to send the result back.
struct Call {
    function: Box<
        dyn FnOnce(&mut FfiWallet, &mut HashMap<Uuid, PendingTransactionHandle>) -> AnyBox + Send,
    >,
    sender: oneshot::Sender<AnyBox>,
}

type AnyBox = Box<dyn Any + Send>;

/// A singleton responsible for managing (creating, opening, ...) wallets.
struct WalletManager {
    /// A wrapper around the raw C++ wallet manager pointer.
    inner: RawWalletManager,
    _log_guard: LogCallbackGuard,
}

/// Refcounted guard for the process-wide C++ log callback.
///
/// `WalletManagerFactory` and the easylogging++ callback registry are global,
/// so the callback must stay installed while any [`WalletManager`] exists and
/// be uninstalled once the last one drops. If a new [`WalletManager`] is later
/// constructed, the callback is re-installed; install/uninstall stay balanced.
struct LogCallbackGuard;

static LOG_CALLBACK_USERS: Mutex<usize> = Mutex::new(0);

impl LogCallbackGuard {
    fn acquire(span_name: &str) -> anyhow::Result<Self> {
        let mut count = LOG_CALLBACK_USERS
            .lock()
            .expect("log callback mutex not poisoned");
        if *count == 0 {
            let_cxx_string!(span_name = span_name);
            bridge::log::install_log_callback(&span_name)
                .context("Failed to install log callback: FFI call failed with exception")?;
        }
        *count += 1;

        Ok(Self)
    }
}

impl Drop for LogCallbackGuard {
    fn drop(&mut self) {
        let mut count = LOG_CALLBACK_USERS
            .lock()
            .expect("log callback mutex not poisoned");
        *count -= 1;
        if *count == 0 {
            if let Err(e) = bridge::log::uninstall_log_callback() {
                tracing::error!(error=%e, "Failed to uninstall C++ log callback");
            }
        }
    }
}

/// This is our own wrapper around a raw C++ wallet manager pointer.
struct RawWalletManager {
    inner: *mut ffi::WalletManager,
}

/// A single Monero wallet.
pub struct FfiWallet {
    inner: RawWallet,
    listeners: Arc<Mutex<Vec<Box<dyn WalletEventListener>>>>,
}

/// This is our own wrapper around a raw C++ wallet pointer.
/// Do not use for anything except passing it to [`FfiWallet::new`].
struct RawWallet {
    inner: *mut ffi::Wallet,
}

pub const fn no_listener<T>() -> Option<fn(T)> {
    Some(|_| {})
}

/// The progress of synchronization of a wallet with the remote node.
#[derive(Debug, Clone, Copy)]
pub struct SyncProgress {
    /// The current block height of the wallet.
    pub current_block: u64,
    /// The target block height of the wallet.
    pub target_block: u64,
}

/// The status of a transaction.
#[derive(Debug, Clone)]
pub struct TxStatus {
    /// The amount received in the transaction.
    pub received: monero_oxide_ext::Amount,
    /// Whether the transaction is in the mempool.
    pub in_pool: bool,
    /// The number of confirmations the transaction has.
    pub confirmations: u64,
}

/// The result of checking a reserve proof.
#[derive(Debug, Clone)]
pub struct ReserveProofStatus {
    /// Whether the proof is valid.
    pub good: bool,
    /// The total amount proven
    pub total: monero_oxide_ext::Amount,
    /// The amount that has been spent from the proven outputs.
    pub spent: monero_oxide_ext::Amount,
}

/// A receipt returned after successfully publishing a transaction.
/// Contains basic information needed for later verification.
pub struct TxReceipt {
    pub txid: String,
    /// A map that has an entry for each non-change output
    /// where the key is the output's address and the value is the transfer key
    /// corresponding to that output. We use these for our transfer proofs.
    /// In Monero lingo, this is the r for each K^s/K^v.
    ///
    /// Key is `MoneroAddress::to_string()`. It's not viable to use the address directly.
    pub tx_keys: HashMap<String, monero_oxide_ext::PrivateKey>,
    /// The blockchain height at the time of publication.
    pub height: u64,
}

/// A remote node to connect to.
#[derive(Debug, Clone, Default)]
pub struct Daemon {
    pub hostname: String,
    pub port: u16,
    pub ssl: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[typeshare]
pub struct TransactionInfo {
    #[serde(with = "monero_serde")]
    pub fee: monero_oxide_ext::Amount,
    #[serde(with = "monero_serde")]
    pub amount: monero_oxide_ext::Amount,
    #[typeshare(serialized_as = "number")]
    pub confirmations: u64,
    pub tx_hash: String,
    pub direction: TransactionDirection,
    #[typeshare(serialized_as = "number")]
    pub timestamp: u64,
    /// For incoming transactions, the address that received the funds (if determinable)
    #[serde(skip_serializing_if = "Option::is_none")]
    #[typeshare(serialized_as = "Option<String>")]
    pub received_address: Option<String>,
}

#[typeshare]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubaddressSummary {
    #[typeshare(serialized_as = "number")]
    pub account_index: u32,
    #[typeshare(serialized_as = "number")]
    pub address_index: u32,
    #[typeshare(serialized_as = "String")]
    #[serde(with = "swap_serde::monero::address_serde")]
    pub address: monero_address::MoneroAddress,
    pub label: String,
    /// The total amount historically received from this subaddress in atomic units
    #[typeshare(serialized_as = "number")]
    pub received: u64,
    /// The total number of transactions received into this subaddress
    #[typeshare(serialized_as = "number")]
    pub tx_count: u32,
    /// Currently spendable (confirmed/unlocked) balance for this subaddress in atomic units
    #[typeshare(serialized_as = "number")]
    pub unlocked_balance: u64,
}

#[typeshare]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum TransactionDirection {
    In,
    Out,
}

/// A wrapper around a pending transaction.
///
/// Safety: do _not_ implement copy, send, sync, ...
///
/// Must be manually dropped via FfiWallet::dispose_pending_transaction.
pub struct PendingTransactionHandle(*mut ffi::PendingTransaction);

/// Struct containing a raw pointer to a transaction history.
struct TransactionHistoryHandle(*mut ffi::TransactionHistory);

/// Struct containing a raw pointer to a single transaction.
struct TransactionInfoHandle(*mut ffi::TransactionInfo);

#[derive(Debug, thiserror::Error)]
#[error("Couldn't complete wallet operation because the channel was closed")]
pub struct ChannelClosed;

impl WalletHandle {
    fn new(call_sender: UnboundedSender<Call>, wallet_thread: std::thread::JoinHandle<()>) -> Self {
        Self {
            inner: Arc::new(WalletThread {
                call_sender: Some(call_sender),
                join_handle: Some(wallet_thread),
            }),
        }
    }

    /// Get a [`WeakWalletHandle`] to the same wallet.
    pub fn downgrade(&self) -> WeakWalletHandle {
        WeakWalletHandle {
            inner: Arc::downgrade(&self.inner),
        }
    }

    fn call_sender(&self) -> &UnboundedSender<Call> {
        // This `expect` never panics:
        // - Only `WalletThread::drop` sets `call_sender` to `None`.
        // - `WalletThread::drop` runs only when no `WalletHandle` exists.
        // - This function borrows a `WalletHandle`, thus a `WalletHandle` exists while it runs.
        self.inner
            .call_sender
            .as_ref()
            .expect("call sender to only be taken when the last handle is dropped")
    }

    /// Open an existing wallet or create a new one, with a random seed.
    pub async fn open_or_create(
        path: String,
        daemon: Daemon,
        network: monero_address::Network,
        background_sync: bool,
    ) -> anyhow::Result<Self> {
        Self::open_or_create_with_password(path, None, daemon, network, background_sync).await
    }

    /// Common implementation used by all `open_*` helpers.
    /// Spawns a dedicated wallet thread. Gets the WalletManager. Calls the wallet_op closure with the WalletManager.
    /// The wallet_op closure determines which specific WalletManager method is called to create the wallet.
    async fn open_with<F>(path: String, daemon: Daemon, wallet_op: F) -> anyhow::Result<Self>
    where
        F: FnOnce(&mut WalletManager) -> anyhow::Result<FfiWallet> + Send + 'static,
    {
        // The name of the wallet thread comes from the wallet path, and
        // `std::thread::Builder::name` panics on a NUL byte. Return an error before that.
        if path.contains('\0') {
            bail!("Wallet path contains a NUL byte");
        }

        let (call_sender, call_receiver) = unbounded_channel();

        let wallet_name = path.rsplit('/').next().unwrap_or(&path).to_owned();
        let thread_name = format!("wallet-{wallet_name}");
        let current_dispatcher = tracing::dispatcher::get_default(|d| d.clone());
        let (tx, rx) = oneshot::channel::<Result<()>>();

        let wallet_thread = std::thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                let _guard = tracing::dispatcher::set_default(&current_dispatcher);

                // See `CANNOT_JOIN_WALLET_THREAD`.
                CANNOT_JOIN_WALLET_THREAD.set(true);

                // Get the WalletManager
                // If we fail, send the error through the oneshot channel
                let mut manager = match WalletManager::new(daemon.clone(), &wallet_name) {
                    Ok(m) => m,
                    Err(e) => {
                        let _ = tx.send(Err(e.context("failed to create wallet manager")));
                        return;
                    }
                };

                // Open the wallet via caller-supplied closure
                // If we fail, send the error through the oneshot channel
                let wallet = match wallet_op(&mut manager) {
                    Ok(w) => w,
                    Err(e) => {
                        let _ = tx.send(Err(e.context("failed to open or create wallet")));
                        return;
                    }
                };

                // Run the wallet thread
                let mut wrapped = Wallet::new(wallet, manager, call_receiver);
                let _ = tx.send(Ok(()));

                if let Err(e) = wrapped.run() {
                    tracing::error!(error=%e, "Wallet thread errored, continuing shutdown of it");
                };
            })
            .context("Couldn't start wallet thread")?;

        // Make the `WalletHandle` before the first `await`. If the caller cancels
        // this future, the `WalletHandle` drops, and `WalletThread::drop` waits
        // until the wallet thread stops.
        let handle = WalletHandle::new(call_sender, wallet_thread);

        // Wait for the thread to report success or failure
        rx.await
            .context("Failed to get result from wallet creation thread through oneshot channel")?
            .context("Failed to open or create wallet")?;

        handle
            .check_wallet()
            .await
            .context("Failed to open wallet because health check failed")?;

        Ok(handle)
    }

    pub async fn open_with_password(
        path: String,
        password: impl Into<Option<String>>,
        daemon: Daemon,
        network: monero_address::Network,
        background_sync: bool,
    ) -> anyhow::Result<Self> {
        let password: Option<String> = password.into();

        Self::open_with(path.clone(), daemon.clone(), move |manager| {
            manager.open_wallet(
                &path,
                password.as_ref(),
                network,
                background_sync,
                daemon,
                Box::new(TraceListener::new(path.clone())),
            )
        })
        .await
    }

    /// Opens an existing wallet or creates a new one with the specified password.
    /// Uses password-based encryption for the wallet file.
    /// If no password is provided, the wallet will be unencrypted.
    pub async fn open_or_create_with_password(
        path: String,
        password: impl Into<Option<String>>,
        daemon: Daemon,
        network: monero_address::Network,
        background_sync: bool,
    ) -> anyhow::Result<Self> {
        let password: Option<String> = password.into();

        Self::open_with(path.clone(), daemon.clone(), move |manager| {
            manager.open_or_create_wallet(
                &path,
                password.as_ref(),
                network,
                background_sync,
                daemon.clone(),
            )
        })
        .await
    }

    /// Opens an existing wallet or recovers it from a mnemonic seed.
    /// If the wallet exists at the path, it opens the existing wallet.
    /// Otherwise, it creates a new wallet by recovering from the provided seed.
    pub async fn open_or_create_from_seed(
        path: String,
        mnemonic: String,
        network: monero_address::Network,
        restore_height: u64,
        background_sync: bool,
        daemon: Daemon,
    ) -> anyhow::Result<Self> {
        Self::open_or_create_from_seed_with_password(
            path,
            mnemonic,
            None,
            network,
            restore_height,
            background_sync,
            daemon,
        )
        .await
    }

    pub async fn open_or_create_from_seed_with_password(
        path: String,
        mnemonic: String,
        password: impl Into<Option<String>>,
        network: monero_address::Network,
        restore_height: u64,
        background_sync: bool,
        daemon: Daemon,
    ) -> anyhow::Result<Self> {
        let password = password.into();

        Self::open_with(path.clone(), daemon.clone(), move |manager| {
            if manager.wallet_exists(&path)? {
                manager.open_wallet(
                    &path,
                    password.as_ref(),
                    network,
                    background_sync,
                    daemon.clone(),
                    Box::new(TraceListener::new(path.clone())),
                )
            } else {
                manager.recover_wallet(
                    &path,
                    password.as_deref(),
                    &mnemonic,
                    network,
                    restore_height,
                    background_sync,
                    daemon.clone(),
                )
            }
        })
        .await
    }

    /// Opens an existing wallet or creates one from spend/view keys.
    /// If the wallet exists at the path, it opens the existing wallet.
    /// Otherwise, it creates a new wallet from the provided cryptographic keys.
    #[allow(clippy::too_many_arguments)]
    pub async fn open_or_create_from_keys(
        path: String,
        password: Option<String>,
        network: monero_address::Network,
        address: monero_address::MoneroAddress,
        view_key: monero_oxide_ext::PrivateKey,
        spend_key: monero_oxide_ext::PrivateKey,
        restore_height: u64,
        background_sync: bool,
        daemon: Daemon,
    ) -> anyhow::Result<Self> {
        Self::open_with(path.clone(), daemon.clone(), move |manager| {
            manager.open_or_create_wallet_from_keys(
                &path,
                password.as_deref(),
                network,
                &address,
                view_key,
                spend_key,
                restore_height,
                background_sync,
                daemon.clone(),
            )
        })
        .await
    }

    /// Execute a function on the wallet thread and return the result.
    /// Necessary because every interaction with the wallet must run on a single thread.
    /// Panics if the channel is closed unexpectedly.
    pub async fn call<F, R>(&self, function: F) -> Result<R, ChannelClosed>
    where
        F: FnOnce(&mut FfiWallet) -> R + Send + 'static,
        R: Sized + Send + 'static,
    {
        // Delegate to call_with_pending_txs but ignore the pending_txs parameter
        self.call_with_pending_txs(move |wallet, _pending_txs| function(wallet))
            .await
            .map_err(|_| ChannelClosed)
    }

    /// Call a function on the wallet with access to pending transactions storage.
    pub async fn call_with_pending_txs<F, R>(&self, function: F) -> Result<R, ChannelClosed>
    where
        F: FnOnce(&mut FfiWallet, &mut HashMap<Uuid, PendingTransactionHandle>) -> R
            + Send
            + 'static,
        R: Sized + Send + 'static,
    {
        // Create a oneshot channel for the result
        let (sender, receiver) = oneshot::channel();

        // Send the function call to the wallet thread (wrapped in a Box)
        self.call_sender()
            .send(Call {
                function: Box::new(move |wallet, pending_txs| {
                    Box::new(function(wallet, pending_txs)) as Box<dyn Any + Send>
                }),
                sender,
            })
            .inspect_err(|e| tracing::error!(error=%e, "failed to send call"))
            .map_err(|_| ChannelClosed)?;

        // Wait for the result, or return an error if the channel was closed
        let result = receiver.await.map_err(|_| ChannelClosed)?;

        // Cast back the result to the expected type and return it
        Ok(*result
            .downcast::<R>()
            .expect("return type to be consistent - we know that our callback returns this type R"))
    }

    /// Get the file system path to the wallet.
    pub async fn path(&self) -> anyhow::Result<String> {
        self.call(move |wallet| wallet.path())
            .await
            .context("Couldn't complete wallet call")?
    }

    /// Get the main address of the wallet.
    /// The main address is the first address of the first account.
    pub async fn main_address(&self) -> anyhow::Result<monero_address::MoneroAddress> {
        self.call(move |wallet| wallet.main_address())
            .await
            .context("Couldn't complete wallet call")?
    }

    /// Compute subaddress summaries for an account on the wallet thread.
    pub async fn subaddress_summaries(
        &self,
        account_index: u32,
    ) -> anyhow::Result<Vec<SubaddressSummary>> {
        self.call(move |wallet| wallet.subaddress_summaries_sync(account_index))
            .await
            .context("Failed to get subaddress summaries")?
    }

    /// Create a new subaddress in the specified account.
    pub async fn create_subaddress(&self, account_index: u32, label: String) -> anyhow::Result<()> {
        self.call(move |wallet| wallet.add_subaddress(account_index, &label))
            .await?
            .context("Failed to add subaddress")?;
        Ok(())
    }

    /// Update the label of an existing subaddress.
    pub async fn update_subaddress_label(
        &self,
        account_index: u32,
        address_index: u32,
        label: String,
    ) -> anyhow::Result<()> {
        self.call(move |wallet| wallet.set_subaddress_label(account_index, address_index, &label))
            .await?
            .context("Failed to set subaddress label")?;
        Ok(())
    }

    /// Get the address of the wallet for a given account and address index.
    pub async fn address(
        &self,
        account_index: u32,
        address_index: u32,
    ) -> anyhow::Result<monero_address::MoneroAddress> {
        self.call(move |wallet| wallet.address(account_index, address_index))
            .await
            .context("Couldn't complete wallet call")?
    }

    /// Get the current height of the blockchain.
    /// May involve an RPC call to the daemon.
    /// Returns `None` if the wallet is not connected to a daemon.
    ///
    /// Retries at most 5 times with a 500ms delay between attempts.
    pub async fn blockchain_height(&self) -> anyhow::Result<u64> {
        const MAX_RETRIES: u64 = 5;
        const RETRY_DELAY: u64 = 500;

        let mut last_error = None;

        for _ in 0..MAX_RETRIES {
            match self
                .call(move |wallet| wallet.daemon_blockchain_height())
                .await
            {
                Ok(Ok(0)) => last_error = Some(anyhow!("Daemon blockchain height is 0")),
                Err(e) => last_error = Some(anyhow!(e)),
                Ok(Ok(height)) => return Ok(height),
                Ok(Err(e)) => last_error = Some(e),
            }

            tracing::warn!(error=%last_error.as_ref().unwrap_or(&anyhow!("Unknown error")), "Failed to get blockchain height, retrying in {}ms", RETRY_DELAY);

            tokio::time::sleep(std::time::Duration::from_millis(RETRY_DELAY)).await;
        }

        self.check_wallet().await?;

        bail!("Failed to get blockchain height after 5 attempts: {last_error:?}");
    }

    /// Transfer funds to an address without approval.
    pub async fn transfer_single_destination(
        &self,
        address: &monero_address::MoneroAddress,
        amount: monero_oxide_ext::Amount,
    ) -> anyhow::Result<TxReceipt> {
        self.transfer_multi_destination(&[(*address, amount)]).await
    }

    /// Transfer funds to multiple addresses in a single transaction without approval.
    pub async fn transfer_multi_destination(
        &self,
        destinations: &[(monero_address::MoneroAddress, monero_oxide_ext::Amount)],
    ) -> anyhow::Result<TxReceipt> {
        let destinations = destinations.to_vec();

        retry_notify(backoff(None, None), || async {
            let destinations = destinations.clone();

            self.call(move |wallet| wallet.transfer_multi_destination(&destinations))
            .await
            .map_err(backoff::Error::transient)
        }, |error, duration: Duration| {
            tracing::error!(error=?error, "Failed to transfer funds, retrying in {} secs", duration.as_secs());
        })
        .await?
        .map_err(|e| anyhow!("Failed to transfer funds after multiple attempts: {e:?}"))
    }

    pub async fn construct_multi_destination_tx(
        &self,
        destinations: &[(monero_address::MoneroAddress, monero_oxide_ext::Amount)],
    ) -> anyhow::Result<(TxReceipt, String)> {
        let destinations = destinations.to_vec();

        retry_notify(backoff(None, None), || async {
            let destinations = destinations.clone();

            self.call(move |wallet| wallet.construct_multi_destination_tx(&destinations))
            .await
            .map_err(backoff::Error::transient)
        }, |error, duration: Duration| {
            tracing::error!(error=?error, "Failed to construct transaction, retrying in {} secs", duration.as_secs());
        })
        .await?
        .map_err(|e| anyhow!("Failed to construct transaction after multiple attempts: {e:?}"))
    }

    /// Sweep all funds to an address.
    pub async fn sweep(
        &self,
        address: &monero_address::MoneroAddress,
    ) -> anyhow::Result<TxReceipt> {
        tracing::debug!(address=?address, "Sweeping to a single destination");

        let address = *address;

        retry_notify(backoff(None, None), || async {
            self.call(move |wallet| wallet.sweep(&address))
                .await
                .map_err(backoff::Error::transient)
        }, |error, duration: Duration| {
            tracing::error!(error=?error, "Failed to sweep funds, retrying in {} secs", duration.as_secs());
        })
        .await?
        .map_err(|e| anyhow!("Failed to sweep funds after multiple attempts: {e:?}"))
    }

    /// Get the seed of the wallet.
    pub async fn seed(&self) -> anyhow::Result<String> {
        self.call(move |wallet| wallet.seed())
            .await
            .context("Couldn't complete wallet call")?
    }

    /// Get the creation height of the wallet.
    pub async fn creation_height(&self) -> anyhow::Result<u64> {
        self.call(move |wallet| wallet.creation_height())
            .await
            .context("Couldn't complete wallet call")
    }

    /// Get the transaction history and convert it to a list of serializable transaction infos.
    /// This is needed because TransactionHistory and TransactionInfo are not Send.
    pub async fn history(&self) -> anyhow::Result<Vec<TransactionInfo>> {
        self.call(move |wallet| wallet.history())
            .await
            .context("Couldn't complete wallet call")
    }

    /// Get the unlocked balance of the wallet.
    pub async fn unlocked_balance(&self) -> anyhow::Result<monero_oxide_ext::Amount> {
        self.call(move |wallet| wallet.unlocked_balance())
            .await
            .context("Couldn't complete wallet call")
    }

    /// Get the total balance of the wallet (unlocked + locked).
    pub async fn total_balance(&self) -> anyhow::Result<monero_oxide_ext::Amount> {
        self.call(move |wallet| wallet.total_balance())
            .await
            .context("Couldn't complete wallet call")
    }

    /// Get the current non-strict balance per subaddress for the main account (index 0).
    /// Returns a map of subaddress index -> balance (in atomic units).
    /// strict: If true, only includes confirmed and unlocked balance.
    ///         If false, pending and unconfirmed transactions are also included.
    pub async fn balance_per_subaddress(&self) -> std::collections::HashMap<u32, u64> {
        self.call(move |wallet| wallet.balance_per_subaddress_sync())
            .await
            .expect("wallet thread closed while fetching balance per subaddress")
    }

    /// Check if the wallet is synchronized.
    pub async fn synchronized(&self) -> anyhow::Result<bool> {
        self.call(move |wallet| wallet.synchronized())
            .await
            .context("Couldn't complete wallet call")
    }

    /// Set the restore height of the wallet.
    pub async fn set_restore_height(&self, height: u64) -> anyhow::Result<()> {
        self.call(move |wallet| wallet.set_restore_height(height))
            .await?
            .context("Failed to set restore height: FFI call failed with exception")
    }

    /// Set the restore height of the wallet.
    pub async fn set_password(&self, password: String) -> anyhow::Result<()> {
        self.call(move |wallet| wallet.set_password(&password))
            .await?
            .context("Couldn't set password")
    }

    /// Get the restore height of the wallet.
    pub async fn get_restore_height(&self) -> anyhow::Result<u64> {
        self.call(move |wallet| wallet.get_restore_height())
            .await
            .context("Couldn't get restore height")
    }

    pub async fn get_blockchain_height_by_date(
        &self,
        year: u16,
        month: u8,
        day: u8,
    ) -> Result<u64> {
        self.call(move |wallet| wallet.get_blockchain_height_by_date(year, month, day))
            .await?
            .map_err(|e| {
                anyhow!(
                    "Failed to get blockchain height by date: FFI call failed with exception: {e}"
                )
            })
    }

    /// Rescan the blockchain asynchronously.
    pub async fn rescan_blockchain_async(&self) -> anyhow::Result<()> {
        self.call(move |wallet| wallet.rescan_blockchain_async())
            .await?
            .context("Couldn't rescan blockchain asynchronously")
    }

    /// Start the refresh.
    pub async fn start_refresh(&self) -> anyhow::Result<()> {
        self.call(move |wallet| wallet.start_refresh())
            .await?
            .context("Couldn't start refresh")
    }

    /// Pause the background refresh.
    pub async fn pause_refresh(&self) -> Result<()> {
        self.call(move |wallet| wallet.pause_refresh())
            .await?
            .context("Couldn't pause refresh")
    }

    /// Start the background refresh thread.
    pub async fn start_refresh_thread(&self) -> Result<()> {
        self.call(move |wallet| wallet.start_refresh_thread())
            .await?
            .context("Refresh blocking failed")
    }

    /// Refresh blocking
    pub async fn refresh_blocking(&self) -> anyhow::Result<()> {
        self.call(move |wallet| wallet.refresh_blocking())
            .await
            .context("Couldn't complete wallet call")?
    }

    /// Stop the background refresh once (doesn't stop background refresh thread).
    pub async fn stop(&self) -> anyhow::Result<()> {
        self.call(move |wallet| wallet.stop())
            .await?
            .context("Couldn't complete wallet call")
    }

    /// Store the wallet state.
    /// If `path` is `None`, the wallet will be stored in the location it was opened from.
    pub async fn store(&self, path: &str) -> anyhow::Result<()> {
        let path = path.to_string();

        self.call(move |wallet| wallet.store(&path))
            .await
            .map_err(|_| ChannelClosed)?
            .context("Failed to store wallet: FFI call failed with exception")?;

        Ok(())
    }

    /// Store the wallet state in the file it was opened from.
    pub async fn store_in_current_file(&self) -> anyhow::Result<()> {
        self.call(move |wallet| wallet.store_in_current_file())
            .await
            .map_err(|_| ChannelClosed)?
            .context("Failed to store wallet in current file: FFI call failed with exception")?;

        Ok(())
    }

    /// Get the sync progress of the wallet.
    pub async fn sync_progress(&self) -> anyhow::Result<SyncProgress> {
        self.call(move |wallet| wallet.sync_progress())
            .await?
            .context("Couldn't get sync progress")
    }

    /// Check if the wallet is connected to a daemon.
    pub async fn connected(&self) -> anyhow::Result<bool> {
        self.call(move |wallet| wallet.connected())
            .await?
            .context("Couldn't get connection status")
    }

    /// Check that the wallet is created and ready to use.
    /// Call this after creating a wallet to make sure the wallet thread responds correctly.
    async fn check_wallet(&self) -> anyhow::Result<()> {
        let (sender, receiver) = oneshot::channel();

        self.call_sender()
            .send(Call {
                function: Box::new(move |wallet, _pending_txs| Box::new(wallet.check_error())),
                sender,
            })
            .map_err(|_| anyhow::anyhow!("failed to send check_wallet call"))?;

        receiver
            .await
            .context("wallet channel closed unexpectedly")?
            .downcast::<anyhow::Result<()>>()
            .expect("type to be consistent")
            .context("Wallet did not pass initial health check")?;

        Ok(())
    }

    /// Allow the wallet to connect to a daemon with a different version.
    /// Also trusts the daemon.
    /// Only used for regtests.
    /// Also forces a full sync, which is only feasible in regtests.
    #[doc(hidden)]
    pub async fn unsafe_prepare_for_regtest(&self) {
        self.call(move |wallet| {
            wallet
                .force_full_sync()
                .context("Couldn't force full sync")
                .unwrap();
            wallet.allow_mismatched_daemon_version();
            wallet.set_trusted_daemon(true);
        })
        .await
        .expect("Wallet channel to be open. Panic is fine because this is only used for testing")
    }

    /// Wait until the wallet is synchronized.
    ///
    /// Polls the wallet's sync status every 500ms until the wallet is synchronized.
    ///
    /// If a listener is provided, it will be called with the sync progress.
    pub async fn wait_until_synced(
        &self,
        listener: Option<impl Fn(SyncProgress) + Send + 'static>,
    ) -> anyhow::Result<()> {
        // We wait for ms before polling the wallet's sync status again.
        // This is ok because this doesn't involve any blocking calls.
        const POLL_INTERVAL_MILLIS: u64 = 500;

        // Initiate the sync (make sure to drop the lock right after)
        {
            self.call(move |wallet| -> anyhow::Result<()> {
                wallet.start_refresh_thread()?;
                wallet.force_background_refresh()?;

                Ok(())
            })
            .await?
            .context("Couldn't initiate wallet refresh")?;
            tracing::debug!("Wallet refresh initiated");
        }

        // Wait until the wallet is connected to the daemon.
        loop {
            let connected = self
                .call(move |wallet| wallet.connected())
                .await?
                .context("Failed to get connection status: FFI call failed with exception")?;

            if connected {
                break;
            }

            tracing::trace!(
                "Wallet not connected to daemon, sleeping for {}ms",
                POLL_INTERVAL_MILLIS
            );

            tokio::time::sleep(std::time::Duration::from_millis(POLL_INTERVAL_MILLIS)).await;
        }

        // Keep track of the sync progress to avoid calling
        // the listener twice with the same progress
        let mut current_progress = self.sync_progress().await?;

        // Continue polling until the sync is complete
        loop {
            // Get the current sync status
            let (synced, sync_progress) =
                { (self.synchronized().await?, self.sync_progress().await?) };

            // Notify the listener (if it exists)
            if sync_progress > current_progress {
                if let Some(listener) = &listener {
                    listener(sync_progress);
                }
            }

            // Update the current progress
            current_progress = sync_progress;

            // If the wallet is synced, break out of the loop.
            if synced {
                break;
            }

            tracing::trace!(
                %sync_progress,
                "Wallet sync not complete, sleeping for {}ms",
                POLL_INTERVAL_MILLIS
            );

            // Otherwise, sleep for a bit and try again.
            tokio::time::sleep(std::time::Duration::from_millis(POLL_INTERVAL_MILLIS)).await;
        }

        tracing::info!("Wallet synced");

        Ok(())
    }

    /// Check the status of a transaction.
    pub async fn check_tx_status(
        &self,
        txid: String,
        tx_key: monero_oxide_ext::PrivateKey,
        destination_address: &monero_address::MoneroAddress,
    ) -> anyhow::Result<TxStatus> {
        let destination_address = *destination_address;
        self.call(move |wallet| wallet.check_tx_status(&txid, tx_key, &destination_address))
            .await?
    }

    /// Scan a transaction for the wallet.
    /// This makes a transaction visible to the wallet without requiring a full sync.
    pub async fn scan_transaction(&self, txid: String) -> anyhow::Result<()> {
        self.call(move |wallet| wallet.scan_transaction(txid))
            .await?
    }

    /// Creates pending transaction, gets approval, then publishes or disposes based on approval.
    /// Return `None` if the transaction is not published, `Some(receipt)` if it is published.
    /// If the amount is `None`, the transaction will be a sweep (whole balance)
    ///
    /// Returns (TxReceipt, amount, fee) if the transaction is published, `None` otherwise.
    pub async fn transfer_with_approval(
        &self,
        address: &monero_address::MoneroAddress,
        amount: Option<monero_oxide_ext::Amount>,
        approval_callback: ApprovalCallback,
    ) -> anyhow::Result<
        Option<(
            TxReceipt,
            monero_oxide_ext::Amount,
            monero_oxide_ext::Amount,
        )>,
    > {
        let address = *address;

        // Construct and sign the transaction. Do not publish the transaction yet
        // Store the pending transaction in the wallet thread inside the [`pending_txs`] map
        let (uuid, txid, amount, fee) = self
            .call_with_pending_txs(move |wallet, pending_txs| {
                let mut pending_tx = match amount {
                    Some(amount) => {
                        wallet.create_pending_transaction_single_dest(&address, amount)?
                    }
                    None => wallet.create_pending_sweep_transaction(&address)?,
                };

                // Closure that returns (txid, amount, fee) or error
                let result = (|| -> Result<(String, monero_oxide_ext::Amount, monero_oxide_ext::Amount), anyhow::Error> {
                    let (txid, _) = pending_tx.validate_single_txid(&[address])
                        .context("Failed to validate PendingTransaction to have single txid and single tx key")?;

                    let amount = ffi::pendingTransactionAmount(&pending_tx)
                        .context("Failed to get amount from pending transaction")?;
                    let amount = monero_oxide_ext::Amount::from_pico(amount);

                    let fee = ffi::pendingTransactionFee(&pending_tx)
                        .context("Failed to get fee from pending transaction")?;
                    let fee = monero_oxide_ext::Amount::from_pico(fee);

                    Ok((txid, amount, fee))
                })();

                // Dispose transaction and return error, or store and return success
                let (txid, amount, fee) = match result {
                    Ok(values) => values,
                    Err(e) => {
                        if let Err(dispose_error) = wallet.dispose_pending_transaction(pending_tx) {
                            tracing::error!(error=%dispose_error, "Failed to dispose pending transaction after validation error");
                        }
                        return Err(e);
                    }
                };

                let uuid = Uuid::new_v4();
                pending_txs.insert(uuid, pending_tx);

                Ok::<(Uuid, String, monero_oxide_ext::Amount, monero_oxide_ext::Amount), anyhow::Error>((
                    uuid, txid, amount, fee,
                ))
            })
            .await??;

        // Get approval asynchronously (no wallet thread blocking)
        let approved = approval_callback(txid, amount, fee).await;

        let result = self
            .call_with_pending_txs(move |wallet, pending_txs| {
                let mut pending_tx = pending_txs
                    .remove(&uuid)
                    .ok_or_else(|| anyhow!("Pending transaction not found for UUID: {}", uuid))?;

                // Publish the transaction
                if approved {
                    let receipt_result =
                        wallet.publish_pending_transaction(&mut pending_tx, &[address]);

                    // Dispose independent of whether the publish succeeded. Log the
                    // disposal error rather than propagating it, so it can't mask a
                    // publish result that may have already moved funds.
                    if let Err(dispose_error) = wallet.dispose_pending_transaction(pending_tx) {
                        tracing::error!(error=%dispose_error, "Failed to dispose pending transaction after publishing");
                    }

                    let receipt = receipt_result?;

                    return Ok(Some((receipt, amount, fee)));
                }

                // Nothing was published, so propagate a disposal failure directly.
                wallet.dispose_pending_transaction(pending_tx)?;

                Ok(None)
            })
            .await;

        result?
    }

    /// Verify the password for a wallet at the given path.
    /// This function spawns a thread to perform the verification and returns the result via a oneshot channel.
    /// Returns `Ok(true)` if the password is correct, `Ok(false)` if incorrect.
    pub fn verify_wallet_password(path: String, password: String) -> anyhow::Result<bool> {
        use std::sync::mpsc;

        let keys_file_path = WalletManager::keys_file_path(&path);

        let (sender, receiver) = mpsc::channel();

        std::thread::spawn(move || {
            let wallet_name = path
                .split('/')
                .last()
                .map(ToString::to_string)
                .unwrap_or_else(|| "wallet".to_string());

            let result = (|| -> anyhow::Result<bool> {
                let mut manager = WalletManager::new(
                    // Dummy daemon address
                    Daemon {
                        hostname: "localhost".to_string(),
                        port: 18081,
                        ssl: false,
                    },
                    &wallet_name,
                )?;

                manager.verify_wallet_password(&keys_file_path, &password)
            })();

            let _ = sender.send(result);
        });

        receiver
            .recv()
            .context("Failed to receive password verification result from thread")?
    }

    /// Sign a message with the wallet's private key.
    ///
    /// # Arguments
    /// * `message` - The message to sign (arbitrary byte data)
    /// * `address` - The address to use for signing (uses main address if None)
    /// * `sign_with_view_key` - Whether to sign with view key instead of spend key (default: false)
    ///
    /// # Returns
    /// A proof type prefix + base58 encoded signature
    pub async fn sign_message(
        &self,
        message: &str,
        address: Option<&str>,
        sign_with_view_key: bool,
    ) -> anyhow::Result<String> {
        let message = message.to_string();
        let address = address.map(|s| s.to_string());

        self.call(move |wallet| {
            wallet.sign_message(&message, address.as_deref(), sign_with_view_key)
        })
        .await?
    }

    /// Get a reserve proof that proves the wallet has a certain amount of XMR.
    ///
    /// # Arguments
    /// * `account_index` - The account index to generate the proof for
    /// * `amount` - The minimum amount to prove, or `None` to prove the entire balance
    /// * `message` - A message to include in the proof
    ///
    /// # Returns
    /// A reserve proof string that can be verified with `check_reserve_proof`
    pub async fn get_reserve_proof(
        &self,
        account_index: u32,
        amount: Option<monero_oxide_ext::Amount>,
        message: &str,
    ) -> anyhow::Result<String> {
        let message = message.to_string();

        self.call(move |wallet| wallet.get_reserve_proof(account_index, amount, &message))
            .await?
    }

    /// Check a reserve proof against an address.
    ///
    /// # Arguments
    /// * `address` - The address that generated the proof
    /// * `message` - The message that was included in the proof
    /// * `signature` - The reserve proof signature to verify
    ///
    /// # Returns
    /// A `ReserveProofStatus` containing whether the proof is valid, the total amount,
    /// and the spent amount.
    pub async fn check_reserve_proof(
        &self,
        address: &monero_address::MoneroAddress,
        message: &str,
        signature: &str,
    ) -> anyhow::Result<ReserveProofStatus> {
        let address = *address;
        let message = message.to_string();
        let signature = signature.to_string();

        self.call(move |wallet| wallet.check_reserve_proof(&address, &message, &signature))
            .await?
    }
}

impl std::fmt::Display for WalletHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "WalletHandle")
    }
}

impl Wallet {
    fn new(
        wallet: FfiWallet,
        manager: WalletManager,
        call_receiver: UnboundedReceiver<Call>,
    ) -> Self {
        Self {
            wallet,
            manager,
            call_receiver,
            pending_transactions: HashMap::new(),
        }
    }

    /// This is  the loop that runs in the wallet thread. It continuously waits for
    /// calls from the [`WalletHandle`] and executes them.
    fn run(&mut self) -> anyhow::Result<()> {
        // Create a tracing span to group the wallet thread logs
        let span = tracing::span!(
            tracing::Level::INFO,
            "wallet-thread",
            wallet_path = self.wallet.filename()?
        );
        let _span_guard = span.enter();

        while let Some(call) = self.call_receiver.blocking_recv() {
            // AssertUnwindSafe is safe here, because we don't access any of the possibly malformed state after the panic
            // is caught. We simply log the error and then re-panic.
            let result = catch_unwind(AssertUnwindSafe(|| {
                (call.function)(&mut self.wallet, &mut self.pending_transactions)
            }));

            let result = match result {
                Ok(result) => result,
                Err(panic_payload) => {
                    let error = panic_message(&*panic_payload);
                    tracing::error!(
                        error=%error,
                        "Panic in wallet thread while executing call. Panicking now after issuing this error message.",
                    );
                    panic!(
                        "Re-panicking after catching panic in wallet thread: `{}`",
                        error
                    );
                }
            };

            if call.sender.send(result).is_err() {
                // Err() contains only the Box<dyn Any> value, so we don't care about the specific value
                tracing::error!(
                    "Failed to send result back to caller, because the channel was closed. Dropping the result."
                );
            }
        }

        tracing::info!("Wallet handle dropped, closing wallet and exiting thread",);

        // Dispose any pending transactions still awaiting approval, otherwise their
        // C++ objects leak when the map is dropped (PendingTransactionHandle has no
        // Drop impl). This must run while the wallet is still open.
        for (_, pending_tx) in self.pending_transactions.drain() {
            if let Err(e) = self.wallet.dispose_pending_transaction(pending_tx) {
                tracing::error!(error=%e, "Failed to dispose pending transaction during shutdown");
            }
        }

        let result = self.manager.close_wallet(&mut self.wallet);

        if let Err(e) = result {
            tracing::error!("Failed to close wallet, continuing anyway: {}", e);
            // If we fail to close the wallet, we can't do anything about it.
            // This results in it being leaked.
        }
        // TODO: dispose of the manager

        Ok(())
    }
}

impl WalletManager {
    /// For now we don't support custom difficulty
    const DEFAULT_KDF_ROUNDS: u64 = 1;

    fn keys_file_path(path: &str) -> String {
        if path.ends_with(".keys") {
            return path.to_owned();
        }

        format!("{path}.keys")
    }

    fn ensure_wallet_parent_directory_exists(path: &str) -> Result<()> {
        let Some(directory) = std::path::Path::new(path).parent() else {
            return Ok(());
        };

        std::fs::create_dir_all(directory).with_context(|| {
            format!(
                "failed to create wallet directory `{}`",
                directory.display()
            )
        })
    }

    /// Get the wallet manager instance.
    /// You can optionally pass a daemon with which the wallet manager and
    /// all wallets opened by the manager will connect.
    pub fn new(daemon: Daemon, span_name: &str) -> anyhow::Result<Self> {
        let log_guard = LogCallbackGuard::acquire(span_name)?;

        let manager = ffi::getWalletManager()
            .context("Couldn't get wallet manager: FFi call failed with exception")?;

        let mut manager = Self {
            inner: RawWalletManager::new(manager),
            _log_guard: log_guard,
        };

        manager
            .set_daemon_address(&daemon)
            .context("Couldn't set daemon address")?;

        Ok(manager)
    }

    /// Create a new wallet, or open if it already exists.
    pub fn open_or_create_wallet(
        &mut self,
        path: &str,
        password: Option<&String>,
        network: monero_address::Network,
        background_sync: bool,
        daemon: Daemon,
    ) -> anyhow::Result<FfiWallet> {
        tracing::debug!(%path, "Opening or creating wallet");

        // If we haven't loaded the wallet, but it already exists, open it.
        if self.wallet_exists(path)? {
            tracing::debug!(wallet=%path, "Wallet already exists, opening it");

            return self
                .open_wallet(
                    path,
                    password,
                    network,
                    background_sync,
                    daemon,
                    Box::new(TraceListener::new(path.to_string())),
                )
                .context(format!("Failed to open wallet `{}`", &path));
        }

        tracing::debug!(%path, "Wallet doesn't exist, creating it");

        Self::ensure_wallet_parent_directory_exists(path)?;

        // Otherwise, create (and open) a new wallet.
        let kdf_rounds = Self::DEFAULT_KDF_ROUNDS;
        let_cxx_string!(path = path);
        let_cxx_string!(password = password.map_or("", |s| s.as_str()));
        let_cxx_string!(language = "English");
        let network_type = network.into();

        let wallet_pointer = self
            .inner
            .pinned()
            .createWallet(&path, &password, &language, network_type, kdf_rounds)
            .context("Failed to create wallet: FFI call failed with exception")?;

        if wallet_pointer.is_null() {
            anyhow::bail!("Failed to create wallet, got null pointer");
        }

        let raw_wallet = RawWallet::new(wallet_pointer);
        let wallet = FfiWallet::new(raw_wallet, background_sync, daemon)
            .context(format!("Failed to initialize wallet `{}`", &path))?;

        Ok(wallet)
    }

    /// Create a new wallet from keys or open if it already exists.
    #[allow(clippy::too_many_arguments)]
    pub fn open_or_create_wallet_from_keys(
        &mut self,
        path: &str,
        password: Option<&str>,
        network: monero_address::Network,
        address: &monero_address::MoneroAddress,
        view_key: monero_oxide_ext::PrivateKey,
        spend_key: monero_oxide_ext::PrivateKey,
        restore_height: u64,
        background_sync: bool,
        daemon: Daemon,
    ) -> Result<FfiWallet> {
        tracing::debug!(%path, "Creating wallet from keys");

        if self.wallet_exists(path)? {
            tracing::info!(wallet=%path, "Wallet already exists, opening it");

            return self
                .open_wallet(
                    path,
                    password.map(|s| s.to_string()).as_ref(),
                    network,
                    background_sync,
                    daemon.clone(),
                    Box::new(TraceListener::new(path.to_string())),
                )
                .context(format!("Failed to open wallet `{}`", &path));
        }

        Self::ensure_wallet_parent_directory_exists(path)?;

        tracing::debug!(restore_height, %address, "Creating wallet from keys");

        let_cxx_string!(path = path);
        let_cxx_string!(password = password.unwrap_or(""));
        let_cxx_string!(language = "English");
        let network_type = network.into();
        let_cxx_string!(address = address.to_string());
        let_cxx_string!(view_key = view_key.to_string());
        let_cxx_string!(spend_key = spend_key.to_string());
        let kdf_rounds = Self::DEFAULT_KDF_ROUNDS;

        let wallet_pointer = self
            .inner
            .pinned()
            .createWalletFromKeys(
                &path,
                &password,
                &language,
                network_type,
                restore_height,
                &address,
                &view_key,
                &spend_key,
                kdf_rounds,
            )
            .context("Failed to create wallet from keys: FFI call failed with exception")?;

        if wallet_pointer.is_null() {
            anyhow::bail!("Failed to create wallet from keys, got null pointer");
        }

        let raw_wallet = RawWallet::new(wallet_pointer);
        tracing::debug!(path=%path, "Created wallet from keys, initializing");
        let wallet = FfiWallet::new(raw_wallet, background_sync, daemon)
            .context(format!("Failed to initialize wallet `{}` from keys", &path))?;

        Ok(wallet)
    }

    /// Recover a wallet from a mnemonic seed (electrum seed).
    #[allow(clippy::too_many_arguments)]
    pub fn recover_wallet(
        &mut self,
        path: &str,
        password: Option<&str>,
        mnemonic: &str,
        network: monero_address::Network,
        restore_height: u64,
        background_sync: bool,
        daemon: Daemon,
    ) -> anyhow::Result<FfiWallet> {
        tracing::debug!(%path, "Recovering wallet from seed");

        Self::ensure_wallet_parent_directory_exists(path)?;

        let_cxx_string!(path = path);
        let_cxx_string!(password = password.unwrap_or(""));
        let_cxx_string!(mnemonic = mnemonic);
        let_cxx_string!(seed_offset = "");

        let network_type = network.into();
        let wallet_pointer = self
            .inner
            .pinned()
            .recoveryWallet(
                &path,
                &password,
                &mnemonic,
                network_type,
                restore_height,
                Self::DEFAULT_KDF_ROUNDS,
                &seed_offset,
            )
            .context("Failed to recover wallet from seed: FFI call failed with exception")?;

        let raw_wallet = RawWallet::new(wallet_pointer);
        let wallet = FfiWallet::new(raw_wallet, background_sync, daemon)
            .context(format!("Failed to initialize wallet `{}` from seed", &path))?;

        Ok(wallet)
    }

    /// Close a wallet, storing the wallet state.
    fn close_wallet(&mut self, wallet: &mut FfiWallet) -> anyhow::Result<()> {
        tracing::info!(wallet=%wallet.filename()?, "Closing wallet");

        // Safety: we know we have a valid, unique pointer to the wallet and are on the same thread it
        // was created on.
        let success = unsafe { self.inner.pinned().closeWallet(wallet.inner.inner, true) }
            .context("Failed to close wallet: Ffi call failed with exception")?;

        if !success {
            anyhow::bail!("Failed to close wallet");
        }

        Ok(())
    }

    /// Open a wallet. Only used internally. Use [`WalletManager::open_or_create_wallet`] instead.
    fn open_wallet(
        &mut self,
        path: &str,
        password: Option<&String>,
        network_type: monero_address::Network,
        background_sync: bool,
        daemon: Daemon,
        listener: Box<dyn WalletEventListener>,
    ) -> anyhow::Result<FfiWallet> {
        tracing::debug!(%path, "Opening wallet");

        let_cxx_string!(path = path);
        let_cxx_string!(password = password.map_or("", |s| s.as_str()));
        let network_type = network_type.into();
        let kdf_rounds = Self::DEFAULT_KDF_ROUNDS;

        // Safety: we pass a null pointer which is safe because we don't use it.
        let wallet_pointer = unsafe {
            self.inner.pinned().openWallet(
                &path,
                &password,
                network_type,
                kdf_rounds,
                std::ptr::null_mut(),
            )
        }
        .context("Failed to open wallet: FFI call failed with exception")?;

        if wallet_pointer.is_null() {
            anyhow::bail!("Failed to open wallet: got null pointer")
        }

        let raw_wallet = RawWallet::new(wallet_pointer);

        let wallet = FfiWallet::new(raw_wallet, background_sync, daemon)
            .context("Failed to initialize re-opened wallet")?;

        wallet.add_listener(listener);

        Ok(wallet)
    }

    /// Set the address of the remote node ("daemon").
    fn set_daemon_address(&mut self, daemon: &Daemon) -> anyhow::Result<()> {
        let address = format!("{}:{}", daemon.hostname, daemon.port);
        tracing::debug!(%address, "Updating wallet manager's remote node");

        let_cxx_string!(address = address);

        self.inner
            .pinned()
            .setDaemonAddress(&address)
            .context("Failed to set daemon address: FFI call failed with exception")
    }

    /// Check if a wallet exists at the given path.
    pub fn wallet_exists(&self, path: &str) -> anyhow::Result<bool> {
        tracing::debug!(%path, "Checking if wallet exists");

        std::path::Path::new(&Self::keys_file_path(path))
            .try_exists()
            .with_context(|| format!("Failed to check if wallet `{path}` exists"))
    }

    /// Verify the password for a wallet at the given path.
    /// Returns `Ok(true)` if the password is correct, `Ok(false)` if incorrect.
    pub fn verify_wallet_password(&mut self, path: &str, password: &str) -> anyhow::Result<bool> {
        let_cxx_string!(path = path);
        let_cxx_string!(password = password);

        // Safety: we know we have a valid, unique pointer to the wallet manager and are on its original thread.
        self.inner
            .deref()
            .verifyWalletPassword(&path, &password, false, Self::DEFAULT_KDF_ROUNDS)
            .context("Failed to verify wallet password: FFI call failed with exception")
    }
}

impl RawWalletManager {
    fn new(inner: *mut ffi::WalletManager) -> Self {
        Self { inner }
    }

    /// Get a pinned reference to the inner (c++) wallet manager.
    /// This is a convenience function necessary because
    /// the ffi interface mostly takes a Pin<&mut T> but
    /// we haven't figured out how to hold that in the struct.
    pub fn pinned(&mut self) -> Pin<&mut ffi::WalletManager> {
        // Safety: we know it's a valid pointer on the original thread, we check for null pointers.
        unsafe {
            Pin::new_unchecked(
                self.inner
                    .as_mut()
                    .expect("wallet manager pointer not to be null"),
            )
        }
    }
}

impl Deref for RawWalletManager {
    type Target = ffi::WalletManager;

    fn deref(&self) -> &Self::Target {
        // Safety: we know it's a valid pointer on the original thread, we check for null pointers.
        unsafe { self.inner.as_ref().expect("wallet manager not to be null") }
    }
}

impl WalletEventListener for Arc<Mutex<Vec<Box<dyn WalletEventListener>>>> {
    fn on_money_spent(&self, txid: &str, amount: u64) {
        for listener in self.lock().unwrap().iter() {
            listener.on_money_spent(txid, amount);
        }
    }

    fn on_money_received(&self, txid: &str, amount: u64) {
        for listener in self.lock().unwrap().iter() {
            listener.on_money_received(txid, amount);
        }
    }

    fn on_unconfirmed_money_received(&self, txid: &str, amount: u64) {
        for listener in self.lock().unwrap().iter() {
            listener.on_unconfirmed_money_received(txid, amount);
        }
    }

    fn on_new_block(&self, height: u64) {
        for listener in self.lock().unwrap().iter() {
            listener.on_new_block(height);
        }
    }

    fn on_updated(&self) {
        for listener in self.lock().unwrap().iter() {
            listener.on_updated();
        }
    }

    fn on_refreshed(&self) {
        for listener in self.lock().unwrap().iter() {
            listener.on_refreshed();
        }
    }

    fn on_reorg(&self, height: u64, blocks_detached: u64, transfers_detached: usize) {
        for listener in self.lock().unwrap().iter() {
            listener.on_reorg(height, blocks_detached, transfers_detached);
        }
    }

    fn on_pool_tx_removed(&self, txid: &str) {
        for listener in self.lock().unwrap().iter() {
            listener.on_pool_tx_removed(txid);
        }
    }
}

impl FfiWallet {
    const MAIN_ACCOUNT_INDEX: u32 = 0;

    /// Create and initialize new wallet from a raw C++ wallet pointer.
    fn new(inner: RawWallet, background_sync: bool, daemon: Daemon) -> anyhow::Result<Self> {
        if inner.inner.is_null() {
            anyhow::bail!("Failed to create wallet: got null pointer");
        }

        let mut wallet = Self {
            inner,
            listeners: Arc::new(Mutex::new(vec![])),
        };

        wallet
            .check_error()
            .context("Something went wrong while creating the wallet (not null pointer, though)")?;

        tracing::debug!(address=%wallet.main_address()?, "Initializing wallet");

        blocking_retry_notify(
            backoff(None, None),
            || {
                wallet
                    .init(&daemon)
                    .context("Failed to initialize wallet")
                    .map_err(backoff::Error::transient)
            },
            |e, duration: Duration| tracing::error!(error=%e, "Failed to initialize wallet, retrying in {} secs", duration.as_secs()),
        )
        .map_err(|e| anyhow!("Failed to initialize wallet: {e}"))?;
        tracing::debug!("Initialized wallet, setting daemon address");

        wallet.set_daemon(&daemon)?;

        if background_sync {
            tracing::debug!("Background sync enabled, starting refresh thread");

            wallet.start_refresh_thread()?;
            wallet.force_background_refresh()?;
        }

        wallet.set_single_listener(Box::new(wallet.listeners.clone()))?;

        // Check for errors on general principles
        wallet.check_error()?;

        Ok(wallet)
    }

    /// Get the path to the wallet file.
    pub fn path(&self) -> anyhow::Result<String> {
        Ok(ffi::walletPath(&self.inner)
            .context("Failed to get wallet path: FFI call failed with exception")?
            .to_string())
    }

    /// Get the filename of the wallet.
    pub fn filename(&self) -> anyhow::Result<String> {
        Ok(ffi::walletFilename(&self.inner)
            .context("Failed to get wallet filename: FFI call failed with exception")?
            .to_string())
    }

    /// Get the address for the given account and address index.
    /// address(0, 0) is the main address.
    /// We don't use anything besides the main address so this is a private method (for now).
    pub fn address(
        &self,
        account_index: u32,
        address_index: u32,
    ) -> anyhow::Result<monero_address::MoneroAddress> {
        let address = ffi::address(&self.inner, account_index, address_index)
            .context("Failed to get wallet address: FFI call failed with exception")?;

        Ok(
            monero_address::MoneroAddress::from_str_with_unchecked_network(&address.to_string())
                .context("wallet's own address is not valid")?,
        )
    }

    pub fn set_daemon(&mut self, daemon: &Daemon) -> anyhow::Result<()> {
        let ssl = daemon.ssl;
        let address = format!("{}:{}", daemon.hostname, daemon.port);

        tracing::debug!(%address, %ssl, "Setting daemon address");

        let_cxx_string!(address = address);
        let raw_wallet = &mut self.inner;

        let success = ffi::setWalletDaemon(raw_wallet.pinned(), &address, ssl)
            .context("Failed to set daemon address: FFI call failed with exception")?;

        if !success {
            self.check_error().context("Failed to set daemon address")?;
            anyhow::bail!("Failed to set daemon address");
        }

        Ok(())
    }

    /// Get the main address of the walllet (account 0, address 0).
    pub fn main_address(&self) -> anyhow::Result<monero_address::MoneroAddress> {
        self.address(Self::MAIN_ACCOUNT_INDEX, 0)
    }

    /// Get the address for the given account and subaddress index.
    pub fn address_at(
        &self,
        account_index: u32,
        address_index: u32,
    ) -> monero_address::MoneroAddress {
        // Reuse the private `address` helper
        self.address(account_index, address_index)
            .expect("failed to fetch address at index")
    }

    /// Get the number of subaddresses for a given account.
    pub fn num_subaddresses(&self, account_index: u32) -> usize {
        ffi::numSubaddresses(&self.inner, account_index) as usize
    }

    /// Get the label for a specific subaddress.
    pub fn get_subaddress_label(
        &self,
        account_index: u32,
        address_index: u32,
    ) -> anyhow::Result<String> {
        Ok(
            ffi::getSubaddressLabel(&self.inner, account_index, address_index)
                .context("Failed to get subaddress label: FFI call failed with exception")?
                .to_string(),
        )
    }

    /// Compute subaddress summaries for a given account index.
    fn subaddress_summaries_sync(
        &mut self,
        account_index: u32,
    ) -> anyhow::Result<Vec<SubaddressSummary>> {
        let history_ptr = self
            .inner
            .pinned()
            .history()
            .context("Failed to get transaction history: FFI call failed with exception")?;

        let history = unsafe {
            Pin::new_unchecked(history_ptr.as_mut().ok_or_else(|| {
                anyhow!("Failed to get transaction history: history pointer is null")
            })?)
        };
        let _ = history
            .refresh()
            .context("Failed to refresh transaction history: FFI call failed with exception")
            .inspect_err(|e| tracing::error!(error=%e,"Failed to refresh transaction history"));

        let history_handle = TransactionHistoryHandle(history_ptr);
        let count = history_handle.count();

        let size = self.num_subaddresses(account_index) as u32;
        let mut received: Vec<u64> = vec![0; size as usize];
        let mut tx_count: Vec<u32> = vec![0; size as usize];
        let mut unlocked_balances: Vec<u64> = vec![0; size as usize];

        for i in 0..count {
            if let Some(tx_info) = history_handle.transaction(i) {
                let Ok(direction) = tx_info.direction() else {
                    anyhow::bail!("Failed to get transaction direction at index {}", i);
                };
                if direction != TransactionDirection::In {
                    continue;
                }

                let tx_account = ffi::transactionInfoSubaddrAccount(tx_info.deref());
                if tx_account != account_index {
                    continue;
                }

                let amount = tx_info.amount();
                let indices_vec = ffi::transactionInfoSubaddrIndices(tx_info.deref());
                let indices_ref = indices_vec
                    .as_ref()
                    .expect("vector should not be null after FFI call");
                for j in 0..indices_ref.len() {
                    let address_index = unsafe { *indices_ref.get_unchecked(j) } as usize;
                    if (address_index) < received.len() {
                        received[address_index] = received[address_index].saturating_add(amount);
                        tx_count[address_index] = tx_count[address_index].saturating_add(1);
                    }
                }
            } else {
                anyhow::bail!("Failed to get transaction info at index {}", i);
            }
        }

        let unlocked_indices =
            ffi::walletUnlockedBalancePerSubaddrIndices(self.inner.pinned(), account_index, false);
        let unlocked_amounts =
            ffi::walletUnlockedBalancePerSubaddrAmounts(self.inner.pinned(), account_index, false);

        if let (Some(indices_ref), Some(amounts_ref)) =
            (unlocked_indices.as_ref(), unlocked_amounts.as_ref())
        {
            let len = std::cmp::min(indices_ref.len(), amounts_ref.len());
            for i in 0..len {
                let address_index = unsafe { *indices_ref.get_unchecked(i) } as usize;
                let amount = unsafe { *amounts_ref.get_unchecked(i) };
                if address_index < unlocked_balances.len() {
                    unlocked_balances[address_index] = amount;
                }
            }
        }

        // Build result list
        let list = (0..size)
            .map(|address_index| {
                let address = self.address_at(account_index, address_index);
                let label = self.get_subaddress_label(account_index, address_index)?;

                Ok(SubaddressSummary {
                    account_index,
                    address_index,
                    address,
                    label,
                    received: received[address_index as usize],
                    tx_count: tx_count[address_index as usize],
                    unlocked_balance: unlocked_balances[address_index as usize],
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;

        Ok(list)
    }

    /// Compute non-strict balances per subaddress for the main account (index 0).
    /// Uses wallet2::balance_per_subaddress via WalletImpl bridge.
    /// strict: If true, only includes confirmed and unlocked balance.
    ///         If false, pending and unconfirmed transactions are also included.
    fn balance_per_subaddress_sync(&mut self) -> std::collections::HashMap<u32, u64> {
        let account_index = Self::MAIN_ACCOUNT_INDEX;
        let indices =
            ffi::walletBalancePerSubaddrIndices(self.inner.pinned(), account_index, false);
        let amounts =
            ffi::walletBalancePerSubaddrAmounts(self.inner.pinned(), account_index, false);

        let indices_ref = indices.as_ref().expect("indices vector not null");
        let amounts_ref = amounts.as_ref().expect("amounts vector not null");

        let mut map = std::collections::HashMap::with_capacity(indices_ref.len());
        let len = std::cmp::min(indices_ref.len(), amounts_ref.len());
        for i in 0..len {
            let address_index = unsafe { *indices_ref.get_unchecked(i) };
            let amount = unsafe { *amounts_ref.get_unchecked(i) };
            map.insert(address_index, amount);
        }
        map
    }

    /// Does not actuallyt sync the wallet, use any of the refresh methods to do that.
    fn init(&mut self, daemon: &Daemon) -> anyhow::Result<()> {
        let daemon_address = format!("{}:{}", daemon.hostname, daemon.port);
        tracing::debug!(%daemon_address, ssl=%daemon.ssl, "Initializing wallet");

        let_cxx_string!(daemon_address = daemon_address);
        let_cxx_string!(daemon_username = "");
        let_cxx_string!(daemon_password = "");
        let_cxx_string!(proxy_address = "");

        let raw_wallet = &mut self.inner;

        let success = raw_wallet
            .pinned()
            .init(
                &daemon_address,
                0,
                &daemon_username,
                &daemon_password,
                daemon.ssl,
                false,
                &proxy_address,
            )
            .context("Couldn't `init` wallet: FFI call failed with exception")?;

        if !success {
            self.check_error().context("Failed to initialize wallet")?;
            anyhow::bail!("Failed to initialize wallet, error string empty");
        }

        Ok(())
    }

    /// Set a listener to the wallet.
    pub fn set_single_listener(
        &mut self,
        listener: Box<dyn WalletEventListener>,
    ) -> anyhow::Result<()> {
        let cpp_listener = bridge::wallet_listener::create_rust_listener_adapter(
            WalletListenerBox::new_boxed(listener),
        ) as *mut ffi::WalletListener;

        unsafe {
            // Safety: we know that create_rust_listener_adapter returns a valid pointer to a c++ object extending Monero::WalletListener.
            self.inner
                .pinned()
                .setListener(cpp_listener)
                .context("Failed to set listener: FFI call failed with exception")?;

            Ok(())
        }
    }

    /// Add a listener to the wallet.
    pub fn add_listener(&self, listener: Box<dyn WalletEventListener>) {
        self.listeners.lock().unwrap().push(listener);
    }

    /// Get the sync progress of the wallet as a percentage.
    ///
    /// Returns a zeroed sync progress if the daemon is not connected.
    pub fn sync_progress(&self) -> anyhow::Result<SyncProgress> {
        let current_block = self
            .inner
            .blockChainHeight()
            .context("Failed to get current block height: FFI call failed with exception")?;
        let target_block = self.daemon_blockchain_height().unwrap_or(0);

        if target_block == 0 {
            return Ok(SyncProgress::zero());
        }

        let progress = SyncProgress::new(current_block, target_block);

        tracing::trace!(%progress, "Sync progress");

        Ok(progress)
    }

    fn connected(&self) -> anyhow::Result<bool> {
        match self
            .inner
            .connected()
            .context("Failed to get connection status: FFI call failed with exception")?
        {
            ffi::ConnectionStatus::Connected => {
                tracing::trace!("Daemon is connected");
                Ok(true)
            }
            ffi::ConnectionStatus::WrongVersion => {
                tracing::error!("Version mismatch with daemon, interpreting as disconnected");
                Ok(false)
            }
            ffi::ConnectionStatus::Disconnected => {
                tracing::trace!("Daemon is disconnected");
                Ok(false)
            }
            // Fallback since C++ allows any other value.
            status => {
                tracing::error!(
                    "Unknown connection status, interpreting as disconnected: `{}`",
                    status.repr
                );
                Ok(false)
            }
        }
    }

    /// Set whether the daemon is trusted.
    ///
    /// This is needed for regnet compatibility.
    ///
    /// _Do not use for anything besides testing._
    fn set_trusted_daemon(&mut self, trusted: bool) {
        self.inner
            .pinned()
            .setTrustedDaemon(trusted)
            .context("Failed to set trusted daemon: FFI call failed with exception")
            .expect("Setting the trusted daemon is a simple assignment and shouldn't fail");
    }

    /// Force a full sync of the wallet.
    /// Use only for regtest environments, utterly slow otherwise.
    fn force_full_sync(&mut self) -> anyhow::Result<()> {
        self.inner
            .pinned()
            .setRefreshFromBlockHeight(0)
            .context("Failed to set refresh from block height: FFI call failed with exception")
    }

    /// Set the restore height of the wallet.
    pub fn set_restore_height(&mut self, height: u64) -> anyhow::Result<()> {
        self.inner
            .pinned()
            .setRefreshFromBlockHeight(height)
            .context("Failed to set restore height: FFI call failed with exception")
    }

    pub fn get_restore_height(&mut self) -> u64 {
        self.inner
            .pinned()
            .getRefreshFromBlockHeight()
            .context("Failed to get restore height: FFI call failed with exception")
            .expect("Getting the restore height is a simple lookup and shouldn't fail")
    }

    pub fn get_blockchain_height_by_date(
        &mut self,
        year: u16,
        month: u8,
        day: u8,
    ) -> anyhow::Result<u64> {
        let height = self
            .inner
            .pinned()
            .getBlockchainHeightByDate(year, month, day)
            .context("Failed to get blockchain height by date: FFI call failed with exception")?;

        // The C++ side catches all exceptions and returns 0 on failure.
        if height == 0 {
            self.check_error()
                .context("Failed to get blockchain height by date")?;
        }

        Ok(height)
    }

    pub fn set_password(&mut self, password: &str) -> anyhow::Result<()> {
        let_cxx_string!(password = password);
        let success = self
            .inner
            .pinned()
            .setPassword(&password)
            .context("Failed to set password: FFI call failed with exception")?;

        if !success {
            self.check_error().context("Failed to set password")?;
            anyhow::bail!("Failed to set password");
        }

        Ok(())
    }

    /// Rescan the blockchain asynchronously.
    fn rescan_blockchain_async(&mut self) -> anyhow::Result<()> {
        self.inner.pinned().rescanBlockchainAsync().context(
            "Failed to rescan blockchain asynchronously: FFI call failed with exception",
        )?;

        Ok(())
    }

    /// Start the refresh.
    fn start_refresh(&mut self) -> anyhow::Result<()> {
        self.inner
            .pinned()
            .startRefresh()
            .context("Failed to start refresh: FFI call failed with exception")
    }

    /// Pause the background refresh.
    fn pause_refresh(&mut self) -> anyhow::Result<()> {
        self.inner
            .pinned()
            .pauseRefresh()
            .context("Failed to pause refresh: FFI call failed with exception")
    }

    /// Stop the background refresh once (doesn't stop background refresh thread).
    fn stop(&mut self) -> anyhow::Result<()> {
        self.inner
            .pinned()
            .stop()
            .context("Failed to stop: FFI call failed with exception")
    }

    /// Store the wallet state.
    fn store(&mut self, path: &str) -> anyhow::Result<()> {
        let_cxx_string!(path = path);

        let success = self
            .inner
            .pinned()
            .store(&path)
            .context("Failed to store wallet: FFI call failed with exception")?;

        if !success {
            self.check_error().context("Failed to store wallet")?;
        }

        Ok(())
    }

    /// Store the wallet state in the current file.
    fn store_in_current_file(&mut self) -> anyhow::Result<()> {
        self.store("")
    }

    /// Start the background refresh thread (refreshes every 10 seconds).
    fn start_refresh_thread(&mut self) -> anyhow::Result<()> {
        self.inner
            .pinned()
            .startRefresh()
            .context("Failed to start refresh: FFI call failed with exception")?;

        Ok(())
    }

    /// Refresh the wallet asynchronously.
    /// Same as start_refresh except that the background thread only
    /// refreshes once. Maybe?
    fn force_background_refresh(&mut self) -> anyhow::Result<()> {
        self.inner
            .pinned()
            .refreshAsync()
            .context("Failed to refresh wallet asynchronously: FFI call failed with exception")?;

        Ok(())
    }

    /// Refresh the wallet synchronously.
    /// No possibility for progress reporting.
    fn refresh_blocking(&mut self) -> anyhow::Result<()> {
        let success = self
            .inner
            .pinned()
            .refresh()
            .context("Failed to refresh wallet: FFI call failed with exception")?;

        if !success {
            let connected = self.connected()?;
            tracing::error!(connected, "Failed to sync Monero wallet");
            self.check_error().context("Failed to refresh wallet")?;
            anyhow::bail!("Failed to refresh wallet (no reason given)");
        }

        Ok(())
    }

    /// Create a new subaddress for an account with a label.
    fn add_subaddress(&mut self, account_index: u32, label: &str) -> anyhow::Result<()> {
        let_cxx_string!(label = label);
        self.inner
            .pinned()
            .addSubaddress(account_index, &label)
            .context("Failed to add subaddress: FFI call failed with exception")?;
        Ok(())
    }

    /// Set the label for an existing subaddress.
    fn set_subaddress_label(
        &mut self,
        account_index: u32,
        address_index: u32,
        label: &str,
    ) -> anyhow::Result<()> {
        let_cxx_string!(label = label);
        self.inner
            .pinned()
            .setSubaddressLabel(account_index, address_index, &label)
            .context("Failed to add subaddress: FFI call failed with exception")?;
        Ok(())
    }

    /// Will fail immediately if we are sure the wallet is not synchronized
    ///
    /// If we believe the wallet is synchronized, we call refresh_blocking() and then return Ok()
    ///
    /// Because synchronized() is not reliable, the idea is that if we were already synced,
    /// calling refresh_blocking() will be quick. If synchronized return true but we weren't synced
    /// then refresh_blocking() will hopefully ensure that we are synced by the time this function returns.
    fn ensure_synchronized_blocking(&mut self) -> anyhow::Result<()> {
        let is_synchronized = self.synchronized();
        tracing::trace!(
            "Ensuring our wallet is synchronized... wallet2_api.h::Wallet::synchronized() = {}",
            is_synchronized
        );

        if !self.synchronized() {
            tracing::trace!(
                "Ensuring our wallet is synchronized failed because wallet2_api.h::Wallet::synchronized() = false"
            );
            bail!("Not synchronized (according to wallet2_api.h::Wallet::synchronized)")
        }

        tracing::trace!(
            "Ensuring our wallet is synchronized... wallet2_api.h::Wallet::synchronized() told us we are synchronized but we calling refresh_blocking() anyway to be safe"
        );

        let start = std::time::Instant::now();
        self.refresh_blocking()?;
        let elapsed = start.elapsed();

        tracing::trace!(
            "Ensured our wallet is synchronized. Successfully called refresh_blocking() and wallet2_api.h::Wallet::synchronized() = true before we called refresh_blocking(). It took us {}ms",
            elapsed.as_millis()
        );

        Ok(())
    }

    /// Get the wallet creation height.
    fn creation_height(&self) -> u64 {
        self.inner
            .getRefreshFromBlockHeight()
            .context("Failed to get refresh from block height: FFI call failed with exception")
            .expect("Getting the creation height is a simple lookup and shouldn't fail")
    }

    /// Get the current blockchain height.
    fn blockchain_height(&self) -> u64 {
        self.inner
            .blockChainHeight()
            .context("Failed to get blockchain height: FFI call failed with exception")
            .expect("Getting the blockchain height is a simple lookup and shouldn't fail")
    }

    /// Get the daemon's blockchain height.
    ///
    /// Returns the height of the blockchain, if connected.
    /// Returns None if not connected.
    fn daemon_blockchain_height(&self) -> anyhow::Result<u64> {
        // Here we actually use the _target_ height -- incase the remote node is
        // currently catching up we want to work with the height it ends up at.
        let target_height = self.inner.daemonBlockChainTargetHeight().context(
            "Failed to get daemon blockchain target height: FFI call failed with exception",
        )?;

        let height = self
            .inner
            .daemonBlockChainHeight()
            .context("Failed to get daemon blockchain height: FFI call failed with exception")?;

        // wallet2 is such a crazy construction that sometimes the target_height is less than the current height
        // we therefore take the max of the two
        let max_height = std::cmp::max(height, target_height);

        Ok(max_height)
    }

    /// Get the total balance across all accounts.
    fn total_balance(&mut self) -> monero_oxide_ext::Amount {
        let balance = self
            .inner
            .balanceAll()
            .context("Failed to get total balance: FFI call failed with exception")
            .expect("Getting the total balance is a simple lookup and shouldn't fail");
        monero_oxide_ext::Amount::from_pico(balance)
    }

    /// Get the total unlocked balance across all accounts in atomic units.
    fn unlocked_balance(&mut self) -> monero_oxide_ext::Amount {
        let balance = self
            .inner
            .unlockedBalanceAll()
            .context("Failed to get unlocked balance: FFI call failed with exception")
            .expect("Getting the unlocked balance is a simple lookup and shouldn't fail");
        monero_oxide_ext::Amount::from_pico(balance)
    }

    /// Check if the wallet is synced with the daemon.
    fn synchronized(&self) -> bool {
        self.inner
            .synchronized()
            .context("Failed to check if wallet is synchronized: FFI call failed with exception")
            .expect("Getting the synchronized status is a simple lookup and shouldn't fail")
    }

    /// Set the allow mismatched daemon version flag.
    ///
    /// This is needed for regnet compatibility.
    ///
    /// _Do not use for anything besides testing._
    fn allow_mismatched_daemon_version(&mut self) {
        self.inner
            .pinned()
            .setAllowMismatchedDaemonVersion(true)
            .context(
                "Failed to set allow mismatched daemon version: FFI call failed with exception",
            )
            .expect("Shouldn't panic");
    }

    /// Check the status of a transaction.
    fn check_tx_status(
        &mut self,
        txid: &str,
        tx_key: monero_oxide_ext::PrivateKey,
        address: &monero_address::MoneroAddress,
    ) -> anyhow::Result<TxStatus> {
        let_cxx_string!(txid = txid);
        let_cxx_string!(tx_key = tx_key.to_string());
        let_cxx_string!(address = address.to_string());

        let mut received = 0;
        let mut in_pool = false;
        let mut confirmations = 0;

        let raw_wallet = &mut self.inner;

        let success = ffi::checkTxKey(
            raw_wallet.pinned(),
            &txid,
            &tx_key,
            &address,
            &mut received,
            &mut in_pool,
            &mut confirmations,
        )
        .context("Failed to check tx key: FFI call failed with exception")?;

        if !success {
            self.check_error().context("Failed to check tx key")?;
            anyhow::bail!("Failed to check tx key");
        }

        Ok(TxStatus {
            received: monero_oxide_ext::Amount::from_pico(received),
            in_pool,
            confirmations,
        })
    }

    /// Scan for a specified transaction.
    /// We use this to import the Monero tx_lock without having to do a
    /// full sync.
    /// This is much faster than a full sync.
    fn scan_transaction(&mut self, tx_id: String) -> anyhow::Result<()> {
        let_cxx_string!(tx_id = tx_id);

        let raw_wallet = &mut self.inner;
        let success = ffi::scanTransaction(raw_wallet.pinned(), &tx_id)
            .context("Failed to scan transaction: FFI call failed with exception")?;

        if !success {
            self.check_error().context("Failed to scan transaction")?;
            anyhow::bail!("Failed to scan transaction (no reason given)");
        }

        Ok(())
    }

    /// Sweep all funds from the wallet to a specified address.
    /// Returns a list of transaction ids of the created transactions.
    fn sweep(&mut self, address: &monero_address::MoneroAddress) -> anyhow::Result<TxReceipt> {
        self.ensure_synchronized_blocking()
            .context("Cannot sweep when wallet is not synchronized")?;

        // Construct the sweep transaction
        let mut pending_tx = self.create_pending_sweep_transaction(&address)?;

        // Publish the transaction
        let result = self
            .publish_pending_transaction(&mut pending_tx, &[*address])
            .context("Failed to publish sweep transaction");

        // Dispose the pending transaction after we're done with it, independent of
        // whether the publish succeeded. Log a disposal error rather than
        // propagating it, so a cleanup failure doesn't override the publish result.
        if let Err(e) = self.dispose_pending_transaction(pending_tx) {
            tracing::error!(error=%e, "Failed to dispose pending transaction after sweeping");
        }

        result
    }

    /// Transfer specified amounts of monero to multiple addresses in a single transaction and return a receipt containing
    /// the transaction id, transaction key and current blockchain height. This can be used later
    /// to prove the transfer or to wait for confirmations.
    fn transfer_multi_destination(
        &mut self,
        destinations: &[(monero_address::MoneroAddress, monero_oxide_ext::Amount)],
    ) -> anyhow::Result<TxReceipt> {
        self.ensure_synchronized_blocking()
            .context("Cannot transfer when wallet is not synchronized")?;

        let output_addresses = destinations
            .iter()
            .map(|(address, _)| *address)
            .collect::<Vec<_>>();

        // Construct the pending transaction
        let mut pending_tx = self.create_pending_transaction_multi_dest(destinations, false)?;

        // Publish the transaction
        let result = self.publish_pending_transaction(&mut pending_tx, &output_addresses);

        // Dispose the pending transaction after we're done with it, independent of
        // whether the publish succeeded. Log a disposal error rather than
        // propagating it, so a cleanup failure doesn't override the publish result.
        if let Err(e) = self.dispose_pending_transaction(pending_tx) {
            tracing::error!(error=%e, "Failed to dispose pending transaction after transferring");
        }

        result
    }

    pub fn construct_multi_destination_tx(
        &mut self,
        destinations: &[(monero_address::MoneroAddress, monero_oxide_ext::Amount)],
    ) -> anyhow::Result<(TxReceipt, String)> {
        self.ensure_synchronized_blocking()
            .context("Cannot construct transaction when wallet is not synchronized")?;

        let output_addresses = destinations
            .iter()
            .map(|(address, _)| *address)
            .collect::<Vec<_>>();

        let mut pending_tx = self.create_pending_transaction_multi_dest(destinations, false)?;

        let built = (|| -> anyhow::Result<(TxReceipt, String)> {
            let (txid, tx_keys) = pending_tx.validate_single_txid(&output_addresses).context(
                "Failed to ensure transaction has one txid and at least one tx key before constructing",
            )?;

            let height = self.blockchain_height();

            let tx_hex = pending_tx.raw_tx_hex(&txid)?;

            Ok((TxReceipt { txid, tx_keys, height }, tx_hex))
        })();

        if let Err(e) = self.dispose_pending_transaction(pending_tx) {
            tracing::error!(error=%e, "Failed to dispose pending transaction after constructing");
        }

        built
    }

    /// Create a pending transaction without publishing it.
    /// Returns the pending transaction that can be inspected before publishing.
    fn create_pending_transaction_single_dest(
        &mut self,
        address: &monero_address::MoneroAddress,
        amount: monero_oxide_ext::Amount,
    ) -> anyhow::Result<PendingTransactionHandle> {
        // This is just a wrapper around the function that creates a multi-destination transaction
        // This is what wallet2 does under the hood:
        // https://github.com/SNeedlewoods/seraphis_wallet/blob/dbbccecc89e1121762a4ad6b531638ece82aa0c7/src/wallet/api/wallet.cpp#L1952
        self.create_pending_transaction_multi_dest(&[(*address, amount)], false)
    }

    /// Create a pending transaction that spends to multiple destinations without publishing it.
    /// Returns the pending transaction that can be inspected before publishing.
    ///
    /// Destinations with zero amount are filtered out.
    fn create_pending_transaction_multi_dest(
        &mut self,
        destinations: &[(monero_address::MoneroAddress, monero_oxide_ext::Amount)],
        // If set to true, the fee will be subtracted from output with the highest amount
        // If set to false, the fee will be paid by the wallet and the exact amounts will be sent to the destinations
        subtract_fee_from_outputs: bool,
    ) -> anyhow::Result<PendingTransactionHandle> {
        self.ensure_synchronized_blocking()
            .context("Cannot construct transaction when wallet is not synchronized")?;

        // Filter out any destinations with zero amount
        let destinations = destinations
            .iter()
            .filter(|(_, amount)| amount.as_pico() > 0)
            .collect::<Vec<_>>();

        // Build a C++ vector of destination addresses
        let mut cxx_addrs: UniquePtr<CxxVector<CxxString>> = CxxVector::<CxxString>::new();

        // Build a C++ vector of amounts
        let mut cxx_amounts: UniquePtr<CxxVector<u64>> = CxxVector::<u64>::new();

        for (address, amount) in destinations {
            let_cxx_string!(s = address.to_string());
            ffi::vector_string_push_back(cxx_addrs.pin_mut(), &s);
            cxx_amounts.pin_mut().push(amount.as_pico());
        }

        let cxx_addrs = cxx_addrs
            .as_ref()
            .context("cxx_addrs was just created, should not be null")?;
        let cxx_amounts = cxx_amounts
            .as_ref()
            .context("cxx_amounts was just created, should not be null")?;

        // Create the multi-destination pending transaction
        let raw_tx = ffi::createTransactionMultiDest(
            self.inner.pinned(),
            cxx_addrs,
            cxx_amounts,
            subtract_fee_from_outputs,
        )
        .context(
            "Failed to create multi-destination transaction: FFI call failed with exception",
        )?;

        self.finalize_created_pending_transaction(raw_tx)
            .context("Failed to create multi-destination transaction")
    }

    /// Wrap a freshly created pending transaction pointer, propagating any error
    /// recorded during construction.
    ///
    /// wallet2 returns a non-null object even when construction fails, recording the
    /// cause in the transaction's own status; checking it here keeps that error from
    /// being masked by the empty-txid check during publishing.
    fn finalize_created_pending_transaction(
        &mut self,
        raw_tx: *mut ffi::PendingTransaction,
    ) -> anyhow::Result<PendingTransactionHandle> {
        if raw_tx.is_null() {
            self.check_error()?;
            bail!("wallet returned a null pending transaction");
        }

        // A failed construction still allocates the object, so it must be
        // disposed rather than leaked when we propagate the error.
        let pending_tx = PendingTransactionHandle(raw_tx);
        if let Err(error) = pending_tx.check_error() {
            if let Err(dispose_error) = self.dispose_pending_transaction(pending_tx) {
                tracing::error!(error=%dispose_error, "Failed to dispose pending transaction after construction error");
            }
            return Err(error);
        }

        Ok(pending_tx)
    }

    /// Create a pending sweep transaction without publishing it.
    /// Returns the pending transaction that can be inspected before publishing.
    fn create_pending_sweep_transaction(
        &mut self,
        address: &monero_address::MoneroAddress,
    ) -> anyhow::Result<PendingTransactionHandle> {
        self.ensure_synchronized_blocking()
            .context("Cannot construct transaction when wallet is not synchronized")?;

        let_cxx_string!(address_str = address.to_string());

        let raw_tx = ffi::createSweepTransaction(self.inner.pinned(), &address_str)
            .context("Failed to create sweep transaction: FFI call failed with exception")?;

        self.finalize_created_pending_transaction(raw_tx)
            .context("Failed to create sweep transaction")
    }

    /// Publish a pending transaction and return a receipt.
    /// Note: Caller is responsible for disposing the pending transaction afterwards.
    ///
    /// `output_addresses` is a list of monero address which are mentioned in outputs for which we
    /// need a tx key.
    fn publish_pending_transaction(
        &mut self,
        pending_tx: &mut PendingTransactionHandle,
        output_addresses: &[monero_address::MoneroAddress],
    ) -> anyhow::Result<TxReceipt> {
        // Ensure the transaction only has a single txid and tx key
        //
        // We forbid splitting transactions. We forbid multiple tx keys.
        let (txid, tx_keys) = pending_tx.validate_single_txid(output_addresses).context(
            "Failed to ensure transaction has one txid and at least one tx key before publishing",
        )?;

        // Get current blockchain height
        // We do this before publishing incase this causes a panic
        let height = self.blockchain_height();

        // Publish the transaction to the blockchain
        //
        // To ensure atomicity, this is the last step in this function
        const MAX_ATTEMPTS: usize = 5;
        const RETRY_DELAY_MS: u64 = 250;

        for attempt in 0..MAX_ATTEMPTS {
            match pending_tx
                .publish()
                .context("Failed to publish transaction")
            {
                Ok(_) => {
                    return Ok(TxReceipt {
                        txid,
                        tx_keys,
                        height,
                    });
                }
                Err(error) => {
                    if attempt == MAX_ATTEMPTS - 1 {
                        tracing::error!(
                            ?error,
                            "Failed to publish transaction after {} attempts",
                            MAX_ATTEMPTS
                        );
                        return Err(error);
                    }

                    tracing::error!(
                        ?error,
                        attempt = attempt + 1,
                        "Failed to publish transaction, retrying"
                    );

                    std::thread::sleep(std::time::Duration::from_millis(RETRY_DELAY_MS));
                }
            }
        }

        // We always return before reaching this
        unreachable!()
    }

    /// Get the transaction history.
    /// Returns an empty vector if the transaction history is missing.
    fn history(&mut self) -> Vec<TransactionInfo> {
        let history_ptr = self
            .inner
            .pinned()
            .history()
            .context("Failed to get transaction history: FFI call failed with exception");

        let Ok(history_ptr) = history_ptr else {
            tracing::error!(error=%history_ptr.unwrap_err(), "Failed to get transaction history, proceeding with empty history");
            return vec![];
        };

        let history = unsafe {
            // Safety: the pointer is valid as long as the wallet is alive (which is is when we called this a millisecond ago)
            Pin::new_unchecked(
                history_ptr
                    // Safety: this pointer isn't exclusive, however this is how we're supposed to do this according to the api
                    .as_mut()
                    .expect("history pointer to not be null after we just checked"),
            )
        };
        // Ignore result, we'll proceed anyway
        let _ = history
            .refresh()
            .context("Failed to refresh transaction history: FFI call failed with exception")
            .inspect_err(|e| tracing::error!(error=%e,"Failed to refresh transaction history"));

        let history_handle = TransactionHistoryHandle(history_ptr);
        let count = history_handle.count();

        let mut transactions = Vec::new();
        for i in 0..count {
            if let Some(tx_info_handle) = history_handle.transaction(i) {
                if let Some(mut serialized_tx) = tx_info_handle.serialize() {
                    // If incoming, attempt to resolve received address from subaddress indices
                    if serialized_tx.direction == TransactionDirection::In {
                        let account_index =
                            ffi::transactionInfoSubaddrAccount(tx_info_handle.deref());
                        let indices_vec =
                            ffi::transactionInfoSubaddrIndices(tx_info_handle.deref());
                        let indices_ref = indices_vec
                            .as_ref()
                            .expect("vector should not be null after FFI call");
                        if !indices_ref.is_empty() {
                            let address_index = unsafe { *indices_ref.get_unchecked(0) };
                            let address = self.address_at(account_index, address_index);
                            serialized_tx.received_address = Some(address.to_string());
                        }
                    }
                    transactions.push(serialized_tx);
                }
            }
        }
        transactions
    }

    /// Dispose (deallocate) a pending transaction object.
    /// Always call this before dropping a pending transaction object,
    /// otherwise we leak memory.
    ///
    /// Returns an error if the underlying FFI call fails. Callers decide whether
    /// to propagate it: where it would mask a more important result (e.g. after a
    /// publish attempt) it should be logged instead.
    fn dispose_pending_transaction(&mut self, tx: PendingTransactionHandle) -> anyhow::Result<()> {
        // Safety: we pass a valid pointer and we verified it's not used again since PendingTransaction is moved into this function
        unsafe {
            self.inner
                .pinned()
                .disposeTransaction(tx.0)
                .context("Failed to dispose transaction: FFI call failed with exception")
        }
    }

    /// Return `Ok` when the wallet is ok, otherwise return the error.
    /// This is a convenience method we use for retrieving errors after
    /// a method call failed.
    ///
    /// We have to pass the raw wallet here to make sure we don't have to
    /// release the mutex in between an operation and the check.
    fn check_error(&self) -> anyhow::Result<()> {
        let mut status = 0;
        let_cxx_string!(error_string = "");

        self.inner
            .statusWithErrorString(&mut status, error_string.as_mut())
            .context("Failed to get wallet status: FFI call failed with exception")?;

        // If the status is ok, we return None
        if status == 0 {
            return Ok(());
        }

        let error_string = if error_string.is_empty() {
            "unknown error, error not set".to_string()
        } else {
            error_string.to_string_lossy().into_owned()
        };

        let error_type = if status == 2 { "critical" } else { "error" };

        // Otherwise we return the error
        bail!(format!(
            "Experienced wallet error ({}): `{}`",
            error_type,
            error_string.to_string()
        ))
    }

    /// Get the seed of the wallet.
    fn seed(&mut self) -> anyhow::Result<String> {
        let_cxx_string!(language = "English");
        self.inner
            .pinned()
            .setSeedLanguage(&language)
            .context("Failed to set seed language")?;

        let_cxx_string!(seed_offset = "");
        let seed = ffi::walletSeed(&self.inner, &seed_offset)
            .context("Failed to get wallet seed: FFI call failed with exception")
            .expect("Shouldn't panic")
            .to_string();

        if seed.is_empty() {
            bail!("Failed to get wallet seed");
        }

        Ok(seed)
    }

    /// Sign a message with the wallet's private key.
    ///
    /// # Arguments
    /// * `message` - The message to sign (arbitrary byte data)
    /// * `address` - The address to use for signing (uses main address if None)
    /// * `sign_with_view_key` - Whether to sign with view key instead of spend key (default: false)
    ///
    /// # Returns
    /// A proof type prefix + base58 encoded signature
    pub fn sign_message(
        &mut self,
        message: &str,
        address: Option<&str>,
        sign_with_view_key: bool,
    ) -> anyhow::Result<String> {
        let_cxx_string!(message_cxx = message);
        let_cxx_string!(address_cxx = address.unwrap_or(""));

        let signature = ffi::signMessage(
            self.inner.pinned(),
            &message_cxx,
            &address_cxx,
            sign_with_view_key,
        )
        .context("Failed to sign message: FFI call failed with exception")?
        .to_string();

        if signature.is_empty() {
            self.check_error().context("Failed to sign message")?;
            anyhow::bail!("Failed to sign message (no signature returned)");
        }

        Ok(signature)
    }

    /// Get a reserve proof that proves the wallet has a certain amount of XMR.
    ///
    /// # Arguments
    /// * `account_index` - The account index to generate the proof for
    /// * `amount` - The minimum amount to prove, or `None` to prove the entire balance
    /// * `message` - An optional message to include in the proof
    ///
    /// # Returns
    /// A reserve proof string that can be verified with `check_reserve_proof`
    pub fn get_reserve_proof(
        &self,
        account_index: u32,
        amount: Option<monero_oxide_ext::Amount>,
        message: &str,
    ) -> anyhow::Result<String> {
        let_cxx_string!(message_cxx = message);

        let (all, amount_pico) = match amount {
            Some(amt) => (false, amt.as_pico()),
            None => (true, 0),
        };

        let proof =
            ffi::getReserveProof(&self.inner, all, account_index, amount_pico, &message_cxx)
                .context("Failed to construct reserve proof: FFI call failed with exception")?
                .to_string();

        // If the proof is empty, it cannot be valid
        if proof.is_empty() {
            self.check_error()
                .context("Failed to construct reserve proof")?;
            anyhow::bail!(
                "Failed to construct reserve proof because wallet2 returned an empty string but no error was returned"
            );
        }

        Ok(proof)
    }

    /// Check a reserve proof against an address.
    ///
    /// # Arguments
    /// * `address` - The address that generated the proof
    /// * `message` - The message that was included in the proof
    /// * `signature` - The reserve proof signature to verify
    ///
    /// # Returns
    /// A `ReserveProofStatus` containing whether the proof is valid, the total amount,
    /// and the spent amount.
    pub fn check_reserve_proof(
        &self,
        address: &monero_address::MoneroAddress,
        message: &str,
        signature: &str,
    ) -> anyhow::Result<ReserveProofStatus> {
        let_cxx_string!(address_cxx = address.to_string());
        let_cxx_string!(message_cxx = message);
        let_cxx_string!(signature_cxx = signature);

        let mut good = false;
        let mut total = 0u64;
        let mut spent = 0u64;

        let success = ffi::checkReserveProof(
            &self.inner,
            &address_cxx,
            &message_cxx,
            &signature_cxx,
            &mut good,
            &mut total,
            &mut spent,
        )
        .context("Failed to check reserve proof: FFI call failed with exception")?;

        if !success {
            self.check_error()
                .context("Failed to check reserve proof")?;
            anyhow::bail!("Failed to check reserve proof");
        }

        Ok(ReserveProofStatus {
            good,
            total: monero_oxide_ext::Amount::from_pico(total),
            spent: monero_oxide_ext::Amount::from_pico(spent),
        })
    }
}

impl PendingTransactionHandle {
    /// Return `Ok` when the pending transaction is ok, otherwise return the error.
    /// This is a convenience method we use for retrieving errors after
    /// a method call failed.
    fn check_error(&self) -> anyhow::Result<()> {
        let status = self
            .status()
            .context("Failed to get pending transaction status: FFI call failed with exception")?;

        if status == 0 {
            return Ok(());
        }

        let error_string = ffi::pendingTransactionErrorString(self)
            .context(
                "Failed to get pending transaction error string: FFI call failed with exception",
            )?
            .to_string();

        let error_type = if status == 2 { "critical" } else { "error" };

        bail!(format!(
            "Experienced pending transaction error ({}): {}",
            error_type, error_string
        ))
    }

    /// Publish this transaction to the blockchain or return an error.
    ///
    /// **Important**: you still have to dispose the transaction.
    fn publish(&mut self) -> anyhow::Result<()> {
        self.check_error().context("Failed to create transaction")?;

        // Then we commit it to the blockchain.
        let_cxx_string!(filename = ""); // Empty filename means we commit to the blockchain
        let success = self.pinned().commit(&filename, false).context(
            "Failed to commit transaction to blockchain: FFI call failed with exception",
        )?;

        if success {
            Ok(())
        } else {
            // Get the error from the pending transaction.
            Err(self
                .check_error()
                .context("Failed to commit transaction to blockchain")
                .err()
                .unwrap_or(anyhow::anyhow!(
                    "Failed to commit transaction to blockchain"
                )))
        }
    }

    /// Validates that the pending tx isn't split and returns the tx id as well as
    /// the transfer key for each output.
    fn validate_single_txid(
        self: &mut Self,
        output_addresses: &[monero_address::MoneroAddress],
    ) -> Result<(String, HashMap<String, monero_oxide_ext::PrivateKey>), anyhow::Error> {
        // This can return multiple txids if wallet2 decided to split the transaction
        let txids = ffi::pendingTransactionTxIds(self)
            .context("Failed to get txid from pending transaction: FFI call failed with exception")?
            .into_iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>();

        // Ensure it only created one transaction
        let txid = match txids.as_slice() {
            [txid] => txid.clone(),
            _ => {
                tracing::debug!(txids=?txids,"Got the transaction id's");
                anyhow::bail!(
                    "Expected 1 txid, got {}. We do not allow splitting transactions",
                    txids.len()
                )
            }
        };

        // Sanity check that the txid is at least the correct length
        const EXPECTED_TXID_LENGTH: usize = 64; // 256 bits in hex is 64 characters
        if txid.len() != EXPECTED_TXID_LENGTH {
            anyhow::bail!(
                "Expected txid to be {} characters, got {}",
                EXPECTED_TXID_LENGTH,
                txid.len()
            );
        }

        // This returns only one tx key, if the destinations included at most one subaddress
        //
        // If there were more than one subaddress, we will get 1 + number of outputs tx keys
        // - one primary tx key
        // - one tx key for each output
        let_cxx_string!(txid_cxx = &txid);
        let tx_keys: Vec<(monero_address::MoneroAddress, monero_oxide_ext::PrivateKey)> =
            ffi::pendingTransactionTxKeys(self, &txid_cxx)
                .context(
                    "Failed to get tx key from pending transaction: FFI call failed with exception",
                )?
                .into_iter()
                .map(
                    |tx_key| -> Result<(monero_address::MoneroAddress, monero_oxide_ext::PrivateKey)> {
                        Ok((
                            monero_address::MoneroAddress::from_str_with_unchecked_network(
                                tx_key
                                    .address
                                    .to_str()
                                    .context("Got non-utf8 address string")?,
                            )?,
                            tx_key
                                .key
                                .to_str()
                                .context("Got non-utf8 key string")?
                                .parse()
                                .context("Got invalid Monero private key")?,
                        ))
                    },
                )
                .collect::<Result<Vec<_>, anyhow::Error>>()?;

        if tx_keys.is_empty() {
            anyhow::bail!("Expected at least one tx key, got 0");
        }

        let mut keys_map = HashMap::new();
        for (address, tx_key) in tx_keys {
            let address = address.to_string();
            if keys_map.contains_key(&address) {
                anyhow::bail!("Address {} is used for multiple outputs", address);
            } else {
                keys_map.insert(address, tx_key);
            }
        }

        for address in output_addresses {
            let address = address.to_string();
            if !keys_map.contains_key(&address) {
                anyhow::bail!(
                    "Output address {} is not mentioned in tx keys for tx {}. tx_keys.len() = {}. Sending funds to your own primary address is NOT supported.",
                    address,
                    txid,
                    keys_map.len()
                );
            }
        }

        Ok((txid, keys_map))
    }

    fn raw_tx_hex(&self, txid: &str) -> anyhow::Result<String> {
        self.check_error()
            .context("Pending transaction is in an error state")?;

        let_cxx_string!(txid_cxx = txid);
        let hex = ffi::pendingTransactionRawTxHex(self, &txid_cxx)
            .context(
                "Failed to get raw transaction hex from pending transaction: FFI call failed with exception",
            )?
            .to_string();

        Ok(hex)
    }
}

impl SyncProgress {
    /// Create a new sync progress object.
    fn new(current_block: u64, target_block: u64) -> Self {
        Self {
            current_block,
            target_block,
        }
    }

    /// Create a new sync progress object with zero progress.
    fn zero() -> Self {
        Self {
            current_block: 0,
            target_block: 1,
        }
    }

    /// Get the sync progress as a fraction.
    pub fn fraction(&self) -> f32 {
        if self.target_block == 0 {
            return 0.0;
        }

        // Handle the case where current_block is greater than target_block
        if self.current_block >= self.target_block {
            return 1.0;
        }

        self.current_block as f32 / self.target_block as f32
    }

    /// Get the sync progress as a percentage.
    pub fn percentage(&self) -> f32 {
        100.0 * self.fraction()
    }
}

impl Display for SyncProgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}%", self.percentage())
    }
}

impl PartialOrd for SyncProgress {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        self.fraction().partial_cmp(&other.fraction())
    }
}

impl PartialEq for SyncProgress {
    fn eq(&self, other: &Self) -> bool {
        self.fraction() == other.fraction()
    }
}

impl RawWallet {
    fn new(inner: *mut ffi::Wallet) -> Self {
        Self { inner }
    }

    /// Convenience method for getting a pinned reference to the inner (c++) wallet.
    fn pinned(&mut self) -> Pin<&mut ffi::Wallet> {
        // Safety: we know this is a valid pointer in the original thread
        unsafe { Pin::new_unchecked(self.inner.as_mut().expect("wallet pointer not to be null")) }
    }
}

// We implement Deref for RawWallet such that we can use the
// const c++ methods directly on the RawWallet struct.
impl Deref for RawWallet {
    type Target = ffi::Wallet;

    fn deref(&self) -> &ffi::Wallet {
        // Safety: we know this is a valid pointer in the original thread
        unsafe { self.inner.as_ref().expect("wallet pointer not to be null") }
    }
}

impl PendingTransactionHandle {
    fn pinned(&mut self) -> Pin<&mut ffi::PendingTransaction> {
        // Safety: we know this is a valid pointer in the original thread
        unsafe {
            Pin::new_unchecked(
                self.0
                    .as_mut()
                    .expect("pending transaction pointer not to be null"),
            )
        }
    }
}

impl Deref for PendingTransactionHandle {
    type Target = ffi::PendingTransaction;

    fn deref(&self) -> &ffi::PendingTransaction {
        // Safety: we know this is a valid pointer in the original thread
        unsafe {
            self.0
                .as_ref()
                .expect("pending transaction pointer not to be null")
        }
    }
}

impl TransactionHistoryHandle {
    /// Get the number of transactions in the history.
    pub fn count(&self) -> i32 {
        self.deref().count()
    }

    /// Get a transaction from the history by index.
    pub fn transaction(&self, index: i32) -> Option<TransactionInfoHandle> {
        let tx_info_ptr = self.deref().transaction(index);

        if tx_info_ptr.is_null() {
            None
        } else {
            // We wrap the raw pointer in our safe wrapper struct.
            Some(TransactionInfoHandle(tx_info_ptr))
        }
    }
}

impl Deref for TransactionHistoryHandle {
    type Target = ffi::TransactionHistory;

    fn deref(&self) -> &Self::Target {
        // Safety: we know this is a valid pointer in the original thread
        unsafe {
            self.0
                .as_ref()
                .expect("transaction history pointer not to be null")
        }
    }
}

impl TryFrom<String> for Daemon {
    type Error = anyhow::Error;

    fn try_from(address: String) -> Result<Self, Self::Error> {
        let url = Url::parse(&address).context("Failed to parse daemon URL")?;

        let hostname = url
            .host_str()
            .ok_or_else(|| anyhow::anyhow!("No hostname found in URL"))?
            .to_string();

        let port = url
            .port()
            .ok_or_else(|| anyhow::anyhow!("No port found in URL"))?;

        let ssl = url.scheme() == "https";

        Ok(Daemon {
            hostname,
            port,
            ssl,
        })
    }
}

impl<'a> TryFrom<&'a str> for Daemon {
    type Error = anyhow::Error;

    fn try_from(address: &'a str) -> Result<Self, Self::Error> {
        address.to_string().try_into()
    }
}

impl Daemon {
    /// Try to convert the daemon configuration to a URL
    pub fn to_url_string(&self) -> String {
        let scheme = if self.ssl { "https" } else { "http" };

        format!("{}://{}:{}", scheme, self.hostname, self.port)
    }
}

impl TransactionInfoHandle {
    /// Get the amount of the transaction.
    pub fn amount(&self) -> u64 {
        self.deref().amount()
    }

    /// Get the fee of the transaction.
    pub fn fee(&self) -> u64 {
        self.deref().fee()
    }

    /// Get the confirmations of the transaction.
    pub fn confirmations(&self) -> u64 {
        self.deref().confirmations()
    }

    /// Get the hash of the transaction.
    pub fn hash(&self) -> String {
        ffi::transactionInfoHash(self.deref()).to_string()
    }

    /// Get the direction of the transaction.
    pub fn direction(&self) -> Result<TransactionDirection> {
        match self.deref().direction() {
            0 => Ok(TransactionDirection::In),
            1 => Ok(TransactionDirection::Out),
            otherwise => bail!(
                "Invalid transaction direction received from ffi call: `{}`",
                otherwise
            ),
        }
    }

    /// Get the timestamp of the transaction.
    pub fn timestamp(&self) -> u64 {
        ffi::transactionInfoTimestamp(self.deref())
    }

    pub fn serialize(&self) -> Option<TransactionInfo> {
        let fee = self.fee();
        let amount = self.amount();
        let confirmations = self.confirmations();
        let tx_hash = self.hash();
        let timestamp = self.timestamp();
        let direction = self
            .direction()
            .inspect_err(
                |e| tracing::error!(error=%e, %tx_hash, "Failed to get direction of transaction"),
            )
            .ok()?;

        Some(TransactionInfo {
            fee: monero_oxide_ext::Amount::from_pico(fee),
            amount: monero_oxide_ext::Amount::from_pico(amount),
            confirmations,
            tx_hash,
            direction,
            timestamp,
            received_address: None,
        })
    }
}

impl Deref for TransactionInfoHandle {
    type Target = ffi::TransactionInfo;

    fn deref(&self) -> &Self::Target {
        // Safety: we know this is a valid pointer in the original thread
        unsafe {
            self.0
                .as_ref()
                .expect("transaction info pointer not to be null")
        }
    }
}

/// This listener does things on certain events like storing the wallet to disk.
/// This is supposed to improve upon the behaviour of wallet2
pub struct WalletHandleListener {
    /// A [`WeakWalletHandle`], because the wallet thread owns this listener.
    wallet: WeakWalletHandle,
    /// We need a handle to the runtime to be able to spawn tasks
    rt_handle: tokio::runtime::Handle,
    /// We throttle the saving of the wallet to disk to avoid storing the wallet too often
    /// Storing can take a little bit of time and there is also no point in doing it super often
    store_job: Throttle<()>,
}

impl WalletHandleListener {
    /// Store the wallet at most every 2 minutes
    const STORE_WALLET_THROTTLE: Duration = Duration::from_millis(2 * 60 * 1000);

    pub fn new(wallet: &WalletHandle) -> Self {
        let wallet = wallet.downgrade();

        // Get the current runtime handle
        let rt_handle = tokio::runtime::Handle::current();

        // Create a throttle wrapper around the save job
        let store_job = {
            let wallet = wallet.clone();
            let rt = rt_handle.clone();

            move |()| {
                let wallet = wallet.clone();
                let rt = rt.clone();

                rt.spawn(async move {
                    let Some(wallet) = wallet.upgrade() else {
                        return;
                    };

                    if let Err(error) = wallet.store_in_current_file().await {
                        tracing::warn!(?error, "Storing the wallet upon an event failed");
                    } else {
                        tracing::trace!("Stored wallet to disk upon an event");
                    }
                });
            }
        };

        use throttle::throttle;

        Self {
            wallet,
            rt_handle,
            store_job: throttle(store_job, Self::STORE_WALLET_THROTTLE),
        }
    }
}

impl WalletEventListener for WalletHandleListener {
    fn on_money_spent(&self, txid: &str, amount: u64) {
        tracing::trace!(%txid, %amount, "Queueing storing wallet because money was spent");
        self.store_job.call(());
    }

    fn on_money_received(&self, txid: &str, amount: u64) {
        tracing::trace!(%txid, %amount, "Queueing storing wallet because money was received");
        self.store_job.call(());
    }

    fn on_unconfirmed_money_received(&self, txid: &str, amount: u64) {
        tracing::trace!(%txid, %amount, "Queueing storing wallet because unconfirmed money was received");
        self.store_job.call(());
    }

    fn on_new_block(&self, _height: u64) {}

    fn on_updated(&self) {}

    fn on_refreshed(&self) {
        tracing::trace!("Queueing storing wallet because wallet was refreshed");
        self.store_job.call(());

        // When the wallet finishes refreshing, we start the refresh thread again.
        // The purpose of this is to ensure that if the user does a rescan (restore height changed)
        // We start the refresh thread again after the rescan is complete.
        let handle = self.wallet.clone();
        self.rt_handle.spawn(async move {
            let Some(handle) = handle.upgrade() else {
                return;
            };

            if let Err(e) = handle.start_refresh_thread().await {
                tracing::error!(error=%e, "Failed to start refresh thread");
            }
        });
    }

    fn on_reorg(&self, _height: u64, _blocks_detached: u64, _transfers_detached: usize) {}

    fn on_pool_tx_removed(&self, _txid: &str) {}
}

pub mod monero_serde {
    use monero_oxide_ext::Amount;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(x: &Amount, s: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        s.serialize_u64(x.as_pico())
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Amount, <D as Deserializer<'de>>::Error>
    where
        D: Deserializer<'de>,
    {
        let picos = u64::deserialize(deserializer)?;
        let amount = Amount::from_pico(picos);

        Ok(amount)
    }
}

/// Create a backoff strategy for retrying a function.
/// Default max elapsed time is 5 minutes, default max interval is 30 seconds.
fn backoff(
    max_elapsed_time_secs: impl Into<Option<u64>>,
    max_interval_secs: impl Into<Option<u64>>,
) -> backoff::ExponentialBackoff {
    let max_elapsed_time_secs: Option<u64> = max_elapsed_time_secs.into();
    let max_elapsed_time = Duration::from_secs(max_elapsed_time_secs.unwrap_or(5 * 60));

    let max_interval_secs: Option<u64> = max_interval_secs.into();
    let max_interval = Duration::from_secs(max_interval_secs.unwrap_or(30));

    backoff::ExponentialBackoffBuilder::new()
        .with_max_elapsed_time(Some(max_elapsed_time))
        .with_max_interval(max_interval)
        .build()
}
