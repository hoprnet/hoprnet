//! HOPR packet processing pipeline.

mod ack_batcher;
mod builder;
mod config;

use ack_batcher::PerPeerAckBatchStream;
pub use builder::{PacketPipelineBuilder, Unset};
use bytes::Bytes;
pub use config::{AcknowledgementPipelineConfig, PacketPipelineConfig, PoolArbitrationConfig};
use futures::{SinkExt, StreamExt, future::Either};
use futures_time::future::FutureExt as TimeExt;
use hopr_api::{
    PeerId,
    node::TicketEvent,
    types::{crypto::prelude::*, internal::prelude::*},
};
use hopr_crypto_packet::{HoprPixSpec, HoprShareResolution, HoprSsaCommitmentState, HoprSurb};
use hopr_protocol_app::prelude::*;
use hopr_protocol_hopr::prelude::*;
use hopr_protocol_pix::{
    CoefficientIndex, ExitAcknowledgementShareProcessor, PixGroup, PixGroupRepr, PixParams, PixSpec, PolynomialIndex,
    ShareResolution, SsaCommitmentProof, SsaCommitmentState, SsaId, TaggedEncryptedPartialSsaShare,
};
use hopr_utils::{
    network_types::timeout::{SinkTimeoutError, TimeoutSinkExt, TimeoutStreamExt},
    runtime::AbortableList,
};
use tracing::{Instrument, instrument::WithSubscriber};

use crate::{
    PeerProtocolCounterRegistry,
    trace_context::{ContextSender, ContextSink, WithContext},
};

/// Default concurrency for the incoming acknowledgement processing pipeline when not overridden
/// via [`AcknowledgementPipelineConfig::ack_input_concurrency`].
const DEFAULT_ACK_INPUT_CONCURRENCY: usize = 10;
/// Default concurrency for the outgoing acknowledgement processing pipeline when not overridden
/// via [`AcknowledgementPipelineConfig::ack_output_concurrency`].
const DEFAULT_ACK_OUTPUT_CONCURRENCY: usize = 10;
const QUEUE_SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(50);
// Set well above the worst-case rayon queue wait so packets are never silently
// dropped due to CPU contention.  The formula (Sphinx ~21 ms/packet, up to 64
// concurrent tasks, 8-core rayon pool) gives a worst-case queue wait of
// 56 × 21 ms / 8 ≈ 147 ms — uncomfortably close to the old 150 ms ceiling.
// Under any real CPU load (container overhead, background node traffic) encoding
// regularly exceeded 150 ms, causing FuturesOrdered to emit None and silently
// drop the packet, which then caused the session sequencer on the far side to
// discard the next in-order frame after frame_timeout.
//
// 5 s gives headroom for sustained saturation while still providing a safety
// net against truly hung encoding futures.  Normal encoding (~21 ms) is
// unaffected; only pathological cases hit the ceiling.
const PACKET_DECODING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const PACKET_ENCODING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Multiplier applied to the CPU count to size each pipeline stage's ready-queue depth.
const PIPELINE_CONCURRENCY_PER_CPU: usize = 8;

/// Default per-stage pipeline concurrency (the ready-queue depth feeding the shared Rayon pool)
/// used when a [`PacketPipelineConfig`] concurrency field is unset or zero.
///
/// This is a queue depth, not a thread count, so it is derived from the CPU count
/// (`available_parallelism * PIPELINE_CONCURRENCY_PER_CPU`) and is deliberately **independent of the
/// Rayon pool size**. In production the pool is only `available_parallelism()/2`; sizing the ingress
/// decode default from the pool (`pool - 2`) collapsed it to a near-serial `1` on small hosts and
/// halved relay forwarding throughput. Keeping encode and decode balanced under a congested shared
/// pool is handled dynamically elsewhere, not by shrinking this default.
fn default_pipeline_concurrency(available_parallelism: usize) -> usize {
    available_parallelism.max(1) * PIPELINE_CONCURRENCY_PER_CPU
}

/// Metric label a replayed packet is rejected under.
///
/// Unlike `duplicate_ticket_index` this is not a ticket failure, so it gets a label of its own rather than sharing
/// `processing_error`.
///
/// A named function rather than a literal at the increment site, so the test can pin the label while the counter
/// increment itself stays behind `#[cfg(all(feature = "telemetry", not(test)))]`.
#[cfg(any(feature = "telemetry", test))]
fn replay_rejection_metric_label() -> &'static str {
    "replay"
}

#[cfg(all(feature = "telemetry", not(test)))]
lazy_static::lazy_static! {
    static ref METRIC_PACKET_COUNT:  hopr_api::types::telemetry::MultiCounter =  hopr_api::types::telemetry::MultiCounter::new(
        "hopr_packets_count",
        "Number of processed packets of different types (sent, received, forwarded)",
        &["type"]
    ).unwrap();
    static ref METRIC_PACKET_REJECTED_COUNT: hopr_api::types::telemetry::MultiCounter = hopr_api::types::telemetry::MultiCounter::new(
        "hopr_packet_rejected_count",
        "Number of incoming packets rejected due various reasons; reason=duplicate_ticket_index counts packets dropped before forwarding because their ticket index was already used on the same channel and epoch, or is too old for the replay window to be told apart from a used one (a ticket of a past epoch counts as reason=invalid_ticket); reason=replay counts packets dropped during decoding, as soon as their replay token is derived, because it had already been seen (these are not acknowledged)",
        &["reason"]
    ).unwrap();
    // Tracks how often the Rayon-backed packet decode path exceeds PACKET_DECODING_TIMEOUT.
    // A sustained non-zero rate here indicates the Rayon pool is saturated—correlate with
    // `hopr_rayon_tasks_cancelled_total` and hopr_rayon_queue_wait_seconds to diagnose whether
    // the bottleneck is queue depth, individual task duration, or both.
    static ref METRIC_PACKET_DECODE_TIMEOUTS: hopr_api::types::telemetry::SimpleCounter = hopr_api::types::telemetry::SimpleCounter::new(
        "hopr_packet_decode_timeouts_total",
        "Number of incoming packets dropped due to decode timeout (sustained rate indicates Rayon pool saturation)"
    ).unwrap();
    static ref METRIC_VALIDATION_ERRORS: hopr_api::types::telemetry::MultiCounter =  hopr_api::types::telemetry::MultiCounter::new(
        "hopr_packet_ticket_validation_errors",
        "Number of different ticket validation errors encountered during packet processing",
        &["type"]
    ).unwrap();
    static ref METRIC_RECEIVED_ACKS: hopr_api::types::telemetry::MultiCounter = hopr_api::types::telemetry::MultiCounter::new(
        "hopr_protocol_ack_received_count",
        "Number of received acknowledgements",
        &["valid"]
    ).unwrap();
    static ref METRIC_SENT_ACKS: hopr_api::types::telemetry::SimpleCounter = hopr_api::types::telemetry::SimpleCounter::new(
        "hopr_protocol_ack_sent_count",
        "Number of sent message acknowledgements"
    ).unwrap();
    static ref METRIC_SENT_ACK_BATCHES: hopr_api::types::telemetry::SimpleCounter = hopr_api::types::telemetry::SimpleCounter::new(
        "hopr_protocol_ack_batches_sent_count",
        "Number of sent acknowledgement batch packets"
    ).unwrap();
    static ref METRIC_TICKETS_COUNT: hopr_api::types::telemetry::MultiCounter = hopr_api::types::telemetry::MultiCounter::new(
        "hopr_tickets_count",
        "Number of tickets by type (winning, losing, rejected)",
        &["type"]
    ).unwrap();
    static ref METRIC_SHARE_INSERT_FAILURES: hopr_api::types::telemetry::SimpleCounter =
        hopr_api::types::telemetry::SimpleCounter::new(
            "hopr_pix_share_insert_failures",
            "Number of failed encrypted share insertions into the exit acknowledgement processor"
        ).unwrap();
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, strum::Display)]
pub enum PacketPipelineProcesses {
    #[strum(to_string = "HOPR [msg] - ingress")]
    MsgIn,
    #[strum(to_string = "HOPR [msg] - egress")]
    MsgOut,
    #[strum(to_string = "HOPR [ack] - egress")]
    AckOut,
    #[strum(to_string = "HOPR [ack] - ingress")]
    AckIn,
    #[strum(to_string = "HOPR [msg] - mixer")]
    Mixer,
}

/// Sink adapter that raises the silence judge's total for the next hop once the inner sink took the
/// packet (`start_send` follows a ready `poll_ready`). A packet the inner sink's timeout drops never
/// reaches it, so it is not counted against the peer.
struct CountOnAccept<S> {
    inner: S,
    counters: PeerProtocolCounterRegistry,
}

