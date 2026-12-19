use std::ops::Div;

use futures::{
    StreamExt,
    channel::mpsc::{Sender, channel},
};
use hopr_api::{
    OffchainPublicKey,
    graph::NetworkGraphError,
    types::internal::routing::{DestinationRouting, PathId},
};
use hopr_utils::runtime::prelude::timeout_fut;
use tracing::{debug, warn};

use crate::errors::{ProbeError, Result};

/// Heartbeat send ping TX type
pub type HeartbeatSendPingTx = crossfire::MAsyncTx<crossfire::mpsc::Array<ManualProbeRequest>>;

/// A manually/explicitly triggered probe request, injected into the probe pipeline
/// unpaced -- it joins the emission stream after the rate-limiting gate, the same way
/// a manual neighbor ping always has, so it is never delayed or dropped by the pacing dial.
#[derive(Debug, Clone)]
pub enum ManualProbeRequest {
    /// Direct 0-hop reachability check of an immediate neighbor.
    Neighbor(OffchainPublicKey, PingQueryReplier),
    /// A targeted loopback round-trip over a caller-supplied path. Carries no reply
    /// notifier: the result is credited into the channel graph the same way any other
    /// loopback probe's result is (via the Tag-keyed `active_path_probes` cache), not
    /// synchronously returned to the caller.
    Loopback(DestinationRouting, PathId),
}

/// Configuration for the `Ping` mechanism
#[derive(Debug, Clone, PartialEq, Eq, smart_default::SmartDefault)]
pub struct PingConfig {
    /// The timeout duration for an indiviual ping
    #[default(std::time::Duration::from_secs(30))]
    pub timeout: std::time::Duration,
}

/// Ping query result type holding data about the ping duration and the string
/// containg an optional version information of the pinged peer, if provided.
pub type PingQueryResult = std::result::Result<std::time::Duration, ()>;

/// Helper object allowing to send a ping query as a wrapped channel combination
/// that can be filled up on the transport part and awaited locally by the `Pinger`.
#[derive(Debug, Clone)]
pub struct PingQueryReplier {
    /// Back channel for notifications, is [`Clone`] to allow caching
    notifier: Sender<PingQueryResult>,
}

impl PingQueryReplier {
    pub fn new(notifier: Sender<PingQueryResult>) -> Self {
        Self { notifier }
    }

    /// Mechanism to finalize the ping operation by providing a `ControlMessage` received by the
    /// transport layer.
    ///
    /// The resulting timing information about the RTT is halved to provide a unidirectional latency.
    pub fn notify(mut self, result: PingQueryResult) {
        let result = result.map(|rtt| rtt.div(2u32));

        if self.notifier.try_send(result).is_err() {
            warn!("Failed to notify the ping query result due to upper layer ping timeout");
        }
    }
}

/// Implementation of the ping mechanism
#[derive(Debug, Clone)]
pub struct Pinger {
    config: PingConfig,
    send_ping: HeartbeatSendPingTx,
}

impl Pinger {
    pub fn new(config: PingConfig, send_ping: HeartbeatSendPingTx) -> Self {
        Self { config, send_ping }
    }

    /// Performs a ping to a single peer.
    #[tracing::instrument(level = "info", skip(self))]
    pub async fn ping(&self, peer: &OffchainPublicKey) -> Result<std::time::Duration> {
        let (tx, mut rx) = channel::<PingQueryResult>(1);
        let replier = PingQueryReplier::new(tx);

        if let Err(error) = self.send_ping.try_send(ManualProbeRequest::Neighbor(*peer, replier)) {
            warn!(%peer, %error, "Failed to initiate a ping request");
        }

        match timeout_fut(self.config.timeout, rx.next()).await {
            Ok(Some(Ok(latency))) => {
                debug!(?latency, %peer, "Ping succeeded",);
                Ok(latency)
            }
            Ok(Some(Err(_))) => {
                debug!(%peer, "Ping failed internally",);
                Err(ProbeError::PingerError(format!("could not successfully ping: {peer}")))
            }
            Ok(None) => {
                debug!(%peer, "Ping canceled");
                Err(ProbeError::PingerError("canceled".into()))
            }
            Err(_) => {
                debug!(%peer, "ping failed due to timeout");
                Err(ProbeError::TrafficError(NetworkGraphError::ProbeNeighborTimeout(
                    Box::new(*peer),
                )))
            }
        }
    }

