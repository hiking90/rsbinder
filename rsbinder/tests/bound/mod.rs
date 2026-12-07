//! One bound Unix-socket server and its connector, for the test binaries that pass fds.

use std::sync::Arc;

use rsbinder::rpc::{
    FileDescriptorTransportMode as FdMode, RpcServer, RpcServerHandle, RpcSession,
};

/// Server + connector; Android binds an abstract name (`shell` can't bind in /data/local/tmp).
pub struct Bound {
    pub server: Arc<RpcServer>,
    #[cfg(not(target_os = "android"))]
    path: std::path::PathBuf,
    #[cfg(target_os = "android")]
    name: Vec<u8>,
}

impl Bound {
    /// `uniq` names the socket: a file in the temp dir, on Android an abstract name.
    pub fn new(uniq: String) -> Self {
        #[cfg(not(target_os = "android"))]
        {
            let mut path = std::env::temp_dir();
            path.push(format!("{uniq}.sock"));
            let server = RpcServer::setup_unix_server(&path).expect("bind");
            Self { server, path }
        }
        #[cfg(target_os = "android")]
        {
            let name = uniq.into_bytes();
            let server = RpcServer::setup_unix_server_abstract(&name).expect("bind abstract");
            // The android13plus client below speaks the versioned wire.
            server.set_android13plus(1);
            Self { server, name }
        }
    }

    /// Start serving; returns the handle that ends the server.
    pub fn run(&self) -> RpcServerHandle {
        self.server.run_background().expect("run_background")
    }

    /// Connect a client, negotiating `Unix` fd mode when `fd_mode`.
    pub fn connect(&self, fd_mode: bool) -> RpcSession {
        #[cfg(not(target_os = "android"))]
        {
            let client = RpcSession::setup_unix_client(&self.path).expect("connect");
            if fd_mode {
                assert_eq!(
                    client.negotiate_fd_transport(FdMode::Unix).unwrap(),
                    FdMode::Unix
                );
            }
            client
        }
        #[cfg(target_os = "android")]
        {
            use rsbinder::rpc::RpcClientConfig;
            let mut cfg = RpcClientConfig::unix_abstract(&self.name, 1);
            if fd_mode {
                cfg = cfg.fd_mode(FdMode::Unix);
            }
            RpcSession::setup_client_android13plus_with_config(cfg).expect("connect abstract")
        }
    }

    pub fn finish(self, bg: RpcServerHandle) {
        let _ = bg.stop_and_join();
        #[cfg(not(target_os = "android"))]
        let _ = std::fs::remove_file(&self.path);
    }
}
