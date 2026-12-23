//! This module contains the bridge between the Monero C++ API and the Rust code.
//! It uses the [cxx](https://cxx.rs) crate to generate the actual bindings.

use cxx::CxxString;
use tracing::Level;

/// This is the main ffi module that exposes the Monero C++ API to Rust.
/// See [cxx.rs](https://cxx.rs/book/ffi-modules.html) for more information
/// on how this works exactly.
///
/// Basically, we just write a corresponding rust function/type header for every c++
/// function/type we wish to call.
#[cxx::bridge(namespace = "Monero")]
#[allow(dead_code)]
pub mod ffi {

    /// The type of the network.
    enum NetworkType {
        #[rust_name = "Mainnet"]
        MAINNET,
        #[rust_name = "Testnet"]
        TESTNET,
        #[rust_name = "Stagenet"]
        STAGENET,
    }

    /// The status of the connection to the daemon.
    #[repr(u32)]
    enum ConnectionStatus {
        #[rust_name = "Disconnected"]
        ConnectionStatus_Disconnected = 0,
        #[rust_name = "Connected"]
        ConnectionStatus_Connected = 1,
        #[rust_name = "WrongVersion"]
        ConnectionStatus_WrongVersion = 2,
    }

    /// A transaction key corresponding to a specific output in a specific transaction.
    struct TxKey {
        txid: UniquePtr<CxxString>,
        address: UniquePtr<CxxString>,
        key: UniquePtr<CxxString>,
    }

