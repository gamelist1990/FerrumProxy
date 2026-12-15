//! Reserve the configured TCP sockets at startup, without a check/rebind race.
use std::io::ErrorKind;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::net::TcpListener;
use tokio::time::{sleep, timeout};
use tracing::warn;

use crate::config::{ListenerRule, Protocol};

// Five attempts over 1.5 s; cap wall time as a hostname may require DNS.
const BACKOFF_MS: &[u64] = &[100, 200, 400, 800];
const BIND_TIMEOUT: Duration = Duration::from_secs(5);

async fn bind_with_retry(bind: &str, delays: &[u64]) -> Result<TcpListener> {
    let mut attempts = 0;
    loop {
        attempts += 1;
        match TcpListener::bind(bind).await {
            Ok(listener) => return Ok(listener),
            Err(err) => {
                let transient = matches!(
                    err.kind(),
                    ErrorKind::AddrInUse | ErrorKind::AddrNotAvailable
                );
                if let Some(ms) = delays.get(attempts - 1).filter(|_| transient) {
                    warn!(
                        "TCP bind {bind} failed on attempt {attempts}: {err}; retrying in {ms} ms"
                    );
                    sleep(Duration::from_millis(*ms)).await;
                } else {
                    return Err(err).with_context(|| {
                        format!("failed to bind TCP listener {bind} after {attempts} attempt(s)")
                    });
                }
            }
        }
    }
}

pub async fn prepare(rules: &[ListenerRule]) -> Result<Vec<Option<TcpListener>>> {
    let mut listeners = Vec::with_capacity(rules.len());
    for rule in rules {
        let socket = if let Some(port) = rule.tcp.filter(|_| rule.has_targets_for(Protocol::Tcp)) {
            let bind = format!("{}:{port}", rule.bind);
            let listener = timeout(BIND_TIMEOUT, bind_with_retry(&bind, BACKOFF_MS))
                .await
                .with_context(|| format!("timed out binding TCP listener {bind}"))??;
            Some(listener)
        } else {
            None
        };
        listeners.push(socket);
    }
    Ok(listeners)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn retakes_a_port_when_the_previous_process_releases_it() -> Result<()> {
        let busy = TcpListener::bind("127.0.0.1:0").await?;
        let addr = busy.local_addr()?;
        let bind = addr.to_string();
        let (listener, ()) = tokio::join!(bind_with_retry(&bind, &[10, 20]), async { drop(busy) });
        assert_eq!(listener?.local_addr()?, addr);
        Ok(())
    }

    #[tokio::test]
    async fn permanent_conflict_exhausts_the_retry_budget() -> Result<()> {
        let busy = TcpListener::bind("127.0.0.1:0").await?;
        let bind = busy.local_addr()?.to_string();
        let err = bind_with_retry(&bind, &[1, 1]).await.unwrap_err();
        assert!(err.to_string().contains("after 3 attempt(s)"));
        assert!(err.to_string().contains(&bind));
        Ok(())
    }

    #[tokio::test]
    async fn only_reserves_routable_tcp_and_preserves_rule_order() -> Result<()> {
        let rules: Vec<ListenerRule> = serde_yaml::from_str(
            r#"
- {bind: 127.0.0.1, udp: 0, target: {host: 127.0.0.1, udp: 99}}
- {bind: 127.0.0.1, tcp: 0, target: {host: 127.0.0.1, tcp: 99}}
- {bind: 127.0.0.1, tcp: 0}
- {bind: 127.0.0.1, tcp: 0, httpMappings: [{path: /, target: {host: 127.0.0.1, tcp: 99}}]}
"#,
        )?;
        let sockets = prepare(&rules).await?;
        assert_eq!(
            sockets.iter().map(Option::is_some).collect::<Vec<_>>(),
            [false, true, false, true]
        );
        Ok(())
    }
}