impl<S> futures::Sink<(OffchainPublicKey, PeerId, Bytes)> for CountOnAccept<S>
where
    S: futures::Sink<(PeerId, Bytes)> + Unpin,
{
    type Error = S::Error;

    fn poll_ready(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::pin::Pin::new(&mut self.inner).poll_ready(cx)
    }

    fn start_send(
        mut self: std::pin::Pin<&mut Self>,
        (next_hop, peer, data): (OffchainPublicKey, PeerId, Bytes),
    ) -> Result<(), Self::Error> {
        std::pin::Pin::new(&mut self.inner).start_send((peer, data))?;
        self.counters.get_or_create(&next_hop).record_message_taken();
        Ok(())
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_close(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::pin::Pin::new(&mut self.inner).poll_close(cx)
    }
}

/// Performs encoding of outgoing Application protocol packets into HOPR protocol outgoing packets.
async fn start_outgoing_packet_pipeline<AppOut, A, E, WOut, WOutErr>(
    app_outgoing: AppOut,
    encoder: std::sync::Arc<E>,
    exit_ack_proc: Option<A>,
    wire_outgoing: WOut,
    counters: PeerProtocolCounterRegistry,
    concurrency: usize,
) where
    AppOut: futures::Stream + Send + 'static,
    AppOut::Item: Into<WithContext<(ResolvedTransportRouting<HoprSurb>, ApplicationDataOut)>> + Send,
    A: ExitAcknowledgementShareProcessor<HoprPixSpec> + Clone + Send + Sync + 'static,
    E: PacketEncoder + Send + Sync + 'static,
    WOut: futures::Sink<(PeerId, Bytes), Error = SinkTimeoutError<WOutErr>> + Clone + Unpin + Send + 'static,
    WOutErr: std::error::Error,
{
    let accepted_counters = counters.clone();
    let res = app_outgoing
        // Use `map().buffered()` (FuturesOrdered) instead of `then_concurrent()` (FuturesUnordered)
        // so that encoded packets are emitted in submission order, preserving session frame sequence.
        // Out-of-order sends to QUIC were causing frame reassembler discards on the receiver side.
        .map(|message| {
            let ((routing, data), span) = message.into().into_parts();
            let encode_span = tracing::debug_span!(parent: &span, "transport.encode", peer = tracing::field::Empty);
            let span_fields = encode_span.clone();
            let span = if encode_span.is_disabled() { span } else { encode_span };
            let encoder = encoder.clone();
            let exit_ack_proc = exit_ack_proc.clone();
            let counters = counters.clone();
            async move {
                hopr_transport_session::counters::ENCODE_STAGE_ENTRIES
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                // The SURB-batch generation was captured with the return-path plan and carried on
                // `packet_info`; stamp that, not a value re-read at encode time.
                let generation = data.packet_info.and_then(|info| info.surb_generation);
                match hopr_utils::parallelize::cpu::spawn_encode_blocking(
                    move || {
                        encoder.encode_packet(
                            data.data.to_bytes(),
                            routing,
                            data.packet_info
                                .map(|data| data.signals_to_destination)
                                .unwrap_or_default(),
                            generation,
                        )
                    },
                    "packet_encode",
                )
                .timeout(futures_time::time::Duration::from(PACKET_ENCODING_TIMEOUT))
                .await
                {
                    Ok(Ok(Ok(packet))) => {
                        let Some(peer) = peer_id_mapper().map_key_to_id(&packet.next_hop) else {
                            tracing::error!(next_hop = %packet.next_hop, "dropping outgoing packet - no peer id for the next hop");
                            return None;
                        };
                        if !span_fields.is_disabled() {
                            span_fields.record("peer", packet.next_hop.to_peerid_str());
                        }
                        #[cfg(all(feature = "telemetry", not(test)))]
                        METRIC_PACKET_COUNT.increment(&["sent"]);
                        // Only the flush counter here; the judge's total is raised by `CountOnAccept`
                        // once the send queue takes the packet.
                        counters.get_or_create(&packet.next_hop).record_message_encoded();

                        // If the pipeline has an exit acknowledgement processor (i.e., on an Exit node),
                        // and the packet contains a non-empty encrypted partial SSA share (it is therefore an RP
                        // packet), add it to the exit acknowledgement processor.
                        if let Some(exit_ack_proc) = exit_ack_proc.as_ref()
                            && let Some(encrypted_pix_share) =
                                packet.encrypted_pix_share.filter(|s| !s.partial_share.is_empty())
                        // Fail-safe to skip empty shares
                        {
                            let spi = encrypted_pix_share.ssa_polynomial_id();
                            if let Err(error) = exit_ack_proc.insert_encrypted_share(
                                &packet.next_hop,
                                packet.ack_challenge,
                                encrypted_pix_share,
                            ) {
                                #[cfg(all(feature = "telemetry", not(test)))]
                                METRIC_SHARE_INSERT_FAILURES.increment();
                                tracing::error!(
                                    ack_challenge = %packet.ack_challenge,
                                    ssa_poly_id = ?spi,
                                    %error,
                                    "failed to insert encrypted share into the exit acknowledgement processor"
                                );
                            } else {
                                tracing::trace!("inserted new encrypted share into the exit acknowledgement processor");
                            }
                        }

                        tracing::trace!("protocol message out");
                        Some((packet.next_hop, peer, packet.data))
                    }
                    Ok(Ok(Err(error))) => {
                        tracing::error!(%error, "outgoing packet could not be encoded");
                        None
                    }
                    Ok(Err(error)) => {
                        tracing::error!(%error, "parallel processing of the outgoing packet failed");
                        None
                    }
                    Err(error) => {
                        tracing::error!(%error, "timeout while processing the outgoing packet");
                        hopr_utils::parallelize::cpu::ENCODE_TIMEOUT_DROPS
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        None
                    }
                }
            }
            .instrument(span)
        })
        .buffered(concurrency)
        .filter_map(futures::future::ready)
        .map(Ok)
        .forward_to_timeout(CountOnAccept {
            inner: wire_outgoing,
            counters: accepted_counters,
        })
        .in_current_span()
        .await;

    if let Err(error) = res {
        tracing::error!(
            task = "transport (protocol - msg egress)",
            %error,
            "long-running background task finished with error"
        );
    } else {
        tracing::warn!(
            task = "transport (protocol - msg egress)",
            "long-running background task finished"
        )
    }
}

/// Performs HOPR protocol decoding of incoming packets into Application protocol packets.
///
/// `wire_incoming` --> `decoder` --> `ack_outgoing` (final + forwarded)
///                             | --> `wire_outgoing` (forwarded)
///                             | --> `ack_incoming` (forwarded)
///                             | --> `app_incoming` (final)
#[allow(clippy::too_many_arguments)]
async fn start_incoming_packet_pipeline<WIn, WOut, D, T, TEvt, AckIn, AckOut, AppIn, AppInErr>(
    (wire_outgoing, wire_incoming): (WOut, WIn),
    decoder: std::sync::Arc<D>,
    ticket_proc: std::sync::Arc<T>,
    ticket_events: TEvt,
    (ack_outgoing, ack_incoming): (AckOut, AckIn),
    app_incoming: AppIn,
    counters: super::counters::PeerProtocolCounterRegistry,
    concurrency: usize,
    map_next_hop: fn(&OffchainPublicKey) -> Option<PeerId>,
) where
    WIn: futures::Stream<Item = (PeerId, Bytes)> + Send + 'static,
    WOut: futures::Sink<(PeerId, Bytes)> + Clone + Unpin + Send + 'static,
    WOut::Error: std::error::Error,
    D: PacketDecoder + Sync + Send + 'static,
    T: UnacknowledgedTicketProcessor + Send + 'static,
    TEvt: futures::Sink<TicketEvent> + Clone + Unpin + Send + 'static,
    TEvt::Error: std::error::Error,
    AckIn: futures::Sink<(OffchainPublicKey, Vec<Acknowledgement>)> + Send + Unpin + Clone + 'static,
    AckIn::Error: std::error::Error,
    AckOut: futures::Sink<(OffchainPublicKey, Option<HalfKey>)> + Send + Unpin + Clone + 'static,
    AckOut::Error: std::error::Error,
    AppIn: futures::Sink<(HoprPseudonym, ApplicationDataIn), Error = SinkTimeoutError<AppInErr>> + Send + 'static,
    AppInErr: std::error::Error,
{
    let ack_outgoing_success = ack_outgoing.clone();
    let ack_outgoing_failure = ack_outgoing;
    let ticket_proc_success = ticket_proc;
    let ticket_events_unack = ticket_events.clone();
    futures::pin_mut!(app_incoming);

    let res = wire_incoming
        // Use `map().buffered()` (FuturesOrdered) instead of `then_concurrent()` (FuturesUnordered)
        // so that decoded packets are emitted in the same order they arrive from the transport.
        // Concurrent decode on rayon is preserved; only the output ordering guarantee changes.
        // Out-of-order delivery was the root cause of session reassembler/sequencer discards.
        .map(move |(peer, data)| {
            let span = tracing::debug_span!(
                parent: None,
                "transport.receive",
                %peer,
                packet_id = crate::trace_context::next_packet_id(),
                next_hop = tracing::field::Empty,
                session_id = tracing::field::Empty
            );
            let output_span = span.clone();
            let decoder = decoder.clone();
            let mut ack_outgoing_failure = ack_outgoing_failure.clone();
            let mut ticket_events_reject = ticket_events.clone();

            async move {
                tracing::trace!("protocol message in");
                match hopr_utils::parallelize::cpu::spawn_decode_blocking(move || decoder.decode(peer, data), "packet_decode")
                    .timeout(futures_time::time::Duration::from(PACKET_DECODING_TIMEOUT))
                    .await {
                    Ok(Ok(Ok(packet))) => {
                        if let IncomingPacket::Final(packet) = &packet {
                            output_span.record("session_id", tracing::field::display(packet.sender));
                        } else if let IncomingPacket::Forwarded(packet) = &packet
                            && !output_span.is_disabled()
                        {
                            output_span.record("next_hop", packet.next_hop.to_peerid_str());
                        }
                        tracing::trace!(?packet, "successfully decoded incoming packet");
                        Some(WithContext::new(packet, output_span))
                    },
                    Ok(Ok(Err(IncomingPacketError::Undecodable(error)))) => {
                        // Do not send an ack back if the packet could not be decoded at all
                        //
                        // Potentially adversarial behavior
                        tracing::trace!(%error, "not sending ack back on undecodable packet - possible adversarial behavior");

                        #[cfg(all(feature = "telemetry", not(test)))]
                        METRIC_PACKET_REJECTED_COUNT.increment(&["undecodable"]);

                        None
                    },
                    Ok(Ok(Err(IncomingPacketError::Replay(sender)))) => {
                        // A replay comes from the packet's token: usually before the header MAC is verified, so
                        // the copy is unauthenticated, but also when a concurrent decode recorded the token
                        // first, in which case this copy authenticated. Do not acknowledge either: an ack would
                        // pay for a packet nobody has proved, or re-pay for one already acknowledged, and would
                        // hide from the sender that its retransmission carries the token that must be delivered.
                        tracing::debug!(%peer, sender = sender.to_peerid_str(), "not sending ack back on replayed packet");

                        #[cfg(all(feature = "telemetry", not(test)))]
                        METRIC_PACKET_REJECTED_COUNT.increment(&[replay_rejection_metric_label()]);

                        None
                    },
                    Ok(Ok(Err(IncomingPacketError::ProcessingError(sender, error)))) => {
                        tracing::error!(%peer, %error, "failed to process the decoded packet");
                        // On this failure, we send back a random acknowledgement
                        ack_outgoing_failure
                            .send((*sender, None))
                            .await
                            .unwrap_or_else(|error| {
                                tracing::error!(%error, "failed to send ack to the egress queue");
                            });

                        #[cfg(all(feature = "telemetry", not(test)))]
                        METRIC_PACKET_REJECTED_COUNT.increment(&["processing_error"]);

                        None
                    },
                    Ok(Ok(Err(IncomingPacketError::DuplicateTicketIndex(sender, ticket, issuer)))) => {
                        tracing::warn!(
                            %peer,
                            previous_hop = sender.to_peerid_str(),
                            %issuer,
                            channel_epoch = ticket.channel_epoch,
                            index = ticket.index,
                            "rejected packet whose ticket index is already used, too old for the replay window or of a past epoch"
                        );
                        if let Err(error) = ticket_events_reject
                            .send(TicketEvent::RejectedTicket(ticket, Some(issuer)))
                            .await {
                            tracing::error!(%error, "failed to notify rejection of the ticket with a duplicate index");
                        }
                        // The packet is not forwarded, but we send back a random acknowledgement
                        ack_outgoing_failure
                            .send((*sender, None))
                            .await
                            .unwrap_or_else(|error| {
                                tracing::error!(%error, "failed to send ack to the egress queue");
                            });

                        #[cfg(all(feature = "telemetry", not(test)))]
                        {
                            METRIC_PACKET_REJECTED_COUNT.increment(&["duplicate_ticket_index"]);
                            METRIC_TICKETS_COUNT.increment(&["rejected"]);
                        }

                        None
                    },
                    Ok(Ok(Err(IncomingPacketError::InvalidTicket(sender, error)))) => {
                        tracing::error!(%peer, %error, "failed to validate ticket on the received packet");
                        if let Err(error) = ticket_events_reject
                            .send(TicketEvent::RejectedTicket(error.ticket, error.issuer))
                            .await {
                            tracing::error!(%error, "failed to notify invalid ticket rejection");
                        }
                        // On this failure, we send back a random acknowledgement
                        ack_outgoing_failure
                            .send((*sender, None))
                            .await
                            .unwrap_or_else(|error| {
                                tracing::error!(%error, "failed to send ack to the egress queue");
                            });

                        #[cfg(all(feature = "telemetry", not(test)))]
                        {
                            METRIC_VALIDATION_ERRORS.increment(&[error.kind.as_metric_label()]);
                            METRIC_PACKET_REJECTED_COUNT.increment(&["invalid_ticket"]);
                            METRIC_TICKETS_COUNT.increment(&["rejected"]);
                        }

                        None
                    }
                    Ok(Err(error)) => {
                        tracing::error!(%error, "parallel processing of the incoming packet failed");
                        None
                    },
                    Err(_) => {
                        // If we cannot decode the packet within the time limit, just drop it
                        tracing::error!(
                            %peer,
                            timeout_ms = PACKET_DECODING_TIMEOUT.as_millis() as u64,
                            "dropped incoming packet: decode timeout - check the 'hopr_rayon_queue_wait_seconds' metric for pool saturation"
                        );
                        hopr_utils::parallelize::cpu::DECODE_TIMEOUT_DROPS
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        #[cfg(all(feature = "telemetry", not(test)))]
                        {
                            METRIC_PACKET_DECODE_TIMEOUTS.increment();
                            METRIC_PACKET_REJECTED_COUNT.increment(&["timeout"]);
                        }

                        None
                    }
                }
            }.instrument(tracing::debug_span!(parent: &span, "incoming_packet_decode")).instrument(span)
        })
        .buffered(concurrency)
        .filter_map(futures::future::ready)
        // Branch on the packet type BEFORE building the async future so each arm only clones
        // the handles it actually needs. `futures::future::Either` lets us return three
        // distinct async blocks from one closure without boxing.
        // FuturesOrdered: preserve decode-stage order so session segments reach the socket in sequence.
        .map(move |message| {
            let (packet, span) = message.into_parts();
            let output_span = span.clone();
            let processing = match packet {
                IncomingPacket::Acknowledgement(ack) => {
                    let mut ack_incoming = ack_incoming.clone();
                    let counters = counters.clone();
                    Either::Left(async move {
                        let IncomingAcknowledgementPacket { previous_hop, received_acks, .. } = *ack;
                        tracing::trace!(num_acks = received_acks.len(), "incoming acknowledgements");
                        counters.get_or_create(&previous_hop).record_acks_received(received_acks.len() as u64);

                        ack_incoming
                            .send((previous_hop, received_acks))
                            .await
                            .unwrap_or_else(|error| {
                                tracing::error!(%error, "failed dispatching received acknowledgement to the ticket ack queue");
                            });

                        // We do not acknowledge back acknowledgements.
                        None
                    })
                }
                IncomingPacket::Final(final_packet) => {
                    let mut ack_outgoing_success = ack_outgoing_success.clone();
                    Either::Right(Either::Left(async move {
                        let IncomingFinalPacket {
                            previous_hop,
                            sender,
                            plain_text,
                            ack_key,
                            info,
                            ..
                        } = *final_packet;
                        tracing::trace!("incoming final packet");

                        // Send acknowledgement back
                        ack_outgoing_success
                            .send((previous_hop, Some(ack_key)))
                            .await
                            .unwrap_or_else(|error| {
                                tracing::error!(%error, "failed to send ack to the egress queue");
                            });

                        #[cfg(all(feature = "telemetry", not(test)))]
                        METRIC_PACKET_COUNT.increment(&["received"]);

                        Some(WithContext::new((sender, plain_text, info), output_span))
                    }))
                }
                IncomingPacket::Forwarded(fwd_packet) => {
                    let ticket_proc = ticket_proc_success.clone();
                    let mut wire_outgoing = wire_outgoing.clone();
                    let mut ack_outgoing_success = ack_outgoing_success.clone();
                    let mut ticket_events_reject = ticket_events_unack.clone();
                    let counters = counters.clone();
                    Either::Right(Either::Right(async move {
                        let IncomingForwardedPacket {
                            previous_hop,
                            next_hop,
                            data,
                            ack_key_prev_hop,
                            ack_challenge,
                            received_ticket,
                            mut outgoing_exposure,
                            mut incoming_reservation,
                            ..
                        } = *fwd_packet;
                        // Per requirements, this call is not blocking
                        if let Err(error) = ticket_proc.insert_unacknowledged_ticket(&next_hop, ack_challenge, received_ticket) {
                            tracing::error!(
                                previous_hop = previous_hop.to_peerid_str(),
                                next_hop = next_hop.to_peerid_str(),
                                %error,
                                "failed to insert unacknowledged ticket into the ticket processor"
                            );

                            // `UnacknowledgedTicket` is `Copy`, so `received_ticket` is still usable here
                            if let Err(error) = ticket_events_reject
                                .send(TicketEvent::RejectedTicket(
                                    Box::new(*received_ticket.verified_ticket()),
                                    Some(*received_ticket.ticket.verified_issuer()),
                                ))
                                .await {
                                tracing::error!(%error, "failed to notify rejection of the ticket not accepted by the ticket processor");
                            }
                            // The packet is not forwarded, but we send back a random acknowledgement.
                            // Dropping `outgoing_exposure` releases the signed outgoing ticket's exposure.
                            ack_outgoing_success
                                .send((previous_hop, None))
                                .await
                                .unwrap_or_else(|error| {
                                    tracing::error!(%error, "failed to send ack to the egress queue");
                                });

                            #[cfg(all(feature = "telemetry", not(test)))]
                            {
                                METRIC_PACKET_REJECTED_COUNT.increment(&["unack_processing_error"]);
                                METRIC_TICKETS_COUNT.increment(&["rejected"]);
                            }

                            return None;
                        }
                        // The ticket processor accepted the ticket, so its ledger entry owns the reservation from
                        // here; later drops release it via `drop_unforwarded_ticket`.
                        if let Some(guard) = incoming_reservation.as_mut() {
                            guard.disarm();
                        }

                        // First, relay the packet to the next hop
                        tracing::trace!("forwarding packet to the next hop");

                        let Some(next_peer) = map_next_hop(&next_hop) else {
                            tracing::error!(%next_hop, "failed to forward a packet - no peer id for the next hop");
                            // The packet never left, so the incoming ticket can never be acknowledged: release its
                            // reservation instead of letting it expire into the issuer's bad debt.
                            ticket_proc.drop_unforwarded_ticket(&next_hop, ack_challenge, &received_ticket);
                            return None;
                        };
                        match wire_outgoing.send((next_peer, data)).await {
                            Ok(()) => {
                                // The packet left this node: keep the outgoing exposure charged until the next hop
                                // acknowledges it, its ticket settles on chain, the epoch changes or its TTL expires.
                                if let Some(guard) = outgoing_exposure.as_mut() {
                                    guard.disarm();
                                }
                                counters.get_or_create(&next_hop).record_message_sent();

                                #[cfg(all(feature = "telemetry", not(test)))]
                                METRIC_PACKET_COUNT.increment(&["forwarded"]);
                            }
                            Err(error) => {
                                // The signed packet was dropped, so dropping `outgoing_exposure` releases the
                                // outgoing ticket's exposure immediately.
                                tracing::error!(%error, "failed to forward a packet to the transport layer");
                                // Nothing was forwarded, so the incoming ticket can never be acknowledged either.
                                ticket_proc.drop_unforwarded_ticket(&next_hop, ack_challenge, &received_ticket);
                                return None;
                            }
                        }

                        // Send acknowledgement back
                        tracing::trace!("acknowledging forwarded packet back");
                        ack_outgoing_success
                            .send((previous_hop, Some(ack_key_prev_hop)))
                            .await
                            .unwrap_or_else(|error| {
                                tracing::error!(%error, "failed to send ack to the egress queue");
                            });

                        None
                    }))
                }
            };
            processing.instrument(tracing::debug_span!(parent: &span, "transport.process")).instrument(span)
        })
        .buffered(concurrency)
        .filter_map(|maybe_data| futures::future::ready(
            // Create the ApplicationDataIn data structure for incoming data
            maybe_data
                .and_then(|message| {
                    let ((sender, data, aux_info), span) = message.into_parts();
                    let _entered = span.enter();
                    ApplicationData::try_from(data)
                    .inspect_err(|error| tracing::error!(%sender, %error, "failed to decode application data"))
                    .ok()
                    .map(|data| WithContext::new((sender, ApplicationDataIn {
                        data,
                        packet_info: IncomingPacketInfo {
                            signals_from_sender: aux_info.packet_signals,
                            num_saved_surbs: aux_info.num_surbs,
                            num_evicted_surbs: aux_info.num_evicted_surbs,
                            min_return_path_hops: aux_info.min_return_path_hops,
                            forward_receipt_tag: aux_info.forward_receipt_tag,
                        }
                    }), span.clone()))
                })
        ))
        .map(Ok)
        .forward_to_timeout(ContextSink::new(app_incoming))
        .in_current_span()
        .await;

    if let Err(error) = res {
        tracing::error!(
            task = "transport (protocol - msg ingress)",
            %error,
            "long-running background task finished with error"
        );
    } else {
        tracing::warn!(
            task = "transport (protocol - msg ingress)",
            "long-running background task finished"
        )
    }
}

async fn start_outgoing_ack_pipeline<AckOut, E, WOut>(
    ack_outgoing: AckOut,
    encoder: std::sync::Arc<E>,
    cfg: AcknowledgementPipelineConfig,
    packet_key: OffchainKeypair,
    wire_outgoing: WOut,
) where
    AckOut: futures::Stream + Send + 'static,
    AckOut::Item: Into<WithContext<(OffchainPublicKey, Option<HalfKey>)>> + Send,
    E: PacketEncoder + Sync + Send + 'static,
    WOut: futures::Sink<(PeerId, Bytes)> + Clone + Unpin + Send + 'static,
    WOut::Error: std::error::Error,
{
    let signed_acks = std::pin::pin!(ack_outgoing.map(move |message| {
        let ((destination, maybe_ack_key), span) = message.into().into_parts();
        let _entered = span.enter();
        let packet_key = packet_key.clone();
        // Sign acknowledgement with the given half-key or generate a signed random one
        let ack = maybe_ack_key
            .map(|ack_key| VerifiedAcknowledgement::new(ack_key, &packet_key))
            .unwrap_or_else(|| VerifiedAcknowledgement::random(&packet_key));
        (destination, WithContext::new(ack, span.clone()))
    }));

    PerPeerAckBatchStream::new(signed_acks, cfg.ack_buffer_interval, cfg.ack_grouping_capacity)
        .for_each_concurrent(
            cfg.ack_output_concurrency
                .filter(|&n| n > 0)
                .unwrap_or(DEFAULT_ACK_OUTPUT_CONCURRENCY),
            move |(destination, acks)| {
                let span = tracing::debug_span!(parent: None, "outgoing_ack_batch", peer = destination.to_peerid_str());
                for ack in &acks {
                    span.follows_from(ack.span());
                }
                let acks = acks.into_iter().map(|ack| ack.value).collect::<Vec<_>>();
                debug_assert!(acks.len() <= MAX_ACKNOWLEDGEMENTS_BATCH_SIZE);
                let encoder = encoder.clone();
                let mut wire_outgoing = wire_outgoing.clone();
                async move {
                    let Some(peer) = peer_id_mapper().map_key_to_id(&destination) else {
                        tracing::error!(%destination, "dropping acknowledgements - no peer id for the destination");
                        return;
                    };
                    #[cfg(all(feature = "telemetry", not(test)))]
                    let ack_count = acks.len() as u64;
                    match hopr_utils::parallelize::cpu::spawn_fifo_blocking(
                        move || encoder.encode_acknowledgements(&acks, &destination),
                        "ack_encode",
                    )
                    .await
                    {
                        Ok(Ok(ack_packet)) => match wire_outgoing.send((peer, ack_packet.data)).await {
                            Ok(()) => {
                                #[cfg(all(feature = "telemetry", not(test)))]
                                {
                                    METRIC_SENT_ACKS.increment_by(ack_count);
                                    METRIC_SENT_ACK_BATCHES.increment();
                                }
                            }
                            Err(error) => {
                                tracing::error!(
                                    %error,
                                    "failed to forward an acknowledgement batch to the transport layer"
                                );
                            }
                        },
                        Ok(Err(error)) => tracing::error!(%error, "failed to encode acknowledgements"),
                        Err(error) => {
                            tracing::error!(%error, "parallel processing of the outgoing acknowledgements failed")
                        }
                    }
                    tracing::trace!("acknowledgements out");
                }
                .instrument(span)
            },
        )
        .in_current_span()
        .await;

    tracing::warn!(
        task = "transport (protocol - ack outgoing)",
        "long-running background task finished"
    );
}

/// Processes incoming acknowledgements using the [`ExitAcknowledgementShareProcessor`], sending
/// all recovered SSAs to the given `recovered_ssa` sink.
///
/// Used by Exit nodes: they do not receive any incoming tickets but still use the incoming acknowledgements
/// to recover SSAs and forward them to the `recovered_ssa` sink.
async fn start_exit_incoming_ack_pipeline<S, AckIn, A, SEvt>(
    ack_incoming: AckIn,
    exit_proc: A,
    recovered_ssa: SEvt,
    concurrency: usize,
) where
    S: PixSpec,
    AckIn: futures::Stream + Send + 'static,
    AckIn::Item: Into<WithContext<(OffchainPublicKey, Vec<Acknowledgement>)>> + Send,
    A: ExitAcknowledgementShareProcessor<S> + Clone + Send + Sync + 'static,
    SEvt: futures::Sink<ShareResolution<S::Pseudonym, S::AddressPrivateKey>> + Clone + Unpin + Send + 'static,
    SEvt::Error: std::error::Error,
{
    // Matches the concurrency of `start_relay_incoming_ack_pipeline`: each batch triggers up to
    // `threshold` share verifications (an EC multi-scalar multiplication each), so processing
    // batches one at a time would serialize all PIX recovery on a dedicated Exit node.
    ack_incoming
        .for_each_concurrent(concurrency, move |message| {
            let ((peer, acks), span) = message.into().into_parts();
            let exit_proc = exit_proc.clone();
            let exit_proc_check = exit_proc.clone();
            let mut recovered_ssa = recovered_ssa.clone();
            async move {
                tracing::trace!(num = acks.len(), "received acknowledgements");

                if !exit_proc_check.has_pending_shares(&peer) {
                    tracing::trace!("no pending pix shares, skipping acknowledgement");
                    return;
                }

                match hopr_utils::parallelize::cpu::spawn_fifo_blocking(
                    move || exit_proc.acknowledge_shares(peer, acks),
                    "exit_ack_decode",
                )
                .await
                {
                    Ok(Ok(ssa_priv_keys)) => {
                        if let Err(error) = recovered_ssa
                            .send_all(&mut futures::stream::iter(ssa_priv_keys.into_iter().map(Ok)))
                            .await
                        {
                            tracing::error!(%peer, %error, "failed to send pix resolution");
                        }
                    }
                    Ok(Err(ref error)) if exit_proc_check.is_expected_error(error) => {
                        tracing::debug!(%peer, %error, "expected error while acknowledging pix share")
                    }
                    Ok(Err(error)) => {
                        tracing::error!(%peer, %error, "failed to acknowledge pix share")
                    }
                    Err(error) => {
                        tracing::error!(%peer, %error, "failed to spawn pix share acknowledgement")
                    }
                }
            }
            .instrument(tracing::debug_span!(parent: &span, "incoming_ack_batch"))
            .instrument(span)
        })
        .in_current_span()
        .await;

    tracing::warn!(
        task = "transport (protocol - pix share acknowledgement)",
        "long-running background task finished"
    );
}

/// Drains incoming acknowledgements without forwarding them to an [`UnacknowledgedTicketProcessor`].
///
/// Used by Entry and Exit nodes — neither processes incoming ticket acknowledgements.
/// Entry nodes receive acks from relays (they pay for forwarding), Exit nodes keep
/// the pipeline alive for future PIX use. In both cases the queue must be actively
/// drained; dropping the receiver causes every inbound ack dispatch to fail with
/// `SendError(disconnected)`.
async fn start_drain_incoming_ack_pipeline<AckIn>(ack_incoming: AckIn)
where
    AckIn: futures::Stream + Send + 'static,
    AckIn::Item: Into<WithContext<(OffchainPublicKey, Vec<Acknowledgement>)>> + Send,
{
    ack_incoming
        .for_each(move |message| {
            let ((_, acks), span) = message.into().into_parts();
            let _entered = span.enter();
            tracing::trace!(num = acks.len(), "received acknowledgements (drained, not processed)");
            futures::future::ready(())
        })
        .in_current_span()
        .await;

    tracing::warn!(
        task = "transport (protocol - ticket acknowledgement drain)",
        "long-running background task finished"
    );
}

async fn start_relay_incoming_ack_pipeline<AckIn, T, TEvt, A, SEvt>(
    ack_incoming: AckIn,
    ticket_events: TEvt,
    ticket_proc: std::sync::Arc<T>,
    exit_ack_proc: std::sync::Arc<A>,
    recovered_ssa: SEvt,
    concurrency: usize,
) where
    AckIn: futures::Stream + Send + 'static,
    AckIn::Item: Into<WithContext<(OffchainPublicKey, Vec<Acknowledgement>)>> + Send,
    T: UnacknowledgedTicketProcessor + Sync + Send + 'static,
    TEvt: futures::Sink<TicketEvent> + Clone + Unpin + Send + 'static,
    TEvt::Error: std::error::Error,
    A: ExitAcknowledgementShareProcessor<HoprPixSpec> + Send + Sync + 'static,
    SEvt: futures::Sink<HoprShareResolution> + Clone + Unpin + Send + 'static,
    SEvt::Error: std::error::Error,
{
    ack_incoming
        .for_each_concurrent(concurrency, move |message| {
            let ((peer, acks), span) = message.into().into_parts();
            let ticket_proc = ticket_proc.clone();
            let mut ticket_evt = ticket_events.clone();
            let exit_proc = exit_ack_proc.clone();
            let mut ssa_evt = recovered_ssa.clone();
            async move {
                tracing::trace!(num = acks.len(), "received acknowledgements");
                if acks.is_empty() {
                    return;
                }

                // Ticket processing always runs — every ack batch on a relay is checked
                // against pending tickets even when none are expected.
                // Unlike exit shares below, there is no has_pending_tickets shortcut:
                // the acknowledge_tickets call itself does the lookup internally, so a
                // separate check would just duplicate the work.

                // When the peer has pending PIX shares (relay is also an Exit for this peer):
                // clone acks for the ticket future and move the original into the exit future,
                // then run both concurrently on the thread pool via join.
                // When there are no pending shares, avoid the clone and move acks directly into
                // the ticket future — a single blocking spawn, no concurrent join needed.
                // Clone before the `if` so it stays alive for `is_expected_error` after the join.
                let exit_proc_for_spawn = exit_proc.clone();
                let (ticket_result, exit_result) = if exit_proc.has_pending_shares(&peer) {
                    let ack_clone = acks.clone();
                    let ticket_fut = hopr_utils::parallelize::cpu::spawn_fifo_blocking(
                        move || ticket_proc.acknowledge_tickets(peer, ack_clone),
                        "ack_decode",
                    );
                    let exit_fut = hopr_utils::parallelize::cpu::spawn_fifo_blocking(
                        move || exit_proc_for_spawn.acknowledge_shares(peer, acks),
                        "exit_ack_decode",
                    );
                    let (t_r, e_r) = futures::future::join(ticket_fut, exit_fut).await;
                    (t_r, Some(e_r))
                } else {
                    let ticket_fut = hopr_utils::parallelize::cpu::spawn_fifo_blocking(
                        move || ticket_proc.acknowledge_tickets(peer, acks),
                        "ack_decode",
                    );
                    let t_r = ticket_fut.await;
                    (t_r, None)
                };

                match ticket_result {
                    Ok(Ok(resolutions)) if !resolutions.is_empty() => {
                        let resolutions_iter = resolutions.into_iter().filter_map(|resolution| match resolution {
                            ResolvedAcknowledgement::RelayingWin(redeemable_ticket) => {
                                tracing::trace!("received ack for a winning ticket");
                                #[cfg(all(feature = "telemetry", not(test)))]
                                {
                                    METRIC_RECEIVED_ACKS.increment(&["true"]);
                                    METRIC_TICKETS_COUNT.increment(&["winning"]);
                                }
                                Some(Ok(TicketEvent::WinningTicket(redeemable_ticket)))
                            }
                            ResolvedAcknowledgement::RelayingLoss(_) => {
                                // Losing tickets are not getting accounted for anywhere.
                                tracing::trace!("received ack for a losing ticket");
                                #[cfg(all(feature = "telemetry", not(test)))]
                                {
                                    METRIC_RECEIVED_ACKS.increment(&["true"]);
                                    METRIC_TICKETS_COUNT.increment(&["losing"]);
                                }
                                None
                            }
                        });

                        // All acknowledgements that resulted in winning tickets go upstream
                        if let Err(error) = ticket_evt.send_all(&mut futures::stream::iter(resolutions_iter)).await {
                            tracing::error!(%error, "failed to notify ticket resolutions");
                        }
                    }
                    Ok(Ok(_)) => {
                        tracing::debug!("acknowledgement batch could not acknowledge any ticket");
                    }
                    Ok(Err(TicketAcknowledgementError::UnexpectedAcknowledgement)) => {
                        // Unexpected acknowledgements naturally happen
                        // as acknowledgements of 0-hop packets
                        tracing::trace!("received unexpected acknowledgement");
                    }
                    Ok(Err(error)) => {
                        tracing::error!(%error, "failed to acknowledge ticket");
                    }
                    Err(error) => {
                        tracing::error!(%error, "parallel processing of the incoming acknowledgements failed")
                    }
                }

                // Process PIX share acknowledgements (skipped when no pending shares).
                if let Some(result) = exit_result {
                    match result {
                        Ok(Ok(ssa_priv_keys)) if !ssa_priv_keys.is_empty() => {
                            if let Err(error) = ssa_evt
                                .send_all(&mut futures::stream::iter(ssa_priv_keys.into_iter().map(Ok)))
                                .await
                            {
                                tracing::error!(%peer, %error, "failed to send pix resolution");
                            }
                        }
                        Ok(Ok(_)) => {
                            tracing::trace!(%peer, "empty pix share resolution batch");
                        }
                        Ok(Err(ref error)) if exit_proc.is_expected_error(error) => {
                            tracing::trace!(%peer, %error, "pix share acknowledgement skipped");
                        }
                        Ok(Err(error)) => {
                            tracing::error!(%peer, %error, "pix share acknowledgement failed");
                        }
                        Err(error) => {
                            tracing::error!(%peer, %error, "failed to spawn pix share acknowledgement")
                        }
                    }
                }
            }
            .instrument(tracing::debug_span!(parent: &span, "incoming_ack_batch"))
            .instrument(span)
        })
        .in_current_span()
        .await;

    tracing::warn!(
        task = "transport (protocol - ticket acknowledgement)",
        "long-running background task finished"
    );
}
/// Node type for which the packet processing pipeline is being constructed.
///
/// The three HOPR node types differ in how they treat tickets and incoming acknowledgements:
/// * [`Relay`](NodeType::Relay) — full pipeline, processes tickets and incoming acknowledgements.
/// * [`Entry`](NodeType::Entry) — does not process tickets and does not even start the incoming acknowledgement
///   pipeline.
/// * [`Exit`](NodeType::Exit) — does not process tickets, but still runs the incoming acknowledgement pipeline (which
///   only drains the stream) for future use.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum NodeType {
    Relay,
    Entry,
    Exit,
}

