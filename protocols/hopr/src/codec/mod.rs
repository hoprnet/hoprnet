mod decoder;
mod encoder;

pub use decoder::HoprDecoder;
pub use encoder::{HoprEncoder, MAX_ACKNOWLEDGEMENTS_BATCH_SIZE};
use validator::Validate as _;

fn default_outgoing_exposure_multiplier() -> u32 {
    1
}

/// Configuration of [`HoprEncoder`] and [`HoprDecoder`].
#[cfg_attr(feature = "serde", cfg_eval::cfg_eval, serde_with::serde_as)]
#[derive(Clone, Copy, Debug, smart_default::SmartDefault, validator::Validate)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct HoprCodecConfig {
    /// Optional price of outgoing tickets.
    ///
    /// If not set (default), the network default will be used, which is the minimum allowed ticket price in the HOPR
    /// network.
    #[cfg_attr(
        feature = "serde",
        serde(default),
        serde_as(as = "Option<serde_with::DisplayFromStr>")
    )]
    pub outgoing_ticket_price: Option<hopr_api::types::primitive::balance::HoprBalance>,
    /// Optional minimum price of incoming tickets.
    ///
    /// The value cannot be lower than the default outgoing ticket price times the node's path position.
    ///
    /// If not set (default), the network default outgoing ticket price times the node's path position
    /// will be used.
    #[cfg_attr(
        feature = "serde",
        serde(default),
        serde_as(as = "Option<serde_with::DisplayFromStr>")
    )]
    pub min_incoming_ticket_price: Option<hopr_api::types::primitive::balance::HoprBalance>,
    /// Optional probability of winning an outgoing ticket.
    ///
    /// If not set (default), the network default will be used, which is the minimum allowed winning probability in the
    /// HOPR network.
    #[cfg_attr(
        feature = "serde",
        serde(default),
        serde_as(as = "Option<serde_with::DisplayFromStr>")
    )]
    pub outgoing_win_prob: Option<hopr_api::types::internal::prelude::WinningProbability>,
    /// Configuration of the packet replay filter used by [`HoprDecoder`].
    ///
    /// The filter is global across previous hops: the replay token names the packet, not the sender, so a replay
    /// injected through a different peer is still caught. See [`ReplayFilterConfig`](crate::ReplayFilterConfig) for
    /// the retention floor and the memory consequences of the two knobs.
    #[validate(nested)]
    #[cfg_attr(feature = "serde", serde(default))]
    pub replay_filter: crate::ReplayFilterConfig,
    /// Multiplier applied to an outgoing channel's balance when capping the cumulative face value of unacknowledged
    /// outgoing multihop tickets.
    ///
    /// Before signing an outgoing multihop ticket the decoder requires its face value to fit into
    /// `channel.balance * outgoing_exposure_multiplier - outstanding_unacknowledged_face_value`. The default of 1
    /// bounds the unacknowledged in-flight face value by the channel balance. Since a multihop ticket's face value is
    /// `(price / winning_probability) * (path_position - 1)`, a channel funded for only one ticket face value allows
    /// one unacknowledged ticket in flight at the default, roughly one packet per acknowledgement round trip. Raise
    /// burst throughput when acknowledgements are batched (e.g. a network whose minimum winning probability is low),
    /// accepting that more issued face value may be redeemable than the current channel balance.
    #[default(default_outgoing_exposure_multiplier())]
    #[validate(range(min = 1))]
    #[cfg_attr(feature = "serde", serde(default = "default_outgoing_exposure_multiplier"))]
    pub outgoing_exposure_multiplier: u32,
}

impl PartialEq for HoprCodecConfig {
    fn eq(&self, other: &Self) -> bool {
        self.outgoing_ticket_price.eq(&other.outgoing_ticket_price)
            && self.min_incoming_ticket_price.eq(&other.min_incoming_ticket_price)
            && self.replay_filter.eq(&other.replay_filter)
            && self.outgoing_exposure_multiplier == other.outgoing_exposure_multiplier
            && match (self.outgoing_win_prob, other.outgoing_win_prob) {
                (Some(a), Some(b)) => a.approx_eq(&b),
                (None, None) => true,
                _ => false,
            }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };

    use anyhow::Context;
    use bytes::Bytes;
    use hopr_api::types::{
        crypto::prelude::*,
        crypto_random::Randomizable,
        internal::{prelude::*, routing::ResolvedTransportRouting},
        primitive::prelude::HoprBalance,
    };
    use hopr_chain_connector::{
        HoprBlockchainSafeConnector,
        testing::{BlokliTestClient, StaticState},
    };
    use hopr_crypto_packet::{
        HoprKeyIdent, HoprPixSpec, HoprSphinxHeaderSpec, HoprSurb, prelude::HoprPacket,
        sphinx::prelude::SphinxHeaderSpec as _,
    };
    use hopr_protocol_pix::{EntryShareGenerator, ExitAcknowledgementShareProcessor, SsaId, SsaShareGenerator};
    use hopr_ticket_manager::{HoprTicketFactory, MemoryStore};

    use crate::{
        AuxiliaryPacketInfo, HoprCodecConfig, HoprDecoder, HoprEncoder, HoprProtocolError, IncomingPacket,
        IncomingPacketError, MemorySurbStore, OutgoingPacket, PacketDecoder, PacketEncoder, SurbStore, SurbStoreConfig,
        codec::encoder::MAX_ACKNOWLEDGEMENTS_BATCH_SIZE, utils::*,
    };

    type TestEncoder = HoprEncoder<
        Arc<HoprBlockchainSafeConnector<BlokliTestClient<StaticState>>>,
        Arc<SsaShareGenerator<HoprPixSpec>>,
        Arc<MemorySurbStore>,
        HoprTicketFactory<MemoryStore>,
    >;

    type TestDecoder = HoprDecoder<
        Arc<HoprBlockchainSafeConnector<BlokliTestClient<StaticState>>>,
        Arc<MemorySurbStore>,
        HoprTicketFactory<MemoryStore>,
    >;

    const MAX_PACKETS: usize = 2_000;

    pub fn create_encoder(sender: &Node) -> TestEncoder {
        HoprEncoder::new(
            sender.chain_key.clone(),
            sender.chain_api.clone(),
            sender.surb_store.clone(),
            HoprTicketFactory::new(MemoryStore::default()),
            Hash::default(),
            sender.ssa_gen.clone(),
            HoprCodecConfig::default(),
        )
    }

    /// A codec config for tests.
    ///
    /// The replay filter defaults to a 10-million-token generation, which allocates tens of megabytes per
    /// decoder; the codec tests build several, so they use the smallest generation the config accepts.
    pub fn test_codec_config() -> HoprCodecConfig {
        HoprCodecConfig {
            replay_filter: crate::ReplayFilterConfig {
                max_tracked_packets: crate::MIN_TRACKED_PACKETS,
                ..Default::default()
            },
            ..HoprCodecConfig::default()
        }
    }

    /// Same as [`create_blokli_client`], but with the given channel balance on every channel.
    fn create_blokli_client_with_channel_balance(
        channel_balance: HoprBalance,
    ) -> anyhow::Result<BlokliTestClient<StaticState>> {
        crate::utils::create_blokli_client_inner(channel_balance, None)
    }

    pub fn create_decoder(receiver: &Node) -> TestDecoder {
        HoprDecoder::new(
            (receiver.offchain_key.clone(), receiver.chain_key.clone()),
            receiver.chain_api.clone(),
            receiver.surb_store.clone(),
            HoprTicketFactory::new(MemoryStore::default()),
            Hash::default(),
            test_codec_config(),
            // These decoders are driven without acknowledgements, so reservations lapse at once. The limit is raised
            // out of the way because the tests below send many packets without ever acknowledging them; the
            // dedicated bad-debt tests set a small limit.
            Arc::new(crate::UnackedValueLedger::new_with_bad_debt_limit(
                std::time::Duration::from_millis(1),
                HoprBalance::new_base(1_000_000),
            )),
        )
    }

    /// Shared harness for PIX round-trip tests.
    ///
    /// Owns three nodes (sender, relay, receiver) with encoders, decoders,
    /// and pre-built forward/return paths through `sender → relay → receiver`.
    struct PixTestFixture {
        sender: Node,
        relay: Node,
        receiver: Node,
        sender_encoder: TestEncoder,
        sender_decoder: TestDecoder,
        relay_decoder: TestDecoder,
        receiver_encoder: TestEncoder,
        receiver_decoder: TestDecoder,
        forward_path: ValidatedPath,
        return_path: ValidatedPath,
    }

    impl PixTestFixture {
        async fn new() -> anyhow::Result<Self> {
            // Several PIX round-trip tests send a few hundred packets without ever redeeming the tickets, so the
            // channels are funded generously enough for the cumulative exposure to stay below the stake.
            let blokli_client = create_blokli_client_with_channel_balance(HoprBalance::new_base(1_000))?;
            let sender = create_node(0, &blokli_client).await?;
            let relay = create_node(1, &blokli_client).await?;
            let receiver = create_node(2, &blokli_client).await?;

            let sender_encoder = create_encoder(&sender);
            let sender_decoder = create_decoder(&sender);
            let relay_decoder = create_decoder(&relay);
            let receiver_encoder = create_encoder(&receiver);
            let receiver_decoder = create_decoder(&receiver);

            let forward_path = ValidatedPath::new(
                sender.chain_key.public().to_address(),
                vec![
                    relay.chain_key.public().to_address(),
                    receiver.chain_key.public().to_address(),
                ],
                &sender.chain_api.as_path_resolver(),
            )
            .await?;

            let return_path = ValidatedPath::new(
                receiver.chain_key.public().to_address(),
                vec![
                    relay.chain_key.public().to_address(),
                    sender.chain_key.public().to_address(),
                ],
                &sender.chain_api.as_path_resolver(),
            )
            .await?;

            Ok(Self {
                sender,
                relay,
                receiver,
                sender_encoder,
                sender_decoder,
                relay_decoder,
                receiver_encoder,
                receiver_decoder,
                forward_path,
                return_path,
            })
        }

        /// Looks up the SURB sent by `sender_pseudonym` and encodes a reply packet.
        fn surb_reply(
            &self,
            sender_pseudonym: HoprPseudonym,
            resp: impl AsRef<[u8]> + Send + 'static,
        ) -> anyhow::Result<OutgoingPacket> {
            let surb = self
                .receiver
                .surb_store
                .find_surb(SurbMatcher::Pseudonym(sender_pseudonym))
                .ok_or(anyhow::anyhow!("no surb found for pseudonym"))?;
            Ok(self.receiver_encoder.encode_packet(
                resp,
                ResolvedTransportRouting::Return(surb.sender_id, surb.surb),
                None,
                None,
            )?)
        }

