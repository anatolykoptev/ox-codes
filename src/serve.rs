use std::net::SocketAddr;
use tracing::info;

pub async fn run(port: u16) -> anyhow::Result<()> {
    let state = ox_server::AppState {
        scope_cache: ox_core::ScopeCache::new(),
        dataflow_cache: ox_server::DataflowCache::new(),
    };
    let app = ox_server::router(state);
    #[cfg(not(unix))]
    if std::env::var_os("OX_CODES_SOCKET").is_some() {
        anyhow::bail!("OX_CODES_SOCKET requires Unix");
    }
    #[cfg(unix)]
    if let Some(path) = std::env::var_os("OX_CODES_SOCKET") {
        let listener = tokio::net::UnixListener::bind(path)?;
        axum::serve(listener, app).await?;
        return Ok(());
    }
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    info!("ox-codes listening on {addr}");
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

#[cfg(all(test, unix))]
#[test]
fn occupied_socket_fails_without_tcp_fallback() {
    // Set the socket only in a fresh process so sibling tests cannot observe it.
    if std::env::var_os("OX_CODES_SOCKET_TEST_CHILD").is_some() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let err = rt
            .block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(3), run(0))
                    .await
                    .unwrap()
            })
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::AddrInUse
        );
        return;
    }
    let path = std::env::temp_dir().join(format!("ox-codes-{}.sock", std::process::id()));
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "serve::occupied_socket_fails_without_tcp_fallback",
        ])
        .env("OX_CODES_SOCKET_TEST_CHILD", "1")
        .env("OX_CODES_SOCKET", &path)
        .status();
    drop(listener);
    std::fs::remove_file(path).unwrap();
    assert!(status.unwrap().success());
}