    unsafe extern "C++" {
        include!("wallet/api/wallet2_api.h");
        include!("bridge.h");

        /// A manager for multiple wallets.
        type WalletManager;

        /// A single wallet.
        type Wallet;

        /// The type of the network.
        type NetworkType;

        /// The status of the connection to the daemon.
        type ConnectionStatus;

        /// A pending transaction.
        type PendingTransaction;

        /// A struct containing transaction history.
        type TransactionHistory;

        /// A struct containing a single transaction.
        type TransactionInfo;

        /// Get the wallet manager.
        fn getWalletManager() -> Result<*mut WalletManager>;

        /// Create a new wallet.
        fn createWallet(
            self: Pin<&mut WalletManager>,
            path: &CxxString,
            password: &CxxString,
            language: &CxxString,
            network_type: NetworkType,
            kdf_rounds: u64,
        ) -> Result<*mut Wallet>;

        /// Create a new wallet from keys.
        #[allow(clippy::too_many_arguments)]
        fn createWalletFromKeys(
            self: Pin<&mut WalletManager>,
            path: &CxxString,
            password: &CxxString,
            language: &CxxString,
            network_type: NetworkType,
            restore_height: u64,
            address: &CxxString,
            view_key: &CxxString,
            spend_key: &CxxString,
            kdf_rounds: u64,
        ) -> Result<*mut Wallet>;

        /// Recover a wallet from a mnemonic seed (electrum seed).
        #[allow(clippy::too_many_arguments)]
        fn recoveryWallet(
            self: Pin<&mut WalletManager>,
            path: &CxxString,
            password: &CxxString,
            mnemonic: &CxxString,
            network_type: NetworkType,
            restore_height: u64,
            kdf_rounds: u64,
            seed_offset: &CxxString,
        ) -> Result<*mut Wallet>;

        type WalletListener;

        ///virtual Wallet * openWallet(const std::string &path, const std::string &password, NetworkType nettype, uint64_t kdf_rounds = 1, WalletListener * listener = nullptr) = 0;
        unsafe fn openWallet(
            self: Pin<&mut WalletManager>,
            path: &CxxString,
            password: &CxxString,
            network_type: NetworkType,
            kdf_rounds: u64,
            listener: *mut WalletListener,
        ) -> Result<*mut Wallet>;

        /// Close a wallet, optionally storing the wallet state.
        unsafe fn closeWallet(
            self: Pin<&mut WalletManager>,
            wallet: *mut Wallet,
            store: bool,
        ) -> Result<bool>;

        /// Store the wallet state.
        fn store(self: Pin<&mut Wallet>, path: &CxxString) -> Result<bool>;

        /// Check whether a wallet exists at the given path.
        fn walletExists(self: Pin<&mut WalletManager>, path: &CxxString) -> Result<bool>;

        /// Verify the password for a wallet at the given path.
        fn verifyWalletPassword(
            self: &WalletManager,
            keys_file_name: &CxxString,
            password: &CxxString,
            no_spend_key: bool,
            kdf_rounds: u64,
        ) -> Result<bool>;

        /// Set the address of the remote node ("daemon").
        fn setDaemonAddress(self: Pin<&mut WalletManager>, address: &CxxString) -> Result<()>;

        /// Get the path of the wallet.
        fn walletPath(wallet: &Wallet) -> Result<UniquePtr<CxxString>>;

        /// Get the filename of the wallet.
        fn walletFilename(wallet: &Wallet) -> Result<UniquePtr<CxxString>>;

        /// Get the status of the wallet and an error string if there is one.
        fn statusWithErrorString(
            self: &Wallet,
            status: &mut i32,
            error_string: Pin<&mut CxxString>,
        ) -> Result<()>;

        /// Address for the given account and address index.
        /// address(0, 0) is the main address.
        fn address(
            wallet: &Wallet,
            account_index: u32,
            address_index: u32,
        ) -> Result<UniquePtr<CxxString>>;

        /// Initialize the wallet by connecting to the specified remote node (daemon).
        #[allow(clippy::too_many_arguments)]
        fn init(
            self: Pin<&mut Wallet>,
            daemon_address: &CxxString,
            upper_transaction_size_limit: u64,
            daemon_username: &CxxString,
            daemon_password: &CxxString,
            use_ssl: bool,
            light_wallet: bool,
            proxy_address: &CxxString,
        ) -> Result<bool>;

        /// Get the seed of the wallet.
        fn walletSeed(wallet: &Wallet, seed_offset: &CxxString) -> Result<UniquePtr<CxxString>>;

        /// Set the seed language of the wallet.
        fn setSeedLanguage(self: Pin<&mut Wallet>, language: &CxxString) -> Result<()>;

        /// Get the wallet creation height.
        fn getRefreshFromBlockHeight(self: &Wallet) -> Result<u64>;

        /// Check whether the wallet is connected to the daemon.
        fn connected(self: &Wallet) -> Result<ConnectionStatus>;

        /// Start the background refresh thread (refreshes every 10 seconds).
        fn startRefresh(self: Pin<&mut Wallet>) -> Result<()>;

        /// Refresh the wallet asynchronously.
        fn refreshAsync(self: Pin<&mut Wallet>) -> Result<()>;

        /// Set the daemon address.
        fn setWalletDaemon(
            wallet: Pin<&mut Wallet>,
            daemon_address: &CxxString,
            try_ssl: bool,
        ) -> Result<bool>;

        /// Set whether the daemon is trusted.
        fn setTrustedDaemon(self: Pin<&mut Wallet>, trusted: bool) -> Result<()>;

        /// Get the current blockchain height.
        fn blockChainHeight(self: &Wallet) -> Result<u64>;

        /// Set a listener to the wallet.
        unsafe fn setListener(self: Pin<&mut Wallet>, listener: *mut WalletListener) -> Result<()>;

        /// Get the daemon's blockchain target height.
        fn daemonBlockChainTargetHeight(self: &Wallet) -> Result<u64>;

        /// Get the daemon's blockchain height.
        fn daemonBlockChainHeight(self: &Wallet) -> Result<u64>;

        /// Check if wallet was ever synchronized.
        fn synchronized(self: &Wallet) -> Result<bool>;

        /// Get the total balance across all accounts in atomic units (piconero).
        fn balanceAll(self: &Wallet) -> Result<u64>;

        /// Get the total unlocked balance across all accounts in atomic units (piconero).
        fn unlockedBalanceAll(self: &Wallet) -> Result<u64>;

        /// Refresh the wallet synchronously.
        fn refresh(self: Pin<&mut Wallet>) -> Result<bool>;

        /// Force a specific restore height.
        fn setRefreshFromBlockHeight(self: Pin<&mut Wallet>, height: u64) -> Result<()>;

        fn getBlockchainHeightByDate(self: &Wallet, year: u16, month: u8, day: u8) -> Result<u64>;

        fn setPassword(self: Pin<&mut Wallet>, password: &CxxString) -> Result<bool>;

        /// Rescan the blockchain asynchronously.
        fn rescanBlockchainAsync(self: Pin<&mut Wallet>) -> Result<()>;

        /// Pause the background refresh.
        fn pauseRefresh(self: Pin<&mut Wallet>) -> Result<()>;

        /// Stop the background refresh once (doesn't stop background refresh thread).
        fn stop(self: Pin<&mut Wallet>) -> Result<()>;

        /// Set whether to allow mismatched daemon versions.
        fn setAllowMismatchedDaemonVersion(
            self: Pin<&mut Wallet>,
            allow_mismatch: bool,
        ) -> Result<()>;

        /// Check whether a transaction is in the mempool / confirmed.
        fn checkTxKey(
            wallet: Pin<&mut Wallet>,
            txid: &CxxString,
            tx_key: &CxxString,
            address: &CxxString,
            received: &mut u64,
            in_pool: &mut bool,
            confirmations: &mut u64,
        ) -> Result<bool>;

        /// Scan for a specified list of transactions.
        fn scanTransaction(wallet: Pin<&mut Wallet>, tx_id: &CxxString) -> Result<bool>;

        /// Create a sweep transaction.
        fn createSweepTransaction(
            wallet: Pin<&mut Wallet>,
            dest_address: &CxxString,
        ) -> Result<*mut PendingTransaction>;

        /// Create a multi-destination transaction.
        fn createTransactionMultiDest(
            wallet: Pin<&mut Wallet>,
            dest_addresses: &CxxVector<CxxString>,
            amounts: &CxxVector<u64>,
            subtract_fee_from_outputs: bool,
        ) -> Result<*mut PendingTransaction>;

        fn vector_string_push_back(v: Pin<&mut CxxVector<CxxString>>, s: &CxxString);

        /// Get the status of a pending transaction.
        fn status(self: &PendingTransaction) -> Result<i32>;

        /// Get the error string of a pending transaction.
        fn pendingTransactionErrorString(tx: &PendingTransaction) -> Result<UniquePtr<CxxString>>;

        /// Get all transaction ids of a pending transaction.
        fn pendingTransactionTxIds(
            tx: &PendingTransaction,
        ) -> Result<UniquePtr<CxxVector<CxxString>>>;

        /// Get the transaction keys for each transaction within the pending set.
        fn pendingTransactionTxKeys(
            tx: &PendingTransaction,
            tx_hash: &CxxString,
        ) -> Result<UniquePtr<CxxVector<TxKey>>>;

        fn pendingTransactionRawTxHex(
            tx: &PendingTransaction,
            tx_hash: &CxxString,
        ) -> Result<UniquePtr<CxxString>>;

        /// Get the fee of a pending transaction.
        fn pendingTransactionFee(tx: &PendingTransaction) -> Result<u64>;

        /// Get the amount of a pending transaction.
        fn pendingTransactionAmount(tx: &PendingTransaction) -> Result<u64>;

        /// Commit a pending transaction to the blockchain.
        fn commit(
            self: Pin<&mut PendingTransaction>,
            filename: &CxxString,
            overwrite: bool,
        ) -> Result<bool>;

        /// Dispose of a pending transaction object.
        unsafe fn disposeTransaction(
            self: Pin<&mut Wallet>,
            tx: *mut PendingTransaction,
        ) -> Result<()>;

        /// Get the transaction history.
        fn history(self: Pin<&mut Wallet>) -> Result<*mut TransactionHistory>;

        /// Get the transaction history count.
        fn count(self: &TransactionHistory) -> i32;

        /// Get a transaction from the history by index.
        fn transaction(self: &TransactionHistory, index: i32) -> *mut TransactionInfo;

        /// Refresh the transaction history so it contains the latest transactions.
        fn refresh(self: Pin<&mut TransactionHistory>) -> Result<()>;

        /// Get the amount of the transaction.
        fn amount(self: &TransactionInfo) -> u64;

        /// Get the fee of the transaction.
        fn fee(self: &TransactionInfo) -> u64;

        /// Get the confirmations of the transaction.
        fn confirmations(self: &TransactionInfo) -> u64;

        /// Get the direction of the transaction.
        fn direction(self: &TransactionInfo) -> i32;

        /// Get the hash of the transaction.
        fn transactionInfoHash(tx_info: &TransactionInfo) -> UniquePtr<CxxString>;

        /// Get the timestamp of the transaction.
        fn transactionInfoTimestamp(tx_info: &TransactionInfo) -> u64;

        /// Get the subaddress account of a transaction (free function form).
        fn transactionInfoSubaddrAccount(tx_info: &TransactionInfo) -> u32;

        /// Get the subaddress indices of a transaction as a vector (free function form).
        fn transactionInfoSubaddrIndices(tx_info: &TransactionInfo) -> UniquePtr<CxxVector<u32>>;

        /// Get subaddress indices for a given account with balance.
        /// strict: If true, only includes confirmed and unlocked balance.
        ///         If false, pending and unconfirmed transactions are also included.
        fn walletBalancePerSubaddrIndices(
            wallet: Pin<&mut Wallet>,
            account_index: u32,
            strict: bool,
        ) -> UniquePtr<CxxVector<u32>>;
        /// Get balance amounts received by subaddresses by a given account.
        /// strict: If true, only includes confirmed and unlocked balance.
        ///         If false, pending and unconfirmed transactions are also included.
        fn walletBalancePerSubaddrAmounts(
            wallet: Pin<&mut Wallet>,
            account_index: u32,
            strict: bool,
        ) -> UniquePtr<CxxVector<u64>>;
        /// Get non-strict or strict unlocked balance per subaddress for a given account (indices).
        fn walletUnlockedBalancePerSubaddrIndices(
            wallet: Pin<&mut Wallet>,
            account_index: u32,
            strict: bool,
        ) -> UniquePtr<CxxVector<u32>>;
        /// Get non-strict or strict unlocked balance per subaddress for a given account (amounts).
        fn walletUnlockedBalancePerSubaddrAmounts(
            wallet: Pin<&mut Wallet>,
            account_index: u32,
            strict: bool,
        ) -> UniquePtr<CxxVector<u64>>;
        /// Sign a message with the wallet's private key.
        fn signMessage(
            wallet: Pin<&mut Wallet>,
            message: &CxxString,
            address: &CxxString,
            sign_with_view_key: bool,
        ) -> Result<UniquePtr<CxxString>>;

        /// Get the number of subaddresses for a given account index.
        fn numSubaddresses(wallet: &Wallet, account_index: u32) -> usize;

        /// Get the label for a given subaddress.
        fn getSubaddressLabel(
            wallet: &Wallet,
            account_index: u32,
            address_index: u32,
        ) -> Result<UniquePtr<CxxString>>;

        /// Create a new subaddress for the given account with an optional label.
        fn addSubaddress(
            self: Pin<&mut Wallet>,
            account_index: u32,
            label: &CxxString,
        ) -> Result<()>;

        /// Set a label for a specific subaddress.
        fn setSubaddressLabel(
            self: Pin<&mut Wallet>,
            account_index: u32,
            address_index: u32,
            label: &CxxString,
        ) -> Result<()>;

        /**
         * Get a reserve proof that proves the wallet has a certain amount of Monero.
         * If `all` is true, proves the entire balance; otherwise proves at least `amount` piconero.
         */
        fn getReserveProof(
            wallet: &Wallet,
            all: bool,
            account_index: u32,
            amount: u64,
            message: &CxxString,
        ) -> Result<UniquePtr<CxxString>>;

        /**
         * Check a reserve proof against an address.
         * Returns true if the check completed without errors, false if an error occurred
         * (e.g., invalid address, address is a subaddress, or exception during verification).
         * The `good` out-parameter indicates whether the proof is actually valid.
         * `total` and `spent` are in piconero.
         */
        fn checkReserveProof(
            wallet: &Wallet,
            address: &CxxString,
            message: &CxxString,
            signature: &CxxString,
            good: &mut bool,
            total: &mut u64,
            spent: &mut u64,
        ) -> Result<bool>;
    }
}

