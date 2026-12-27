use monero_address::Network;
use monero_sys::{Daemon, WalletHandle};
use tempfile::tempdir;

#[tokio::test]
async fn test_wallet_with_special_paths() {
    let tempdir = tempdir().unwrap();

    let special_paths = vec![
        "path_with_unicode_漢字",
        "müller wallet",
        "path_with_emoji_😊",
        "path with space",
        "path-with-hyphen",
        "path_with_extension.keys",
    ];

    let daemon = Daemon::try_from("https://moneronode.org:18081").unwrap();

    let futures = special_paths
        .into_iter()
        .map(|path| {
            let path = tempdir.path().join(path);
            let daemon = daemon.clone();

            tokio::spawn(async move {
                let path = path.display().to_string();
                let open_or_create = || {
                    WalletHandle::open_or_create(
                        path.clone(),
                        daemon.clone(),
                        Network::Mainnet,
                        false,
                    )
                };

                let created = open_or_create()
                    .await
                    .unwrap_or_else(|e| panic!("Failed to create wallet `{path}`: {e:#}"));
                let address = created.main_address().await.unwrap();
                drop(created);

                let reopened = open_or_create()
                    .await
                    .unwrap_or_else(|e| panic!("Failed to reopen wallet `{path}`: {e:#}"));

                assert_eq!(
                    reopened.main_address().await.unwrap(),
                    address,
                    "Reopening replaced the wallet `{path}`"
                );
            })
        })
        .collect::<Vec<_>>();

    futures::future::try_join_all(futures).await.unwrap();
}
