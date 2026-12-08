use std::collections::HashMap;

use mdns_sd::{ServiceDaemon, ServiceEvent};
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use ts_rs::TS;

use crate::utils::{is_not_self_ip, parse_mdns_endpoint_info, KnownNames};
use crate::DeviceType;

#[derive(Debug, Clone, Default, Deserialize, Serialize, TS)]
#[ts(export)]
pub struct EndpointInfo {
    pub fullname: String,
    pub id: String,
    pub name: Option<String>,
    pub ip: Option<String>,
    pub port: Option<String>,
    pub rtype: Option<DeviceType>,
    pub present: Option<bool>,
}

pub struct MDnsDiscovery {
    daemon: ServiceDaemon,
    sender: broadcast::Sender<EndpointInfo>,
}

impl MDnsDiscovery {
    pub fn new(sender: broadcast::Sender<EndpointInfo>) -> Result<Self, anyhow::Error> {
        let daemon = ServiceDaemon::new()?;

        Ok(Self { daemon, sender })
    }

    pub async fn run(self, ctk: CancellationToken) -> Result<(), anyhow::Error> {
        info!("MDnsDiscovery: service starting");

        let service_type = "_FC9F5ED42C8A._tcp.local.";
        let receiver = self.daemon.browse(service_type)?;

        // Map with fullname as key and EndpointInfo as value
        let mut cache: HashMap<String, EndpointInfo> = HashMap::new();
        // Real display names seen so far, keyed by ip:port, saved to disk so
        // the next session shows them right away.
        let names_path = KnownNames::default_path();
        let mut names = match &names_path {
            Some(path) => KnownNames::load_from(path),
            None => KnownNames::default(),
        };

        loop {
            tokio::select! {
                _ = ctk.cancelled() => {
                    info!("MDnsDiscovery: tracker cancelled, breaking");
                    break;
                }
                r = receiver.recv_async() => {
                    match r {
                        Ok(event) => {
                            match event {
                                ServiceEvent::ServiceResolved(info) => {
                                    let port = info.get_port();

                                    let ip_hash = info.get_addresses_v4();
                                    if ip_hash.is_empty() {
                                        continue;
                                    }

                                    let ip = match ip_hash.iter().next() {
                                        Some(i) => i,
                                        None => continue,
                                    };

                                    // Check that the IP is not a "self IP"
                                    if !is_not_self_ip(ip) {
                                        continue;
                                    }

                                    // Decode the "n" text properties
                                    let n = match info.get_property("n") {
                                        Some(_n) => _n,
                                        None => continue,
                                    };

                                    // Parse the endpoint info
                                    let (dt, dn) = match parse_mdns_endpoint_info(n.val_str()) {
                                        Ok(r) => r,
                                        Err(_) => continue
                                    };

                                    let ip_port = format!("{ip}:{port}");
                                    // Compact n= records carry no display name: reuse the
                                    // name seen earlier for this endpoint, or fall back to
                                    // the mDNS hostname so the device is still listed.
                                    let dn = names.resolve(&ip_port, dn, info.get_hostname());
                                    if names.is_dirty() {
                                        if let Some(path) = &names_path {
                                            if let Err(e) = names.save_to(path) {
                                                warn!("MDnsDiscovery: couldn't save known names to {}: {e}", path.display());
                                            }
                                        }
                                    }

                                    let fullname = info.get_fullname().to_string();
                                    if TcpStream::connect(&ip_port).await.is_ok() {
                                        let ei = EndpointInfo {
                                            fullname: fullname.clone(),
                                            id: ip_port,
                                            name: Some(dn),
                                            ip: Some(ip.to_string()),
                                            port: Some(port.to_string()),
                                            rtype: Some(dt),
                                            present: Some(true),
                                        };
                                        info!("ServiceResolved: Resolved a new service: {:?}", ei);
                                        cache.insert(fullname.clone(), ei.clone());
                                        let _ = self.sender.send(ei);
                                    }
                                }
                                ServiceEvent::ServiceRemoved(_, fullname) => {
                                    trace!("ServiceRemoved: checking if should remove {}", fullname);
                                    // Only remove if it has not been seen in the last cleanup_threshold
                                    let should_remove = cache.get(&fullname).map(|ei| ei.id.clone());

                                    if let Some(id) = should_remove {
                                        info!("ServiceRemoved: Remove a previous service: {}", fullname);
                                        cache.remove(&fullname);
                                        let _ = self.sender.send(EndpointInfo {
                                            id,
                                            ..Default::default()
                                        });
                                    }
                                }
                                ServiceEvent::SearchStarted(_) | ServiceEvent::SearchStopped(_) => {}
                                _ => {}
                            }
                        },
                        Err(err) => error!("MDnsDiscovery: error: {}", err),
                    }
                }
            }
        }

        // Without this the daemon thread outlives the discovery and keeps
        // sending to a receiver nobody reads ("sending on a closed channel"
        // on every announcement, for the rest of the process).
        // Wait for the daemon to confirm: dropping the receiver right away
        // makes it log "failed to send response of shutdown".
        match self.daemon.shutdown() {
            Ok(done) => {
                let _ = done.recv_async().await;
                info!("MDnsDiscovery: daemon shut down");
            }
            Err(e) => warn!("MDnsDiscovery: daemon shutdown failed: {e}"),
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cancelled token makes `run` return (and shut its daemon down)
    /// instead of browsing forever.
    #[tokio::test]
    async fn run_returns_as_soon_as_the_token_is_cancelled() {
        let (sender, _receiver) = broadcast::channel(4);
        let discovery = MDnsDiscovery::new(sender).unwrap();
        let ctk = CancellationToken::new();
        ctk.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(5), discovery.run(ctk))
            .await
            .expect("run must return once cancelled")
            .unwrap();
    }
}