impl From<monero_address::Network> for ffi::NetworkType {
    fn from(network: monero_address::Network) -> Self {
        match network {
            monero_address::Network::Mainnet => ffi::NetworkType::Mainnet,
            monero_address::Network::Testnet => ffi::NetworkType::Testnet,
            monero_address::Network::Stagenet => ffi::NetworkType::Stagenet,
        }
    }
}

/// We want do use the `monero-rs` type so we convert as early as possible.
impl From<ffi::NetworkType> for monero_address::Network {
    fn from(network: ffi::NetworkType) -> Self {
        match network {
            ffi::NetworkType::Mainnet => monero_address::Network::Mainnet,
            ffi::NetworkType::Testnet => monero_address::Network::Testnet,
            ffi::NetworkType::Stagenet => monero_address::Network::Stagenet,
            // We have to include this path due to the way C++ translates the enum.
            // The enum only has these 3 values.
            _ => unreachable!(
                "There should be no other network type besides Mainnet, Testnet, and Stagenet"
            ),
        }
    }
}

/// This is a bridge that enables us to capture c++ log messages and forward them
/// to tracing.
///
/// We do this by installing a custom callback to the easylogging++ logging system
/// that forwards all log messages to our rust callback function.
#[cxx::bridge(namespace = "monero_rust_log")]
pub mod log {
    extern "Rust" {
        fn forward_cpp_log(
            span_name: &CxxString,
            level: u8,
            file: &CxxString,
            line: u32,
            func: &CxxString,
            msg: &CxxString,
        );
    }