        /// Decodes the reply that was relayed back to the sender and asserts its plaintext.
        fn sender_assert_reply(&self, relay_forwarded_data: bytes::Bytes, expected: &[u8]) -> anyhow::Result<()> {
            let in_packet = self
                .sender_decoder
                .decode(self.relay.offchain_key.public().into(), relay_forwarded_data)?;
            let in_packet = in_packet.try_as_final().ok_or(anyhow::anyhow!("packet is not final"))?;
            assert_eq!(expected, in_packet.plain_text.as_ref());
            Ok(())
        }
    }

    #[tokio::test]
    async fn encode_decode_packet() -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;
        let sender = create_node(0, &blokli_client).await?;
        let receiver = create_node(1, &blokli_client).await?;

        let encoder = create_encoder(&sender);
        let decoder = create_decoder(&receiver);

        let data = b"some random message to encode and decode";

        let out_packet = encoder.encode_packet(
            data,
            ResolvedTransportRouting::Forward {
                pseudonym: HoprPseudonym::random(),
                forward_path: ValidatedPath::direct(
                    *receiver.offchain_key.public(),
                    receiver.chain_key.public().to_address(),
                ),
                return_paths: vec![],
            },
            None,
            None,
        )?;

        let in_packet = decoder.decode(sender.offchain_key.public().into(), out_packet.data)?;
        let in_packet = in_packet.try_as_final().ok_or(anyhow::anyhow!("packet is not final"))?;