/// No-op [`UnacknowledgedTicketProcessor`] used by node types that do not process tickets
/// (Entry and Exit). All methods are unreachable because the inner pipeline never invokes
/// them on those node types (Entry skips the ack pipeline entirely, Exit uses the drain
/// variant, and the forwarded packet branch never fires on a terminal/source node).
#[derive(Debug, Default, Copy, Clone)]
#[doc(hidden)]
pub struct NoopTicketProcessor;

impl UnacknowledgedTicketProcessor for NoopTicketProcessor {
    type Error = std::convert::Infallible;

    #[inline]
    fn insert_unacknowledged_ticket(
        &self,
        _: &OffchainPublicKey,
        _: HalfKeyChallenge,
        _: UnacknowledgedTicket,
    ) -> Result<(), Self::Error> {
        Ok(())
    }

    #[inline]
    fn acknowledge_tickets(
        &self,
        _: OffchainPublicKey,
        _: Vec<Acknowledgement>,
    ) -> Result<Vec<ResolvedAcknowledgement>, TicketAcknowledgementError<Self::Error>> {
        Ok(Vec::with_capacity(0))
    }
}

#[derive(Debug, Default, Copy, Clone)]
#[doc(hidden)]
pub struct NopExitAcknowledgementShareProcessor;

impl ExitAcknowledgementShareProcessor<HoprPixSpec> for NopExitAcknowledgementShareProcessor {
    type Error = std::convert::Infallible;

    fn has_pending_shares(&self, _: &OffchainPublicKey) -> bool {
        false
    }

    /// Returns the identity element, which is **only** sound because the value is never consumed.
    ///
    /// This processor is installed exactly where PIX is not negotiated, so nothing ever combines
    /// this with a client commitment. If it ever were on a live path, the combined SSA would be
    /// `client_commitment + identity` — leaving the Entry as the sole holder of the deposit private
    /// key, which is precisely the rogue-key outcome the Schnorr proof of knowledge on the client
    /// commitment exists to prevent, and the Exit would hold no share of it.
    ///
    /// `Infallible` is what forces the identity here: there is no error to return. Widening the
    /// error type so this can refuse outright is the better shape, and is worth doing if this
    /// processor ever becomes reachable with PIX negotiated.
    fn new_exit_commitment(&self, _: SsaId<HoprPseudonym>, _: PixParams) -> Result<PixGroup<HoprPixSpec>, Self::Error> {
        Ok(PixGroup::<HoprPixSpec>::default())
    }

    #[inline]
    fn insert_coefficient_commitments(
        &self,
        ssa_id: SsaId<SimplePseudonym>,
        _: CoefficientIndex,
        _: Option<SsaCommitmentProof<HoprPixSpec>>,
        _: impl Iterator<Item = (PolynomialIndex, PixGroupRepr<HoprPixSpec>)>,
    ) -> Result<HoprSsaCommitmentState, Self::Error> {
        Ok(SsaCommitmentState::new(ssa_id))
    }

    #[inline]
    fn retire_ssa(&self, _: SsaId<HoprPseudonym>) {}

    #[inline]
    fn insert_encrypted_share(
        &self,
        _: &OffchainPublicKey,
        _: HalfKeyChallenge,
        _: TaggedEncryptedPartialSsaShare<HoprPixSpec>,
    ) -> Result<(), Self::Error> {
        Ok(())
    }

    #[inline]
    fn acknowledge_shares(
        &self,
        _: OffchainPublicKey,
        _: Vec<Acknowledgement>,
    ) -> Result<Vec<HoprShareResolution>, Self::Error> {
        Ok(Vec::with_capacity(0))
    }
}

// NOTE: `PixScalar<HoprPixSpec>` normalizes to `HoprPixScalar` (i.e.
// `<Secp256k1 as CurveArithmetic>::Scalar`). The bound is spelled in its
// normalized form because rustc fails to equate the deeply nested
// associated-type projection with `HoprPixScalar` during trait selection
// when the bound is written as `Sink<PixScalar<HoprPixSpec>>` here.

