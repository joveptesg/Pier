pub mod auth;
pub mod cleanup;
pub mod compose;
pub mod compose_service;
pub mod containers;
pub mod deploy_reconcile;
pub mod events;
pub mod image_gc;
pub mod images;
pub mod logs;
pub mod pgdata_migration;
pub mod port_sync;
pub mod pull;
pub mod recreate;
pub mod version_check;

pub use compose_service::{
    deploy_service_stack, deploy_service_stack_no_cache, deploy_service_stack_with_progress,
};

/// Wait until the Docker daemon answers, asking it every `every`.
pub async fn wait_ready(docker: &bollard::Docker, every: std::time::Duration) {
    while docker.ping().await.is_err() {
        tokio::time::sleep(every).await;
    }
}

/// A `docker` CLI command pre-pointed at the daemon Pier actually manages.
///
/// bollard honours `PIER_DOCKER_HOST`, but a bare `Command::new("docker")`
/// inherits the daemon from the process environment instead. On a host
/// configured against a remote daemon that split meant every prune ran on the
/// local one — cleaning a machine nothing was deployed to while the real host
/// kept filling up.
pub fn docker_cmd(state: &crate::state::SharedState) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("docker");
    if let Some(host) = &state.config.docker_host {
        cmd.env("DOCKER_HOST", host);
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Pier may start before Docker; what needs Docker waits for it.
    #[tokio::test]
    async fn wait_ready_returns_once_docker_answers() {
        // A free port with nothing behind it yet.
        let addr = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            l.local_addr().expect("addr")
        };
        let docker = bollard::Docker::connect_with_http(
            &format!("http://{addr}"),
            5,
            version_check::PINNED_API_VERSION,
        )
        .expect("client");
        let waiting =
            tokio::spawn(async move { wait_ready(&docker, Duration::from_millis(50)).await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!waiting.is_finished(), "Docker is not there yet");

        let l = tokio::net::TcpListener::bind(addr).await.expect("bind");
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let _ = s.read(&mut [0; 1024]).await;
                let _ = s
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK",
                    )
                    .await;
            }
        });
        tokio::time::timeout(Duration::from_secs(10), waiting)
            .await
            .expect("returns once Docker answers")
            .expect("no panic");
    }
}