    unsafe extern "C++" {
        include!("easylogging++.h");
        include!("bridge.h");

        fn install_log_callback(span_name: &CxxString) -> Result<()>;
        fn uninstall_log_callback() -> Result<()>;
    }
}

/// Wallet listener bridge using cxx's virtual table approach
#[cxx::bridge(namespace = "wallet_listener")]
pub mod wallet_listener {
    extern "Rust" {
        // Opaque Rust type owned by C++
        type WalletListenerBox;

        // Callback methods invoked from C++
        fn money_spent(listener: &mut WalletListenerBox, txid: &CxxString, amount: u64);
        fn money_received(listener: &mut WalletListenerBox, txid: &CxxString, amount: u64);
        fn unconfirmed_money_received(
            listener: &mut WalletListenerBox,
            txid: &CxxString,
            amount: u64,
        );
        fn new_block(listener: &mut WalletListenerBox, height: u64);
        fn updated(listener: &mut WalletListenerBox);
        fn refreshed(listener: &mut WalletListenerBox);
        fn on_reorg(
            listener: &mut WalletListenerBox,
            height: u64,
            blocks_detached: u64,
            transfers_detached: usize,
        );
        fn pool_tx_removed(listener: &mut WalletListenerBox, txid: &CxxString);
    }

    unsafe extern "C++" {
        include!("wallet/api/wallet2_api.h");
        include!("bridge.h");

        // The C++ WalletListener type lives in the Monero namespace.
        #[namespace = "Monero"]
        #[rust_name = "MoneroWalletListener"]
        type WalletListener;

        // Functions implemented in bridge.h that create / destroy the adapter.
        #[namespace = "wallet_listener"]
        fn create_rust_listener_adapter(
            listener: Box<WalletListenerBox>,
        ) -> *mut MoneroWalletListener;
        #[namespace = "wallet_listener"]
        unsafe fn destroy_rust_listener_adapter(ptr: *mut MoneroWalletListener);
    }
}