/// Shared implementation of the packet pipeline used by [`PacketPipelineBuilder`]'s
/// terminal `build_for_*` methods.
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(skip_all, level = "trace", fields(me = packet_key.public().to_peerid_str()))]
pub(super) fn run_packet_pipeline_inner<WIn, WOut, A, C, D, T, TEvt, SEvt, AppOut, AppIn>(
    node_type: NodeType,
    packet_key: OffchainKeypair,
    wire_msg: (WOut, WIn),
    codec: (C, D),
    ticket_proc: T,
    exit_ack_proc: A,
    ticket_events: TEvt,
    ssa_events: SEvt,
    cfg: PacketPipelineConfig,
    api: (AppOut, AppIn),
    counters: PeerProtocolCounterRegistry,
) -> AbortableList<PacketPipelineProcesses>
where
    WOut: futures::Sink<(PeerId, Bytes)> + Clone + Unpin + Send + 'static,
    WOut::Error: std::error::Error,
    WIn: futures::Stream<Item = (PeerId, Bytes)> + Send + 'static,
    C: PacketEncoder + Sync + Send + 'static,
    D: PacketDecoder + Sync + Send + 'static,
    A: ExitAcknowledgementShareProcessor<HoprPixSpec> + Send + Sync + 'static,
    T: UnacknowledgedTicketProcessor + Sync + Send + 'static,
    SEvt: futures::Sink<HoprShareResolution> + Clone + Unpin + Send + 'static,
    SEvt::Error: std::error::Error,
    TEvt: futures::Sink<TicketEvent> + Clone + Unpin + Send + 'static,
    TEvt::Error: std::error::Error,
    AppOut: futures::Sink<(HoprPseudonym, ApplicationDataIn)> + Send + 'static,
    AppOut::Error: std::error::Error,
    AppIn: futures::Stream + Send + 'static,
    AppIn::Item: Into<WithContext<(ResolvedTransportRouting<HoprSurb>, ApplicationDataOut)>> + Send,
{
    let mut processes = AbortableList::default();

    #[cfg(all(feature = "telemetry", not(test)))]
    {
        // Initialize the lazy statics here
        lazy_static::initialize(&METRIC_PACKET_COUNT);
        lazy_static::initialize(&METRIC_PACKET_DECODE_TIMEOUTS);
        lazy_static::initialize(&METRIC_PACKET_REJECTED_COUNT);
        lazy_static::initialize(&METRIC_VALIDATION_ERRORS);
    }

    let (outgoing_ack_tx, outgoing_ack_rx) = hopr_utils::network_types::crossfire_sink::bounded_sink_channel::<
        WithContext<(OffchainPublicKey, Option<HalfKey>)>,
    >(cfg.ack_config.ack_out_buffer_size);

    let (incoming_ack_tx, incoming_ack_rx) = hopr_utils::network_types::crossfire_sink::bounded_sink_channel::<
        WithContext<(OffchainPublicKey, Vec<Acknowledgement>)>,
    >(cfg.ack_config.ticket_ack_buffer_size);

    // Attach timeouts to all Sinks so that the pipelines are not blocked when
    // some channel is not being timely processed
    let (wire_out, wire_in) = (wire_msg.0.with_timeout(QUEUE_SEND_TIMEOUT), wire_msg.1);
    let (app_out, app_in) = (api.0.with_timeout(QUEUE_SEND_TIMEOUT), api.1);
    let incoming_ack_tx = ContextSender::new(incoming_ack_tx).with_timeout(QUEUE_SEND_TIMEOUT);
    let outgoing_ack_tx = ContextSender::new(outgoing_ack_tx).with_timeout(QUEUE_SEND_TIMEOUT);
    let ticket_events = ticket_events.with_timeout(QUEUE_SEND_TIMEOUT);
    let ssa_events = ssa_events.with_timeout(QUEUE_SEND_TIMEOUT);

    let encoder = std::sync::Arc::new(codec.0);
    let decoder = std::sync::Arc::new(codec.1);
    let ticket_proc = std::sync::Arc::new(ticket_proc);
    let exit_ack_proc = std::sync::Arc::new(exit_ack_proc);

    // Default per-stage concurrency is a CPU-derived ready-queue depth (see
    // `default_pipeline_concurrency`); a `None`/`Some(0)` config value falls back to it. The default
    // is intentionally not tied to the Rayon pool size — see that function for why.
    let available_parallelism = std::thread::available_parallelism().ok().map(|n| n.get()).unwrap_or(1);
    let default_concurrency = default_pipeline_concurrency(available_parallelism);

    let output_concurrency = cfg.output_concurrency.filter(|&n| n > 0).unwrap_or(default_concurrency);
    let input_concurrency = cfg.input_concurrency.filter(|&n| n > 0).unwrap_or(default_concurrency);

    // Encode/decode fair-share of the shared Rayon pool is enforced inside `spawn_decode_blocking`,
    // superseding the previous per-packet ingress sleep-gate. The pool — and thus the arbiter — is
    // process-global, so we configure it *first-wins*: the first pipeline to start (the node, in
    // production) applies its config; later starts in a multi-node-per-process host (tests, the
    // cluster example) neither clobber it nor an explicit benchmark override.
    hopr_utils::parallelize::cpu::with_arbitration_once(cfg.arbitration.to_arbitration());

    processes.insert(
        PacketPipelineProcesses::MsgOut,
        hopr_utils::spawn_as_abortable!(
            start_outgoing_packet_pipeline(
                app_in,
                encoder.clone(),
                // Pass exit_ack_proc to any node that has an outgoing packet pipeline
                // (Relay, Exit, or Relay+Exit). Entry nodes never have a processor.
                // The Option inside already guards absent processors (e.g. pure Relay
                // without PIX uses a no-op), so this is safe to pass unconditionally.
                (node_type != NodeType::Entry).then(|| exit_ack_proc.clone()),
                wire_out.clone(),
                counters.clone(),
                output_concurrency
            )
            .in_current_span()
            .with_current_subscriber()
        ),
    );

    processes.insert(
        PacketPipelineProcesses::MsgIn,
        hopr_utils::spawn_as_abortable!(
            start_incoming_packet_pipeline(
                (wire_out.clone(), wire_in),
                decoder,
                ticket_proc.clone(),
                ticket_events.clone(),
                (outgoing_ack_tx, incoming_ack_tx),
                app_out,
                counters.clone(),
                input_concurrency,
                |key| peer_id_mapper().map_key_to_id(key),
            )
            .in_current_span()
            .with_current_subscriber()
        ),
    );

    processes.insert(
        PacketPipelineProcesses::AckOut,
        hopr_utils::spawn_as_abortable!(
            start_outgoing_ack_pipeline(outgoing_ack_rx, encoder, cfg.ack_config, packet_key.clone(), wire_out,)
                .in_current_span()
                .with_current_subscriber()
        ),
    );

    let ack_input_concurrency = cfg
        .ack_config
        .ack_input_concurrency
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_ACK_INPUT_CONCURRENCY);

    match node_type {
        NodeType::Relay => {
            processes.insert(
                PacketPipelineProcesses::AckIn,
                hopr_utils::spawn_as_abortable!(
                    start_relay_incoming_ack_pipeline(
                        incoming_ack_rx,
                        ticket_events,
                        ticket_proc,
                        exit_ack_proc.clone(),
                        ssa_events.clone(),
                        ack_input_concurrency,
                    )
                    .in_current_span()
                    .with_current_subscriber()
                ),
            );
        }
        NodeType::Exit => {
            // Exit nodes still run the incoming acknowledgement pipeline (for future PIX use),
            // but only drain the stream — incoming acknowledgements are NOT forwarded to the
            // UnacknowledgedTicketProcessor because Exit nodes do not process tickets.
            let _ = (ticket_events, ticket_proc);
            processes.insert(
                PacketPipelineProcesses::AckIn,
                hopr_utils::spawn_as_abortable!(
                    start_exit_incoming_ack_pipeline(
                        incoming_ack_rx,
                        exit_ack_proc,
                        ssa_events,
                        ack_input_concurrency,
                    )
                    .in_current_span()
                    .with_current_subscriber()
                ),
            );
        }
        NodeType::Entry => {
            // Entry nodes do not process tickets, but they DO receive ticket acknowledgements
            // (they pay relays for forwarding). The queue must be actively drained so the
            // inbound dispatcher can keep sending without hitting `SendError(disconnected)`.
            let _ = (ticket_events, ticket_proc, ack_input_concurrency);
            processes.insert(
                PacketPipelineProcesses::AckIn,
                hopr_utils::spawn_as_abortable!(
                    start_drain_incoming_ack_pipeline(incoming_ack_rx)
                        .in_current_span()
                        .with_current_subscriber()
                ),
            );
        }
    }

    processes
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, num::NonZeroU8, sync::Mutex};

    use futures::channel::mpsc;
    use hopr_api::{
        chain::{ChainReadChannelOperations, ChannelSelector},
        types::{
            crypto_random::Randomizable,
            internal::channels::ChannelStatus,
            primitive::prelude::{Address, HoprBalance},
        },
    };
    use hopr_crypto_packet::prelude::PacketSignals;
    use hopr_ticket_manager::{HoprTicketFactory, MemoryStore};

    use super::*;

    /// Observe the span from inside the real encoding worker without requiring valid SPHINX packets.
    struct ContextTestEncoder {
        dispatch: tracing::Dispatch,
        next_hop: Option<OffchainPublicKey>,
    }

    #[cfg(feature = "tracing-context")]
    struct ContextTestDecoder {
        dispatch: tracing::Dispatch,
        peer: OffchainPublicKey,
        sessions: [HoprPseudonym; 2],
    }

    #[cfg(feature = "tracing-context")]
    impl PacketDecoder for ContextTestDecoder {
        type Error = std::io::Error;

        fn decode(&self, _: PeerId, data: Bytes) -> Result<IncomingPacket, IncomingPacketError<Self::Error>> {
            let marker = data.first().copied().ok_or_else(|| {
                IncomingPacketError::Undecodable(std::io::Error::other("missing context-test marker"))
            })?;
            tracing::dispatcher::with_default(&self.dispatch, || {
                tracing::debug!(marker, "actual decoder context");
            });
            if marker < 2 {
                let data = ApplicationData::new(1234u64, vec![marker])
                    .map_err(|error| IncomingPacketError::Undecodable(std::io::Error::other(error)))?;
                Ok(IncomingPacket::Final(Box::new(IncomingFinalPacket {
                    packet_tag: Default::default(),
                    previous_hop: self.peer,
                    sender: self.sessions[usize::from(marker)],
                    replied_on_surb: None,
                    plain_text: data.to_bytes().into(),
                    ack_key: HalfKey::default(),
                    info: Default::default(),
                })))
            } else if marker == 2 {
                Ok(IncomingPacket::Acknowledgement(Box::new(
                    IncomingAcknowledgementPacket {
                        packet_tag: Default::default(),
                        previous_hop: self.peer,
                        received_acks: vec![VerifiedAcknowledgement::random(&OffchainKeypair::random()).leak()],
                    },
                )))
            } else {
                Err(IncomingPacketError::Undecodable(std::io::Error::other(
                    "context-test decode failure",
                )))
            }
        }
    }

    #[cfg(feature = "tracing-context")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(routing_logs)]
    async fn incoming_packets_should_keep_context_through_decode_dispatch_and_ack_queues() -> anyhow::Result<()> {
        use anyhow::Context;

        let logs = crate::tests::support::Logs::default();
        logs.with_cpu_subscriber(logs.subscriber(tracing::Level::DEBUG), async {
            let peer = *OffchainKeypair::random().public();
            let sessions = [HoprPseudonym::random(), HoprPseudonym::random()];
            let dispatch = tracing::dispatcher::get_default(Clone::clone);
            let decoder = std::sync::Arc::new(ContextTestDecoder {
                dispatch: dispatch.clone(),
                peer,
                sessions,
            });
            let (app_tx, app_rx) = hopr_utils::network_types::crossfire_sink::bounded_sink_channel(4);
            let (ack_tx, ack_rx) = hopr_utils::network_types::crossfire_sink::bounded_sink_channel(4);
            start_incoming_packet_pipeline(
                (
                    futures::sink::drain(),
                    futures::stream::iter((0u8..4).map(move |marker| (PeerId::from(peer), Bytes::from(vec![marker])))),
                ),
                decoder,
                std::sync::Arc::new(ScriptedTicketProc::resolving_nothing()),
                futures::sink::drain(),
                (futures::sink::drain(), ContextSender::new(ack_tx)),
                ContextSender::new(app_tx).with_timeout(QUEUE_SEND_TIMEOUT),
                PeerProtocolCounterRegistry::default(),
                2,
                |key| peer_id_mapper().map_key_to_id(key),
            )
            .await;
            let messages = app_rx.collect::<Vec<_>>().await;
            assert_eq!(
                messages.len(),
                2,
                "failed decode and acknowledgements must not reach the app"
            );
            for (index, message) in messages.into_iter().enumerate() {
                assert_eq!(message.value.0, sessions[index]);
                assert_eq!(message.value.1.data.plain_text.as_ref(), [index as u8]);
                async {
                    tracing::debug!(index, "received session dispatch");
                }
                .instrument(message.into_parts().1)
                .await;
            }
            let acknowledgements = ack_rx.collect::<Vec<_>>().await;
            assert_eq!(acknowledgements.len(), 1);
            let tickets = ScriptedTicketProc {
                outcome: std::sync::Arc::new(move || {
                    tracing::dispatcher::with_default(&dispatch, || {
                        tracing::debug!("actual acknowledgement worker context");
                    });
                    Ok(Vec::new())
                }),
                calls: Default::default(),
            };
            start_relay_incoming_ack_pipeline(
                futures::stream::iter(acknowledgements),
                futures::sink::drain(),
                std::sync::Arc::new(tickets),
                std::sync::Arc::new(ScriptedExitProc::new(|| Ok(vec![])).never_pending()),
                futures::sink::drain(),
                2,
            )
            .await;

            let decoded = logs.records("actual decoder context");
            assert_eq!(decoded.len(), 4);
            assert!(
                decoded
                    .iter()
                    .all(|record| record.ancestry == ["transport.receive", "incoming_packet_decode"])
            );
            let workers = logs.records("actual acknowledgement worker context");
            assert_eq!(workers.len(), 1);
            assert_eq!(
                workers[0].ancestry,
                ["transport.receive", "transport.process", "incoming_ack_batch"]
            );
            assert!(!workers[0].fields.contains_key("peer"));
            let output = logs.output();
            let worker = output
                .lines()
                .find(|line| line.contains("actual acknowledgement worker context"))
                .context("missing acknowledgement worker output")?;
            assert!(
                worker.contains("packet_id=") && worker.contains(&peer.to_peerid_str()),
                "{worker}"
            );
            for (index, id) in sessions.iter().enumerate() {
                let line = output
                    .lines()
                    .find(|line| line.contains("received session dispatch") && line.contains(&format!("index={index}")))
                    .context("missing session dispatch output")?;
                assert!(line.contains(&id.to_string()) && line.contains("packet_id="), "{line}");
                assert!(!line.contains(&sessions[1 - index].to_string()), "{line}");
            }
            anyhow::Ok(())
        })?
    }

    /// Decoder that reports every packet as carrying an already accepted ticket index.
    struct DuplicateIndexDecoder {
        peer: OffchainPublicKey,
        ticket: Ticket,
        issuer: hopr_api::types::primitive::prelude::Address,
    }

    impl PacketDecoder for DuplicateIndexDecoder {
        type Error = std::io::Error;

        fn decode(&self, _: PeerId, _: Bytes) -> Result<IncomingPacket, IncomingPacketError<Self::Error>> {
            Err(IncomingPacketError::DuplicateTicketIndex(
                Box::new(self.peer),
                Box::new(self.ticket),
                self.issuer,
            ))
        }
    }

    /// A packet whose ticket index is already accepted is rejected with a ticket event and a random ack, and is not
    /// forwarded.
    #[tokio::test]
    async fn duplicate_ticket_index_emits_rejection_and_random_ack_without_forwarding() -> anyhow::Result<()> {
        use hopr_api::types::{
            crypto::prelude::{ChainKeypair, Hash},
            internal::prelude::{TicketBuilder, WinningProbability},
            primitive::prelude::{Address, BytesRepresentable},
        };

        let peer = *OffchainKeypair::random().public();
        let issuer = ChainKeypair::random().public().to_address();
        let ticket = *TicketBuilder::default()
            .amount(10)
            .counterparty(Address::new(&[10u8; Address::SIZE]))
            .eth_challenge(Default::default())
            .win_prob(WinningProbability::ALWAYS)
            .channel_epoch(1)
            .index(7)
            .build_signed(&ChainKeypair::random(), &Hash::default())?
            .verified_ticket();
        let decoder = std::sync::Arc::new(DuplicateIndexDecoder { peer, ticket, issuer });

        let (events_tx, events_rx) = mpsc::unbounded();
        let (ack_out_tx, ack_out_rx) = mpsc::unbounded();
        let (ack_in_tx, ack_in_rx) = mpsc::unbounded();
        let (app_tx, app_rx) = hopr_utils::network_types::crossfire_sink::bounded_sink_channel(4);
        start_incoming_packet_pipeline(
            (
                futures::sink::drain(),
                futures::stream::iter([(PeerId::from(peer), Bytes::from_static(&[0]))]),
            ),
            decoder,
            std::sync::Arc::new(ScriptedTicketProc::resolving_nothing()),
            events_tx,
            (ack_out_tx, ack_in_tx),
            ContextSender::new(app_tx).with_timeout(QUEUE_SEND_TIMEOUT),
            PeerProtocolCounterRegistry::default(),
            1,
            |key| peer_id_mapper().map_key_to_id(key),
        )
        .await;

        let events = events_rx.collect::<Vec<_>>().await;
        assert!(
            matches!(events.as_slice(), [TicketEvent::RejectedTicket(t, Some(i))] if *i == issuer && t.index == 7),
            "{events:?}"
        );
        let acks = ack_out_rx.collect::<Vec<_>>().await;
        assert!(matches!(acks.as_slice(), [(sender, None)] if *sender == peer));
        assert!(ack_in_rx.collect::<Vec<_>>().await.is_empty());
        assert!(app_rx.collect::<Vec<_>>().await.is_empty());
        Ok(())
    }

    /// A wire sink that never becomes ready, so the timeout drops every packet.
    #[derive(Clone)]
    struct NeverReady;

    impl futures::Sink<(PeerId, Bytes)> for NeverReady {
        type Error = std::convert::Infallible;

        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Pending
        }

        fn start_send(self: std::pin::Pin<&mut Self>, _: (PeerId, Bytes)) -> Result<(), Self::Error> {
            unreachable!("the sink is never ready")
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// A sink that takes the first packet and then blocks: only that one counts for the judge.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(routing_logs)]
    async fn outgoing_encoder_should_count_only_the_packets_the_queue_took_before_it_blocked() -> anyhow::Result<()> {
        let next_hop = *OffchainKeypair::random().public();
        let input = (0..2u8)
            .map(|marker| {
                let data = ApplicationDataOut::with_no_packet_info(ApplicationData::new(1234u64, vec![marker])?);
                let path = hopr_api::types::internal::path::ValidatedPath::direct(
                    *OffchainKeypair::random().public(),
                    ChainKeypair::random().public().to_address(),
                );
                anyhow::Ok(WithContext::new(
                    (ResolvedTransportRouting::forward_only(path), data),
                    tracing::Span::none(),
                ))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let encoder = std::sync::Arc::new(ContextTestEncoder {
            dispatch: tracing::dispatcher::get_default(Clone::clone),
            next_hop: Some(next_hop),
        });
        let counters = PeerProtocolCounterRegistry::default();
        // One slot for the sender and nobody reading: the second packet times out.
        let (wire_tx, _wire_rx) = mpsc::channel(0);
        start_outgoing_packet_pipeline(
            futures::stream::iter(input),
            encoder,
            None::<NopExitAcknowledgementShareProcessor>,
            wire_tx.with_timeout(QUEUE_SEND_TIMEOUT),
            counters.clone(),
            2,
        )
        .await;
        let peer = counters.get_or_create(&next_hop);
        assert_eq!(peer.totals().0, 1);
        assert_eq!(peer.take_sent(), 2);
        Ok(())
    }

    /// The flush counter counts a packet when it is encoded; the judge's total only when the send
    /// queue takes it, so a packet the queue drops after its timeout is not held against the peer.
    #[rstest::rstest]
    #[case(true)]
    #[case(false)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(routing_logs)]
    async fn outgoing_encoder_should_count_a_packet_for_the_judge_only_when_the_queue_takes_it(
        #[case] accepts: bool,
    ) -> anyhow::Result<()> {
        let next_hop = *OffchainKeypair::random().public();
        let input = (0..2u8)
            .map(|marker| {
                let data = ApplicationDataOut::with_no_packet_info(ApplicationData::new(1234u64, vec![marker])?);
                let path = hopr_api::types::internal::path::ValidatedPath::direct(
                    *OffchainKeypair::random().public(),
                    ChainKeypair::random().public().to_address(),
                );
                anyhow::Ok(WithContext::new(
                    (ResolvedTransportRouting::forward_only(path), data),
                    tracing::Span::none(),
                ))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let encoder = std::sync::Arc::new(ContextTestEncoder {
            dispatch: tracing::dispatcher::get_default(Clone::clone),
            next_hop: Some(next_hop),
        });
        let counters = PeerProtocolCounterRegistry::default();
        let (wire_tx, wire_rx) = mpsc::channel(2);
        if accepts {
            start_outgoing_packet_pipeline(
                futures::stream::iter(input),
                encoder,
                None::<NopExitAcknowledgementShareProcessor>,
                wire_tx.with_timeout(QUEUE_SEND_TIMEOUT),
                counters.clone(),
                2,
            )
            .await;
            assert_eq!(wire_rx.collect::<Vec<_>>().await.len(), 2);
        } else {
            start_outgoing_packet_pipeline(
                futures::stream::iter(input),
                encoder,
                None::<NopExitAcknowledgementShareProcessor>,
                NeverReady.with_timeout(QUEUE_SEND_TIMEOUT),
                counters.clone(),
                2,
            )
            .await;
        }
        let peer = counters.get_or_create(&next_hop);
        assert_eq!(peer.totals().0, if accepts { 2 } else { 0 });
        assert_eq!(peer.take_sent(), 2, "the flush counter counts every encoded packet");
        Ok(())
    }

    impl PacketEncoder for ContextTestEncoder {
        type Error = std::io::Error;

        fn encode_packet<T: AsRef<[u8]> + Send + 'static, S: Into<PacketSignals> + Send + 'static>(
            &self,
            data: T,
            _: ResolvedTransportRouting<HoprSurb>,
            _: S,
            _: Option<u8>,
        ) -> Result<OutgoingPacket, Self::Error> {
            // Production uses a global subscriber; install this test's scoped one on the worker.
            tracing::dispatcher::with_default(&self.dispatch, || {
                let marker = data.as_ref().last().copied();
                tracing::debug!(?marker, "actual encoder context");
            });
            if let Some(next_hop) = self.next_hop {
                Ok(OutgoingPacket {
                    next_hop,
                    ack_challenge: HalfKeyChallenge::default(),
                    encrypted_pix_share: None,
                    data: Bytes::copy_from_slice(data.as_ref()),
                    minted_surbs: Vec::new(),
                    forward_receipt_tag: None,
                })
            } else {
                Err(std::io::Error::other("context test stops after encoding entry"))
            }
        }

        fn encode_acknowledgements(
            &self,
            acks: &[VerifiedAcknowledgement],
            _: &OffchainPublicKey,
        ) -> Result<OutgoingPacket, Self::Error> {
            tracing::dispatcher::with_default(&self.dispatch, || {
                tracing::debug!(count = acks.len(), "actual acknowledgement encoder context");
            });
            Ok(OutgoingPacket {
                next_hop: self
                    .next_hop
                    .ok_or_else(|| std::io::Error::other("missing acknowledgement destination"))?,
                ack_challenge: HalfKeyChallenge::default(),
                encrypted_pix_share: None,
                data: Bytes::new(),
                minted_surbs: Vec::new(),
                forward_receipt_tag: None,
            })
        }
    }

    /// Each role starts all four workers, delivers application data and drains acknowledgements appropriately.
    #[cfg(feature = "tracing-context")]
    #[rstest::rstest]
    #[case::entry(NodeType::Entry)]
    #[case::exit(NodeType::Exit)]
    #[case::relay(NodeType::Relay)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(routing_logs)]
    async fn packet_workers_deliver_messages_and_process_acks_for_their_role(
        #[case] role: NodeType,
    ) -> anyhow::Result<()> {
        use anyhow::Context;

        let logs = crate::tests::support::Logs::default();
        logs.with_cpu_subscriber(logs.subscriber(tracing::Level::DEBUG), async {
            let key = OffchainKeypair::random();
            let peer = *key.public();
            let session = HoprPseudonym::random();
            let dispatch = tracing::dispatcher::get_default(Clone::clone);
            let (wire_tx, wire_rx) = mpsc::channel(8);
            let (app_tx, app_rx) = mpsc::channel(8);
            let (ssa_tx, ssa_rx) = mpsc::channel(8);
            let tickets = ScriptedTicketProc::resolving_nothing();
            let ssa_id = SsaId::new(session, 1.try_into()?);
            let shares = ScriptedExitProc::new(move || Ok(vec![HoprShareResolution::AlmostRecoveredSsa(ssa_id)]));
            let outgoing = ApplicationDataOut::with_no_packet_info(ApplicationData::new(1234u64, vec![9])?);
            let expected_outgoing = outgoing.data.to_bytes();
            let path = hopr_api::types::internal::path::ValidatedPath::direct(
                peer,
                ChainKeypair::random().public().to_address(),
            );
            let processes = run_packet_pipeline_inner(
                role,
                key,
                (
                    wire_tx,
                    futures::stream::iter([0u8, 2].map(|marker| (peer.into(), Bytes::from(vec![marker])))),
                ),
                (
                    ContextTestEncoder {
                        dispatch: dispatch.clone(),
                        next_hop: Some(peer),
                    },
                    ContextTestDecoder {
                        dispatch,
                        peer,
                        sessions: [session, HoprPseudonym::random()],
                    },
                ),
                tickets.clone(),
                shares.clone(),
                futures::sink::drain(),
                ssa_tx,
                PacketPipelineConfig::default(),
                (
                    app_tx,
                    futures::stream::iter([(ResolvedTransportRouting::forward_only(path), outgoing)]),
                ),
                PeerProtocolCounterRegistry::default(),
            );
            for worker in [
                PacketPipelineProcesses::MsgIn,
                PacketPipelineProcesses::MsgOut,
                PacketPipelineProcesses::AckIn,
                PacketPipelineProcesses::AckOut,
            ] {
                assert!(processes.contains(&worker), "missing worker {worker:?} for {role:?}");
            }
            let (app, wire, resolutions) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                futures::join!(
                    app_rx.collect::<Vec<_>>(),
                    wire_rx.collect::<Vec<_>>(),
                    ssa_rx.collect::<Vec<_>>()
                )
            })
            .await
            .context("all workers must drain finite input and close their outputs")?;
            assert_eq!(app.len(), 1);
            assert_eq!(app[0].0, session);
            assert_eq!(app[0].1.data.plain_text.as_ref(), [0]);
            assert!(
                wire.iter().any(
                    |(target, bytes)| *target == PeerId::from(peer) && bytes.as_ref() == expected_outgoing.as_ref()
                )
            );
            assert_eq!(tickets.calls(), usize::from(role == NodeType::Relay));
            assert_eq!(shares.calls(), usize::from(role != NodeType::Entry));
            assert_eq!(resolutions.len(), usize::from(role != NodeType::Entry));
            if role != NodeType::Entry {
                assert_eq!(resolutions[0], HoprShareResolution::AlmostRecoveredSsa(ssa_id));
            }
            anyhow::Ok(())
        })?
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(routing_logs)]
    async fn acknowledgement_batches_should_link_all_packets_without_changing_grouping() -> anyhow::Result<()> {
        let logs = crate::tests::support::Logs::default();
        logs.with_cpu_subscriber(logs.subscriber(tracing::Level::DEBUG), async {
            let key = OffchainKeypair::random();
            let peer = *key.public();
            let messages = ["packet.one", "packet.two"];
            let spans = [
                tracing::debug_span!("packet.one", packet_id = 1),
                tracing::debug_span!("packet.two", packet_id = 2),
            ];
            let input = spans
                .into_iter()
                .map(move |span| WithContext::new((peer, Some(HalfKey::default())), span))
                .collect::<Vec<_>>();
            let (wire_tx, wire_rx) = mpsc::channel(4);
            start_outgoing_ack_pipeline(
                futures::stream::iter(input),
                std::sync::Arc::new(ContextTestEncoder {
                    dispatch: tracing::dispatcher::get_default(Clone::clone),
                    next_hop: Some(peer),
                }),
                AcknowledgementPipelineConfig::default(),
                key,
                wire_tx,
            )
            .await;
            assert_eq!(
                wire_rx.collect::<Vec<_>>().await.len(),
                1,
                "same-peer acknowledgements must stay batched"
            );
            let encoded = logs.records("actual acknowledgement encoder context");
            assert_eq!(encoded.len(), 1);
            assert_eq!(encoded[0].fields["count"], "2");
            assert_eq!(encoded[0].ancestry, ["outgoing_ack_batch"]);
            for cause in messages {
                assert!(logs.causes().contains(&("outgoing_ack_batch", cause)));
            }
            anyhow::Ok(())
        })?
    }

    struct PerPeerAckCountEncoder;

    impl PacketEncoder for PerPeerAckCountEncoder {
        type Error = std::io::Error;

        fn encode_packet<T: AsRef<[u8]> + Send + 'static, S: Into<PacketSignals> + Send + 'static>(
            &self,
            _: T,
            _: ResolvedTransportRouting<HoprSurb>,
            _: S,
            _: Option<u8>,
        ) -> Result<OutgoingPacket, Self::Error> {
            unreachable!()
        }

        fn encode_acknowledgements(
            &self,
            acks: &[VerifiedAcknowledgement],
            destination: &OffchainPublicKey,
        ) -> Result<OutgoingPacket, Self::Error> {
            let count = u8::try_from(acks.len())
                .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "ack batch exceeds u8::MAX"))?;
            Ok(OutgoingPacket {
                next_hop: *destination,
                ack_challenge: Default::default(),
                data: Bytes::from(vec![count]),
                encrypted_pix_share: None,
                minted_surbs: Vec::new(),
                forward_receipt_tag: None,
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn full_ack_batch_flushes_immediately_without_waiting_for_interval() -> anyhow::Result<()> {
        use anyhow::Context as _;

        let key = OffchainKeypair::random();
        let peer = *key.public();
        let (mut ack_tx, ack_rx) = mpsc::channel(64);
        let (wire_tx, mut wire_rx) = mpsc::channel(16);

        let cfg = AcknowledgementPipelineConfig {
            // Very long interval: must NOT wait for it once MAX_ACKNOWLEDGEMENTS_BATCH_SIZE is reached.
            ack_buffer_interval: std::time::Duration::from_secs(10),
            ..Default::default()
        };

        let pipeline = tokio::spawn(start_outgoing_ack_pipeline(
            ack_rx,
            std::sync::Arc::new(PerPeerAckCountEncoder),
            cfg,
            key,
            wire_tx,
        ));

        for _ in 0..MAX_ACKNOWLEDGEMENTS_BATCH_SIZE {
            ack_tx
                .send(WithContext::new(
                    (peer, Some(HalfKey::default())),
                    tracing::Span::none(),
                ))
                .await?;
        }

        // Keep ack_tx open so the only trigger is hitting MAX_ACKNOWLEDGEMENTS_BATCH_SIZE.
        let batch = tokio::time::timeout(std::time::Duration::from_millis(500), wire_rx.next())
            .await
            .context("full batch did not flush before ack_buffer_interval")?
            .context("wire_rx closed early")?;
        assert_eq!(batch.0, peer.into());
        assert_eq!(
            batch.1.as_ref(),
            &[u8::try_from(MAX_ACKNOWLEDGEMENTS_BATCH_SIZE)?],
            "expected exactly MAX_ACKNOWLEDGEMENTS_BATCH_SIZE acks in the flushed batch"
        );

        drop(ack_tx);
        pipeline.await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn multi_peer_acks_flush_independently_on_full_or_deadline() -> anyhow::Result<()> {
        use anyhow::Context as _;

        let key = OffchainKeypair::random();
        let peer_a = *OffchainKeypair::random().public();
        let peer_b = *OffchainKeypair::random().public();
        let (mut ack_tx, ack_rx) = mpsc::channel(128);
        let (wire_tx, mut wire_rx) = mpsc::channel(16);

        let interval = std::time::Duration::from_millis(120);
        let cfg = AcknowledgementPipelineConfig {
            ack_buffer_interval: interval,
            ..Default::default()
        };

        let pipeline = tokio::spawn(start_outgoing_ack_pipeline(
            ack_rx,
            std::sync::Arc::new(PerPeerAckCountEncoder),
            cfg,
            key,
            wire_tx,
        ));

        let peer_b_queued_at = std::time::Instant::now();
        // Send 3 acks for peer B, then a full batch of 33 for peer A.
        for _ in 0..3 {
            ack_tx
                .send(WithContext::new(
                    (peer_b, Some(HalfKey::default())),
                    tracing::Span::none(),
                ))
                .await?;
        }
        for _ in 0..MAX_ACKNOWLEDGEMENTS_BATCH_SIZE {
            ack_tx
                .send(WithContext::new(
                    (peer_a, Some(HalfKey::default())),
                    tracing::Span::none(),
                ))
                .await?;
        }

        // Peer A must arrive immediately (well before the 120 ms deadline) with all 33 acks.
        let first = tokio::time::timeout(std::time::Duration::from_millis(80), wire_rx.next())
            .await
            .context("peer A full batch did not flush immediately")?
            .context("wire_rx closed early")?;
        assert_eq!(first.0, peer_a.into());
        assert_eq!(first.1.as_ref(), &[u8::try_from(MAX_ACKNOWLEDGEMENTS_BATCH_SIZE)?]);

        // Peer B must arrive after its deadline (not prematurely when peer A flushed) with its 3 acks.
        let second = tokio::time::timeout(std::time::Duration::from_millis(500), wire_rx.next())
            .await
            .context("peer B partial batch did not flush on deadline")?
            .context("wire_rx closed early")?;
        let elapsed_b = peer_b_queued_at.elapsed();
        assert_eq!(second.0, peer_b.into());
        assert_eq!(second.1.as_ref(), &[3u8]);
        assert!(
            elapsed_b >= std::time::Duration::from_millis(100),
            "peer B flushed prematurely after {elapsed_b:?} (interval={interval:?})"
        );

        drop(ack_tx);
        pipeline.await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn continuous_acks_for_hot_peer_do_not_starve_expired_peer_deadline() -> anyhow::Result<()> {
        use anyhow::Context as _;

        let key = OffchainKeypair::random();
        let hot_peer = *OffchainKeypair::random().public();
        let cold_peer = *OffchainKeypair::random().public();
        let (wire_tx, mut wire_rx) = mpsc::channel(64);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let deadline_cutoff = std::time::Instant::now() + std::time::Duration::from_secs(2);

        // Stream that yields one ack for `cold_peer` and then keeps `hot_peer` continuously
        // `Poll::Ready` (never returning `Poll::Pending`) until stopped, so the timer branch is
        // never reached and only the pre-poll expiry check in `PerPeerAckBatchStream` can emit
        // `cold_peer`.
        struct ContinuousHotStream {
            cold_peer: Option<OffchainPublicKey>,
            hot_peer: OffchainPublicKey,
            stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
            cutoff: std::time::Instant,
        }
        impl futures::Stream for ContinuousHotStream {
            type Item = WithContext<(OffchainPublicKey, Option<HalfKey>)>;

            fn poll_next(
                mut self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Option<Self::Item>> {
                if let Some(cold) = self.cold_peer.take() {
                    return std::task::Poll::Ready(Some(WithContext::new(
                        (cold, Some(HalfKey::default())),
                        tracing::Span::none(),
                    )));
                }
                if self.stop.load(std::sync::atomic::Ordering::Relaxed) || std::time::Instant::now() >= self.cutoff {
                    return std::task::Poll::Ready(None);
                }
                std::task::Poll::Ready(Some(WithContext::new(
                    (self.hot_peer, Some(HalfKey::default())),
                    tracing::Span::none(),
                )))
            }
        }

        let cfg = AcknowledgementPipelineConfig {
            ack_buffer_interval: std::time::Duration::from_millis(80),
            ..Default::default()
        };

        let ack_stream = ContinuousHotStream {
            cold_peer: Some(cold_peer),
            hot_peer,
            stop: stop.clone(),
            cutoff: deadline_cutoff,
        };

        let pipeline = tokio::spawn(start_outgoing_ack_pipeline(
            ack_stream,
            std::sync::Arc::new(PerPeerAckCountEncoder),
            cfg,
            key,
            wire_tx,
        ));

        let cold_peer_id: PeerId = cold_peer.into();
        let found_cold = tokio::time::timeout(std::time::Duration::from_millis(500), async {
            while let Some((peer, payload)) = wire_rx.next().await {
                if peer == cold_peer_id {
                    return Some(payload);
                }
            }
            None
        })
        .await
        .context("cold_peer deadline batch starved under hot_peer load")?;

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(found_cold.as_deref(), Some(&[1u8][..]));

        // Drain any already-buffered hot batches so the pipeline exits cleanly.
        drop(wire_rx);
        pipeline.await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unrepresentable_ack_buffer_interval_does_not_panic_and_still_flushes_full_and_eof() -> anyhow::Result<()> {
        use anyhow::Context as _;

        let key = OffchainKeypair::random();
        let peer_a = *OffchainKeypair::random().public();
        let peer_b = *OffchainKeypair::random().public();
        let (mut ack_tx, ack_rx) = mpsc::channel(64);
        let (wire_tx, mut wire_rx) = mpsc::channel(16);

        let cfg = AcknowledgementPipelineConfig {
            ack_buffer_interval: std::time::Duration::MAX,
            ..Default::default()
        };

        let pipeline = tokio::spawn(start_outgoing_ack_pipeline(
            ack_rx,
            std::sync::Arc::new(PerPeerAckCountEncoder),
            cfg,
            key,
            wire_tx,
        ));

        ack_tx
            .send(WithContext::new(
                (peer_b, Some(HalfKey::default())),
                tracing::Span::none(),
            ))
            .await?;
        for _ in 0..MAX_ACKNOWLEDGEMENTS_BATCH_SIZE {
            ack_tx
                .send(WithContext::new(
                    (peer_a, Some(HalfKey::default())),
                    tracing::Span::none(),
                ))
                .await?;
        }

        let first = tokio::time::timeout(std::time::Duration::from_millis(500), wire_rx.next())
            .await
            .context("full batch did not flush with Duration::MAX interval")?
            .context("wire_rx closed early")?;
        assert_eq!(first.0, peer_a.into());
        assert_eq!(first.1.as_ref(), &[u8::try_from(MAX_ACKNOWLEDGEMENTS_BATCH_SIZE)?]);

        // Closing the input must still flush the partial batch for peer B.
        drop(ack_tx);
        let second = tokio::time::timeout(std::time::Duration::from_millis(500), wire_rx.next())
            .await
            .context("partial batch did not flush on EOF with Duration::MAX interval")?
            .context("wire_rx closed early")?;
        assert_eq!(second.0, peer_b.into());
        assert_eq!(second.1.as_ref(), &[1u8]);

        pipeline.await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn asymmetric_endpoints_flush_outgoing_partial_batches_on_their_own_ack_buffer_interval() -> anyhow::Result<()>
    {
        use anyhow::Context as _;

        let key_a = OffchainKeypair::random();
        let key_b = OffchainKeypair::random();
        let peer_a = *key_a.public();
        let peer_b = *key_b.public();

        let (mut ack_tx_a, ack_rx_a) = mpsc::channel(32);
        let (mut ack_tx_b, ack_rx_b) = mpsc::channel(32);
        let (wire_tx_a, wire_rx_a_to_b) = mpsc::channel(16);
        let (wire_tx_b, wire_rx_b_to_a) = mpsc::channel(16);

        let interval_a = std::time::Duration::from_millis(200);
        let interval_b = std::time::Duration::from_millis(50);

        let pipeline_a = tokio::spawn(start_outgoing_ack_pipeline(
            ack_rx_a,
            std::sync::Arc::new(PerPeerAckCountEncoder),
            AcknowledgementPipelineConfig {
                ack_buffer_interval: interval_a,
                ..Default::default()
            },
            key_a,
            wire_tx_a,
        ));
        let pipeline_b = tokio::spawn(start_outgoing_ack_pipeline(
            ack_rx_b,
            std::sync::Arc::new(PerPeerAckCountEncoder),
            AcknowledgementPipelineConfig {
                ack_buffer_interval: interval_b,
                ..Default::default()
            },
            key_b,
            wire_tx_b,
        ));

        // Record each batch's arrival in a task dedicated to its wire, so a stall in the test task
        // neither reorders nor delays the measurements.
        let stamp = |mut wire: mpsc::Receiver<(PeerId, Bytes)>| {
            let (tx, rx) = mpsc::unbounded();
            tokio::spawn(async move {
                while let Some(batch) = wire.next().await {
                    if tx.unbounded_send((std::time::Instant::now(), batch)).is_err() {
                        break;
                    }
                }
            });
            rx
        };
        let mut arrivals_a_to_b = stamp(wire_rx_a_to_b);
        let mut arrivals_b_to_a = stamp(wire_rx_b_to_a);

        // Run two rounds while keeping both input streams open, proving each endpoint's own
        // `ack_buffer_interval` independently governs its outgoing partial batches in both
        // directions (and across timer resets).
        for (a_count, b_count) in [(2u8, 3u8), (1u8, 4u8)] {
            let round_start = std::time::Instant::now();
            for _ in 0..a_count {
                ack_tx_a
                    .send(WithContext::new(
                        (peer_b, Some(HalfKey::default())),
                        tracing::Span::none(),
                    ))
                    .await?;
            }
            for _ in 0..b_count {
                ack_tx_b
                    .send(WithContext::new(
                        (peer_a, Some(HalfKey::default())),
                        tracing::Span::none(),
                    ))
                    .await?;
            }

            // Each endpoint's partial batch must flush on its own interval. The upper bound on B
            // separates its 50 ms override from A's 200 ms, so an ignored override fails here.
            let (b_at, b_batch) = tokio::time::timeout(std::time::Duration::from_secs(1), arrivals_b_to_a.next())
                .await
                .context("endpoint B did not flush its partial batch")?
                .context("wire_rx_b_to_a closed early")?;
            let b_elapsed = b_at.duration_since(round_start);
            assert_eq!(b_batch.0, peer_a.into());
            assert_eq!(b_batch.1.as_ref(), &[b_count]);
            assert!(
                (std::time::Duration::from_millis(40)..std::time::Duration::from_millis(150)).contains(&b_elapsed),
                "endpoint B flushed after {b_elapsed:?}, outside its interval {interval_b:?}"
            );

            let (a_at, a_batch) = tokio::time::timeout(std::time::Duration::from_secs(1), arrivals_a_to_b.next())
                .await
                .context("endpoint A did not flush its partial batch")?
                .context("wire_rx_a_to_b closed early")?;
            let a_elapsed = a_at.duration_since(round_start);
            assert_eq!(a_batch.0, peer_b.into());
            assert_eq!(a_batch.1.as_ref(), &[a_count]);
            assert!(
                (std::time::Duration::from_millis(180)..std::time::Duration::from_millis(500)).contains(&a_elapsed),
                "endpoint A flushed after {a_elapsed:?}, outside its interval {interval_a:?}"
            );
        }

        drop(ack_tx_a);
        drop(ack_tx_b);
        pipeline_a.await?;
        pipeline_b.await?;
        Ok(())
    }

    #[rstest::rstest]
    #[case(true, false, false)]
    #[case(false, false, false)]
    #[case(true, true, false)]
    #[case(true, false, true)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(routing_logs)]
    async fn outgoing_encoder_should_enter_each_queued_messages_session(
        #[case] succeeds: bool,
        #[case] wire_closed: bool,
        #[case] filtered: bool,
    ) -> anyhow::Result<()> {
        use anyhow::Context as _;

        use crate::{tests::support::Logs, trace_context::WithContext};

        let logs = Logs::default();
        let subscriber = logs.subscriber_disabling_spans(
            tracing::Level::DEBUG,
            if filtered { &["transport.encode"] } else { &[] },
        );
        logs.with_cpu_subscriber(subscriber, async {
            let mut input = Vec::new();
            // A single packet makes cancellation after a wire error deterministic.
            let markers: &[u8] = if wire_closed { &[11] } else { &[11, 22] };
            for &marker in markers {
                let span = tracing::debug_span!("session", session_id = marker);
                let data = ApplicationDataOut::with_no_packet_info(ApplicationData::new(1234u64, vec![marker])?);
                let path = hopr_api::types::internal::path::ValidatedPath::direct(
                    *OffchainKeypair::random().public(),
                    ChainKeypair::random().public().to_address(),
                );
                input.push(WithContext::new(
                    (ResolvedTransportRouting::forward_only(path), data),
                    span,
                ));
            }
            let next_hop = *OffchainKeypair::random().public();
            let encoder = std::sync::Arc::new(ContextTestEncoder {
                dispatch: tracing::dispatcher::get_default(Clone::clone),
                next_hop: succeeds.then_some(next_hop),
            });
            let counters = PeerProtocolCounterRegistry::default();
            let (wire_tx, wire_rx) = mpsc::channel(2);
            let wire_rx = (!wire_closed).then_some(wire_rx);
            start_outgoing_packet_pipeline(
                futures::stream::iter(input),
                encoder,
                None::<NopExitAcknowledgementShareProcessor>,
                wire_tx.with_timeout(QUEUE_SEND_TIMEOUT),
                counters.clone(),
                2,
            )
            .await;
            let delivered = if let Some(wire_rx) = wire_rx {
                wire_rx.collect::<Vec<_>>().await
            } else {
                Vec::new()
            };
            assert_eq!(
                delivered.len(),
                if succeeds && !wire_closed { markers.len() } else { 0 }
            );
            assert_eq!(
                counters.get_or_create(&next_hop).take_sent(),
                if succeeds { markers.len() as u64 } else { 0 }
            );
            assert_eq!(
                counters.get_or_create(&next_hop).totals().0,
                if succeeds && !wire_closed {
                    markers.len() as u64
                } else {
                    0
                },
                "a sink error is not counted for the judge"
            );
            for ((peer, data), marker) in delivered.iter().zip([11u8, 22]) {
                assert_eq!(*peer, PeerId::from(next_hop));
                assert_eq!(
                    data.last(),
                    Some(&marker),
                    "encoded messages must retain submission order"
                );
            }
            let events = logs.records("actual encoder context");
            assert_eq!(events.len(), markers.len());
            for event in events {
                assert_eq!(
                    event.ancestry,
                    if filtered {
                        vec!["session"]
                    } else {
                        vec!["session", "transport.encode"]
                    }
                );
            }
            let output = logs.output();
            for marker in markers {
                let line = output
                    .lines()
                    .find(|line| {
                        line.contains("actual encoder context") && line.contains(&format!("marker=Some({marker})"))
                    })
                    .context("missing encoding record")?;
                assert!(line.contains(&format!("session_id={marker}")), "wrong session: {line}");
            }
            assert_eq!(
                logs.records("long-running background task finished with error").len(),
                usize::from(wire_closed),
                "wire failures must terminate the pipeline with an error: {output}"
            );
            anyhow::Ok(())
        })?
    }

    /// A replayed packet must be alertable on its own: it is dropped before the packet is authenticated, which is a
    /// different condition from a ticket-processing failure.
    #[test]
    fn a_replay_has_its_own_rejection_metric_label() {
        assert_eq!(replay_rejection_metric_label(), "replay");
        assert_ne!(
            replay_rejection_metric_label(),
            "processing_error",
            "sharing the generic label would hide replays among ordinary drops"
        );
    }

    /// Regression guard for the 4.1.x relay throughput collapse (#8246 fallout).
    ///
    /// In production the Rayon pool is sized to `available_parallelism()/2`, so a 4-core node has a
    /// 2-thread pool. The old default `pool_thread_count - ENCODE_RESERVED_THREADS` evaluated to `0`
    /// there, clamped to `1`, decoding packets essentially one at a time. The per-stage concurrency
    /// default MUST instead track the CPU-derived deep queue and never collapse below the CPU count,
    /// independent of the (smaller) pool size.
    #[test]
    fn default_pipeline_concurrency_is_cpu_scaled() {
        // 4-core node: default is available_parallelism * 8 == 32, regardless of pool sizing.
        assert_eq!(
            default_pipeline_concurrency(4),
            4 * PIPELINE_CONCURRENCY_PER_CPU,
            "per-stage concurrency default must be the CPU-scaled deep queue",
        );
        // Never collapse below the CPU count on any small host.
        for cpus in 1..=16 {
            assert!(
                default_pipeline_concurrency(cpus) >= cpus,
                "concurrency default collapsed below CPU count for cpus={cpus}",
            );
        }
        // A degenerate `0` (available_parallelism unknown) still yields a working, non-zero queue.
        assert!(default_pipeline_concurrency(0) >= 1);
    }

    #[test]
    fn noop_exit_proc_has_no_pending_shares() {
        let noop = NopExitAcknowledgementShareProcessor;
        let dummy = *OffchainKeypair::random().public();
        assert!(
            !noop.has_pending_shares(&dummy),
            "NopExitAcknowledgementShareProcessor must always report no pending shares"
        );
    }

    /// The no-op processor stands in wherever a node is not an Exit, so it is on the hot path of
    /// every relay. Every method must succeed and do nothing — an error from any of them would be
    /// logged once per acknowledgement batch.
    #[test]
    fn noop_exit_proc_succeeds_on_every_method() -> anyhow::Result<()> {
        let noop = NopExitAcknowledgementShareProcessor;
        let peer = *OffchainKeypair::random().public();
        let ssa_id = SsaId::new(HoprPseudonym::random(), 1.try_into()?);

        assert_eq!(
            noop.new_exit_commitment(ssa_id, PixParams::try_new_for::<HoprPixSpec>(2, 2, 0)?)?,
            PixGroup::<HoprPixSpec>::default()
        );

        let state = noop.insert_coefficient_commitments(ssa_id, 0, None, std::iter::empty())?;
        assert_eq!(state, SsaCommitmentState::new(ssa_id));

        noop.retire_ssa(ssa_id);

        noop.insert_encrypted_share(
            &peer,
            HalfKey::random().to_challenge()?,
            TaggedEncryptedPartialSsaShare {
                pseudonym: HoprPseudonym::random(),
                nonce: Default::default(),
                partial_share: Default::default(),
            },
        )?;

        assert!(noop.acknowledge_shares(peer, vec![])?.is_empty());

        // `is_expected_error` keeps its trait default of `false`, which the no-op processor does not
        // override: `Infallible` has no value to classify, so nothing can ever be downgraded to a
        // debug log. (`has_pending_shares` *is* overridden — asserted above.)
        Ok(())
    }

    /// A processor whose `acknowledge_shares` returns whatever the test wants, so the four arms of
    /// the exit acknowledgement pipeline can each be reached.
    #[derive(Clone)]
    struct ScriptedExitProc {
        outcome: std::sync::Arc<dyn Fn() -> Result<Vec<HoprShareResolution>, ScriptedError> + Send + Sync>,
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        /// What `has_pending_shares` reports. A field rather than a wrapper type, so the pipeline's
        /// guard can be exercised without a second processor whose only difference is one method
        /// and which would drift out of step every time the trait grows one.
        pending: bool,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
    enum ScriptedError {
        #[error("nothing was expected from this peer")]
        Expected,
        #[error("the reconstructor is broken")]
        Unexpected,
    }

    impl ScriptedExitProc {
        fn new(outcome: impl Fn() -> Result<Vec<HoprShareResolution>, ScriptedError> + Send + Sync + 'static) -> Self {
            Self {
                outcome: std::sync::Arc::new(outcome),
                calls: Default::default(),
                pending: true,
            }
        }

        /// Reports no pending shares, so the pipeline's cheap guard short-circuits.
        fn never_pending(mut self) -> Self {
            self.pending = false;
            self
        }

        fn calls(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl ExitAcknowledgementShareProcessor<HoprPixSpec> for ScriptedExitProc {
        type Error = ScriptedError;

        fn has_pending_shares(&self, _: &OffchainPublicKey) -> bool {
            self.pending
        }

        fn is_expected_error(&self, error: &Self::Error) -> bool {
            matches!(error, ScriptedError::Expected)
        }

        fn new_exit_commitment(
            &self,
            _: SsaId<HoprPseudonym>,
            _: PixParams,
        ) -> Result<PixGroup<HoprPixSpec>, Self::Error> {
            Ok(PixGroup::<HoprPixSpec>::default())
        }

        fn insert_coefficient_commitments(
            &self,
            ssa_id: SsaId<SimplePseudonym>,
            _: CoefficientIndex,
            _: Option<SsaCommitmentProof<HoprPixSpec>>,
            _: impl Iterator<Item = (PolynomialIndex, PixGroupRepr<HoprPixSpec>)>,
        ) -> Result<HoprSsaCommitmentState, Self::Error> {
            Ok(SsaCommitmentState::new(ssa_id))
        }

        fn retire_ssa(&self, _: SsaId<HoprPseudonym>) {}

        fn insert_encrypted_share(
            &self,
            _: &OffchainPublicKey,
            _: HalfKeyChallenge,
            _: TaggedEncryptedPartialSsaShare<HoprPixSpec>,
        ) -> Result<(), Self::Error> {
            Ok(())
        }

        fn acknowledge_shares(
            &self,
            _: OffchainPublicKey,
            _: Vec<Acknowledgement>,
        ) -> Result<Vec<HoprShareResolution>, Self::Error> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            (self.outcome)()
        }
    }

    fn one_batch() -> Vec<(OffchainPublicKey, Vec<Acknowledgement>)> {
        vec![(*OffchainKeypair::random().public(), vec![])]
    }

    async fn run_exit_pipeline(proc: ScriptedExitProc, evt: mpsc::Sender<HoprShareResolution>) -> ScriptedExitProc {
        start_exit_incoming_ack_pipeline(futures::stream::iter(one_batch()), proc.clone(), evt, 4).await;
        proc
    }

    /// Resolutions are forwarded to the event sink, and a dead sink is logged rather than
    /// propagated: the acknowledgement pipeline is a long-running task with nowhere to return to.
    #[tokio::test]
    async fn exit_ack_pipeline_survives_a_dead_resolution_sink() {
        let ssa_id = SsaId::new(HoprPseudonym::random(), 1.try_into().expect("non-zero"));
        let proc = ScriptedExitProc::new(move || Ok(vec![HoprShareResolution::AlmostRecoveredSsa(ssa_id)]));

        let (tx, rx) = mpsc::channel::<HoprShareResolution>(4);
        drop(rx);

        let proc = run_exit_pipeline(proc, tx).await;
        assert_eq!(proc.calls(), 1, "the batch must still have been processed");
    }

    #[tokio::test]
    async fn exit_ack_pipeline_forwards_resolutions_to_the_sink() -> anyhow::Result<()> {
        let ssa_id = SsaId::new(HoprPseudonym::random(), 1.try_into()?);
        let proc = ScriptedExitProc::new(move || Ok(vec![HoprShareResolution::AlmostRecoveredSsa(ssa_id)]));

        let (tx, mut rx) = mpsc::channel::<HoprShareResolution>(4);
        run_exit_pipeline(proc, tx).await;

        let received = rx
            .next()
            .await
            .ok_or_else(|| anyhow::anyhow!("no resolution forwarded"))?;
        assert_eq!(received, HoprShareResolution::AlmostRecoveredSsa(ssa_id));
        Ok(())
    }

    /// Both error kinds must keep the pipeline running; only their log level differs. An expected
    /// error means "no acks from this peer were pending", which is ordinary relay traffic.
    #[tokio::test]
    async fn exit_ack_pipeline_survives_both_error_kinds() {
        for error in [ScriptedError::Expected, ScriptedError::Unexpected] {
            let proc = ScriptedExitProc::new(move || Err(error));
            let (tx, _rx) = mpsc::channel::<HoprShareResolution>(4);
            let proc = run_exit_pipeline(proc, tx).await;
            assert_eq!(proc.calls(), 1, "{error:?} must not abort the pipeline");
        }
    }

    /// The cheap `has_pending_shares` check exists so a relay never pays for a thread-pool
    /// round-trip it has no shares for. If it says no, `acknowledge_shares` must not be called.
    #[tokio::test]
    async fn exit_ack_pipeline_skips_peers_with_no_pending_shares() {
        let proc = ScriptedExitProc::new(|| Ok(vec![])).never_pending();
        let (tx, _rx) = mpsc::channel::<HoprShareResolution>(4);
        let proc = run_exit_pipeline(proc, tx).await;

        assert_eq!(
            proc.calls(),
            0,
            "a peer with no pending shares must not reach the thread pool"
        );
    }

    /// A ticket processor with a scripted outcome, so the relay pipeline's ticket arm can be driven
    /// independently of its PIX arm.
    #[derive(Clone)]
    struct ScriptedTicketProc {
        outcome: std::sync::Arc<
            dyn Fn() -> Result<Vec<ResolvedAcknowledgement>, TicketAcknowledgementError<ScriptedError>> + Send + Sync,
        >,
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl ScriptedTicketProc {
        /// Acknowledges no ticket, which is what a relay reports for a batch that resolves nothing.
        /// The ticket arm is not what these tests are about — they only assert that it still runs.
        fn resolving_nothing() -> Self {
            Self {
                outcome: std::sync::Arc::new(|| Ok(Vec::new())),
                calls: Default::default(),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl UnacknowledgedTicketProcessor for ScriptedTicketProc {
        type Error = ScriptedError;

        fn insert_unacknowledged_ticket(
            &self,
            _: &OffchainPublicKey,
            _: HalfKeyChallenge,
            _: UnacknowledgedTicket,
        ) -> Result<(), Self::Error> {
            Ok(())
        }

        fn acknowledge_tickets(
            &self,
            _: OffchainPublicKey,
            _: Vec<Acknowledgement>,
        ) -> Result<Vec<ResolvedAcknowledgement>, TicketAcknowledgementError<Self::Error>> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            (self.outcome)()
        }
    }

    /// A single-acknowledgement batch, which is the smallest one that gets past the pipeline's
    /// empty-batch guard.
    fn one_ack_batch() -> Vec<(OffchainPublicKey, Vec<Acknowledgement>)> {
        vec![(
            *OffchainKeypair::random().public(),
            vec![VerifiedAcknowledgement::random(&OffchainKeypair::random()).leak()],
        )]
    }

    /// Runs the relay pipeline to completion over `batch` and hands both processors back so the
    /// test can assert on what each of them was asked to do.
    async fn run_relay_pipeline(
        tickets: ScriptedTicketProc,
        exit: ScriptedExitProc,
        ssa_evt: mpsc::Sender<HoprShareResolution>,
        batch: Vec<(OffchainPublicKey, Vec<Acknowledgement>)>,
    ) -> (ScriptedTicketProc, ScriptedExitProc) {
        // Kept alive for the duration of the run: a dropped receiver would turn every ticket
        // resolution into a send error, which is a different path than the one under test.
        let (ticket_evt, _ticket_rx) = mpsc::channel::<TicketEvent>(4);
        start_relay_incoming_ack_pipeline(
            futures::stream::iter(batch),
            ticket_evt,
            std::sync::Arc::new(tickets.clone()),
            std::sync::Arc::new(exit.clone()),
            ssa_evt,
            4,
        )
        .await;
        (tickets, exit)
    }

    /// A relay that is also the Exit for the peer has to do both jobs from a single ack batch:
    /// tickets and PIX shares are acknowledged concurrently, and the resolutions reach the SSA sink.
    #[tokio::test]
    async fn relay_ack_pipeline_acknowledges_tickets_and_shares_for_the_same_batch() -> anyhow::Result<()> {
        let ssa_id = SsaId::new(HoprPseudonym::random(), 1.try_into()?);
        let exit = ScriptedExitProc::new(move || Ok(vec![HoprShareResolution::AlmostRecoveredSsa(ssa_id)]));

        let (tx, mut rx) = mpsc::channel::<HoprShareResolution>(4);
        let (tickets, exit) =
            run_relay_pipeline(ScriptedTicketProc::resolving_nothing(), exit, tx, one_ack_batch()).await;

        assert_eq!(tickets.calls(), 1, "the ticket arm must run for every batch");
        assert_eq!(exit.calls(), 1, "a peer with pending shares must reach the share arm");
        assert_eq!(
            rx.next().await,
            Some(HoprShareResolution::AlmostRecoveredSsa(ssa_id)),
            "the recovered SSA must be forwarded to the sink"
        );
        Ok(())
    }

    /// The `has_pending_shares` guard is what keeps PIX off the hot path of an ordinary relay: with
    /// nothing pending, the batch must cost one thread-pool round-trip instead of two.
    #[tokio::test]
    async fn relay_ack_pipeline_skips_share_acknowledgement_without_pending_shares() {
        let exit = ScriptedExitProc::new(|| Ok(vec![])).never_pending();

        let (tx, mut rx) = mpsc::channel::<HoprShareResolution>(4);
        let (tickets, exit) =
            run_relay_pipeline(ScriptedTicketProc::resolving_nothing(), exit, tx, one_ack_batch()).await;

        assert_eq!(tickets.calls(), 1, "the ticket arm runs regardless of pending shares");
        assert_eq!(
            exit.calls(),
            0,
            "a peer with no pending shares must not reach the thread pool"
        );
        assert_eq!(rx.next().await, None, "a skipped share arm can resolve nothing");
    }

    /// An empty batch is dropped before either arm is reached — neither processor should be paid for
    /// a batch with nothing in it.
    #[tokio::test]
    async fn relay_ack_pipeline_ignores_empty_acknowledgement_batches() {
        let (tx, _rx) = mpsc::channel::<HoprShareResolution>(4);
        let (tickets, exit) = run_relay_pipeline(
            ScriptedTicketProc::resolving_nothing(),
            ScriptedExitProc::new(|| Ok(vec![])),
            tx,
            vec![(*OffchainKeypair::random().public(), vec![])],
        )
        .await;

        assert_eq!(tickets.calls(), 0);
        assert_eq!(exit.calls(), 0);
    }

    /// The two PIX error kinds differ only in log level. Neither may abort the pipeline, and neither
    /// may cost the ticket arm its batch — ticket acknowledgement is the relay's primary job.
    #[tokio::test]
    async fn relay_ack_pipeline_survives_both_pix_error_kinds() {
        for error in [ScriptedError::Expected, ScriptedError::Unexpected] {
            let (tx, _rx) = mpsc::channel::<HoprShareResolution>(4);
            let (tickets, exit) = run_relay_pipeline(
                ScriptedTicketProc::resolving_nothing(),
                ScriptedExitProc::new(move || Err(error)),
                tx,
                one_ack_batch(),
            )
            .await;

            assert_eq!(exit.calls(), 1, "{error:?} must not abort the pipeline");
            assert_eq!(tickets.calls(), 1, "{error:?} must not cost the ticket arm its batch");
        }
    }

    /// An empty resolution batch is the ordinary case for a peer whose shares are still incomplete:
    /// it must not be forwarded as an event.
    #[tokio::test]
    async fn relay_ack_pipeline_forwards_nothing_for_an_empty_resolution_batch() {
        let (tx, mut rx) = mpsc::channel::<HoprShareResolution>(4);
        let (_, exit) = run_relay_pipeline(
            ScriptedTicketProc::resolving_nothing(),
            ScriptedExitProc::new(|| Ok(vec![])),
            tx,
            one_ack_batch(),
        )
        .await;

        assert_eq!(exit.calls(), 1);
        assert_eq!(rx.next().await, None, "an empty batch must produce no event");
    }

    /// Like the exit pipeline, the relay pipeline is a long-running task with nowhere to return an
    /// error to: a dead SSA sink is logged and the batch is still processed.
    #[tokio::test]
    async fn relay_ack_pipeline_survives_a_dead_pix_resolution_sink() -> anyhow::Result<()> {
        let ssa_id = SsaId::new(HoprPseudonym::random(), 1.try_into()?);
        let (tx, rx) = mpsc::channel::<HoprShareResolution>(4);
        drop(rx);

        let (tickets, exit) = run_relay_pipeline(
            ScriptedTicketProc::resolving_nothing(),
            ScriptedExitProc::new(move || Ok(vec![HoprShareResolution::AlmostRecoveredSsa(ssa_id)])),
            tx,
            one_ack_batch(),
        )
        .await;

        assert_eq!(exit.calls(), 1, "the batch must still have been processed");
        assert_eq!(tickets.calls(), 1);
        Ok(())
    }

    /// Regression test for the Entry-node ack-sink bug.
    ///
    /// Before the fix, `NodeType::Entry` dropped `incoming_ack_rx` immediately at
    /// pipeline startup. Every subsequent call to `incoming_ack_tx.send(…)` then
    /// returned `SendError(disconnected)`, flooding logs with ~300 errors per run.
    ///
    /// `start_drain_incoming_ack_pipeline` must hold the receiver open for the
    /// lifetime of its task; once the sender side is dropped the task completes
    /// cleanly.
    #[tokio::test]
    async fn drain_pipeline_keeps_receiver_alive() {
        let (tx, rx) = mpsc::channel::<(OffchainPublicKey, Vec<Acknowledgement>)>(16);
        let drain = tokio::spawn(start_drain_incoming_ack_pipeline(rx));

        // Give the drain task a chance to start up.
        tokio::task::yield_now().await;

        // With the old code (drop receiver) tx.is_closed() would be true here.
        assert!(!tx.is_closed(), "drain task must hold the receiver alive");

        // Drop the sender — drain task should complete cleanly.
        drop(tx);
        drain
            .await
            .expect("drain task must finish cleanly after sender is dropped");
    }

    #[test_log::test(tokio::test)]
    async fn drain_pipeline_consumes_nonempty_and_empty_batches_under_backpressure() -> anyhow::Result<()> {
        let key = OffchainKeypair::random();
        let (mut tx, rx) = mpsc::channel(0);
        let drain = start_drain_incoming_ack_pipeline(rx);
        let send = async move {
            tx.send((*key.public(), vec![VerifiedAcknowledgement::random(&key).leak()]))
                .await?;
            tx.send((*key.public(), vec![])).await?;
            drop(tx);
            anyhow::Ok(())
        };

        let (sent, ()) =
            tokio::time::timeout(std::time::Duration::from_secs(5), futures::future::join(send, drain)).await?;
        sent?;
        Ok(())
    }

    /// Regression: the drain must complete cleanly when the sender is dropped (no deadlock/panic).
    #[tokio::test]
    async fn drain_pipeline_completes_on_empty_stream() {
        let (tx, rx) = mpsc::channel::<(OffchainPublicKey, Vec<Acknowledgement>)>(32);
        let drain = tokio::spawn(start_drain_incoming_ack_pipeline(rx));
        drop(tx);
        drain
            .await
            .expect("drain task must finish cleanly after sender is dropped");
    }

    /// A disconnected `futures::mpsc::Sender` must not panic; `send` returns `Err`.
    #[tokio::test]
    async fn disconnected_sender_returns_err_not_panic() {
        let (tx, rx) = mpsc::channel::<u8>(4);
        drop(rx);
        let mut tx2 = tx.clone();
        let result = tx2.send(42u8).await;
        assert!(result.is_err(), "send to disconnected receiver must return Err");
    }

    /// The `for_each` loop used in `SessionsManagement(0)` must not terminate when
    /// the receiver is dropped; it must continue consuming the upstream stream.
    #[tokio::test]
    async fn session_management_dispatcher_survives_disconnected_sink() -> anyhow::Result<()> {
        use anyhow::Context;
        use futures::SinkExt;

        let (data_tx, data_rx) = mpsc::channel::<u8>(4);

        // Drop the receiver immediately — simulates HoprSocket being dropped.
        drop(data_rx);

        // Upstream stream of 10 items.
        let upstream = futures::stream::iter(0u8..10);

        // Run the resilient for_each pattern used in SessionsManagement(0).
        let dispatcher = tokio::spawn(async move {
            upstream
                .for_each(move |item| {
                    let mut tx = data_tx.clone();
                    async move {
                        // Error is expected (disconnected); we must NOT abort the stream.
                        let _ = tx.send(item).await;
                    }
                })
                .await;
        });

        // Task must complete without panic even though every send fails.
        dispatcher
            .await
            .context("dispatcher must complete cleanly even with a disconnected sink")?;
        Ok(())
    }

    /// Regression: previously, the first `Unrelated` packet triggered task exit and
    /// dropped `rx_from_protocol`.  After the fix the task must run to completion.
    #[tokio::test]
    async fn session_management_dispatcher_does_not_drop_upstream_on_disconnected_sink() -> anyhow::Result<()> {
        use anyhow::Context;
        use futures::SinkExt;

        let (data_tx, data_rx) = mpsc::channel::<u8>(1);
        drop(data_rx); // receiver gone from the start

        let (upstream_tx, upstream_rx) = mpsc::channel::<u8>(16);
        let upstream = upstream_rx;

        let dispatcher = tokio::spawn(async move {
            upstream
                .for_each(move |item| {
                    let mut tx = data_tx.clone();
                    async move {
                        let _ = tx.send(item).await;
                    }
                })
                .await;
        });

        // Send several items; the dispatcher must process them all.
        let mut sender = upstream_tx;
        for i in 0u8..20 {
            sender.send(i).await.context("upstream send must succeed")?;
        }
        drop(sender); // close upstream → dispatcher finishes

        dispatcher
            .await
            .context("dispatcher must complete when upstream closes, even with disconnected sink")?;
        Ok(())
    }

    /// Contract test pinning the ordering semantics the decode stages rely on.
    ///
    /// The incoming/outgoing packet decode stages use `map(..).buffered(concurrency)`
    /// (`FuturesOrdered`) rather than `then_concurrent(..)` (`FuturesUnordered`) precisely so decoded
    /// packets are emitted in arrival order even when per-packet decode latencies differ. Out-of-order
    /// emission was the root cause of session reassembler/sequencer frame discards under burst.
    ///
    /// NOTE: this reconstructs the `map(..).buffered(..).filter_map(ready)` shape locally rather than
    /// driving `start_incoming_packet_pipeline` (which would require mocking `PacketDecoder`, the
    /// ticket processor and five sinks plus constructing valid `IncomingFinalPacket` crypto types). It
    /// therefore documents and locks the ordering *contract* of the combinator the stage is built from,
    /// not the production wiring itself — a change from `buffered` to `then_concurrent` in the pipeline
    /// is caught end-to-end by the session loopback e2e test, not here. Latency is *inverted* w.r.t.
    /// position (item 0 slowest, last fastest) so completion order is the reverse of arrival order;
    /// `buffered` must still yield arrival order, whereas `FuturesUnordered` would yield completion
    /// order and fail this assertion.
    #[tokio::test]
    async fn buffered_decode_preserves_arrival_order_under_inverted_latency() {
        use std::time::Duration;

        const N: usize = 16;
        let concurrency = N; // all decode futures in flight simultaneously

        let output: Vec<usize> = futures::stream::iter(0..N)
            .map(|i| async move {
                // Invert latency: earlier items complete later than later items.
                tokio::time::sleep(Duration::from_millis(((N - i) * 4) as u64)).await;
                // `None` models an undecodable packet dropped by the `filter_map` below.
                if i == 3 { None } else { Some(i) }
            })
            .buffered(concurrency)
            .filter_map(futures::future::ready)
            .collect()
            .await;

        let expected: Vec<usize> = (0..N).filter(|&i| i != 3).collect();
        assert_eq!(
            output, expected,
            "buffered(concurrency) must emit decoded packets in arrival order regardless of decode latency; got \
             {output:?}. A regression to then_concurrent()/FuturesUnordered would emit completion order and fail here."
        );
    }

    /// Drives `start_incoming_packet_pipeline` with a decoder that always reports a replay, so the ack sink can be
    /// observed. A replay is detected before the header MAC is verified, so nothing may be acknowledged.
    #[tokio::test]
    async fn a_replayed_packet_should_not_be_acknowledged() -> anyhow::Result<()> {
        struct AlwaysReplay(std::sync::atomic::AtomicUsize);

        impl PacketDecoder for AlwaysReplay {
            type Error = HoprProtocolError;

            fn decode(
                &self,
                sender: PeerId,
                _: bytes::Bytes,
            ) -> Result<IncomingPacket, IncomingPacketError<Self::Error>> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err(IncomingPacketError::Replay(
                    OffchainPublicKey::from_peerid(&sender)
                        .map_err(|_| IncomingPacketError::Undecodable(HoprProtocolError::InvalidSender))?
                        .into(),
                ))
            }
        }

        let sender = *OffchainKeypair::random().public();
        // `wire_in` is the stream of decoded packets; `wire_out` is where the pipeline would put the ones it
        // forwards. Neither is exercised beyond admitting the replayed packet.
        let (packet_tx, packet_rx) = futures::channel::mpsc::unbounded::<(PeerId, bytes::Bytes)>();
        let (wire_out, _wire_out_rx) = futures::channel::mpsc::unbounded::<(PeerId, bytes::Bytes)>();
        let (app_out, _app_rx) = futures::channel::mpsc::unbounded::<(HoprPseudonym, ApplicationDataIn)>();
        let (ack_out_tx, mut ack_out_rx) = futures::channel::mpsc::unbounded::<(OffchainPublicKey, Option<HalfKey>)>();
        let (ack_in_tx, _ack_in_rx) = futures::channel::mpsc::unbounded::<(OffchainPublicKey, Vec<Acknowledgement>)>();
        // The pipeline requires sinks whose error is a timeout wrapper; `.with_timeout` supplies it.
        let app_out = app_out.with_timeout(QUEUE_SEND_TIMEOUT);
        let ack_out_tx = ack_out_tx.with_timeout(QUEUE_SEND_TIMEOUT);
        let ack_in_tx = ack_in_tx.with_timeout(QUEUE_SEND_TIMEOUT);
        let (ticket_evt, _ticket_rx) = mpsc::channel::<TicketEvent>(4);

        let decoder = std::sync::Arc::new(AlwaysReplay(Default::default()));
        let _process = hopr_utils::spawn_as_abortable!(start_incoming_packet_pipeline(
            (wire_out, packet_rx),
            decoder.clone(),
            std::sync::Arc::new(NoopTicketProcessor),
            ticket_evt,
            (ack_out_tx, ack_in_tx),
            app_out,
            PeerProtocolCounterRegistry::default(),
            1,
            |key| peer_id_mapper().map_key_to_id(key),
        ));

        // One replayed packet in; the pipeline must swallow it without an ack.
        packet_tx.unbounded_send((sender.into(), bytes::Bytes::from_static(b"replayed")))?;

        // Wait until the decoder has actually been asked, so the absence of an ack below is not just the
        // pipeline not having started yet.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while decoder.0.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("the packet must reach the decoder"))?;

        let acked = tokio::time::timeout(std::time::Duration::from_millis(300), ack_out_rx.next())
            .await
            .ok()
            .flatten();
        assert!(
            acked.is_none(),
            "a replayed packet must not be acknowledged, got {acked:?}"
        );

        Ok(())
    }

    /// Regression test for #8802.
    ///
    /// The forwarded-packet and acknowledgement paths push into the same mixer as the egress. One
    /// of them taking the last free slot between the egress's `poll_ready` and its `start_send`
    /// used to make `start_send` return `Full`; `forward_to_timeout` propagated that error and the
    /// egress of originated packets ended for good, so the node could never send again.
    #[tokio::test]
    async fn outgoing_pipeline_should_survive_a_mixer_slot_taken_after_poll_ready() -> anyhow::Result<()> {
        use hopr_utils::network_types::timeout::TimeoutSink;

        /// Wire sink that lets a competing mixer sender take the last free slot immediately before
        /// `start_send` — what the forwarded and acknowledgement paths do in production.
        struct RacingWire {
            inner: TimeoutSink<crate::mixer::channel::Sender<(PeerId, Bytes)>>,
            competitor: crate::mixer::channel::Sender<(PeerId, Bytes)>,
        }

        impl Clone for RacingWire {
            fn clone(&self) -> Self {
                Self {
                    inner: self.inner.clone(),
                    competitor: self.competitor.clone(),
                }
            }
        }

        impl futures::Sink<(PeerId, Bytes)> for RacingWire {
            type Error = SinkTimeoutError<crate::mixer::SenderError>;

            fn poll_ready(
                self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::pin::Pin::new(&mut self.get_mut().inner).poll_ready(cx)
            }

            fn start_send(self: std::pin::Pin<&mut Self>, item: (PeerId, Bytes)) -> Result<(), Self::Error> {
                let this = self.get_mut();
                // Competes for the slot exactly like a forwarded packet or an ack would. Tagged, so
                // the assertion below cannot pass on this packet instead of the egress's own.
                let _ = this.competitor.send((item.0, Bytes::from_static(b"competitor")));
                std::pin::Pin::new(&mut this.inner).start_send(item)
            }

            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::pin::Pin::new(&mut self.get_mut().inner).poll_flush(cx)
            }

            fn poll_close(
                self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::pin::Pin::new(&mut self.get_mut().inner).poll_close(cx)
            }
        }

        let (mixer_tx, mut mixer_rx) = crate::mixer::channel::<(PeerId, Bytes)>(crate::mixer::MixerConfig {
            capacity: 1,
            ..crate::mixer::MixerConfig::new_uniform(std::time::Duration::ZERO, std::time::Duration::ZERO)
        });
        let wire = RacingWire {
            inner: mixer_tx.clone().with_timeout(QUEUE_SEND_TIMEOUT),
            competitor: mixer_tx.clone(),
        };
        drop(mixer_tx);

        let peer = *OffchainKeypair::random().public();
        let data = ApplicationDataOut::with_no_packet_info(ApplicationData::new(1234u64, vec![9])?);
        let path =
            hopr_api::types::internal::path::ValidatedPath::direct(peer, ChainKeypair::random().public().to_address());

        start_outgoing_packet_pipeline(
            futures::stream::iter([WithContext::new(
                (ResolvedTransportRouting::forward_only(path), data),
                tracing::debug_span!("session"),
            )]),
            std::sync::Arc::new(ContextTestEncoder {
                dispatch: tracing::dispatcher::get_default(Clone::clone),
                next_hop: Some(peer),
            }),
            None::<NopExitAcknowledgementShareProcessor>,
            wire,
            PeerProtocolCounterRegistry::default(),
            1,
        )
        .await;

        // The receiver is only polled here, so every slot stays taken until it is drained below.
        let mut delivered = Vec::new();
        while let Ok(Some(item)) = tokio::time::timeout(std::time::Duration::from_secs(1), mixer_rx.next()).await {
            delivered.push(item.1);
        }
        assert!(
            delivered.iter().any(|data| data.last() == Some(&9)),
            "the egress must still deliver its own packet when another sender takes a slot after its poll_ready \
             (#8802); it ended with Full instead. Delivered: {delivered:?}"
        );
        Ok(())
    }

    /// Minimal chain reader for [`HoprUnacknowledgedTicketProcessor`]; ticket insertion never queries it.
    #[derive(Clone)]
    struct NoopChain {
        me: Address,
    }

    impl ChainReadChannelOperations for NoopChain {
        type Error = std::io::Error;

        fn me(&self) -> &Address {
            &self.me
        }

        fn channel_by_id(&self, _: &ChannelId) -> Result<Option<ChannelEntry>, Self::Error> {
            Ok(None)
        }

        fn stream_channels<'a>(
            &'a self,
            _: ChannelSelector,
        ) -> Result<futures::stream::BoxStream<'a, ChannelEntry>, Self::Error> {
            Ok(Box::pin(futures::stream::empty()))
        }
    }

    struct ScriptedForwardedDecoder {
        packets: Mutex<VecDeque<IncomingForwardedPacket>>,
    }

    impl ScriptedForwardedDecoder {
        fn new(packets: impl IntoIterator<Item = IncomingForwardedPacket>) -> Self {
            Self {
                packets: Mutex::new(packets.into_iter().collect()),
            }
        }
    }

    impl PacketDecoder for ScriptedForwardedDecoder {
        type Error = std::io::Error;

        fn decode(&self, _: PeerId, _: Bytes) -> Result<IncomingPacket, IncomingPacketError<Self::Error>> {
            self.packets
                .lock()
                .expect("decoder mutex")
                .pop_front()
                .map(|packet| IncomingPacket::Forwarded(Box::new(packet)))
                .ok_or_else(|| IncomingPacketError::Undecodable(std::io::Error::other("no scripted packet")))
        }
    }

    /// A wire sink that fails every send immediately, to exercise the pipeline's transport-failure drop path.
    #[derive(Clone)]
    struct FailingWire;

    impl futures::Sink<(PeerId, Bytes)> for FailingWire {
        type Error = std::io::Error;

        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn start_send(self: std::pin::Pin<&mut Self>, _: (PeerId, Bytes)) -> Result<(), Self::Error> {
            Err(std::io::Error::other("injected forwarding failure"))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    fn build_incoming_ticket(
        issuer: &ChainKeypair,
        counterparty: &ChainKeypair,
        index: u64,
    ) -> anyhow::Result<UnacknowledgedTicket> {
        let own_share = HalfKey::random();
        let ack_share = HalfKey::random();
        let challenge = Challenge::from_own_share_and_half_key(&own_share.to_challenge()?, &ack_share)?;
        Ok(TicketBuilder::default()
            .counterparty(counterparty)
            .index(index)
            .channel_epoch(1)
            .amount(10_u32)
            .challenge(challenge)
            .build_signed(issuer, &Hash::default())?
            .into_unacknowledged(own_share))
    }

    fn charge_outgoing(
        ledger: &std::sync::Arc<OutgoingTicketLedger>,
        factory: &HoprTicketFactory<MemoryStore>,
        channel: &ChannelEntry,
        next_hop: OffchainPublicKey,
        ack_challenge: HalfKeyChallenge,
    ) -> anyhow::Result<OutgoingTicketExposureGuard> {
        let (_builder, exposure) = ledger
            .new_multihop_ticket(
                factory,
                channel,
                NonZeroU8::new(2).expect("path position"),
                WinningProbability::ALWAYS,
                HoprBalance::from(1_u32),
                Some((next_hop, ack_challenge)),
            )
            .map_err(|error| anyhow::anyhow!("issue outgoing ticket: {error}"))?;
        Ok(OutgoingTicketExposureGuard::new(ledger.clone(), exposure))
    }

    fn forwarded_packet(
        previous_hop: OffchainPublicKey,
        next_hop: OffchainPublicKey,
        ack_challenge: HalfKeyChallenge,
        received_ticket: UnacknowledgedTicket,
        outgoing_exposure: OutgoingTicketExposureGuard,
        incoming_reservation: Option<IncomingReservationGuard>,
    ) -> IncomingForwardedPacket {
        IncomingForwardedPacket {
            packet_tag: Default::default(),
            previous_hop,
            next_hop,
            data: Bytes::from_static(b"forwarded"),
            ack_challenge,
            received_ticket,
            ack_key_prev_hop: HalfKey::random(),
            outgoing_exposure: Some(outgoing_exposure),
            incoming_reservation,
        }
    }

    /// Two packets with the same sender-chosen acknowledgement hint: the first is forwarded, the second is rejected
    /// by the ticket processor as a duplicate hint. Dropping the second signed packet must release its outgoing
    /// exposure, so the channel's outstanding exposure returns to its prior value.
    #[tokio::test]
    async fn duplicate_acknowledgement_hint_releases_the_outgoing_exposure_of_the_dropped_packet() -> anyhow::Result<()>
    {
        let ledger = std::sync::Arc::new(OutgoingTicketLedger::new());
        let factory = HoprTicketFactory::new(MemoryStore::default());
        let channel = ChannelEntry::builder()
            .between(&ChainKeypair::random(), &ChainKeypair::random())
            .balance(HoprBalance::from(100_u32))
            .ticket_index(0)
            .status(ChannelStatus::Open)
            .epoch(1)
            .build()?;
        let previous_hop = *OffchainKeypair::random().public();
        let next_hop = *OffchainKeypair::random().public();
        let ack_share = HalfKey::random();
        let ack_challenge = ack_share.to_challenge()?;
        let issuer = ChainKeypair::random();
        let relay_key = ChainKeypair::random();

        let first_ticket = build_incoming_ticket(&issuer, &relay_key, 0)?;
        let second_ticket = build_incoming_ticket(&issuer, &relay_key, 1)?;
        let first_guard = charge_outgoing(&ledger, &factory, &channel, next_hop, ack_challenge)?;
        let second_guard = charge_outgoing(&ledger, &factory, &channel, next_hop, ack_challenge)?;
        assert_eq!(
            ledger.outstanding(channel.get_id()),
            HoprBalance::from(2_u32),
            "both signed packets are charged before the pipeline runs"
        );

        let decoder = std::sync::Arc::new(ScriptedForwardedDecoder::new([
            forwarded_packet(previous_hop, next_hop, ack_challenge, first_ticket, first_guard, None),
            forwarded_packet(previous_hop, next_hop, ack_challenge, second_ticket, second_guard, None),
        ]));
        let ticket_proc = std::sync::Arc::new(HoprUnacknowledgedTicketProcessor::new(
            NoopChain {
                me: relay_key.public().to_address(),
            },
            relay_key.clone(),
            Hash::default(),
            HoprUnacknowledgedTicketProcessorConfig::default(),
        ));
        let (ack_out_tx, _ack_out_rx) = mpsc::unbounded();
        let (ack_in_tx, _ack_in_rx) = mpsc::unbounded();
        let (app_tx, _app_rx) = hopr_utils::network_types::crossfire_sink::bounded_sink_channel(4);

        start_incoming_packet_pipeline(
            (
                futures::sink::drain(),
                futures::stream::iter([
                    (PeerId::from(previous_hop), Bytes::from_static(&[1])),
                    (PeerId::from(previous_hop), Bytes::from_static(&[2])),
                ]),
            ),
            decoder,
            ticket_proc,
            futures::sink::drain::<TicketEvent>(),
            (ack_out_tx, ack_in_tx),
            ContextSender::new(app_tx).with_timeout(QUEUE_SEND_TIMEOUT),
            PeerProtocolCounterRegistry::default(),
            1,
            |key| peer_id_mapper().map_key_to_id(key),
        )
        .await;

        assert_eq!(
            ledger.outstanding(channel.get_id()),
            HoprBalance::from(1_u32),
            "only the forwarded packet's exposure may stay charged; the duplicate hint's exposure must be released"
        );
        Ok(())
    }

    /// Creates a ticket processor whose incoming reservation expires after `timeout` and reserves `ticket` in its
    /// incoming-value ledger, exactly as the decoder does before the pipeline sees the forwarded packet.
    fn ticket_processor_with_incoming_reservation(
        relay_key: &ChainKeypair,
        issuer: &ChainKeypair,
        ticket: &UnacknowledgedTicket,
        timeout: std::time::Duration,
    ) -> anyhow::Result<(
        std::sync::Arc<HoprUnacknowledgedTicketProcessor<NoopChain>>,
        std::sync::Arc<UnackedValueLedger>,
        Address,
    )> {
        let ticket_proc = HoprUnacknowledgedTicketProcessor::new(
            NoopChain {
                me: relay_key.public().to_address(),
            },
            relay_key.clone(),
            Hash::default(),
            HoprUnacknowledgedTicketProcessorConfig {
                unack_ticket_timeout: timeout,
                ..HoprUnacknowledgedTicketProcessorConfig::default()
            },
        );
        let ledger = ticket_proc.unacked_value_ledger();
        let issuer_addr = issuer.public().to_address();
        let verified = ticket.verified_ticket();
        ledger
            .try_reserve(
                &issuer_addr,
                verified.channel_epoch,
                verified.index,
                verified.amount,
                verified.amount,
                HoprBalance::from(100_u32),
                HoprBalance::zero(),
            )
            .map_err(|error| anyhow::anyhow!("reserve incoming ticket: {error:?}"))?;
        assert_eq!(
            verified.amount,
            ledger.reserved(&issuer_addr),
            "the decoder reservation must be counted before the pipeline runs"
        );
        Ok((std::sync::Arc::new(ticket_proc), ledger, issuer_addr))
    }

    /// Asserts that the incoming reservation of a dropped packet was released and does not expire into the
    /// issuer's permanent bad debt after the ledger TTL.
    async fn assert_incoming_reservation_released_without_bad_debt(ledger: &UnackedValueLedger, issuer: &Address) {
        assert_eq!(
            HoprBalance::zero(),
            ledger.reserved(issuer),
            "the dropped packet's incoming reservation must be released immediately"
        );
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert_eq!(
            HoprBalance::zero(),
            ledger.expired_unacked(issuer),
            "a packet the relay dropped itself must not expire into the issuer's bad debt"
        );
    }

    /// A signed outgoing packet whose send to the transport fails must release its outgoing exposure and the
    /// incoming reservation of the ticket it carried immediately, so neither expires into the issuer's bad debt.
    #[tokio::test]
    async fn transport_send_failure_releases_the_outgoing_exposure_of_the_dropped_packet() -> anyhow::Result<()> {
        let ledger = std::sync::Arc::new(OutgoingTicketLedger::new());
        let factory = HoprTicketFactory::new(MemoryStore::default());
        let channel = ChannelEntry::builder()
            .between(&ChainKeypair::random(), &ChainKeypair::random())
            .balance(HoprBalance::from(100_u32))
            .ticket_index(0)
            .status(ChannelStatus::Open)
            .epoch(1)
            .build()?;
        let previous_hop = *OffchainKeypair::random().public();
        let next_hop = *OffchainKeypair::random().public();
        let ack_challenge = HalfKey::random().to_challenge()?;
        let issuer = ChainKeypair::random();
        let relay_key = ChainKeypair::random();
        let ticket = build_incoming_ticket(&issuer, &relay_key, 0)?;
        let guard = charge_outgoing(&ledger, &factory, &channel, next_hop, ack_challenge)?;
        assert_eq!(ledger.outstanding(channel.get_id()), HoprBalance::from(1_u32));
        let (ticket_proc, incoming_ledger, issuer_addr) = ticket_processor_with_incoming_reservation(
            &relay_key,
            &issuer,
            &ticket,
            std::time::Duration::from_millis(50),
        )?;

        let decoder = std::sync::Arc::new(ScriptedForwardedDecoder::new([forwarded_packet(
            previous_hop,
            next_hop,
            ack_challenge,
            ticket,
            guard,
            None,
        )]));
        let (ack_out_tx, _ack_out_rx) = mpsc::unbounded();
        let (ack_in_tx, _ack_in_rx) = mpsc::unbounded();
        let (app_tx, _app_rx) = hopr_utils::network_types::crossfire_sink::bounded_sink_channel(4);

        start_incoming_packet_pipeline(
            (
                FailingWire,
                futures::stream::iter([(PeerId::from(previous_hop), Bytes::from_static(&[1]))]),
            ),
            decoder,
            ticket_proc,
            futures::sink::drain::<TicketEvent>(),
            (ack_out_tx, ack_in_tx),
            ContextSender::new(app_tx).with_timeout(QUEUE_SEND_TIMEOUT),
            PeerProtocolCounterRegistry::default(),
            1,
            |key| peer_id_mapper().map_key_to_id(key),
        )
        .await;

        assert_eq!(
            ledger.outstanding(channel.get_id()),
            HoprBalance::zero(),
            "the send failure must release the signed packet's outgoing exposure"
        );
        assert_incoming_reservation_released_without_bad_debt(&incoming_ledger, &issuer_addr).await;
        Ok(())
    }

    /// A forwarded packet whose next hop has no peer id is dropped before the transport sink is called. The
    /// incoming reservation and cache entry of its ticket must be released instead of expiring into the issuer's
    /// bad debt.
    #[tokio::test]
    async fn missing_next_hop_peer_id_releases_the_incoming_reservation_of_the_dropped_packet() -> anyhow::Result<()> {
        let ledger = std::sync::Arc::new(OutgoingTicketLedger::new());
        let factory = HoprTicketFactory::new(MemoryStore::default());
        let channel = ChannelEntry::builder()
            .between(&ChainKeypair::random(), &ChainKeypair::random())
            .balance(HoprBalance::from(100_u32))
            .ticket_index(0)
            .status(ChannelStatus::Open)
            .epoch(1)
            .build()?;
        let previous_hop = *OffchainKeypair::random().public();
        let next_hop = *OffchainKeypair::random().public();
        let ack_challenge = HalfKey::random().to_challenge()?;
        let issuer = ChainKeypair::random();
        let relay_key = ChainKeypair::random();
        let ticket = build_incoming_ticket(&issuer, &relay_key, 0)?;
        let guard = charge_outgoing(&ledger, &factory, &channel, next_hop, ack_challenge)?;
        let (ticket_proc, incoming_ledger, issuer_addr) = ticket_processor_with_incoming_reservation(
            &relay_key,
            &issuer,
            &ticket,
            std::time::Duration::from_millis(50),
        )?;

        let decoder = std::sync::Arc::new(ScriptedForwardedDecoder::new([forwarded_packet(
            previous_hop,
            next_hop,
            ack_challenge,
            ticket,
            guard,
            None,
        )]));
        let (wire_out, mut wire_out_rx) = futures::channel::mpsc::unbounded::<(PeerId, Bytes)>();
        let (ack_out_tx, _ack_out_rx) = mpsc::unbounded();
        let (ack_in_tx, _ack_in_rx) = mpsc::unbounded();
        let (app_tx, _app_rx) = hopr_utils::network_types::crossfire_sink::bounded_sink_channel(4);

        start_incoming_packet_pipeline(
            (
                wire_out,
                futures::stream::iter([(PeerId::from(previous_hop), Bytes::from_static(&[1]))]),
            ),
            decoder,
            ticket_proc,
            futures::sink::drain::<TicketEvent>(),
            (ack_out_tx, ack_in_tx),
            ContextSender::new(app_tx).with_timeout(QUEUE_SEND_TIMEOUT),
            PeerProtocolCounterRegistry::default(),
            1,
            |_| None,
        )
        .await;

        assert!(
            wire_out_rx.try_recv().is_err(),
            "a packet without a next-hop peer id must not reach the transport sink"
        );
        assert_eq!(
            ledger.outstanding(channel.get_id()),
            HoprBalance::zero(),
            "the dropped packet must release its outgoing exposure"
        );
        assert_incoming_reservation_released_without_bad_debt(&incoming_ledger, &issuer_addr).await;
        Ok(())
    }

    /// A ticket processor that rejects every insertion without touching the ledger, so the pipeline's pre-forward
    /// failure path can only release the reservation through the incoming reservation guard.
    struct RejectingTicketProc;

    #[derive(Debug, thiserror::Error)]
    #[error("injected ticket rejection")]
    struct RejectedTicket;

    impl UnacknowledgedTicketProcessor for RejectingTicketProc {
        type Error = RejectedTicket;

        fn insert_unacknowledged_ticket(
            &self,
            _: &OffchainPublicKey,
            _: HalfKeyChallenge,
            _: UnacknowledgedTicket,
        ) -> Result<(), Self::Error> {
            Err(RejectedTicket)
        }

        fn acknowledge_tickets(
            &self,
            _: OffchainPublicKey,
            _: Vec<Acknowledgement>,
        ) -> Result<Vec<ResolvedAcknowledgement>, TicketAcknowledgementError<Self::Error>> {
            Ok(Vec::new())
        }
    }

    /// A packet carrying an armed incoming-reservation guard must keep its reservation after the ticket processor
    /// accepts the ticket and the packet is forwarded; the pipeline disarms the guard before dropping the packet.
    #[tokio::test]
    async fn successful_forwarding_keeps_the_incoming_reservation_of_an_accepted_packet() -> anyhow::Result<()> {
        let ledger = std::sync::Arc::new(OutgoingTicketLedger::new());
        let factory = HoprTicketFactory::new(MemoryStore::default());
        let channel = ChannelEntry::builder()
            .between(&ChainKeypair::random(), &ChainKeypair::random())
            .balance(HoprBalance::from(100_u32))
            .ticket_index(0)
            .status(ChannelStatus::Open)
            .epoch(1)
            .build()?;
        let previous_hop = *OffchainKeypair::random().public();
        let next_hop = *OffchainKeypair::random().public();
        let ack_challenge = HalfKey::random().to_challenge()?;
        let issuer = ChainKeypair::random();
        let relay_key = ChainKeypair::random();
        let ticket = build_incoming_ticket(&issuer, &relay_key, 0)?;
        let guard = charge_outgoing(&ledger, &factory, &channel, next_hop, ack_challenge)?;
        let (ticket_proc, incoming_ledger, issuer_addr) = ticket_processor_with_incoming_reservation(
            &relay_key,
            &issuer,
            &ticket,
            std::time::Duration::from_secs(60),
        )?;
        let (channel_epoch, index, expected) = {
            let verified = ticket.verified_ticket();
            (verified.channel_epoch, verified.index, verified.amount)
        };
        let reservation = IncomingReservationGuard::new(incoming_ledger.clone(), issuer_addr, channel_epoch, index);
        let decoder = std::sync::Arc::new(ScriptedForwardedDecoder::new([forwarded_packet(
            previous_hop,
            next_hop,
            ack_challenge,
            ticket,
            guard,
            Some(reservation),
        )]));
        let (wire_out, mut wire_out_rx) = futures::channel::mpsc::unbounded::<(PeerId, Bytes)>();
        let (ack_out_tx, mut ack_out_rx) = mpsc::unbounded();
        let (ack_in_tx, _ack_in_rx) = mpsc::unbounded();
        let (app_tx, _app_rx) = hopr_utils::network_types::crossfire_sink::bounded_sink_channel(4);

        start_incoming_packet_pipeline(
            (
                wire_out,
                futures::stream::iter([(PeerId::from(previous_hop), Bytes::from_static(&[1]))]),
            ),
            decoder,
            ticket_proc,
            futures::sink::drain::<TicketEvent>(),
            (ack_out_tx, ack_in_tx),
            ContextSender::new(app_tx).with_timeout(QUEUE_SEND_TIMEOUT),
            PeerProtocolCounterRegistry::default(),
            1,
            |key| peer_id_mapper().map_key_to_id(key),
        )
        .await;

        assert!(
            wire_out_rx.try_recv().is_ok(),
            "the accepted packet must be forwarded to the next hop"
        );
        assert!(
            ack_out_rx.try_recv().is_ok(),
            "the forwarded packet must be acknowledged to the previous hop"
        );
        assert_eq!(
            incoming_ledger.reserved(&issuer_addr),
            expected,
            "the accepted ticket's incoming reservation must stay charged; dropping the armed guard must not release \
             it"
        );
        assert_eq!(
            incoming_ledger.expired_unacked(&issuer_addr),
            HoprBalance::zero(),
            "an accepted reservation must not expire into bad debt"
        );
        Ok(())
    }

    /// A ticket rejected before forwarding must release its armed incoming reservation when the guard is dropped.
    #[tokio::test]
    async fn failed_ticket_insert_releases_the_armed_incoming_reservation_of_the_dropped_packet() -> anyhow::Result<()>
    {
        let ledger = std::sync::Arc::new(OutgoingTicketLedger::new());
        let factory = HoprTicketFactory::new(MemoryStore::default());
        let channel = ChannelEntry::builder()
            .between(&ChainKeypair::random(), &ChainKeypair::random())
            .balance(HoprBalance::from(100_u32))
            .ticket_index(0)
            .status(ChannelStatus::Open)
            .epoch(1)
            .build()?;
        let previous_hop = *OffchainKeypair::random().public();
        let next_hop = *OffchainKeypair::random().public();
        let ack_challenge = HalfKey::random().to_challenge()?;
        let issuer = ChainKeypair::random();
        let relay_key = ChainKeypair::random();
        let ticket = build_incoming_ticket(&issuer, &relay_key, 0)?;
        let guard = charge_outgoing(&ledger, &factory, &channel, next_hop, ack_challenge)?;
        let (channel_epoch, index, amount) = {
            let verified = ticket.verified_ticket();
            (verified.channel_epoch, verified.index, verified.amount)
        };
        let issuer_addr = issuer.public().to_address();
        let incoming_ledger = std::sync::Arc::new(UnackedValueLedger::new(std::time::Duration::from_secs(60)));
        incoming_ledger
            .try_reserve(
                &issuer_addr,
                channel_epoch,
                index,
                amount,
                amount,
                HoprBalance::from(100_u32),
                HoprBalance::zero(),
            )
            .map_err(|error| anyhow::anyhow!("reserve incoming ticket: {error:?}"))?;
        let reservation = IncomingReservationGuard::new(incoming_ledger.clone(), issuer_addr, channel_epoch, index);
        let decoder = std::sync::Arc::new(ScriptedForwardedDecoder::new([forwarded_packet(
            previous_hop,
            next_hop,
            ack_challenge,
            ticket,
            guard,
            Some(reservation),
        )]));
        let (wire_out, mut wire_out_rx) = futures::channel::mpsc::unbounded::<(PeerId, Bytes)>();
        let (ack_out_tx, _ack_out_rx) = mpsc::unbounded();
        let (ack_in_tx, _ack_in_rx) = mpsc::unbounded();
        let (app_tx, _app_rx) = hopr_utils::network_types::crossfire_sink::bounded_sink_channel(4);

        start_incoming_packet_pipeline(
            (
                wire_out,
                futures::stream::iter([(PeerId::from(previous_hop), Bytes::from_static(&[1]))]),
            ),
            decoder,
            std::sync::Arc::new(RejectingTicketProc),
            futures::sink::drain::<TicketEvent>(),
            (ack_out_tx, ack_in_tx),
            ContextSender::new(app_tx).with_timeout(QUEUE_SEND_TIMEOUT),
            PeerProtocolCounterRegistry::default(),
            1,
            |key| peer_id_mapper().map_key_to_id(key),
        )
        .await;

        assert!(
            wire_out_rx.try_recv().is_err(),
            "a packet whose ticket was rejected must not reach the transport sink"
        );
        assert_eq!(
            ledger.outstanding(channel.get_id()),
            HoprBalance::zero(),
            "the dropped packet must release its outgoing exposure"
        );
        assert_eq!(
            incoming_ledger.reserved(&issuer_addr),
            HoprBalance::zero(),
            "dropping the still-armed guard must release the incoming reservation"
        );
        assert_eq!(
            incoming_ledger.expired_unacked(&issuer_addr),
            HoprBalance::zero(),
            "the released reservation must not expire into bad debt"
        );
        Ok(())
    }
}
