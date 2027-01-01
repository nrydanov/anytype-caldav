//! CLI adapter: environment, config, listener and lifetime belong here.

use anyhow::{Context, Result, ensure};
use caldav_gateway::{Gateway, GatewayConfig, discover};
use serde::Deserialize;
use std::{sync::Arc, time::Duration};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    listen: std::net::SocketAddr,
    poll_seconds: u64,
    #[serde(default)]
    use_upstream_auth: bool,
    #[serde(flatten)]
    gateway: GatewayConfig,
}

fn secret(name: &str) -> Result<String> {
    std::env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .with_context(|| format!("missing secret {name}"))
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .context("usage: caldav-gateway CONFIG.toml [check | discover ENTRY_URL]")?;
    let action = args.next();
    if action.as_deref() == Some("discover") {
        let entry = args
            .next()
            .context("discover requires DAV entry URL")?
            .parse()?;
        ensure!(args.next().is_none(), "unknown argument");
        let c: FileConfig = toml::from_str(&std::fs::read_to_string(path)?)?;
        for url in discover(
            entry,
            &c.gateway.upstream_user,
            &secret("CALDAV_UPSTREAM_PASSWORD")?,
        )
        .await?
        {
            println!("{url}")
        }
        return Ok(());
    }
    ensure!(
        action.as_deref().is_none_or(|a| a == "check") && args.next().is_none(),
        "unknown argument"
    );
    let c: FileConfig = toml::from_str(&std::fs::read_to_string(path)?)?;
    let upstream_password = secret("CALDAV_UPSTREAM_PASSWORD")?;
    if action.is_some() {
        let (resources, reminders) = c.gateway.check(upstream_password).await?;
        println!("resources={resources}, reminders_in_window={reminders}");
        return Ok(());
    }
    ensure!(
        c.listen.ip().is_loopback() && (10..=3600).contains(&c.poll_seconds),
        "listen on loopback; poll interval must be 10..3600 seconds"
    );
    let gateway = Arc::new(Gateway::open(&c.gateway, upstream_password)?);
    let router = if c.use_upstream_auth {
        gateway.upstream_auth_router()
    } else {
        gateway.router(&secret("CALDAV_GATEWAY_PASSWORD")?)?
    };
    let listener = tokio::net::TcpListener::bind(c.listen).await?;
    tokio::select! {
        result = gateway.run(Duration::from_secs(c.poll_seconds)) => result,
        result = axum::serve(listener, router).into_future() => Ok(result?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_keeps_the_original_flat_toml() {
        let example = include_str!("../config.example.toml");
        let c: FileConfig = toml::from_str(example).unwrap();
        assert!(!c.gateway.enable_push);
        assert_eq!(c.poll_seconds, 60);
        assert!(toml::from_str::<FileConfig>(&format!("{example}\nunknown_key=1")).is_err());
    }
}