// Callback functions called from C++ - these bridge the C++ callbacks to Rust trait methods.
// Each one first calls `enter_cpp_callback`, see `CANNOT_JOIN_WALLET_THREAD`.
pub fn money_spent(listener: &mut WalletListenerBox, txid: &CxxString, amount: u64) {
    crate::enter_cpp_callback();
    listener.on_money_spent(&txid.to_string(), amount);
}

pub fn money_received(listener: &mut WalletListenerBox, txid: &CxxString, amount: u64) {
    crate::enter_cpp_callback();
    listener.on_money_received(&txid.to_string(), amount);
}

pub fn unconfirmed_money_received(listener: &mut WalletListenerBox, txid: &CxxString, amount: u64) {
    crate::enter_cpp_callback();
    listener.on_unconfirmed_money_received(&txid.to_string(), amount);
}

pub fn new_block(listener: &mut WalletListenerBox, height: u64) {
    crate::enter_cpp_callback();
    listener.on_new_block(height);
}

pub fn updated(listener: &mut WalletListenerBox) {
    crate::enter_cpp_callback();
    listener.on_updated();
}

pub fn refreshed(listener: &mut WalletListenerBox) {
    crate::enter_cpp_callback();
    listener.on_refreshed();
}

pub fn on_reorg(
    listener: &mut WalletListenerBox,
    height: u64,
    blocks_detached: u64,
    transfers_detached: usize,
) {
    crate::enter_cpp_callback();
    listener.on_reorg(height, blocks_detached, transfers_detached);
}