        assert_eq!(data, in_packet.plain_text.as_ref());
        Ok(())
    }

    #[tokio::test]
    async fn encode_decode_packet_should_fail_for_too_long_messages() -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;
        let sender = create_node(0, &blokli_client).await?;
        let receiver = create_node(1, &blokli_client).await?;

        let encoder = create_encoder(&sender);

        let data = [1u8; HoprPacket::PAYLOAD_SIZE + 1];

        assert!(
            encoder
                .encode_packet(
                    data,
                    ResolvedTransportRouting::Forward {
                        pseudonym: HoprPseudonym::random(),
                        forward_path: ValidatedPath::direct(
                            *receiver.offchain_key.public(),
                            receiver.chain_key.public().to_address(),
                        ),
                        return_paths: vec![],
                    },
                    None,
                    None,
                )
                .is_err()
        );

        Ok(())
    }

    /// Builds a syntactically valid SURB whose receiver-info `chain_length` byte is controlled by
    /// the caller. The SURB parser does no cryptographic validation, so this is what a hostile SURB
    /// creator can deliver.
    fn surb_with_chain_length(first_relayer: HoprKeyIdent, chain_length: u8) -> anyhow::Result<HoprSurb> {
        let mut bytes = vec![0u8; HoprSurb::SIZE];
        let key_id_size = HoprSphinxHeaderSpec::KEY_ID_SIZE.get();
        bytes[..key_id_size].copy_from_slice(first_relayer.as_ref());
        let chain_length_offset = HoprSurb::SIZE - HoprSphinxHeaderSpec::SURB_RECEIVER_DATA_SIZE;
        bytes[chain_length_offset] = chain_length;

        let surb = HoprSurb::try_from(bytes.as_slice())?;
        assert_eq!(
            chain_length,
            surb.additional_data_receiver.proof_of_relay_values().chain_length()
        );
        Ok(surb)
    }

    /// A SURB's `chain_length` prices the return-path ticket: it becomes the ticket `path_position`.
    /// Only values from 1 up to the Sphinx header's MAX_HOPS are well-formed, so the encoder must
    /// reject malformed SURBs before they can make the node overpay its first relayer.
    #[tokio::test]
    async fn encoder_should_reject_a_surb_declaring_more_than_maximum_hops() -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;
        let sender = create_node(0, &blokli_client).await?;
        let encoder = create_encoder(&sender);

        let sender_id = HoprSenderId::from_pseudonym_and_id(&HoprPseudonym::random(), [0u8; 8]);
        let max_chain_length = HoprSphinxHeaderSpec::MAX_HOPS.get() as u8;

        for chain_length in [0u8, max_chain_length + 1, u8::MAX] {
            let surb = surb_with_chain_length(HoprKeyIdent::from(2u32), chain_length)?;
            let result = encoder.encode_packet(b"pong", ResolvedTransportRouting::Return(sender_id, surb), None, None);
            assert!(
                matches!(result, Err(HoprProtocolError::InvalidState(_))),
                "SURB chain_length {chain_length} must be rejected, got {result:?}"
            );
        }

        // The largest legitimate return path remains accepted.
        let surb = surb_with_chain_length(HoprKeyIdent::from(2u32), max_chain_length)?;
        encoder.encode_packet(b"pong", ResolvedTransportRouting::Return(sender_id, surb), None, None)?;

        Ok(())
    }

    #[tokio::test]
    async fn encode_decode_packet_on_relay() -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;
        let sender = create_node(0, &blokli_client).await?;
        let relay = create_node(1, &blokli_client).await?;
        let receiver = create_node(2, &blokli_client).await?;

        let sender_encoder = create_encoder(&sender);
        let relay_decoder = create_decoder(&relay);
        let receiver_decoder = create_decoder(&receiver);

        let data = b"some random message to encode and decode";

        let out_packet = sender_encoder.encode_packet(
            data,
            ResolvedTransportRouting::Forward {
                pseudonym: HoprPseudonym::random(),
                forward_path: ValidatedPath::new(
                    sender.chain_key.public().to_address(),
                    vec![
                        relay.chain_key.public().to_address(),
                        receiver.chain_key.public().to_address(),
                    ],
                    &sender.chain_api.as_path_resolver(),
                )
                .await?,
                return_paths: vec![],
            },
            None,
            None,
        )?;

        let fwd_packet = relay_decoder.decode(sender.offchain_key.public().into(), out_packet.data)?;
        let fwd_packet = fwd_packet
            .try_as_forwarded()
            .ok_or(anyhow::anyhow!("packet is not forwarded"))?;

        let in_packet = receiver_decoder.decode(relay.offchain_key.public().into(), fwd_packet.data)?;
        let in_packet = in_packet.try_as_final().ok_or(anyhow::anyhow!("packet is not final"))?;

        assert_eq!(data, in_packet.plain_text.as_ref());
        Ok(())
    }

    /// A relay must stop accepting tickets of an issuer whose accepted-but-unacknowledged tickets already use up
    /// the channel stake, until a reservation is released or expires.
    #[tokio::test]
    async fn relay_should_reject_tickets_once_unacknowledged_value_exhausts_the_stake() -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;
        let sender = create_node(0, &blokli_client).await?;
        let relay = create_node(1, &blokli_client).await?;
        let receiver = create_node(2, &blokli_client).await?;

        let ledger = Arc::new(crate::UnackedValueLedger::new(std::time::Duration::from_secs(60)));
        let relay_decoder = HoprDecoder::new(
            (relay.offchain_key.clone(), relay.chain_key.clone()),
            relay.chain_api.clone(),
            relay.surb_store.clone(),
            HoprTicketFactory::new(MemoryStore::default()),
            Hash::default(),
            test_codec_config(),
            ledger.clone(),
        );
        let sender_encoder = create_encoder(&sender);
        let forward_path = ValidatedPath::new(
            sender.chain_key.public().to_address(),
            vec![
                relay.chain_key.public().to_address(),
                receiver.chain_key.public().to_address(),
            ],
            &sender.chain_api.as_path_resolver(),
        )
        .await?;

        let encode = || -> anyhow::Result<bytes::Bytes> {
            Ok(sender_encoder
                .encode_packet(
                    b"unacknowledged",
                    ResolvedTransportRouting::Forward {
                        pseudonym: HoprPseudonym::random(),
                        forward_path: forward_path.clone(),
                        return_paths: vec![],
                    },
                    None,
                    None,
                )?
                .data)
        };
        let sender_id: PeerId = sender.offchain_key.public().into();
        let issuer = sender.chain_key.public().to_address();

        let mut accepted = 0;
        let mut rejection = None;
        for _ in 0..MAX_PACKETS {
            match relay_decoder.decode(sender_id, encode()?) {
                Ok(mut packet) => {
                    // Model the pipeline accepting the ticket: keep the reservation alive once the packet is dropped.
                    if let IncomingPacket::Forwarded(fwd) = &mut packet
                        && let Some(guard) = fwd.incoming_reservation.as_mut()
                    {
                        guard.disarm();
                    }
                    accepted += 1;
                }
                Err(error) => {
                    rejection = Some(error);
                    break;
                }
            }
        }
        assert!(accepted > 0, "the first ticket must be accepted");
        assert!(
            matches!(
                &rejection,
                Some(IncomingPacketError::InvalidTicket(
                    _,
                    hopr_crypto_packet::errors::TicketValidationError {
                        kind: hopr_crypto_packet::errors::ValidationErrorKind::InsufficientFunds(..),
                        ..
                    }
                ))
            ),
            "tickets must be rejected with InsufficientFunds once the stake is reserved, got {rejection:?}"
        );
        assert!(ledger.reserved(&issuer) > HoprBalance::zero());

        Ok(())
    }

    /// Builds a sender -> relay -> `PEERS[2]` -> `PEERS[3]` setup (so the relay needs an outgoing channel) where the
    /// relay decoder shares `ledger`; the relay's chain view lacks the relay -> receiver channel iff
    /// `relay_without_outgoing_channel`.
    async fn relay_setup(
        ledger: Arc<crate::UnackedValueLedger>,
        relay_without_outgoing_channel: bool,
    ) -> anyhow::Result<(
        TestEncoder,
        TestDecoder,
        bytes::Bytes,
        PeerId,
        hopr_api::types::primitive::prelude::Address,
    )> {
        let full = create_blokli_client()?;
        let sender = create_node(0, &full).await?;
        let relay = if relay_without_outgoing_channel {
            create_node(1, &create_blokli_client_without_channel(Some((1, 2)))?).await?
        } else {
            create_node(1, &full).await?
        };

        let decoder = HoprDecoder::new(
            (relay.offchain_key.clone(), relay.chain_key.clone()),
            relay.chain_api.clone(),
            relay.surb_store.clone(),
            HoprTicketFactory::new(MemoryStore::default()),
            Hash::default(),
            test_codec_config(),
            ledger,
        );
        let encoder = create_encoder(&sender);
        let packet = encoder
            .encode_packet(
                b"unacknowledged",
                ResolvedTransportRouting::Forward {
                    pseudonym: HoprPseudonym::random(),
                    forward_path: ValidatedPath::new(
                        sender.chain_key.public().to_address(),
                        vec![
                            relay.chain_key.public().to_address(),
                            PEERS[2].0.public().to_address(),
                            PEERS[3].0.public().to_address(),
                        ],
                        &sender.chain_api.as_path_resolver(),
                    )
                    .await?,
                    return_paths: vec![],
                },
                None,
                None,
            )?
            .data;
        Ok((
            encoder,
            decoder,
            packet,
            sender.offchain_key.public().into(),
            sender.chain_key.public().to_address(),
        ))
    }

    #[tokio::test]
    async fn a_decode_failing_after_the_reservation_leaves_nothing_reserved() -> anyhow::Result<()> {
        let ledger = Arc::new(crate::UnackedValueLedger::new(std::time::Duration::from_secs(60)));
        let (_, decoder, packet, sender_id, issuer) = relay_setup(ledger.clone(), true).await?;

        let result = decoder.decode(sender_id, packet);
        assert!(
            matches!(
                result,
                Err(IncomingPacketError::ProcessingError(
                    _,
                    HoprProtocolError::ChannelNotFound(..)
                ))
            ),
            "expected ChannelNotFound, got {result:?}"
        );
        assert_eq!(HoprBalance::zero(), ledger.reserved(&issuer));
        Ok(())
    }

    #[tokio::test]
    async fn dropping_a_decoded_forwarded_packet_releases_its_incoming_reservation() -> anyhow::Result<()> {
        let ledger = Arc::new(crate::UnackedValueLedger::new(std::time::Duration::from_millis(100)));
        let (_, decoder, packet, sender_id, issuer) = relay_setup(ledger.clone(), false).await?;

        let decoded = decoder.decode(sender_id, packet)?;
        assert!(
            matches!(decoded, IncomingPacket::Forwarded(_)),
            "expected a forwarded packet, got: {decoded:?}"
        );
        assert!(ledger.reserved(&issuer) > HoprBalance::zero());

        // Dropping the decoded packet before the pipeline accepts its ticket must release the reservation.
        drop(decoded);
        assert_eq!(HoprBalance::zero(), ledger.reserved(&issuer));

        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(
            HoprBalance::zero(),
            ledger.expired_unacked(&issuer),
            "a decoded packet dropped with its guard must not expire into bad debt"
        );
        Ok(())
    }

    #[tokio::test]
    async fn an_already_reserved_key_is_rejected_without_an_outgoing_ticket() -> anyhow::Result<()> {
        let ledger = Arc::new(crate::UnackedValueLedger::new(std::time::Duration::from_secs(60)));
        let (_, decoder, packet, sender_id, issuer) = relay_setup(ledger.clone(), false).await?;

        let first = decoder.decode(sender_id, packet)?;
        let received = match &first {
            IncomingPacket::Forwarded(fwd) => fwd.received_ticket,
            other => anyhow::bail!("packet is not forwarded: {other:?}"),
        };
        assert!(ledger.reserved(&issuer) > HoprBalance::zero());
        let reserved_after_first = ledger.reserved(&issuer);

        // A fresh sender issues its first ticket on the same (issuer, epoch, index) again.
        let (_, decoder2, packet2, sender_id2, _) = relay_setup(ledger.clone(), false).await?;
        assert_eq!(
            0,
            received.verified_ticket().index,
            "test assumes a fresh sender starts at index 0"
        );

        let result = decoder2.decode(sender_id2, packet2);
        assert!(
            matches!(result, Err(IncomingPacketError::DuplicateTicketIndex(..))),
            "expected DuplicateTicketIndex, got {result:?}"
        );
        assert_eq!(reserved_after_first, ledger.reserved(&issuer));
        Ok(())
    }

    /// The relay must stop signing outgoing multihop tickets once their cumulative face value has used up the
    /// outgoing channel balance, even when each single ticket would fit the balance and the incoming ticket is
    /// still valid.
    #[tokio::test]
    async fn relay_refuses_an_outgoing_ticket_over_cumulative_channel_exposure() -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;
        let sender = create_node(0, &blokli_client).await?;
        let relay = create_node(1, &blokli_client).await?;

        let ledger = Arc::new(crate::UnackedValueLedger::new(std::time::Duration::from_secs(60)));
        let outgoing_ledger = Arc::new(crate::OutgoingTicketLedger::new());
        let relay_decoder = HoprDecoder::new(
            (relay.offchain_key.clone(), relay.chain_key.clone()),
            relay.chain_api.clone(),
            relay.surb_store.clone(),
            HoprTicketFactory::new(MemoryStore::default()),
            Hash::default(),
            test_codec_config(),
            ledger.clone(),
        )
        .with_outgoing_ticket_ledger(outgoing_ledger.clone());
        let sender_encoder = create_encoder(&sender);

        let forward_path = ValidatedPath::new(
            sender.chain_key.public().to_address(),
            vec![
                relay.chain_key.public().to_address(),
                PEERS[2].0.public().to_address(),
                PEERS[3].0.public().to_address(),
            ],
            &sender.chain_api.as_path_resolver(),
        )
        .await?;
        let packet = sender_encoder
            .encode_packet(
                b"outgoing-exposure",
                ResolvedTransportRouting::Forward {
                    pseudonym: HoprPseudonym::random(),
                    forward_path,
                    return_paths: vec![],
                },
                None,
                None,
            )?
            .data;

        // Exhaust the relay -> PEERS[2] channel's 100 wxHOPR balance with 100 face-value-1 wxHOPR tickets.
        let mut outgoing_channel = ChannelEntry::builder()
            .between(&relay.chain_key, &PEERS[2].0)
            .balance(HoprBalance::new_base(100))
            .ticket_index(0)
            .status(ChannelStatus::Open)
            .epoch(1)
            .build()?;
        let pre_exposure_factory = HoprTicketFactory::new(MemoryStore::default());
        for _ in 0..100 {
            outgoing_ledger
                .new_multihop_ticket(
                    &pre_exposure_factory,
                    &outgoing_channel,
                    std::num::NonZeroU8::new(2).expect("path position"),
                    WinningProbability::ALWAYS,
                    HoprBalance::new_base(1),
                    None,
                )
                .map_err(|e| anyhow::anyhow!("pre-exposure ticket: {e}"))?;
        }
        assert_eq!(HoprBalance::new_base(100), outgoing_ledger.total_outstanding());

        let result = relay_decoder.decode(sender.offchain_key.public().into(), packet);
        assert!(
            matches!(
                result,
                Err(IncomingPacketError::ProcessingError(
                    _,
                    HoprProtocolError::OutgoingTicketExposureExceeded { .. }
                ))
            ),
            "expected OutgoingTicketExposureExceeded, got {result:?}"
        );
        assert_eq!(
            HoprBalance::new_base(100),
            outgoing_ledger.total_outstanding(),
            "the refused ticket must not be added to the exposure"
        );
        assert_eq!(
            HoprBalance::zero(),
            ledger.reserved(&sender.chain_key.public().to_address()),
            "the refused relay must release the incoming reservation"
        );

        // Once the on-chain state shows a high-index winning redemption (index advanced past all earlier losers,
        // balance reduced by the winning face value), the settled exposure is released and a new ticket fits again.
        outgoing_channel.ticket_index = 100;
        outgoing_channel.balance = HoprBalance::new_base(99);
        outgoing_ledger
            .new_multihop_ticket(
                &pre_exposure_factory,
                &outgoing_channel,
                std::num::NonZeroU8::new(2).expect("path position"),
                WinningProbability::ALWAYS,
                HoprBalance::new_base(1),
                None,
            )
            .map_err(|e| anyhow::anyhow!("post-redemption ticket: {e}"))?;
        Ok(())
    }

    #[tokio::test]
    async fn a_repeated_index_is_still_refused_after_the_ledger_ttl() -> anyhow::Result<()> {
        let ledger = Arc::new(crate::UnackedValueLedger::new(std::time::Duration::from_millis(100)));
        let (_, decoder, packet, sender_id, issuer) = relay_setup(ledger.clone(), false).await?;
        decoder.decode(sender_id, packet)?;

        std::thread::sleep(std::time::Duration::from_millis(250));
        assert_eq!(HoprBalance::zero(), ledger.reserved(&issuer));

        // A fresh sender issues its first ticket on the same (issuer, epoch, index) again.
        let (_, decoder2, packet2, sender_id2, _) = relay_setup(ledger.clone(), false).await?;
        let result = decoder2.decode(sender_id2, packet2);
        assert!(
            matches!(result, Err(IncomingPacketError::DuplicateTicketIndex(..))),
            "expected DuplicateTicketIndex, got {result:?}"
        );
        assert_eq!(HoprBalance::zero(), ledger.reserved(&issuer));
        Ok(())
    }

    #[tokio::test]
    async fn an_index_stays_used_when_the_decode_fails_behind_its_reservation() -> anyhow::Result<()> {
        let ledger = Arc::new(crate::UnackedValueLedger::new(std::time::Duration::from_secs(60)));
        let (_, failing, packet, sender_id, issuer) = relay_setup(ledger.clone(), true).await?;
        let result = failing.decode(sender_id, packet);
        assert!(
            matches!(
                result,
                Err(IncomingPacketError::ProcessingError(
                    _,
                    HoprProtocolError::ChannelNotFound(..)
                ))
            ),
            "expected ChannelNotFound, got {result:?}"
        );
        assert_eq!(HoprBalance::zero(), ledger.reserved(&issuer));

        // A fresh sender issues its first ticket on the same (issuer, epoch, index) again.
        let (_, decoder, packet2, sender_id2, _) = relay_setup(ledger.clone(), false).await?;
        let result = decoder.decode(sender_id2, packet2);
        assert!(
            matches!(result, Err(IncomingPacketError::DuplicateTicketIndex(..))),
            "expected DuplicateTicketIndex, got {result:?}"
        );
        assert_eq!(HoprBalance::zero(), ledger.reserved(&issuer));
        Ok(())
    }

    /// An issuer whose expired-unacknowledged value exceeds the configured limit must be refused before the relay
    /// looks up the outgoing channel or signs an outgoing ticket.
    #[tokio::test]
    async fn issuer_over_bad_debt_limit_is_refused_before_an_outgoing_ticket_is_signed() -> anyhow::Result<()> {
        let ledger = Arc::new(crate::UnackedValueLedger::new_with_bad_debt_limit(
            std::time::Duration::from_millis(50),
            HoprBalance::from(10_u32),
        ));
        // The relay lacks the outgoing channel: if the bad-debt check ran after the outgoing channel lookup, the
        // decode would fail with ChannelNotFound instead.
        let (_, decoder, packet, sender_id, issuer) = relay_setup(ledger.clone(), true).await?;

        // Create a reservation that can never be acknowledged on a non-conflicting index and let it expire.
        ledger
            .try_reserve(
                &issuer,
                1,
                999,
                HoprBalance::from(50_u32),
                HoprBalance::from(50_u32),
                HoprBalance::from(50_u32),
                HoprBalance::zero(),
            )
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        std::thread::sleep(std::time::Duration::from_millis(90));
        assert_eq!(HoprBalance::from(50_u32), ledger.expired_unacked(&issuer));

        let outgoing_ledger = decoder.outgoing_ticket_ledger();
        let result = decoder.decode(sender_id, packet);
        assert!(
            matches!(
                result,
                Err(IncomingPacketError::ProcessingError(
                    _,
                    HoprProtocolError::IssuerBadDebt { issuer: bad_issuer, debt, limit }
                )) if bad_issuer == issuer
                    && debt == HoprBalance::from(50_u32)
                    && limit == HoprBalance::from(10_u32)
            ),
            "expected IssuerBadDebt, got {result:?}"
        );
        assert_eq!(HoprBalance::zero(), outgoing_ledger.total_outstanding());
        assert_eq!(HoprBalance::zero(), ledger.reserved(&issuer));
        Ok(())
    }

    /// End-to-end K4-1 two-window scenario: real relayed packets whose tickets are never acknowledged exhaust the
    /// stake, cross the ledger TTL, and then earn the issuer no fresh relaying credit. After the TTL the relay must
    /// neither accept another packet nor sign another outgoing ticket.
    #[tokio::test]
    async fn never_acknowledged_issuer_does_not_get_fresh_credit_after_the_ttl() -> anyhow::Result<()> {
        let ttl = std::time::Duration::from_millis(200);
        let blokli = create_blokli_client()?;
        let sender = create_node(0, &blokli).await?;
        let relay = create_node(1, &blokli).await?;

        let ledger = Arc::new(crate::UnackedValueLedger::new_with_bad_debt_limit(
            ttl,
            HoprBalance::zero(),
        ));
        let outgoing_ledger = Arc::new(crate::OutgoingTicketLedger::new_with_ttl(ttl));
        let decoder = HoprDecoder::new(
            (relay.offchain_key.clone(), relay.chain_key.clone()),
            relay.chain_api.clone(),
            relay.surb_store.clone(),
            HoprTicketFactory::new(MemoryStore::default()),
            Hash::default(),
            test_codec_config(),
            ledger.clone(),
        )
        .with_outgoing_ticket_ledger(outgoing_ledger.clone());
        let encoder = create_encoder(&sender);
        let forward_path = ValidatedPath::new(
            sender.chain_key.public().to_address(),
            vec![
                relay.chain_key.public().to_address(),
                PEERS[2].0.public().to_address(),
                PEERS[3].0.public().to_address(),
            ],
            &sender.chain_api.as_path_resolver(),
        )
        .await?;
        let encode = || -> anyhow::Result<bytes::Bytes> {
            Ok(encoder
                .encode_packet(
                    b"k4-1-never-acknowledged",
                    ResolvedTransportRouting::Forward {
                        pseudonym: HoprPseudonym::random(),
                        forward_path: forward_path.clone(),
                        return_paths: vec![],
                    },
                    None,
                    None,
                )?
                .data)
        };
        let sender_id = sender.offchain_key.public().into();
        let issuer = sender.chain_key.public().to_address();

        // Window 1: fill the relay until the incoming stake, outgoing exposure or bad-debt gate stops it.
        let mut accepted = 0usize;
        for _ in 0..200 {
            match decoder.decode(sender_id, encode()?) {
                Ok(IncomingPacket::Forwarded(mut fwd)) => {
                    accepted += 1;
                    // The test never acknowledges the ticket; disarm the guards as the pipeline would after accepting
                    // and forwarding the ticket.
                    if let Some(guard) = fwd.outgoing_exposure.as_mut() {
                        guard.disarm();
                    }
                    if let Some(guard) = fwd.incoming_reservation.as_mut() {
                        guard.disarm();
                    }
                }
                Ok(other) => anyhow::bail!("unexpected decoded packet: {other:?}"),
                Err(IncomingPacketError::InvalidTicket(
                    _,
                    hopr_crypto_packet::errors::TicketValidationError {
                        kind: hopr_crypto_packet::errors::ValidationErrorKind::InsufficientFunds(..),
                        ..
                    },
                )) => break,
                Err(IncomingPacketError::ProcessingError(
                    _,
                    HoprProtocolError::OutgoingTicketExposureExceeded { .. },
                )) => break,
                Err(IncomingPacketError::ProcessingError(_, HoprProtocolError::IssuerBadDebt { .. })) => break,
                Err(other) => anyhow::bail!("unexpected rejection in window 1: {other:?}"),
            }
        }
        assert!(
            accepted > 0,
            "the relay must have accepted a real packet before the TTL"
        );
        assert!(
            ledger.reserved(&issuer) > HoprBalance::zero(),
            "the accepted tickets must hold a reservation before the TTL"
        );

        std::thread::sleep(ttl + std::time::Duration::from_millis(150));
        assert_eq!(ledger.reserved(&issuer), HoprBalance::zero());
        assert!(
            ledger.expired_unacked(&issuer) > HoprBalance::zero(),
            "the expired reservation must have moved into bad debt"
        );
        assert_eq!(
            outgoing_ledger.total_outstanding(),
            HoprBalance::zero(),
            "the outgoing exposure must also expire with the TTL"
        );

        // Window 2: every packet must be refused before any outgoing ticket is signed, even with fresh indices.
        for attempt in 0..3 {
            let result = decoder.decode(sender_id, encode()?);
            assert!(
                matches!(
                    result,
                    Err(IncomingPacketError::ProcessingError(
                        _,
                        HoprProtocolError::IssuerBadDebt { issuer: bad_issuer, debt, limit }
                    )) if bad_issuer == issuer && debt > HoprBalance::zero() && limit == HoprBalance::zero()
                ),
                "attempt {attempt}: expected the indebted issuer to be refused by the bad-debt gate, got {result:?}"
            );
        }
        assert_eq!(
            outgoing_ledger.total_outstanding(),
            HoprBalance::zero(),
            "no outgoing ticket may be signed for an issuer over its bad-debt limit"
        );
        assert_eq!(ledger.reserved(&issuer), HoprBalance::zero());
        Ok(())
    }

    #[tokio::test]
    async fn encode_decode_packet_full_round_trip() -> anyhow::Result<()> {
        let f = PixTestFixture::new().await?;
        let data = b"some random message to encode and decode";
        let resp = b"some random response to encode and decode";

        let pseudonym = HoprPseudonym::random();
        let out_packet = f.sender_encoder.encode_packet(
            data,
            ResolvedTransportRouting::Forward {
                pseudonym,
                forward_path: f.forward_path.clone(),
                return_paths: vec![f.return_path.clone()],
            },
            None,
            None,
        )?;

        let fwd_packet = f
            .relay_decoder
            .decode(f.sender.offchain_key.public().into(), out_packet.data)?;
        let fwd_packet = fwd_packet
            .try_as_forwarded()
            .ok_or(anyhow::anyhow!("packet is not forwarded"))?;

        let in_packet = f
            .receiver_decoder
            .decode(f.relay.offchain_key.public().into(), fwd_packet.data)?;
        let in_packet = in_packet.try_as_final().ok_or(anyhow::anyhow!("packet is not final"))?;
        assert_eq!(data, in_packet.plain_text.as_ref());

        let out_packet = f.surb_reply(pseudonym, resp)?;

        let fwd_packet = f
            .relay_decoder
            .decode(f.receiver.offchain_key.public().into(), out_packet.data)?;
        let fwd_packet = fwd_packet
            .try_as_forwarded()
            .ok_or(anyhow::anyhow!("packet is not forwarded"))?;

        f.sender_assert_reply(fwd_packet.data, resp)?;

        Ok(())
    }

    /// A reply carries the SURB's alpha, so its replay token is fixed when the SURB was minted. Two replies over
    /// two different SURBs must both be accepted, and the replay of one must be rejected - which is what keeps the
    /// shared alpha of the SURB mechanism from looking like a replay to the filter.
    #[tokio::test]
    async fn surb_replies_should_be_distinct_but_replayable() -> anyhow::Result<()> {
        let f = PixTestFixture::new().await?;
        let pseudonym = HoprPseudonym::random();

        // Ask for two SURBs, so the receiver can produce two distinct replies.
        let out_packet = f.sender_encoder.encode_packet(
            b"a message carrying surbs",
            ResolvedTransportRouting::Forward {
                pseudonym,
                forward_path: f.forward_path.clone(),
                return_paths: vec![f.return_path.clone(), f.return_path.clone()],
            },
            None,
            None,
        )?;

        let fwd_packet = f
            .relay_decoder
            .decode(f.sender.offchain_key.public().into(), out_packet.data)?;
        let fwd_packet = fwd_packet
            .try_as_forwarded()
            .ok_or(anyhow::anyhow!("packet is not forwarded"))?;
        f.receiver_decoder
            .decode(f.relay.offchain_key.public().into(), fwd_packet.data)?;

        let first = f.surb_reply(pseudonym, b"first reply")?;
        let second = f.surb_reply(pseudonym, b"second reply")?;

        // The relay sees each reply, so its filter is where a legitimate reply must not look like a replay.
        let forwarded_first = f
            .relay_decoder
            .decode(f.receiver.offchain_key.public().into(), first.data.clone())?;
        f.relay_decoder
            .decode(f.receiver.offchain_key.public().into(), second.data)?;

        let forwarded_first = forwarded_first
            .try_as_forwarded()
            .ok_or(anyhow::anyhow!("packet is not forwarded"))?
            .data
            .clone();

        // Delivering the reply consumes its opener at the destination.
        f.sender_assert_reply(forwarded_first.clone(), b"first reply")?;

        // A duplicate must still be recognised as a replay there, rather than reported undecodable because the
        // opener it needs is already gone.
        let replayed_at_destination = f
            .sender_decoder
            .decode(f.relay.offchain_key.public().into(), forwarded_first);
        assert!(
            replayed_at_destination
                .err()
                .context("a duplicate reply must be rejected")?
                .is_replay(),
            "a duplicate reply must be a replay even though its opener was consumed"
        );

        // And the wire copy is caught at the relay as well.
        let replayed = f
            .relay_decoder
            .decode(f.receiver.offchain_key.public().into(), first.data);
        assert!(
            replayed.err().context("a replayed reply must be rejected")?.is_replay(),
            "a replayed reply must be caught"
        );

        Ok(())
    }

    /// A packet that never authenticates must not consume the SURB reply opener it names. The opener lookup is a
    /// removing read, so if it ran for a forged packet the genuine reply would find nothing and be lost.
    #[tokio::test]
    async fn a_forged_packet_should_not_consume_a_reply_opener() -> anyhow::Result<()> {
        let f = PixTestFixture::new().await?;
        let pseudonym = HoprPseudonym::random();

        // One SURB out to the receiver, so the sender holds the opener that will decrypt the reply.
        let out_packet = f.sender_encoder.encode_packet(
            b"a message carrying a surb",
            ResolvedTransportRouting::Forward {
                pseudonym,
                forward_path: f.forward_path.clone(),
                return_paths: vec![f.return_path.clone()],
            },
            None,
            None,
        )?;
        let fwd_packet = f
            .relay_decoder
            .decode(f.sender.offchain_key.public().into(), out_packet.data)
            .context("relay must forward the packet carrying the surb")?
            .try_as_forwarded()
            .ok_or(anyhow::anyhow!("packet is not forwarded"))?
            .data
            .clone();
        f.receiver_decoder
            .decode(f.relay.offchain_key.public().into(), fwd_packet)
            .context("receiver must accept the packet and store the surb")?;

        // The reply leaves the receiver and is relayed back towards the sender, which is where its opener lives.
        let reply = f.surb_reply(pseudonym, b"the genuine reply")?;
        let reply_to_sender = f
            .relay_decoder
            .decode(f.receiver.offchain_key.public().into(), reply.data)
            .context("relay must forward the reply")?
            .try_as_forwarded()
            .ok_or(anyhow::anyhow!("reply is not forwarded"))?
            .data
            .clone();

        // A forged copy of what the sender will receive: a valid alpha, so the tag is derivable and `is_replay`
        // runs, but a corrupted header, so it never authenticates - and so must never reach the opener lookup.
        const ALPHA_LEN: usize = 32;
        let mut forged = reply_to_sender.to_vec();
        forged[ALPHA_LEN..ALPHA_LEN + 64].fill(0xff);
        let forged = Bytes::from(forged);

        assert!(
            f.sender_decoder
                .decode(f.relay.offchain_key.public().into(), forged)
                .err()
                .context("a forged reply must be rejected")?
                .is_undecodable(),
            "a forged reply must not decode"
        );

        // The genuine reply must still decrypt at the sender, which it can only do if its opener survived.
        f.sender_assert_reply(reply_to_sender, b"the genuine reply")?;

        Ok(())
    }

    /// Two concurrent decodes of the *same reply* must deliver it, not consume each other's opener.
    ///
    /// The pipeline decodes on a pool, so both copies pass `is_replay`, both look the opener up, and only one of
    /// them can win the tag race. If the lookup consumed the opener, the loser would fail and the winner would
    /// then find nothing to decrypt with - losing a reply that arrived intact.
    #[test]
    fn concurrent_decodes_of_a_reply_should_still_deliver_it() -> anyhow::Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        let f = runtime.block_on(PixTestFixture::new())?;
        let pseudonym = HoprPseudonym::random();

        let out_packet = f.sender_encoder.encode_packet(
            b"a message carrying a surb",
            ResolvedTransportRouting::Forward {
                pseudonym,
                forward_path: f.forward_path.clone(),
                return_paths: vec![f.return_path.clone()],
            },
            None,
            None,
        )?;
        let fwd_packet = f
            .relay_decoder
            .decode(f.sender.offchain_key.public().into(), out_packet.data)
            .context("relay must forward the packet carrying the surb")?
            .try_as_forwarded()
            .ok_or(anyhow::anyhow!("packet is not forwarded"))?
            .data
            .clone();
        f.receiver_decoder
            .decode(f.relay.offchain_key.public().into(), fwd_packet)
            .context("receiver must accept the packet and store the surb")?;

        let reply = f.surb_reply(pseudonym, b"the genuine reply")?;
        let reply_to_sender = f
            .relay_decoder
            .decode(f.receiver.offchain_key.public().into(), reply.data)
            .context("relay must forward the reply")?
            .try_as_forwarded()
            .ok_or(anyhow::anyhow!("reply is not forwarded"))?
            .data
            .clone();

        // Both copies race through the sender's decoder, released together.
        let sender_decoder = std::sync::Arc::new(create_decoder(&f.sender));
        let relay_peer_id: PeerId = f.relay.offchain_key.public().into();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let outcomes: Vec<_> = std::thread::scope(|scope| {
            let handles = (0..2)
                .map(|_| {
                    let (decoder, data, barrier) = (sender_decoder.clone(), reply_to_sender.clone(), barrier.clone());
                    scope.spawn(move || {
                        barrier.wait();
                        decoder.decode(relay_peer_id, data)
                    })
                })
                .collect::<Vec<_>>();
            handles
                .into_iter()
                .map(|h| h.join().map_err(|_| anyhow::anyhow!("decode must not panic")))
                .collect::<anyhow::Result<Vec<_>>>()
        })?;

        let delivered = outcomes.iter().filter(|o| o.is_ok()).count();
        assert_eq!(1, delivered, "exactly one copy must be delivered; got {outcomes:?}");
        assert!(
            outcomes.iter().any(|o| matches!(o, Err(e) if e.is_replay())),
            "the other copy must be recognised as a replay"
        );

        Ok(())
    }

    /// The decoder reports the shortest return path among the SURBs a packet carried, which is what
    /// lets an Exit turn away a PIX offer whose shares could never be decrypted.
    #[tokio::test]
    async fn decode_should_report_the_shortest_return_path_of_the_carried_surbs() -> anyhow::Result<()> {
        let f = PixTestFixture::new().await?;
        let direct_return_path = ValidatedPath::direct(
            *f.sender.offchain_key.public(),
            f.sender.chain_key.public().to_address(),
        );

        for (return_paths, expected) in [
            (vec![], None),
            (vec![f.return_path.clone()], Some(1)),
            (vec![f.return_path.clone(), direct_return_path], Some(0)),
        ] {
            let out_packet = f.sender_encoder.encode_packet(
                b"some random message to encode and decode",
                ResolvedTransportRouting::Forward {
                    pseudonym: HoprPseudonym::random(),
                    forward_path: f.forward_path.clone(),
                    return_paths,
                },
                None,
                None,
            )?;

            let fwd_packet = f
                .relay_decoder
                .decode(f.sender.offchain_key.public().into(), out_packet.data)?;
            let fwd_packet = fwd_packet
                .try_as_forwarded()
                .ok_or(anyhow::anyhow!("packet is not forwarded"))?;

            let in_packet = f
                .receiver_decoder
                .decode(f.relay.offchain_key.public().into(), fwd_packet.data)?;
            let in_packet = in_packet.try_as_final().ok_or(anyhow::anyhow!("packet is not final"))?;
            assert_eq!(expected, in_packet.info.min_return_path_hops);
        }

        Ok(())
    }

    /// The Exit reads the same tag the Entry computed at the encoder, and a SURB reply carries none.
    #[tokio::test]
    async fn the_encoder_tag_should_equal_the_decoder_tag_and_replies_should_carry_none() -> anyhow::Result<()> {
        let f = PixTestFixture::new().await?;
        let pseudonym = HoprPseudonym::random();
        let out_packet = f.sender_encoder.encode_packet(
            b"some random message to encode and decode",
            ResolvedTransportRouting::Forward {
                pseudonym,
                forward_path: f.forward_path.clone(),
                return_paths: vec![f.return_path.clone()],
            },
            None,
            None,
        )?;
        let sent_tag = out_packet.forward_receipt_tag;
        assert!(sent_tag.is_some());

        let fwd_packet = f
            .relay_decoder
            .decode(f.sender.offchain_key.public().into(), out_packet.data)?;
        let fwd_packet = fwd_packet
            .try_as_forwarded()
            .ok_or(anyhow::anyhow!("packet is not forwarded"))?;
        let in_packet = f
            .receiver_decoder
            .decode(f.relay.offchain_key.public().into(), fwd_packet.data)?;
        let in_packet = in_packet.try_as_final().ok_or(anyhow::anyhow!("packet is not final"))?;
        assert_eq!(sent_tag, in_packet.info.forward_receipt_tag);

        let reply = f.surb_reply(pseudonym, b"reply")?;
        assert_eq!(None, reply.forward_receipt_tag);
        let fwd_packet = f
            .relay_decoder
            .decode(f.receiver.offchain_key.public().into(), reply.data)?;
        let fwd_packet = fwd_packet
            .try_as_forwarded()
            .ok_or(anyhow::anyhow!("packet is not forwarded"))?;
        let in_packet = f
            .sender_decoder
            .decode(f.relay.offchain_key.public().into(), fwd_packet.data)?;
        let in_packet = in_packet.try_as_final().ok_or(anyhow::anyhow!("packet is not final"))?;
        assert_eq!(None, in_packet.info.forward_receipt_tag);

        Ok(())
    }

    /// Counts the events by level. `enabled` is always true, so the logging macros' bodies actually run.
    #[derive(Default)]
    struct LevelCounter {
        warnings: AtomicU64,
        debugs: AtomicU64,
    }

    impl tracing::Subscriber for LevelCounter {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            match *event.metadata().level() {
                tracing::Level::WARN => self.warnings.fetch_add(1, Ordering::Relaxed),
                tracing::Level::DEBUG => self.debugs.fetch_add(1, Ordering::Relaxed),
                _ => 0,
            };
        }

        fn enter(&self, _: &tracing::span::Id) {}

        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// A sender that bypasses the balancer gate keeps the Exit's share-less tier full, so each packet it
    /// sends evicts share-less SURBs although no share is lost. The decoder reports that at debug level
    /// only: the store's interval summary carries the warning, which a lost share always triggers, so such
    /// a flood must not log once per packet.
    #[tokio::test]
    async fn decode_should_not_warn_per_packet_when_a_full_buffer_drops_share_less_surbs() -> anyhow::Result<()> {
        let f = PixTestFixture::new().await?;
        let pseudonym = HoprPseudonym::random();

        // A packet carrying a return path, sent as far as the relay's output, which is what the receiver gets.
        let from_relay = || -> anyhow::Result<bytes::Bytes> {
            let out_packet = f.sender_encoder.encode_packet(
                b"some random message to encode and decode",
                ResolvedTransportRouting::Forward {
                    pseudonym,
                    forward_path: f.forward_path.clone(),
                    return_paths: vec![f.return_path.clone()],
                },
                None,
                None,
            )?;
            let fwd_packet = f
                .relay_decoder
                .decode(f.sender.offchain_key.public().into(), out_packet.data)?;
            let fwd_packet = fwd_packet
                .try_as_forwarded()
                .ok_or(anyhow::anyhow!("packet is not forwarded"))?;
            Ok(fwd_packet.data)
        };
        let receive = |data: bytes::Bytes| -> anyhow::Result<AuxiliaryPacketInfo> {
            let in_packet = f.receiver_decoder.decode(f.relay.offchain_key.public().into(), data)?;
            let in_packet = in_packet.try_as_final().ok_or(anyhow::anyhow!("packet is not final"))?;
            Ok(in_packet.info)
        };

        // The first packet leaves a real, share-less SURB behind. Take it, and fill the buffer to capacity
        // with copies of it, as a sender that has been outproducing the Exit for a while would have.
        // The full-buffer arithmetic is admitted-ring arithmetic: unadmitted SURBs would cap out at the
        // quarantine's 16, so admit the pseudonym the way an established Session would have.
        receive(from_relay()?)?;
        f.receiver
            .surb_store
            .admit(&pseudonym, SurbStoreConfig::default().rb_capacity);
        let surb = f
            .receiver
            .surb_store
            .find_surb(SurbMatcher::Pseudonym(pseudonym))
            .ok_or(anyhow::anyhow!("the first packet must have left a SURB behind"))?
            .surb;
        let capacity = SurbStoreConfig::default().rb_capacity;
        let filled = f.receiver.surb_store.insert_surbs(
            pseudonym,
            (0..capacity as u64).map(|i| (i.to_be_bytes(), surb.clone())).collect(),
        );
        assert_eq!(capacity, filled.retained, "precondition: the buffer is full");

        // Only the receiver's decode is recorded: the fixture's relay logs warnings of its own.
        let data = from_relay()?;
        let log = Arc::new(LevelCounter::default());
        let info = tracing::subscriber::with_default(log.clone(), || receive(data))?;

        assert!(info.num_surbs > 0, "the packet must carry a return path");
        assert_eq!(
            info.num_surbs, info.num_evicted_surbs,
            "each SURB of the packet costs the full buffer one, and that total is what the layers above are told"
        );
        assert_eq!(
            0,
            log.warnings.load(Ordering::Relaxed),
            "no share was lost, and the store's summary carries the warning, not the decoder"
        );
        assert!(
            log.debugs.load(Ordering::Relaxed) > 0,
            "the overflow is still reported, at debug level"
        );

        Ok(())
    }

    /// The SURB store behind the decoder reports how many of a packet's SURBs carry no PIX share: all of them before
    /// the sender has committed, none once it has.
    #[test_log::test(tokio::test)]
    async fn decode_should_report_the_surbs_that_carry_no_share() -> anyhow::Result<()> {
        let f = PixTestFixture::new().await?;
        let pseudonym = HoprPseudonym::random();
        let ssa_id = SsaId::new(pseudonym, 1.try_into()?);

        let reported = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let counter = reported.clone();
        assert!(
            f.receiver
                .surb_store
                .set_shareless_observer(Arc::new(move |observed, count| {
                    assert_eq!(pseudonym, *observed);
                    counter.fetch_add(count, std::sync::atomic::Ordering::Relaxed);
                }))
        );

        // Returns the number of SURBs the packet carried and how many of them were reported as share-less.
        let receive_with = |paths: usize, message: &'static [u8]| -> anyhow::Result<(usize, u64)> {
            let out_packet = f.sender_encoder.encode_packet(
                message,
                ResolvedTransportRouting::Forward {
                    pseudonym,
                    forward_path: f.forward_path.clone(),
                    return_paths: vec![f.return_path.clone(); paths],
                },
                None,
                None,
            )?;
            let fwd_packet = f
                .relay_decoder
                .decode(f.sender.offchain_key.public().into(), out_packet.data)?;
            let fwd_packet = fwd_packet
                .try_as_forwarded()
                .ok_or(anyhow::anyhow!("packet is not forwarded"))?;
            let before = reported.load(std::sync::atomic::Ordering::Relaxed);
            let in_packet = f
                .receiver_decoder
                .decode(f.relay.offchain_key.public().into(), fwd_packet.data)?;
            let num_surbs = in_packet
                .try_as_final()
                .ok_or(anyhow::anyhow!("packet is not final"))?
                .info
                .num_surbs;
            Ok((num_surbs, reported.load(std::sync::atomic::Ordering::Relaxed) - before))
        };
        let message = b"some random message to encode and decode";
        let receive = || receive_with(1, message);

        let (num_surbs, shareless) = receive()?;
        assert!(num_surbs > 0, "the packet must carry a return path");
        assert_eq!(num_surbs as u64, shareless, "no commitment yet");

        // A payload too short to be an application message still reports its SURBs.
        let (num_surbs, shareless) = receive_with(1, b"abc")?;
        assert!(num_surbs > 0, "the packet must carry a return path");
        assert_eq!(num_surbs as u64, shareless, "the payload is not looked at");

        let _ = f.receiver.ssa_rcn.new_exit_commitment(
            ssa_id,
            hopr_protocol_pix::PixParams::try_from_config::<HoprPixSpec>(f.sender.ssa_gen.config())?,
        )?;
        f.sender
            .ssa_gen
            .new_ssa_commitment(&pseudonym, ssa_id.ssa_index())?
            .process_into_reconstructor(&f.receiver.ssa_rcn)?;

        let (num_surbs, shareless) = receive()?;
        assert!(num_surbs > 0, "the packet must carry a return path");
        assert_eq!(0, shareless, "every SURB carries a share once committed");

        // Spend all but one of the committed shares, so the next packet's two SURBs split.
        let config = f.sender.ssa_gen.config();
        let total_shares =
            config.polynomials_per_ssa as usize * (config.threshold as usize + config.surplus_shares as usize);
        for _ in 0..total_shares - 2 {
            assert_eq!(0, receive()?.1);
        }
        let (num_surbs, shareless) = receive_with(2, message)?;
        assert_eq!(2, num_surbs);
        assert_eq!(1, shareless, "one SURB carries the last share, the other none");
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn encode_decode_packet_full_round_trip_with_pix() -> anyhow::Result<()> {
        let f = PixTestFixture::new().await?;

        let pseudonym = HoprPseudonym::random();
        let ssa_id = SsaId::new(pseudonym, 1.try_into()?);

        // New commitment of the receiver
        let _ = f.receiver.ssa_rcn.new_exit_commitment(
            ssa_id,
            hopr_protocol_pix::PixParams::try_from_config::<HoprPixSpec>(f.sender.ssa_gen.config())?,
        )?;

        // Sender makes a commitment too and delivers it to the receiver
        let sender_commitment = f.sender.ssa_gen.new_ssa_commitment(&pseudonym, ssa_id.ssa_index())?;
        sender_commitment.process_into_reconstructor(&f.receiver.ssa_rcn)?;

        // Need to generate multiple messages to recover the SSA
        let threshold = f.sender.ssa_gen.config().threshold as usize;
        let num_polys = f.sender.ssa_gen.config().polynomials_per_ssa as usize;
        let surplus = f.sender.ssa_gen.config().surplus_shares as usize;
        // Shares are emitted round-robin across the emission window, so every polynomial reaches
        // `threshold` inside the same round and the SSA completes on the last share of round
        // `threshold` — exactly the `polys × threshold` packets the agreed quota is priced on.
        // Draining one polynomial at a time instead spent earlier polynomials' surplus before the
        // last one had any shares at all, pushing recovery out to nearly the whole budget.
        //
        // That holds only while the *whole* SSA fits in one emission window. Above it the window
        // covers a prefix of the queue, later polynomials do not start until earlier ones are drained
        // to `threshold + surplus`, and recovery moves out to
        // `(polys − window)(threshold + surplus) + window × threshold`. This fixture is well under
        // the window; the assertion keeps a future widening from silently making the expectation
        // wrong rather than loudly failing.
        assert!(
            num_polys <= hopr_protocol_pix::SHARE_EMISSION_WINDOW,
            "recovery_at assumes the whole SSA fits in one emission window ({num_polys} polynomials against a window \
             of {})",
            hopr_protocol_pix::SHARE_EMISSION_WINDOW
        );
        let recovery_at = num_polys * threshold - 1;

        let num_msgs_to_recover_ssa = num_polys * (threshold + surplus);
        for i in 0..num_msgs_to_recover_ssa {
            let data = format!("some random message #{i} to encode and decode");
            let resp = format!("some random response #{i} to encode and decode");

            // Sender creates a packet
            let out_packet = f.sender_encoder.encode_packet(
                data.clone(),
                ResolvedTransportRouting::Forward {
                    pseudonym,
                    forward_path: f.forward_path.clone(),
                    return_paths: vec![f.return_path.clone()],
                },
                None,
                None,
            )?;

            // Relay decodes the packet
            let fwd_packet = f
                .relay_decoder
                .decode(f.sender.offchain_key.public().into(), out_packet.data)?;
            let fwd_packet = fwd_packet
                .try_as_forwarded()
                .ok_or(anyhow::anyhow!("packet is not forwarded"))?;

            // Receiver receives the packet from the relay and decodes it
            let in_packet = f
                .receiver_decoder
                .decode(f.relay.offchain_key.public().into(), fwd_packet.data)?;
            let in_packet = in_packet.try_as_final().ok_or(anyhow::anyhow!("packet is not final"))?;

            assert_eq!(pseudonym, in_packet.sender);
            assert_eq!(data.as_bytes(), in_packet.plain_text.as_ref());

            // Receiver creates a response packet using a SURB
            let out_packet = f.surb_reply(pseudonym, resp.clone())?;

            // Receiver discovers the encrypted share from the used SURB
            let enc_share = out_packet
                .encrypted_pix_share
                .ok_or(anyhow::anyhow!("no pix share found"))?;
            assert_eq!(pseudonym, enc_share.pseudonym);

            // The receiver inserts the encrypted share to be decoded by the acknowledgement from the relay
            f.receiver.ssa_rcn.insert_encrypted_share(
                f.relay.offchain_key.public(),
                out_packet.ack_challenge,
                enc_share,
            )?;

            let fwd_packet = f
                .relay_decoder
                .decode(f.receiver.offchain_key.public().into(), out_packet.data)?;
            let fwd_packet = fwd_packet
                .try_as_forwarded()
                .ok_or(anyhow::anyhow!("packet is not forwarded"))?;

            // Relay delivers the acknowledgement to back to the receiver
            let resolutions = f.receiver.ssa_rcn.acknowledge_shares(
                *f.relay.offchain_key.public(),
                vec![VerifiedAcknowledgement::new(fwd_packet.ack_key_prev_hop, &f.relay.offchain_key).leak()],
            )?;

            // Every share that advances reconstruction reports progress, so what distinguishes the
            // recovering share from the rest is the terminal resolution, not the resolution count.
            let recovered = resolutions
                .iter()
                .filter_map(|r| r.clone().try_as_recovered_ssa())
                .collect::<Vec<_>>();

            // Once enough shares have been received, the receiver can recover the SSA
            if i == recovery_at {
                assert_eq!(
                    1,
                    recovered.len(),
                    "expected exactly one recovery at #{i}: {resolutions:?}"
                );
                assert_eq!(recovered[0].ssa_id, ssa_id);
            } else {
                assert!(recovered.is_empty(), "no recovery must happen at #{i}: {resolutions:?}");
            }

            // Sender decodes the response packet
            f.sender_assert_reply(fwd_packet.data, resp.as_bytes())?;
        }

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn encode_decode_packet_full_round_trip_with_pix_multi_commitment() -> anyhow::Result<()> {
        let f = PixTestFixture::new().await?;

        const NUM_COMMITMENTS: usize = 2;
        const GAP_MSGS: usize = 10;

        let pseudonym = HoprPseudonym::random();

        let threshold = f.sender.ssa_gen.config().threshold as usize;
        let num_polys = f.sender.ssa_gen.config().polynomials_per_ssa as usize;
        let surplus = f.sender.ssa_gen.config().surplus_shares as usize;
        let shares_per_poly = threshold + surplus;
        let msgs_per_commitment = num_polys * shares_per_poly;

        // Create SSA IDs for all commitments upfront
        let ssa_ids: Vec<SsaId<HoprPseudonym>> = (0..NUM_COMMITMENTS)
            .map(|k| SsaId::new(pseudonym, ((k + 1) as u32).try_into().unwrap()))
            .collect();

        // --- First commitment setup (before the loop) ---
        let _ = f.receiver.ssa_rcn.new_exit_commitment(
            ssa_ids[0],
            hopr_protocol_pix::PixParams::try_from_config::<HoprPixSpec>(f.sender.ssa_gen.config())?,
        )?;
        let sender_commitment = f
            .sender
            .ssa_gen
            .new_ssa_commitment(&pseudonym, ssa_ids[0].ssa_index())?;
        sender_commitment.process_into_reconstructor(&f.receiver.ssa_rcn)?;

        let segment_len = msgs_per_commitment + GAP_MSGS;

        let mut recovered_ssa_ids: Vec<SsaId<HoprPseudonym>> = Vec::new();
        let mut no_share_indices: Vec<usize> = Vec::new();

        let total_msgs = NUM_COMMITMENTS * msgs_per_commitment + (NUM_COMMITMENTS - 1) * GAP_MSGS;

        for i in 0..total_msgs {
            let data = format!("some random message #{i} to encode and decode");
            let resp = format!("some random response #{i} to encode and decode");

            // 1. Forward: sender encodes with SURB
            let out_packet = f.sender_encoder.encode_packet(
                data.clone(),
                ResolvedTransportRouting::Forward {
                    pseudonym,
                    forward_path: f.forward_path.clone(),
                    return_paths: vec![f.return_path.clone()],
                },
                None,
                None,
            )?;

            // 2. Relay decodes forward packet
            let fwd_packet = f
                .relay_decoder
                .decode(f.sender.offchain_key.public().into(), out_packet.data)?;
            let fwd_packet = fwd_packet
                .try_as_forwarded()
                .ok_or(anyhow::anyhow!("packet is not forwarded"))?;

            // 3. Receiver decodes forward packet
            let in_packet = f
                .receiver_decoder
                .decode(f.relay.offchain_key.public().into(), fwd_packet.data)?;
            let in_packet = in_packet.try_as_final().ok_or(anyhow::anyhow!("packet is not final"))?;
            assert_eq!(pseudonym, in_packet.sender);
            assert_eq!(data.as_bytes(), in_packet.plain_text.as_ref());

            // 4. Receiver finds SURB and encodes reply
            let out_packet = f.surb_reply(pseudonym, resp.clone())?;

            // 5. Relay decodes the reply (always)
            let fwd_packet = f
                .relay_decoder
                .decode(f.receiver.offchain_key.public().into(), out_packet.data)?;
            let fwd_packet = fwd_packet
                .try_as_forwarded()
                .ok_or(anyhow::anyhow!("packet is not forwarded"))?;

            let pos_in_segment = i % segment_len;

            // 6. Determine if we are in a share phase or a gap
            if pos_in_segment < msgs_per_commitment {
                // Share phase — PIX share should exist
                let enc_share = out_packet
                    .encrypted_pix_share
                    .ok_or(anyhow::anyhow!("expected pix share at msg #{i}"))?;
                assert_eq!(pseudonym, enc_share.pseudonym);

                f.receiver.ssa_rcn.insert_encrypted_share(
                    f.relay.offchain_key.public(),
                    out_packet.ack_challenge,
                    enc_share,
                )?;

                let resolutions = f.receiver.ssa_rcn.acknowledge_shares(
                    *f.relay.offchain_key.public(),
                    vec![VerifiedAcknowledgement::new(fwd_packet.ack_key_prev_hop, &f.relay.offchain_key).leak()],
                )?;

                // Progress resolutions accompany every share that advances reconstruction; only a
                // recovery is a milestone worth collecting here.
                recovered_ssa_ids.extend(
                    resolutions
                        .into_iter()
                        .filter_map(|r| r.try_as_recovered_ssa())
                        .map(|r| r.ssa_id),
                );
            } else {
                // Gap phase — no PIX share
                assert!(
                    out_packet.encrypted_pix_share.is_none(),
                    "unexpected PIX share during gap at message #{i}"
                );
                no_share_indices.push(i);

                // At the last message of this gap, set up the next commitment
                if pos_in_segment == segment_len - 1 {
                    let next_idx = i / segment_len + 1;
                    let _ = f.receiver.ssa_rcn.new_exit_commitment(
                        ssa_ids[next_idx],
                        hopr_protocol_pix::PixParams::try_from_config::<HoprPixSpec>(f.sender.ssa_gen.config())?,
                    )?;
                    let next_commitment = f
                        .sender
                        .ssa_gen
                        .new_ssa_commitment(&pseudonym, ssa_ids[next_idx].ssa_index())?;
                    next_commitment.process_into_reconstructor(&f.receiver.ssa_rcn)?;
                }
            }

            // 7. Sender decodes the response (always)
            f.sender_assert_reply(fwd_packet.data, resp.as_bytes())?;
        }

        // --- Final verification ---

        // 1. Verify the number of recovered secrets equals the number of commitments made
        assert_eq!(
            recovered_ssa_ids.len(),
            NUM_COMMITMENTS,
            "expected {NUM_COMMITMENTS} RecoveredSsa (1 per commitment), got {}",
            recovered_ssa_ids.len()
        );

        // 2. Verify each recovered SSA corresponds to the correct commitment
        recovered_ssa_ids.sort_by_key(|id| id.ssa_index());
        for (k, ssa_id) in ssa_ids.iter().enumerate() {
            assert_eq!(
                recovered_ssa_ids[k], *ssa_id,
                "recovered SSA #{k} should match commitment {k}"
            );
        }

        // 3. Verify that no_share_indices covers exactly all gap periods
        let expected_no_share_indices: Vec<usize> = (0..NUM_COMMITMENTS - 1)
            .flat_map(|k| {
                let gap_start = (k + 1) * msgs_per_commitment + k * GAP_MSGS;
                gap_start..gap_start + GAP_MSGS
            })
            .collect();
        assert_eq!(
            no_share_indices, expected_no_share_indices,
            "no-share indices must match all gap periods"
        );

        Ok(())
    }

    #[tokio::test]
    async fn encode_decode_acknowledgements() -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;
        let sender = create_node(0, &blokli_client).await?;
        let receiver = create_node(1, &blokli_client).await?;

        let encoder = create_encoder(&sender);
        let decoder = create_decoder(&receiver);

        let acks = (0..MAX_ACKNOWLEDGEMENTS_BATCH_SIZE)
            .map(|_| VerifiedAcknowledgement::random(&PEERS[0].1))
            .collect::<Vec<_>>();
        let out_packet = encoder.encode_acknowledgements(&acks, PEERS[1].1.public())?;

        let in_packet = decoder.decode(sender.offchain_key.public().into(), out_packet.data)?;
        let in_packet = in_packet
            .try_as_acknowledgement()
            .ok_or(anyhow::anyhow!("packet is not acknowledgement"))?;

        assert_eq!(acks.len(), in_packet.received_acks.len());

        for (i, ack) in in_packet.received_acks.into_iter().enumerate() {
            let verified = ack.verify(PEERS[0].1.public())?;
            assert_eq!(acks[i], verified);
        }

        Ok(())
    }

    #[tokio::test]
    async fn encode_should_fail_on_too_many_acknowledgements() -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;
        let sender = create_node(0, &blokli_client).await?;

        let encoder = create_encoder(&sender);
        let acks = (0..MAX_ACKNOWLEDGEMENTS_BATCH_SIZE + 1)
            .map(|_| VerifiedAcknowledgement::random(&PEERS[0].1))
            .collect::<Vec<_>>();

        assert!(encoder.encode_acknowledgements(&acks, PEERS[1].1.public()).is_err());

        Ok(())
    }

    #[tokio::test]
    async fn decode_should_fail_on_invalid_data() -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;
        let receiver = create_node(0, &blokli_client).await?;
        let decoder = create_decoder(&receiver);

        let sender_peer_id = PEERS[1].1.public().into();
        let invalid_data = bytes::Bytes::from(vec![0u8; 100]);

        let result = decoder.decode(sender_peer_id, invalid_data);
        assert!(result.is_err());
        assert!(result.err().context("must not decode")?.is_undecodable());

        Ok(())
    }

    #[tokio::test]
    async fn decode_should_fail_on_replay() -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;
        let sender = create_node(0, &blokli_client).await?;
        let receiver = create_node(1, &blokli_client).await?;

        let encoder = create_encoder(&sender);
        let decoder = create_decoder(&receiver);

        let data = b"some message";
        let out_packet = encoder.encode_packet(
            data,
            ResolvedTransportRouting::Forward {
                pseudonym: HoprPseudonym::random(),
                forward_path: ValidatedPath::direct(
                    *receiver.offchain_key.public(),
                    receiver.chain_key.public().to_address(),
                ),
                return_paths: vec![],
            },
            None,
            None,
        )?;

        // First decode should succeed
        decoder.decode(sender.offchain_key.public().into(), out_packet.data.clone())?;

        // Second decode with same packet should fail (replay)
        let result = decoder.decode(sender.offchain_key.public().into(), out_packet.data);
        assert!(result.is_err());
        assert!(
            result.err().context("a duplicate must be rejected")?.is_replay(),
            "a duplicate must be reported as a replay"
        );

        Ok(())
    }

    /// The replay check runs before the packet is decoded, so a replay whose remainder has been corrupted is
    /// reported as a replay rather than as undecodable. This pins the ordering: if the check moved back after
    /// `from_incoming`, this test would see `Undecodable` instead.
    #[tokio::test]
    async fn replay_should_be_detected_before_the_packet_is_decoded() -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;
        let sender = create_node(0, &blokli_client).await?;
        let receiver = create_node(1, &blokli_client).await?;

        let encoder = create_encoder(&sender);
        let decoder = create_decoder(&receiver);

        let out_packet = encoder.encode_packet(
            b"a message to replay",
            ResolvedTransportRouting::Forward {
                pseudonym: HoprPseudonym::random(),
                forward_path: ValidatedPath::direct(
                    *receiver.offchain_key.public(),
                    receiver.chain_key.public().to_address(),
                ),
                return_paths: vec![],
            },
            None,
            None,
        )?;

        let sender_peer_id: PeerId = sender.offchain_key.public().into();
        decoder.decode(sender_peer_id, out_packet.data.clone())?;

        // Keep the alpha, so the shared secret - and hence the tag - is still derivable, but destroy the routing
        // header and payload after it, so the packet cannot be decoded any further. The replay must be caught from
        // the tag, before the header MAC is checked.
        const ALPHA_LEN: usize = 32;
        let mut corrupted = out_packet.data.to_vec();
        let header_start = ALPHA_LEN;
        let header_end = header_start + hopr_crypto_packet::prelude::HoprPacket::SIZE / 2;
        corrupted[header_start..header_end].fill(0xff);
        let corrupted = Bytes::from(corrupted);

        let result = decoder.decode(sender_peer_id, corrupted);
        assert!(
            result.err().context("a replay must be rejected")?.is_replay(),
            "a replay must be caught from the tag, before the rest of the packet is decoded"
        );

        Ok(())
    }

    /// Random bytes must not enter the filter: the tag is only derived once the shared secret exists, so garbage is
    /// rejected before the filter is consulted at all.
    #[tokio::test]
    async fn an_undecodable_packet_should_not_be_remembered() -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;
        let sender = create_node(0, &blokli_client).await?;
        let receiver = create_node(1, &blokli_client).await?;

        let decoder = create_decoder(&receiver);
        let sender_peer_id: PeerId = sender.offchain_key.public().into();

        let garbage = Bytes::from(vec![0x42u8; hopr_crypto_packet::prelude::HoprPacket::SIZE]);

        let first = decoder.decode(sender_peer_id, garbage.clone());
        assert!(
            first.err().context("random bytes must not decode")?.is_undecodable(),
            "random bytes must not decode"
        );
        assert_eq!(
            0,
            decoder.replay_filter().count(),
            "a failed decode must not enter the filter"
        );

        let second = decoder.decode(sender_peer_id, garbage);
        assert!(
            second
                .err()
                .context("the same garbage must be rejected")?
                .is_undecodable(),
            "the same garbage must be undecodable twice, not a replay the second time"
        );

        Ok(())
    }

    /// The decoder's own check-then-commit must let exactly one of two concurrent decodes of the same packet
    /// through. Both threads pass the `contains` check before either commits, so this is the `commit` return value
    /// that decides - the filter-level test alone would not catch a decoder that dropped it.
    #[test]
    fn concurrent_decodes_of_the_same_packet_should_yield_exactly_one_success() -> anyhow::Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        let blokli_client = create_blokli_client()?;
        let (sender, receiver) = runtime.block_on(async {
            Ok::<_, anyhow::Error>((
                create_node(0, &blokli_client).await.context("sender node")?,
                create_node(1, &blokli_client).await.context("receiver node")?,
            ))
        })?;

        let encoder = create_encoder(&sender);
        let decoder = std::sync::Arc::new(create_decoder(&receiver));
        let sender_peer_id: PeerId = sender.offchain_key.public().into();

        // Several rounds, so a lost race in one round does not hide an always-broken commit.
        for _ in 0..8 {
            let out_packet = encoder.encode_packet(
                b"a message decoded concurrently",
                ResolvedTransportRouting::Forward {
                    pseudonym: HoprPseudonym::random(),
                    forward_path: ValidatedPath::direct(
                        *receiver.offchain_key.public(),
                        receiver.chain_key.public().to_address(),
                    ),
                    return_paths: vec![],
                },
                None,
                None,
            )?;

            // Two OS threads released together: both pass `contains` before either commits, so only the `commit`
            // return value can decide between them.
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let successes = std::thread::scope(|scope| {
                let handles = (0..2)
                    .map(|_| {
                        let (decoder, data, barrier) = (decoder.clone(), out_packet.data.clone(), barrier.clone());
                        scope.spawn(move || {
                            barrier.wait();
                            decoder.decode(sender_peer_id, data).is_ok()
                        })
                    })
                    .collect::<Vec<_>>();
                handles
                    .into_iter()
                    .map(|h| h.join().map_err(|_| anyhow::anyhow!("decode must not panic")))
                    .collect::<anyhow::Result<Vec<_>>>()
                    .map(|joined| joined.into_iter().filter(|ok| *ok).count())
            })?;

            assert_eq!(1, successes, "exactly one concurrent decode may succeed");
        }

        Ok(())
    }

    /// A packet that fails its header MAC must not enter the filter. The tag is derivable from the node's public
    /// key and the wire alpha alone, so were it committed before the MAC, any stranger could rotate the filter at
    /// one elliptic-curve multiplication per token.
    #[tokio::test]
    async fn a_packet_failing_the_header_mac_should_not_enter_the_filter() -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;
        let sender = create_node(0, &blokli_client).await?;
        let receiver = create_node(1, &blokli_client).await?;

        let encoder = create_encoder(&sender);
        let out_packet = encoder.encode_packet(
            b"a packet whose header will be damaged",
            ResolvedTransportRouting::Forward {
                pseudonym: HoprPseudonym::random(),
                forward_path: ValidatedPath::direct(
                    *receiver.offchain_key.public(),
                    receiver.chain_key.public().to_address(),
                ),
                return_paths: vec![],
            },
            None,
            None,
        )?;

        let decoder = create_decoder(&receiver);
        let sender_peer_id: PeerId = OffchainKeypair::random().public().into();

        // Keep the alpha, so the secret and the tag are derivable, but damage the header after it.
        const ALPHA_LEN: usize = 32;
        let mut forged = out_packet.data.to_vec();
        forged[ALPHA_LEN..ALPHA_LEN + 64].fill(0xff);
        let forged = Bytes::from(forged);

        assert!(
            decoder
                .decode(sender_peer_id, forged)
                .err()
                .context("a damaged header must be rejected")?
                .is_undecodable(),
            "a damaged header must be undecodable, not a replay"
        );
        assert_eq!(
            0,
            decoder.replay_filter().count(),
            "a packet that fails the header MAC must not be recorded"
        );

        Ok(())
    }

    /// The filter is global across previous hops: the token names the packet, not the sender, so replaying the same
    /// bytes through a different peer must still be caught.
    #[tokio::test]
    async fn a_replay_should_be_detected_from_a_different_peer() -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;
        let sender = create_node(0, &blokli_client).await?;
        let other_sender = create_node(2, &blokli_client).await?;
        let receiver = create_node(1, &blokli_client).await?;

        let encoder = create_encoder(&sender);
        let decoder = create_decoder(&receiver);

        let out_packet = encoder.encode_packet(
            b"a message to replay",
            ResolvedTransportRouting::Forward {
                pseudonym: HoprPseudonym::random(),
                forward_path: ValidatedPath::direct(
                    *receiver.offchain_key.public(),
                    receiver.chain_key.public().to_address(),
                ),
                return_paths: vec![],
            },
            None,
            None,
        )?;

        decoder.decode(sender.offchain_key.public().into(), out_packet.data.clone())?;
        let result = decoder.decode(other_sender.offchain_key.public().into(), out_packet.data);

        assert!(
            result.err().context("a replay must be rejected")?.is_replay(),
            "a replay must be caught regardless of which peer delivered it"
        );

        Ok(())
    }

    #[tokio::test]
    async fn decode_should_fail_on_incorrect_key() -> anyhow::Result<()> {
        let blokli_client = create_blokli_client()?;
        let sender = create_node(0, &blokli_client).await?;
        let receiver = create_node(1, &blokli_client).await?;
        let incorrect_receiver = create_node(2, &blokli_client).await?;

        let encoder = create_encoder(&sender);
        let decoder = create_decoder(&incorrect_receiver);

        let data = b"some message";
        let out_packet = encoder.encode_packet(
            data,
            ResolvedTransportRouting::Forward {
                pseudonym: HoprPseudonym::random(),
                forward_path: ValidatedPath::direct(
                    *receiver.offchain_key.public(),
                    receiver.chain_key.public().to_address(),
                ),
                return_paths: vec![],
            },
            None,
            None,
        )?;

        let result = decoder.decode(sender.offchain_key.public().into(), out_packet.data);
        assert!(result.is_err());
        assert!(result.err().context("must not decode")?.is_undecodable());

        Ok(())
    }

    /// The manual `PartialEq` is what the transport compares configs with, so a field it forgets is a field that
    /// silently stops participating in equality. This pins the replay-filter field into it.
    #[test]
    fn codec_config_equality_should_include_the_replay_filter() {
        let base = HoprCodecConfig::default();
        assert_eq!(base, HoprCodecConfig::default());

        let other = HoprCodecConfig {
            replay_filter: crate::ReplayFilterConfig {
                max_tracked_packets: base.replay_filter.max_tracked_packets * 2,
                ..base.replay_filter
            },
            ..base
        };
        assert_ne!(base, other, "a different replay capacity must make the configs unequal");

        let other = HoprCodecConfig {
            replay_filter: crate::ReplayFilterConfig {
                shards: base.replay_filter.shards / 2,
                ..base.replay_filter
            },
            ..base
        };
        assert_ne!(base, other, "a different shard count must make the configs unequal");

        let other = HoprCodecConfig {
            outgoing_exposure_multiplier: base.outgoing_exposure_multiplier + 1,
            ..base
        };
        assert_ne!(
            base, other,
            "a different outgoing exposure multiplier must make the configs unequal"
        );
    }

    #[cfg(feature = "serde")]
    #[test]
    fn the_replay_filter_config_should_round_trip_through_yaml() -> anyhow::Result<()> {
        let doc = "replay_filter:\n  max_tracked_packets: 5000\n  shards: 8\n";
        let parsed: HoprCodecConfig = serde_saphyr::from_str(doc)?;

        assert_eq!(5000, parsed.replay_filter.max_tracked_packets);
        assert_eq!(8, parsed.replay_filter.shards);

        let serialized = serde_saphyr::to_string(&parsed)?;
        let reparsed: HoprCodecConfig = serde_saphyr::from_str(&serialized)?;
        assert_eq!(parsed, reparsed);

        // An omitted block must fall back to the defaults, not fail under `deny_unknown_fields`.
        let omitted: HoprCodecConfig = serde_saphyr::from_str("outgoing_ticket_price: null\n")?;
        assert_eq!(crate::ReplayFilterConfig::default(), omitted.replay_filter);
        assert_eq!(1, omitted.outgoing_exposure_multiplier);

        let configured: HoprCodecConfig = serde_saphyr::from_str("outgoing_exposure_multiplier: 1000\n")?;
        assert_eq!(1000, configured.outgoing_exposure_multiplier);

        Ok(())
    }

    #[cfg(feature = "serde")]
    #[test]
    fn an_invalid_replay_filter_config_should_be_rejected() -> anyhow::Result<()> {
        let doc = "replay_filter:\n  max_tracked_packets: 10\n  shards: 3\n";
        let parsed: HoprCodecConfig = serde_saphyr::from_str(doc).context("must deserialize")?;
        assert!(
            validator::Validate::validate(&parsed).is_err(),
            "out-of-range capacity and a non-power-of-two shard count must fail validation"
        );

        let invalid = HoprCodecConfig {
            outgoing_exposure_multiplier: 0,
            ..HoprCodecConfig::default()
        };
        assert!(
            validator::Validate::validate(&invalid).is_err(),
            "a zero outgoing exposure multiplier must fail validation"
        );
        Ok(())
    }
}