    /// Triggers a targeted loopback round-trip over `routing` immediately, bypassing the probe
    /// pacing dial -- the same way a manual neighbor ping always has. Fire-and-forget: a probe
    /// result (success or failure) is credited into the channel graph through the normal
    /// loopback-probe path, not returned to the caller (see [`ManualProbeRequest::Loopback`]).
    ///
    /// Returns `true` once the request is handed to the probe pipeline, `false` if it could not
    /// be enqueued (e.g. the channel is full or closed) -- the caller did not just fire a probe
    /// that will eventually confirm or time out, so a caller that paces further injections on a
    /// successful hand-off (e.g. a rate limit) must not advance on a `false` return.
    ///
    /// `routing` must actually be a self-routed loop and `path_id` must name the same path --
    /// this method does not validate either, and there is no single constructor for both.
    /// [`TaggedDestinationRouting::loopback`](crate::types::TaggedDestinationRouting::loopback)
    /// builds only the routing half, returning a
    /// [`TaggedDestinationRouting`](crate::types::TaggedDestinationRouting) (`destination` set to
    /// this node's own identity, `forward_options` a
    /// [`RoutingOptions::IntermediatePath`](hopr_api::types::internal::routing::RoutingOptions::IntermediatePath)
    /// over the chosen path) that converts to [`DestinationRouting::Forward`] via its `From`
    /// impl; the caller derives `path_id` separately from that same path.
    #[must_use = "a false return means the probe was never enqueued; a caller pacing further injections on success \
                  must check it"]
    #[tracing::instrument(level = "info", skip(self, routing))]
    pub fn loopback(&self, routing: DestinationRouting, path_id: PathId) -> bool {
        match self.send_ping.try_send(ManualProbeRequest::Loopback(routing, path_id)) {
            Ok(()) => true,
            Err(error) => {
                warn!(%error, "Failed to initiate a manual loopback probe");
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use anyhow::anyhow;
    use hex_literal::hex;

    use super::*;
    use crate::ping::Pinger;

    const SECRET_0: [u8; 32] = hex!("60741b83b99e36aa0c1331578156e16b8e21166d01834abb6c64b103f885734d");

    #[tokio::test]
    async fn ping_query_replier_should_yield_a_failed_probe() -> anyhow::Result<()> {
        let (tx, mut rx) = futures::channel::mpsc::channel::<PingQueryResult>(256);

        let replier = PingQueryReplier::new(tx);

        replier.notify(Err(()));

        assert!(rx.next().await.is_some_and(|r| r.is_err()));

        Ok(())
    }

    #[tokio::test]
    async fn ping_query_replier_should_yield_a_successful_probe_as_unidirectional_latency() -> anyhow::Result<()> {
        const RTT: Duration = Duration::from_millis(100);

        let (tx, mut rx) = futures::channel::mpsc::channel::<PingQueryResult>(256);

        let replier = PingQueryReplier::new(tx);

        replier.notify(Ok(RTT));

        let result = rx.next().await.ok_or(anyhow!("should contain a value"))?;

        assert!(result.is_ok());
        let result = result.map_err(|_| anyhow!("should succeed"))?;
        assert_eq!(result, RTT.div(2));

        Ok(())
    }

    #[tokio::test]
    async fn pinger_should_return_an_error_if_the_latency_is_longer_than_the_configure_timeout() -> anyhow::Result<()> {
        let (tx, rx) = crossfire::mpsc::bounded_async::<ManualProbeRequest>(256);

        let delay = Duration::from_millis(10);
        let delaying_channel = tokio::task::spawn(async move {
            let mut rx_stream = rx.into_stream();
            while let Some(request) = rx_stream.next().await {
                match request {
                    ManualProbeRequest::Neighbor(_peer, replier) => {
                        tokio::time::sleep(delay).await;

                        replier.notify(Ok(delay));
                    }
                    // This helper only exercises `Pinger::ping`, which never sends a `Loopback`
                    // request; exhaustive on purpose so a future variant (or a test that starts
                    // sending `Loopback` through here) doesn't silently do nothing.
                    ManualProbeRequest::Loopback(..) => {}
                }
            }
        });

        let pinger = Pinger::new(
            PingConfig {
                timeout: Duration::from_millis(0),
            },
            tx,
        );
        assert!(pinger.ping(&OffchainPublicKey::from_privkey(&SECRET_0)?).await.is_err());

        delaying_channel.abort();

        Ok(())
    }

    #[tokio::test]
    async fn pinger_loopback_should_send_a_manual_loopback_request() -> anyhow::Result<()> {
        let (tx, rx) = crossfire::mpsc::bounded_async::<ManualProbeRequest>(1);
        let pinger = Pinger::new(PingConfig::default(), tx);

        let peer = OffchainPublicKey::from_privkey(&SECRET_0)?;
        let routing = DestinationRouting::Forward {
            destination: Box::new(peer.into()),
            pseudonym: Some(hopr_api::types::crypto_random::Randomizable::random()),
            forward_options: hopr_api::types::internal::routing::RoutingOptions::Hops(
                1.try_into().expect("1 is a valid u8"),
            ),
            return_options: None,
        };
        let path_id: PathId = [1, 2, 3, 4, 5];

        assert!(pinger.loopback(routing, path_id));

        let request = tokio::time::timeout(Duration::from_millis(100), rx.into_stream().next())
            .await?
            .ok_or_else(|| anyhow!("no request sent"))?;

        match request {
            ManualProbeRequest::Loopback(_, received_path_id) => assert_eq!(received_path_id, path_id),
            ManualProbeRequest::Neighbor(..) => anyhow::bail!("expected a Loopback request"),
        }

        Ok(())
    }
}