pub fn pool_tx_removed(listener: &mut WalletListenerBox, txid: &CxxString) {
    crate::enter_cpp_callback();
    listener.on_pool_tx_removed(&txid.to_string());
}

/// Trait for wallet event listeners - allows custom callback implementations
pub trait WalletEventListener: Send + Sync {
    fn on_money_spent(&self, txid: &str, amount: u64);
    fn on_money_received(&self, txid: &str, amount: u64);
    fn on_unconfirmed_money_received(&self, txid: &str, amount: u64);
    fn on_new_block(&self, height: u64);
    fn on_updated(&self);
    fn on_refreshed(&self);
    fn on_reorg(&self, height: u64, blocks_detached: u64, transfers_detached: usize);
    fn on_pool_tx_removed(&self, txid: &str);
}

/// A wrapper around Box<dyn WalletEventListener> because CXX doesn't support trait objects (yet).
pub struct WalletListenerBox {
    inner: Box<dyn WalletEventListener>,
}

impl WalletListenerBox {
    /// Create a new wrapper around any WalletEventListener implementation
    pub fn new(listener: Box<dyn WalletEventListener>) -> Self {
        WalletListenerBox { inner: listener }
    }

    /// Create a new boxed wrapper around any WalletEventListener implementation
    pub fn new_boxed(listener: Box<dyn WalletEventListener>) -> Box<Self> {
        Box::new(Self::new(listener))
    }
}

impl WalletEventListener for WalletListenerBox {
    fn on_money_spent(&self, txid: &str, amount: u64) {
        self.inner.on_money_spent(txid, amount);
    }

    fn on_money_received(&self, txid: &str, amount: u64) {
        self.inner.on_money_received(txid, amount);
    }

    fn on_unconfirmed_money_received(&self, txid: &str, amount: u64) {
        self.inner.on_unconfirmed_money_received(txid, amount);
    }

    fn on_new_block(&self, height: u64) {
        self.inner.on_new_block(height);
    }

    fn on_updated(&self) {
        self.inner.on_updated();
    }

    fn on_refreshed(&self) {
        self.inner.on_refreshed();
    }

    fn on_reorg(&self, height: u64, blocks_detached: u64, transfers_detached: usize) {
        self.inner
            .on_reorg(height, blocks_detached, transfers_detached);
    }

    fn on_pool_tx_removed(&self, txid: &str) {
        self.inner.on_pool_tx_removed(txid);
    }
}

/// Listener implementation that logs all wallet events using tracing with filename context.
pub struct TraceListener {
    /// The wallet filename for logging context
    pub filename: String,
}

impl TraceListener {
    /// Creates a new TraceListener with a filename for logging context.
    pub fn new(filename: String) -> Self {
        TraceListener { filename }
    }
}

impl WalletEventListener for TraceListener {
    fn on_money_spent(&self, txid: &str, amount: u64) {
        tracing::info!(
            wallet = self.filename,
            "Money spent: {} XMR in transaction {}",
            amount as f64 / 1e12,
            txid
        );
    }

    fn on_money_received(&self, txid: &str, amount: u64) {
        tracing::info!(
            wallet = self.filename,
            "Money received: {} XMR in transaction {}",
            amount as f64 / 1e12,
            txid
        );
    }

    fn on_unconfirmed_money_received(&self, txid: &str, amount: u64) {
        tracing::info!(
            wallet = self.filename,
            "Unconfirmed money received: {} XMR in transaction {}",
            amount as f64 / 1e12,
            txid
        );
    }

    fn on_new_block(&self, _height: u64) {}

    fn on_updated(&self) {}

    fn on_refreshed(&self) {}

    fn on_reorg(&self, height: u64, blocks_detached: u64, transfers_detached: usize) {
        tracing::warn!(
            wallet = self.filename,
            "Blockchain reorganization at height {}: {} blocks detached, {} transfers detached",
            height,
            blocks_detached,
            transfers_detached
        );
    }

    fn on_pool_tx_removed(&self, _txid: &str) {}
}

/// This is the actual rust function that forwards the c++ log messages to tracing.
/// It is called every time C++ issues a log message.
///
/// It just calls e.g. `tracing` with the appropriate log level and message.
fn forward_cpp_log(
    span_name: &CxxString,
    level: u8,
    file: &CxxString,
    _line: u32,
    func: &CxxString,
    msg: &CxxString,
) {
    // See `CANNOT_JOIN_WALLET_THREAD`.
    crate::enter_cpp_callback();

    if std::thread::panicking() {
        return;
    }

    let msg = msg.to_string();
    let span_name = span_name.to_string();
    let file = file.to_string();
    let func = func.to_string();

    // Sometimes C++ still issues log messages after the rust side is i.e. panicking (especially in tests).
    // We have to ignore those because tracing is no longer functional.
    // TODO: Is this a performance issue?

    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let result = std::panic::catch_unwind(|| tracing::span!(Level::TRACE, "probe"));
    // Restore the original hook irrespective of whether the probe panicked.
    std::panic::set_hook(default_hook);

    if result.is_err() {
        eprintln!("Tracing is no longer functional, skipping log: {msg}");
        return;
    }

    // Ensure that any panic happening during logging is caught so it does **not**
    // unwind across the FFI boundary (which would otherwise lead to an abort).
    // This typically happens when `tracing` accesses thread-local storage after
    // it has already been torn down at thread shutdown.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // We can't log while already panicking – ignore logs in that case.
        if std::thread::panicking() {
            return;
        }

        let _file_str = file.to_string();
        let msg_str = msg.to_string();
        let func_str = func.to_string();

        // We don't want to log the performance timer.
        if func_str.starts_with("tools::LoggingPerformanceTimer")
            || func_str.starts_with("void tools::detail::print_source_entry(")
            || func_str.starts_with("bool cryptonote::construct_tx_with_tx_key(")
            || func_str.starts_with("void tools::wallet2::get_outs(")
            || msg_str.starts_with("Processed block: <")
            || msg_str.starts_with("Found new pool tx: <")
            || msg_str.starts_with("Block is already in blockchain: ")
            || msg_str.starts_with("Skipped block by height: ")
            || msg_str.starts_with("READ ENDS: Success")
            || msg_str.starts_with("http_stream_filter::parse_cached_header(*)")
        {
            return;
        }

        match level {
            0 => {
                tracing::trace!(target: "monero_cpp", wallet=%span_name, function=func_str, "{}", msg_str)
            }
            1 => {
                tracing::debug!(target: "monero_cpp", wallet=%span_name, function=func_str, "{}", msg_str)
            }
            2 => {
                tracing::info!(target: "monero_cpp", wallet=%span_name, function=func_str, "{}", msg_str)
            }
            3 => {
                tracing::warn!(target: "monero_cpp", wallet=%span_name, function=func_str, "{}", msg_str)
            }
            4 => {
                tracing::error!(target: "monero_cpp", wallet=%span_name, function=func_str, "{}", msg_str)
            }
            _ => {
                tracing::info!(target: "monero_cpp", wallet=%span_name, function=func_str, "{}", msg_str)
            }
        };
    }));
}
