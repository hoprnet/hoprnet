use std::fmt::Formatter;

use bytes::Bytes;
use hopr_protocol_pix::{EntryShareGenerator, TaggedEncryptedPartialSsaShare};
use hopr_types::{
    crypto::prelude::*,
    internal::{
        prelude::*,
        routing::{HoprSenderId, HoprSurbId},
    },
    primitive::prelude::*,
};
#[cfg(feature = "rayon")]
use hopr_utils::parallelize::cpu::rayon::prelude::*;

use crate::{
    HoprEncryptedPartialSsaShare, HoprPixSpec, HoprPseudonym, HoprReplyOpener, HoprSphinxHeaderSpec, HoprSphinxSuite,
    HoprSurb, PAYLOAD_SIZE_INT,
    errors::{
        PacketError::{PacketConstructionError, PacketDecodingError, PacketReplay},
        Result,
    },
    expand::KeyExpander,
    por::{ProofOfRelayString, ProofOfRelayValues, derive_ack_key_share, generate_proof_of_relay, pre_verify},
    sphinx::prelude::*,
    types::{HoprPacketMessage, HoprPacketParts, HoprReceivedPacketParts, PacketSignals, SurbReceiverInfo},
};

/// Represents an outgoing packet that has been only partially instantiated.
///
/// It contains [`PartialPacket`], required Proof-of-Relay
/// fields, and the [`Ticket`], but it does not contain the payload.
///
/// This can be used to pre-compute packets for certain destinations,
/// and [convert](PartialHoprPacket::into_hopr_packet) them to full packets
/// once the payload is known.
#[derive(Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PartialHoprPacket {
    partial_packet: PartialPacket<HoprSphinxSuite, HoprSphinxHeaderSpec>,
    surbs: Vec<HoprSurb>,
    openers: Vec<HoprReplyOpener>,
    ticket: Ticket,
    next_hop: OffchainPublicKey,
    ack_challenge: HalfKeyChallenge,
    encrypted_pix_share: Option<TaggedEncryptedPartialSsaShare<HoprPixSpec>>,
    final_packet_tag: Option<PacketTag>,
}

/// Shared key data for a path.
///
/// This contains the derived shared secrets and Proof of Relay data for a path.
struct PathKeyData {
    /// Shared secrets for the path.
    pub shared_keys: SharedKeys<<HoprSphinxSuite as SphinxSuite>::E, <HoprSphinxSuite as SphinxSuite>::G>,
    /// Proof of Relay data for each hop on the path.
    pub por_strings: Vec<ProofOfRelayString>,
    /// Proof of Relay values for the first ticket on the path.
    pub por_values: ProofOfRelayValues,
    /// Solution to the first PoR challenge.
    ///
    /// This is set only for non-zero hop paths.
    pub first_relayer_solution: Option<HalfKey>,
}

impl PathKeyData {
    /// The single place in the protocol where a peer's packet key has to be decompressed; see
    /// [`KeyExpander`].
    ///
    /// `for_reply` is set for a return path: its keys then also carry the alpha with which the reply will
    /// arrive back here (`SharedKeys::recipient_alpha`), which a forward path does not need.
    fn new<X: KeyExpander>(path: &[OffchainPublicKey], expander: &X, for_reply: bool) -> Result<Self> {
        let expanded = expander.expand_path(path)?;
        let shared_keys = if for_reply {
            HoprSphinxSuite::new_reply_shared_keys_expanded(&expanded)?
        } else {
            HoprSphinxSuite::new_shared_keys_expanded(&expanded)?
        };
        let (por_strings, (por_values, first_relayer_solution)) = generate_proof_of_relay(&shared_keys.secrets)?;

        Ok(Self {
            shared_keys,
            por_strings,
            por_values,
            // We do not offer the first relayer solution on 0-hops
            first_relayer_solution: (path.len() > 1).then_some(first_relayer_solution),
        })
    }

    /// Computes `PathKeyData` for the given paths: the first is the forward path, the others are
    /// return paths.
    ///
    /// Uses parallel processing if the `rayon` feature is enabled.
    fn iter_from_paths<X: KeyExpander>(
        paths: Vec<&[OffchainPublicKey]>,
        expander: &X,
    ) -> Result<impl Iterator<Item = Self> + use<X>> {
        #[cfg(not(feature = "rayon"))]
        let paths = paths.into_iter();

        #[cfg(feature = "rayon")]
        let paths = paths.into_par_iter();

        paths
            .enumerate()
            .map(|(i, path)| Self::new(path, expander, i > 0))
            .collect::<Result<Vec<_>>>()
            .map(|paths| paths.into_iter())
    }
}

impl PartialHoprPacket {
    /// Instantiates a new partial HOPR packet.
    ///
    /// # Arguments
    ///
    /// * `pseudonym` our pseudonym as packet sender.
    /// * `routing` routing to the destination.
    /// * `chain_keypair` private key of the local node.
    /// * `ticket` ticket builder for the first hop on the path.
    /// * `mapper` of the public key identifiers.
    /// * `expander` supplying the expanded form of the packet keys on the path.
    /// * `pix_share_gen` generator for the pix share.
    /// * `domain_separator` channel contract domain separator.
    #[allow(clippy::too_many_arguments)] // TODO: needs refactoring (perhaps introduce a builder pattern?)
    pub fn new<
        G: EntryShareGenerator<HoprPixSpec>,
        M: ProtocolKeyIdMapper<HoprSphinxSuite, HoprSphinxHeaderSpec>,
        P: NonEmptyPath<OffchainPublicKey> + Send,
        X: KeyExpander,
    >(
        pseudonym: &HoprPseudonym,
        routing: PacketRouting<P>,
        chain_keypair: &ChainKeypair,
        ticket: TicketBuilder,
        mapper: &M,
        expander: &X,
        pix_share_gen: &G,
        domain_separator: &Hash,
    ) -> Result<Self> {
        match routing {
            PacketRouting::ForwardPath {
                forward_path,
                return_paths,
                generation,
            } => {
                // Create shared secrets and PoR challenge chain for forward and return paths
                let mut key_data = PathKeyData::iter_from_paths(
                    std::iter::once(forward_path.hops())
                        .chain(return_paths.iter().map(|p| p.hops()))
                        .collect(),
                    expander,
                )?;

                let PathKeyData {
                    shared_keys,
                    por_strings,
                    por_values,
                    ..
                } = key_data
                    .next()
                    .ok_or_else(|| PacketConstructionError("empty path".into()))?;

                // The tag the final hop will derive for this packet
                let final_packet_tag = shared_keys.secrets.last().map(derive_packet_tag).transpose()?;

                let receiver_data = HoprSenderId::new(pseudonym);

                // Create SURBs if some return paths were specified
                // Possibly makes little sense to parallelize this iterator via rayon,
                // as in most cases the number of return paths is 1.
                // TODO: PIX shares consumed here (via create_surb_for_path → next_share) are
                // not rolled back on later fallible operations (ticket signing, encoding).
                // This is intentional: the EntryShareGenerator emits surplus shares to absorb
                // such packet-loss events, so the budget impact is bounded and expected.
                let (surbs, openers): (Vec<_>, Vec<_>) = key_data
                    .zip(return_paths)
                    .zip(receiver_data.into_sequence())
                    .map(|((key_data, rp), data)| {
                        create_surb_for_path((rp, key_data), data, mapper, pix_share_gen, generation)
                    })
                    .collect::<Result<Vec<_>>>()?
                    .into_iter()
                    .unzip();

                // Update the ticket with the challenge
                let ticket = ticket
                    .eth_challenge(por_values.ticket_challenge())
                    .build_signed(chain_keypair, domain_separator)?
                    .leak();

                Ok(Self {
                    partial_packet: PartialPacket::<HoprSphinxSuite, HoprSphinxHeaderSpec>::new(
                        MetaPacketRouting::ForwardPath {
                            shared_keys,
                            forward_path: &forward_path,
                            receiver_data: &receiver_data,
                            additional_data_relayer: &por_strings,
                            no_ack: false,
                        },
                        mapper,
                    )?,
                    surbs,
                    openers,
                    ticket,
                    next_hop: forward_path[0],
                    ack_challenge: por_values.acknowledgement_challenge(),
                    encrypted_pix_share: None,
                    final_packet_tag,
                })
            }
            PacketRouting::Surb(id, surb) => {
                let surb_por_values = surb.additional_data_receiver.proof_of_relay_values();

                // Update the ticket with the challenge
                let ticket = ticket
                    .eth_challenge(surb_por_values.ticket_challenge())
                    .build_signed(chain_keypair, domain_separator)?
                    .leak();

                // Extract the encrypted partial SSA share from the SURB. PIX is not supported on 0-hop paths, so a
                // direct SURB (chain length 1) is never expected to carry a share; one that does is ignored.
                let partial_share = if surb_por_values.chain_length() > 1 {
                    surb.additional_data_receiver.encrypted_partial_ssa_share()
                } else {
                    tracing::trace!("ignoring the PIX share of a direct SURB");
                    Default::default()
                };

                Ok(Self {
                    ticket,
                    next_hop: mapper.map_id_to_public(&surb.first_relayer).ok_or_else(|| {
                        PacketConstructionError(format!(
                            "failed to map key id {} to public key",
                            surb.first_relayer.to_hex()
                        ))
                    })?,
                    ack_challenge: surb_por_values.acknowledgement_challenge(),
                    encrypted_pix_share: (!partial_share.is_empty())
                        .then(|| TaggedEncryptedPartialSsaShare::new(id.pseudonym(), &surb.sender_key, partial_share))
                        .transpose()?,
                    partial_packet: PartialPacket::<HoprSphinxSuite, HoprSphinxHeaderSpec>::new(
                        MetaPacketRouting::Surb(surb, &id),
                        mapper,
                    )?,
                    surbs: vec![],
                    openers: vec![],
                    final_packet_tag: None,
                })
            }
            PacketRouting::NoAck(destination) => {
                // Create shared secrets and PoR challenge chain
                let PathKeyData {
                    shared_keys,
                    por_strings,
                    por_values,
                    ..
                } = PathKeyData::new(&[destination], expander, false)?;

                // Update the ticket with the challenge
                let ticket = ticket
                    .eth_challenge(por_values.ticket_challenge())
                    .build_signed(chain_keypair, domain_separator)?
                    .leak();

                Ok(Self {
                    partial_packet: PartialPacket::<HoprSphinxSuite, HoprSphinxHeaderSpec>::new(
                        MetaPacketRouting::ForwardPath {
                            shared_keys,
                            forward_path: &[destination],
                            receiver_data: &HoprSenderId::new(pseudonym),
                            additional_data_relayer: &por_strings,
                            no_ack: true, // Indicate this is a no-acknowledgement probe packet
                        },
                        mapper,
                    )?,
                    ticket,
                    next_hop: destination,
                    ack_challenge: por_values.acknowledgement_challenge(),
                    surbs: vec![],
                    openers: vec![],
                    encrypted_pix_share: None,
                    final_packet_tag: None,
                })
            }
        }
    }

    /// Turns this partial HOPR packet into a full [`Outgoing`](HoprPacket::Outgoing) [`HoprPacket`] by
    /// attaching the given payload `msg` and optional packet `signals` for the recipient.
    ///
    /// No `signals` are equivalent to `0`.
    pub fn into_hopr_packet<S: Into<PacketSignals>>(
        self,
        msg: &[u8],
        signals: S,
    ) -> Result<(HoprPacket, Vec<HoprReplyOpener>)> {
        let msg = HoprPacketMessage::try_from(HoprPacketParts {
            surbs: self.surbs,
            payload: msg.into(),
            signals: signals.into(),
        })?;
        Ok((
            HoprPacket::Outgoing(
                HoprOutgoingPacket {
                    packet: self.partial_packet.into_meta_packet(msg.into()),
                    ticket: self.ticket,
                    next_hop: self.next_hop,
                    ack_challenge: self.ack_challenge,
                    encrypted_pix_share: self.encrypted_pix_share,
                    final_packet_tag: self.final_packet_tag,
                }
                .into(),
            ),
            self.openers,
        ))
    }
}

/// Represents a packet incoming to its final destination.
#[derive(Clone)]
pub struct HoprIncomingPacket {
    /// Packet's authentication tag.
    pub packet_tag: PacketTag,
    /// Acknowledgement to be sent to the previous hop.
    ///
    /// In case an acknowledgement is not required, this field is `None`. This arises specifically
    /// in case the message payload is used to send one or more acknowledgements in the payload.
    pub ack_key: Option<HalfKey>,
    /// Address of the previous hop.
    pub previous_hop: OffchainPublicKey,
    /// Decrypted packet payload.
    pub plain_text: Bytes,
    /// Pseudonym of the packet creator.
    pub sender: HoprPseudonym,
    /// List of [`SURBs`](SURB) to be used for replies sent to the packet creator.
    pub surbs: Vec<(HoprSurbId, HoprSurb)>,
    /// Additional packet signals from the lower protocol layer passed from the packet sender.
    ///
    /// Zero if no signal flags were specified.
    pub signals: PacketSignals,
}

impl std::fmt::Debug for HoprIncomingPacket {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HoprIncomingPacket")
            .field("packet_tag", &self.packet_tag)
            .field("ack_key", &self.ack_key)
            .field("previous_hop", &self.previous_hop)
            .field("sender", &self.sender)
            .field("signals", &self.signals)
            .finish_non_exhaustive()
    }
}

/// Represents a packet destined for another node.
#[derive(Clone)]
pub struct HoprOutgoingPacket {
    /// Encrypted packet.
    pub packet: MetaPacket<HoprSphinxSuite, HoprSphinxHeaderSpec, PAYLOAD_SIZE_INT>,
    /// Ticket for this node.
    pub ticket: Ticket,
    /// Next hop this packet should be sent to.
    pub next_hop: OffchainPublicKey,
    /// Acknowledgement challenge solved once the next hop sends us an acknowledgement.
    pub ack_challenge: HalfKeyChallenge,
    /// PIX protocol encrypted partial SSA share to be decrypted once the next hop sends back an acknowledgement.
    ///
    /// This is populated only if this is a return path packet and the associated SURB contained an encrypted partial
    /// SSA share.
    pub encrypted_pix_share: Option<TaggedEncryptedPartialSsaShare<HoprPixSpec>>,
    /// Tag the final hop derives for this packet; set only on packets built from a forward path.
    pub final_packet_tag: Option<PacketTag>,
}

impl HoprOutgoingPacket {
    /// Builds the wire frame (the packet followed by its ticket) in the packet's own buffer.
    ///
    /// This does not copy the packet if its buffer has room for the ticket, as is the case for relayed packets.
    pub fn frame(packet: MetaPacket<HoprSphinxSuite, HoprSphinxHeaderSpec, PAYLOAD_SIZE_INT>, ticket: Ticket) -> Bytes {
        let encoded_ticket = ticket.into_encoded();
        let mut frame = packet.into_vec();
        frame.reserve_exact(encoded_ticket.len());
        frame.extend_from_slice(&encoded_ticket);
        frame.into()
    }
}

impl std::fmt::Debug for HoprOutgoingPacket {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HoprOutgoingPacket")
            .field("ticket", &self.ticket)
            .field("next_hop", &self.next_hop)
            .field("ack_challenge", &self.ack_challenge)
            .field("encrypted_pix_share", &self.encrypted_pix_share)
            .finish_non_exhaustive()
    }
}

/// Represents a [`HoprOutgoingPacket`] with additional forwarding information.
#[derive(Clone)]
pub struct HoprForwardedPacket {
    /// Packet to be sent.
    pub outgoing: HoprOutgoingPacket,
    /// Authentication tag of the packet's header.
    pub packet_tag: PacketTag,
    /// Acknowledgement to be sent to the previous hop.
    pub ack_key: HalfKey,
    /// Sender of this packet.
    pub previous_hop: OffchainPublicKey,
    /// Key used to verify our challenge.
    pub own_key: HalfKey,
    /// Challenge for the next hop.
    pub next_challenge: EthereumChallenge,
    /// Our position in the path.
    pub path_pos: u8,
}

impl std::fmt::Debug for HoprForwardedPacket {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HoprForwardedPacket")
            .field("outgoing", &self.outgoing)
            .field("packet_tag", &const_hex::encode(self.packet_tag))
            .field("ack_key", &self.ack_key)
            .field("previous_hop", &self.previous_hop)
            .field("own_key", &self.own_key)
            .field("next_challenge", &self.next_challenge)
            .field("path_pos", &self.path_pos)
            .finish_non_exhaustive()
    }
}

/// Contains HOPR packet and its variants.
///
/// See [`HoprIncomingPacket`], [`HoprForwardedPacket`] and [`HoprOutgoingPacket`] for details.
///
/// The members are intentionally boxed to equalize the variant sizes.
#[derive(Clone, Debug, strum::EnumTryAs, strum::EnumIs, strum::IntoStaticStr, strum::Display)]
pub enum HoprPacket {
    /// The packet is intended for us
    #[strum(to_string = "Final")]
    Final(Box<HoprIncomingPacket>),
    /// The packet must be forwarded
    #[strum(to_string = "Forwarded")]
    Forwarded(Box<HoprForwardedPacket>),
    /// The packet that is being sent out by us
    #[strum(to_string = "Outgoing")]
    Outgoing(Box<HoprOutgoingPacket>),
}

impl HoprPacket {
    /// Returns the [`PacketTag`] of forwarded or final packets, or `None` for outgoing packets.
    pub fn packet_tag(&self) -> Option<&PacketTag> {
        match self {
            HoprPacket::Final(packet) => Some(&packet.packet_tag),
            HoprPacket::Forwarded(packet) => Some(&packet.packet_tag),
            HoprPacket::Outgoing(_) => None,
        }
    }
}

/// Determines options on how HOPR packet can be routed to its destination.
#[derive(Clone)]
pub enum PacketRouting<P: NonEmptyPath<OffchainPublicKey> = TransportPath> {
    /// The packet is routed directly via the given path.
    /// Optionally, return paths for
    /// attached SURBs can be specified.
    ///
    /// `generation` is the RFC-1982 serial stamped into every SURB minted here (see
    /// `SurbReceiverInfo::generation()`). The creator bumps it whenever it changes the return path,
    /// so the replying side can drop SURBs left over from a superseded path. It is irrelevant when
    /// `return_paths` is empty; pass `0` there.
    ForwardPath {
        forward_path: P,
        return_paths: Vec<P>,
        generation: u8,
    },
    /// The packet is routed via an existing SURB that corresponds to a pseudonym.
    Surb(HoprSenderId, HoprSurb),
    /// No acknowledgement packet: a special type of 0-hop packet that is not going to be acknowledged but can carry a
    /// payload.
    NoAck(OffchainPublicKey),
}

fn create_surb_for_path<
    G: EntryShareGenerator<HoprPixSpec>,
    M: ProtocolKeyIdMapper<HoprSphinxSuite, HoprSphinxHeaderSpec>,
    P: NonEmptyPath<OffchainPublicKey>,
>(
    return_path: (P, PathKeyData),
    recv_data: HoprSenderId,
    mapper: &M,
    pix_share_gen: &G,
    generation: u8,
) -> Result<(HoprSurb, HoprReplyOpener)> {
    let (
        return_path,
        PathKeyData {
            shared_keys,
            por_strings,
            por_values,
            first_relayer_solution,
        },
    ) = return_path;

    // The first relayer challenge solution is known only if this is not a 0-hop return path.
    // It is a logical protocol bug otherwise.
    debug_assert!(
        (return_path.len() == 1 && first_relayer_solution.is_none())
            || (return_path.len() > 1 && first_relayer_solution.is_some()),
        "multi-hop return path must have a first relayer challenge solution"
    );

    tracing::debug!(
        has_first_relayer_solution = first_relayer_solution.is_some(),
        "prepared return-path PoR data"
    );

    let (mut surb, (surb_id, ro)) = create_surb::<HoprSphinxSuite, HoprSphinxHeaderSpec>(
        shared_keys,
        &return_path
            .iter()
            .map(|k| {
                mapper
                    .map_key_to_id(k)
                    .ok_or_else(|| PacketConstructionError(format!("failed to map key {} to id", k.to_hex())))
            })
            .collect::<Result<Vec<_>>>()?,
        &por_strings,
        recv_data,
        SurbReceiverInfo::new(por_values, HoprEncryptedPartialSsaShare::default(), generation),
    )
    .map(|(s, r)| (s, (recv_data.surb_id(), r)))?;

    // Existence of the first-relayer challenge solution indicates this is not a 0-hop return path.
    if let Some(first_solution) = first_relayer_solution
        && let Some(enc_share) = pix_share_gen
            .next_share(&recv_data.pseudonym(), &ro.sender_key)
            .map_err(|e| PacketConstructionError(format!("failed to generate PIX share: {e}")))?
            .map(|gen_share| gen_share.encrypt(&first_solution))
            .transpose()?
    {
        // Replace the empty encrypted share with the generated one, encrypted using the first relayer ticket challenge
        // solution.
        surb.additional_data_receiver = SurbReceiverInfo::new(por_values, enc_share, generation);
    }

    Ok((surb, (surb_id, ro)))
}

/// Guards the SURB-batch generation byte added to `SurbReceiverInfo`: it must not have shrunk the
/// per-packet SURB capacity. The larger packet payload must still fit eight SURBs.
const _: () = assert!(
    HoprPacket::MAX_SURBS_IN_PACKET == 8,
    "SURB size grew enough to reduce MAX_SURBS_IN_PACKET; the generation carrier must move to spare bits (e.g. \
     ProofOfRelayValues chain_length high bits) instead of enlarging SurbReceiverInfo"
);

impl HoprPacket {
    /// Maximum message size accepted from a peer, which may send up to a full padded payload.
    pub const MAX_RECEIVED_PAYLOAD_SIZE: usize = PAYLOAD_SIZE_INT - HoprPacketMessage::HEADER_LEN;
    /// The maximum number of SURBs that fit into a packet that contains no message.
    pub const MAX_SURBS_IN_PACKET: usize = HoprPacket::PAYLOAD_SIZE / HoprSurb::SIZE;
    /// Maximum message size when no SURBs are present in the packet.
    ///
    /// See [`HoprPacket::max_surbs_with_message`].
    pub const PAYLOAD_SIZE: usize = PAYLOAD_SIZE_INT - HoprPacketMessage::HEADER_LEN;
    /// The size of the packet including header, padded payload, ticket, and ack challenge.
    pub const SIZE: usize =
        MetaPacket::<HoprSphinxSuite, HoprSphinxHeaderSpec, PAYLOAD_SIZE_INT>::PACKET_LEN + Ticket::SIZE;

    /// Constructs a new outgoing packet with the given path.
    ///
    /// # Arguments
    /// * `msg` packet payload.
    /// * `pseudonym` our pseudonym as packet sender.
    /// * `routing` routing to the destination.
    /// * `chain_keypair` private key of the local node.
    /// * `ticket` ticket builder for the first hop on the path.
    /// * `mapper` of the public key identifiers.
    /// * `expander` supplying the expanded form of the packet keys on the path.
    /// * `domain_separator` channel contract domain separator.
    /// * `pix_share_gen` generator of the PIX protocol shares.
    /// * `signals` optional signals passed to the packet's final destination.
    ///
    /// **NOTE**
    /// For the given pseudonym, the [`ReplyOpener`] order matters.
    #[allow(clippy::too_many_arguments)] // TODO: needs refactoring (perhaps introduce a builder pattern?)
    pub fn into_outgoing<
        G: EntryShareGenerator<HoprPixSpec>,
        M: ProtocolKeyIdMapper<HoprSphinxSuite, HoprSphinxHeaderSpec>,
        P: NonEmptyPath<OffchainPublicKey> + Send,
        S: Into<PacketSignals>,
        X: KeyExpander,
    >(
        msg: &[u8],
        pseudonym: &HoprPseudonym,
        routing: PacketRouting<P>,
        chain_keypair: &ChainKeypair,
        ticket: TicketBuilder,
        mapper: &M,
        expander: &X,
        domain_separator: &Hash,
        pix_share_gen: &G,
        signals: S,
    ) -> Result<(Self, Vec<HoprReplyOpener>)> {
        PartialHoprPacket::new(
            pseudonym,
            routing,
            chain_keypair,
            ticket,
            mapper,
            expander,
            pix_share_gen,
            domain_separator,
        )?
        .into_hopr_packet(msg, signals)
    }

    /// Calculates how many SURBs can be fitted into a packet that
    /// also carries a message of the given length.
    pub const fn max_surbs_with_message(msg_len: usize) -> usize {
        HoprPacket::PAYLOAD_SIZE.saturating_sub(msg_len) / HoprSurb::SIZE
    }

    /// Calculates the maximum length of the message that can be carried by a packet
    /// with the given number of SURBs.
    pub const fn max_message_with_surbs(num_surbs: usize) -> usize {
        HoprPacket::PAYLOAD_SIZE.saturating_sub(num_surbs * HoprSurb::SIZE)
    }

    /// Deserializes the packet and performs the forward-transformation, so the
    /// packet can be further delivered (relayed to the next hop or read), after asking `is_replay` about the
    /// packet's [`PacketTag`].
    ///
    /// The tag is derived from the shared secret, so it is meaningful only once the elliptic-curve multiplication
    /// has been done - but it is available *before* the header MAC is verified and before the payload is permuted
    /// or parsed. This constructor therefore lets a caller reject a replayed packet after the multiplication and
    /// before that remaining work.
    ///
    /// `is_replay` is called at most once, after the secret is derived and before the header MAC is verified; it
    /// should only *check*. `commit` is called at most once, once the header MAC and the payload permutation have
    /// succeeded, and it should insert. Returning `true` from either reports [`PacketReplay`].
    ///
    /// Splitting them this way is what makes a token cost a well-formed packet: the secret is derived from the
    /// node's *public* key and the packet's alpha, so anybody can make this function derive a tag - but only a
    /// packet whose header MAC verifies reaches `commit`, and the MAC cannot be forged without the real secret.
    ///
    /// A tag that passes `is_replay` but whose packet then fails to transform is committed only if the header MAC
    /// had already verified - the "we consumed the SURB opener, then could not finish" case, so its retry is
    /// recognised. A packet that never authenticated is not committed, so a forged alpha neither advances the
    /// filter nor can be retried for free.
    pub fn from_incoming_checked<M, F, R, C>(
        data: &[u8],
        node_keypair: &OffchainKeypair,
        previous_hop: OffchainPublicKey,
        mapper: &M,
        reply_openers: F,
        is_replay: R,
        commit: C,
    ) -> Result<Self>
    where
        M: ProtocolKeyIdMapper<HoprSphinxSuite, HoprSphinxHeaderSpec>,
        F: FnMut(&HoprSenderId) -> Option<ReplyOpener>,
        R: FnOnce(&PacketTag) -> bool,
        C: FnOnce(&PacketTag) -> bool,
    {
        Self::from_incoming_checked_with_known_secret(
            data,
            node_keypair,
            previous_hop,
            mapper,
            |_| None,
            reply_openers,
            is_replay,
            commit,
        )
    }

    /// As [`HoprPacket::from_incoming_checked`], with a way to skip the shared-secret derivation.
    ///
    /// `known_secret` is given the packet's Alpha and may return the shared secret this node would derive from
    /// it. That is possible for exactly one kind of packet: a reply on a SURB this node created, whose Alpha and
    /// secret were fixed at SURB creation (`ReplyOpener::recipient_alpha` and the last of
    /// `ReplyOpener::shared_secrets`). Returning `None` runs the usual derivation. Everything after the secret
    /// (tag, replay check, header MAC, payload) is the same either way.
    #[allow(clippy::too_many_arguments)]
    pub fn from_incoming_checked_with_known_secret<M, K, F, R, C>(
        data: &[u8],
        node_keypair: &OffchainKeypair,
        previous_hop: OffchainPublicKey,
        mapper: &M,
        known_secret: K,
        reply_openers: F,
        is_replay: R,
        commit: C,
    ) -> Result<Self>
    where
        M: ProtocolKeyIdMapper<HoprSphinxSuite, HoprSphinxHeaderSpec>,
        K: FnOnce(&[u8]) -> Option<SharedSecret>,
        F: FnMut(&HoprSenderId) -> Option<ReplyOpener>,
        R: FnOnce(&PacketTag) -> bool,
        C: FnOnce(&PacketTag) -> bool,
    {
        if data.len() == Self::SIZE {
            let (pre_packet, pre_ticket) =
                data.split_at(MetaPacket::<HoprSphinxSuite, HoprSphinxHeaderSpec, PAYLOAD_SIZE_INT>::PACKET_LEN);

            // Spare room for the ticket lets a relayed packet become the outbound frame without another copy.
            let mut owned = Vec::with_capacity(Self::SIZE);
            owned.extend_from_slice(pre_packet);
            let mp: MetaPacket<HoprSphinxSuite, HoprSphinxHeaderSpec, PAYLOAD_SIZE_INT> = MetaPacket::try_from(owned)?;

            let state = match known_secret(mp.alpha()) {
                Some(secret) => mp.forward_secret_known(secret)?,
                None => mp.forward_secret(node_keypair)?,
            };
            let tag = *state.tag();
            if is_replay(&tag) {
                return Err(PacketReplay);
            }

            // Only a packet whose header MAC verifies gets this far, so recording the tag from here on means a
            // forged alpha costs the sender a well-formed packet rather than the public key alone.
            //
            // A failure past this point is not *necessarily* permanent - on a reply it can be the opener's
            // absence, which a concurrent copy of the same packet may still be about to fix - so the tag is
            // committed and the original error is returned. Reporting a replay instead would misdescribe a packet
            // that was never seen before.
            let mut authenticated = false;
            let forwarded = match mp.into_forwarded_with_secret(state, mapper, reply_openers, || authenticated = true) {
                Ok(forwarded) => forwarded,
                Err(error) => {
                    // A packet that never authenticated is not recorded - that is what keeps a token costing a
                    // well-formed packet. One that did is, so its retry is recognised instead of paying a second
                    // decode that cannot succeed either.
                    //
                    // `commit` reporting an already-present tag means a concurrent decode of the same packet got
                    // there first, so this copy is the duplicate - whatever local failure ended this attempt.
                    //
                    // A missing reply opener is *not* by itself evidence of that: it is equally what an expired,
                    // evicted or restart-lost opener looks like, and calling those replays would send an operator
                    // looking at the wrong subsystem. So the opener error is recorded and returned as itself, and
                    // only an already-known tag is reported as a replay.
                    if authenticated && commit(&tag) {
                        return Err(PacketReplay);
                    }
                    return Err(error.into());
                }
            };

            // Closes the race between `is_replay` above and this insertion: of two concurrent decodes of the
            // same packet, exactly one commits and the other is told it is the duplicate.
            if commit(&tag) {
                return Err(PacketReplay);
            }

            Self::from_forwarded_meta_packet(forwarded, pre_ticket, previous_hop)
        } else {
            Err(PacketDecodingError("packet has invalid size".into()))
        }
    }

    /// Deserializes the packet and performs the forward-transformation, so the
    /// packet can be further delivered (relayed to the next hop or read).
    ///
    /// Equivalent to [`HoprPacket::from_incoming_checked`] with no replay filter: the size check and parse live
    /// there, so the two cannot diverge in which packets they accept.
    pub fn from_incoming<M, F>(
        data: &[u8],
        node_keypair: &OffchainKeypair,
        previous_hop: OffchainPublicKey,
        mapper: &M,
        reply_openers: F,
    ) -> Result<Self>
    where
        M: ProtocolKeyIdMapper<HoprSphinxSuite, HoprSphinxHeaderSpec>,
        F: FnMut(&HoprSenderId) -> Option<ReplyOpener>,
    {
        Self::from_incoming_checked(
            data,
            node_keypair,
            previous_hop,
            mapper,
            reply_openers,
            |_| false,
            |_| false,
        )
    }

    /// Turns a transformed packet into the [`HoprPacket`] the rest of the stack consumes.
    ///
    /// Shared by [`HoprPacket::from_incoming`] and [`HoprPacket::from_incoming_checked`], so that the checked
    /// constructor cannot drift from the unchecked one in what it returns.
    fn from_forwarded_meta_packet(
        forwarded: ForwardedMetaPacket<HoprSphinxSuite, HoprSphinxHeaderSpec, PAYLOAD_SIZE_INT>,
        pre_ticket: &[u8],
        previous_hop: OffchainPublicKey,
    ) -> Result<Self> {
        match forwarded {
            ForwardedMetaPacket::Relayed {
                packet,
                derived_secret,
                additional_info,
                packet_tag,
                next_node,
                path_pos,
                ..
            } => {
                let ack_key = derive_ack_key_share(&derived_secret);

                let ticket = Ticket::try_from(pre_ticket)?;
                let verification_output = pre_verify(&derived_secret, &additional_info, &ticket.challenge)?;
                Ok(Self::Forwarded(
                    HoprForwardedPacket {
                        outgoing: HoprOutgoingPacket {
                            packet,
                            ticket,
                            next_hop: next_node,
                            ack_challenge: verification_output.ack_challenge,
                            encrypted_pix_share: None,
                            final_packet_tag: None,
                        },
                        packet_tag,
                        ack_key,
                        previous_hop,
                        path_pos,
                        own_key: verification_output.own_key,
                        next_challenge: verification_output.next_ticket_challenge,
                    }
                    .into(),
                ))
            }
            ForwardedMetaPacket::Final {
                packet_tag,
                plain_text,
                derived_secret,
                receiver_data,
                no_ack,
            } => {
                // The pre_ticket is not parsed nor verified on the final hop
                let HoprReceivedPacketParts {
                    surbs,
                    payload,
                    signals,
                } = HoprPacketMessage::from(plain_text).try_into()?;
                let should_acknowledge = !no_ack;
                Ok(Self::Final(
                    HoprIncomingPacket {
                        packet_tag,
                        ack_key: should_acknowledge.then(|| derive_ack_key_share(&derived_secret)),
                        previous_hop,
                        plain_text: payload,
                        surbs: receiver_data.into_sequence().map(|d| d.surb_id()).zip(surbs).collect(),
                        sender: receiver_data.pseudonym(),
                        signals,
                    }
                    .into(),
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use anyhow::{Context, bail};
    use bimap::BiHashMap;
    use hex_literal::hex;
    use hopr_protocol_pix::SsaGeneratorConfig;
    use hopr_types::crypto_random::Randomizable;
    use parameterized::parameterized;

    use super::*;
    use crate::{expand::DirectKeyExpander, types::PacketSignal};

    lazy_static::lazy_static! {
        static ref PEERS: [(ChainKeypair, OffchainKeypair); 5] = [
            (hex!("a7c486ceccf5ab53bd428888ab1543dc2667abd2d5e80aae918da8d4b503a426"), hex!("5eb212d4d6aa5948c4f71574d45dad43afef6d330edb873fca69d0e1b197e906")),
            (hex!("9a82976f7182c05126313bead5617c623b93d11f9f9691c87b1a26f869d569ed"), hex!("e995db483ada5174666c46bafbf3628005aca449c94ebdc0c9239c3f65d61ae0")),
            (hex!("ca4bdfd54a8467b5283a0216288fdca7091122479ccf3cfb147dfa59d13f3486"), hex!("9dec751c00f49e50fceff7114823f726a0425a68a8dc6af0e4287badfea8f4a4")),
            (hex!("e306ebfb0d01d0da0952c9a567d758093a80622c6cb55052bf5f1a6ebd8d7b5c"), hex!("9a82976f7182c05126313bead5617c623b93d11f9f9691c87b1a26f869d569ed")),
            (hex!("492057cf93e99b31d2a85bc5e98a9c3aa0021feec52c227cc8170e8f7d047775"), hex!("e0bf93e9c916104da00b1850adc4608bd7e9087bbd3f805451f4556aa6b3fd6e")),
        ].map(|(p1,p2)| (ChainKeypair::from_secret(&p1).expect("lazy static keypair should be valid"), OffchainKeypair::from_secret(&p2).expect("lazy static keypair should be valid")));

        static ref MAPPER: SimpleBiMapper<HoprSphinxSuite, HoprSphinxHeaderSpec> = PEERS
            .iter()
            .enumerate()
            .map(|(i, (_, k))| (KeyIdent::from(i as u32), *k.public()))
            .collect::<BiHashMap<_, _>>()
            .into();
    }

    /// Re-signs a forwarded packet's ticket so the next hop sees this node as its issuer.
    fn forward(
        mut packet: HoprPacket,
        chain_keypair: &ChainKeypair,
        next_ticket: TicketBuilder,
        domain_separator: &Hash,
    ) -> HoprPacket {
        if let HoprPacket::Forwarded(fwd) = &mut packet {
            fwd.outgoing.ticket = next_ticket
                .eth_challenge(fwd.next_challenge)
                .build_signed(chain_keypair, domain_separator)
                .expect("ticket should create")
                .leak();
        }

        packet
    }

    impl HoprPacket {
        /// Serializes the packet the way the wire format expects: sphinx payload then ticket.
        pub fn to_bytes(&self) -> Box<[u8]> {
            let dummy_ticket = hex!(
                "67f0ca18102feec505e5bfedcc25963e9c64a6f8a250adcad7d2830dd607585700000000000000000000000000000000000000000000000000000000000000003891bf6fd4a78e868fc7ad477c09b16fc70dd01ea67e18264d17e3d04f6d8576de2e6472b0072e510df6e9fa1dfcc2727cc7633edfeb9ec13860d9ead29bee71d68de3736c2f7a9f42de76ccd57a5f5847bc7349"
            );
            let (packet, ticket) = match self {
                Self::Final(packet) => (packet.plain_text.as_ref().into(), dummy_ticket.as_ref().into()),
                Self::Forwarded(fwd) => (
                    Vec::from(fwd.outgoing.packet.as_ref()).into_boxed_slice(),
                    fwd.outgoing.ticket.into_boxed(),
                ),
                Self::Outgoing(out) => (
                    Vec::from(out.packet.as_ref()).into_boxed_slice(),
                    out.ticket.into_boxed(),
                ),
            };

            let mut ret = Vec::with_capacity(Self::SIZE);
            ret.extend_from_slice(packet.as_ref());
            ret.extend_from_slice(&ticket);
            ret.into_boxed_slice()
        }
    }

    /// A ticket builder for a path of `path_len` hops to `next_peer_channel_key`.
    fn mock_ticket(next_peer_channel_key: &PublicKey, path_len: usize) -> anyhow::Result<TicketBuilder> {
        assert!(path_len > 0);
        let price_per_packet: U256 = 10000000000000000u128.into();

        if path_len > 1 {
            Ok(TicketBuilder::default()
                .counterparty(next_peer_channel_key.to_address())
                .amount(price_per_packet.div_f64(1.0)? * U256::from(path_len as u64 - 1))
                .index(1)
                .win_prob(WinningProbability::ALWAYS)
                .channel_epoch(1)
                .eth_challenge(Default::default()))
        } else {
            Ok(TicketBuilder::zero_hop().counterparty(next_peer_channel_key.to_address()))
        }
    }

    const FLAGS: PacketSignal = PacketSignal::OutOfSurbs;

    /// Builds an outgoing packet with the given forward path and optional return paths.
    fn create_packet(
        forward_hops: usize,
        pseudonym: HoprPseudonym,
        return_hops: Vec<usize>,
        msg: &[u8],
    ) -> anyhow::Result<(HoprPacket, Vec<HoprReplyOpener>)> {
        assert!((0..=3).contains(&forward_hops), "forward hops must be between 1 and 3");
        assert!(
            return_hops.iter().all(|h| (0..=3).contains(h)),
            "return hops must be between 1 and 3"
        );

        let ticket = mock_ticket(PEERS[1].0.public(), forward_hops + 1)?;
        let forward_path = TransportPath::new(PEERS[1..=forward_hops + 1].iter().map(|kp| *kp.1.public()))?;

        let return_paths = return_hops
            .into_iter()
            .map(|h| TransportPath::new(PEERS[0..=h].iter().rev().map(|kp| *kp.1.public())))
            .collect::<std::result::Result<Vec<_>, hopr_types::internal::errors::PathError>>()?;

        let ssa_gen = hopr_protocol_pix::SsaShareGenerator::new(SsaGeneratorConfig::default());

        Ok(HoprPacket::into_outgoing(
            msg,
            &pseudonym,
            PacketRouting::ForwardPath {
                forward_path,
                return_paths,
                generation: 0,
            },
            &PEERS[0].0,
            ticket,
            &*MAPPER,
            &DirectKeyExpander,
            &Hash::default(),
            &ssa_gen,
            FLAGS,
        )?)
    }

    /// Builds a reply packet over `surb`, signed by the node at `sender_node`.
    fn create_packet_from_surb(
        sender_node: usize,
        surb_id: HoprSurbId,
        surb: HoprSurb,
        hopr_pseudonym: &HoprPseudonym,
        msg: &[u8],
    ) -> anyhow::Result<HoprPacket> {
        assert!((1..=4).contains(&sender_node), "sender_node must be between 1 and 4");

        let ticket = mock_ticket(
            PEERS[sender_node - 1].0.public(),
            surb.additional_data_receiver.proof_of_relay_values().chain_length() as usize,
        )?;

        let ssa_gen = hopr_protocol_pix::SsaShareGenerator::new(SsaGeneratorConfig::default());

        Ok(HoprPacket::into_outgoing(
            msg,
            hopr_pseudonym,
            PacketRouting::<TransportPath>::Surb(HoprSenderId::from_pseudonym_and_id(hopr_pseudonym, surb_id), surb),
            &PEERS[sender_node].0,
            ticket,
            &*MAPPER,
            &DirectKeyExpander,
            &Hash::default(),
            &ssa_gen,
            FLAGS,
        )?
        .0)
    }

    fn process_packet_at_node<F>(
        path_len: usize,
        node_pos: usize,
        is_reply: bool,
        packet: HoprPacket,
        openers: F,
    ) -> anyhow::Result<HoprPacket>
    where
        F: FnMut(&HoprSenderId) -> Option<ReplyOpener>,
    {
        assert!((0..=4).contains(&node_pos), "node position must be between 1 and 3");

        let prev_hop = match (node_pos, is_reply) {
            (1, false) => *PEERS[0].1.public(),
            (_, false) => *PEERS[node_pos - 1].1.public(),
            (3, true) => *PEERS[4].1.public(),
            (_, true) => *PEERS[node_pos + 1].1.public(),
        };

        let packet = HoprPacket::from_incoming(&packet.to_bytes(), &PEERS[node_pos].1, prev_hop, &*MAPPER, openers)
            .context(format!("deserialization failure at hop {node_pos}"))?;

        match &packet {
            HoprPacket::Final(_) => Ok(packet),
            HoprPacket::Forwarded(_) => {
                let next_hop = match (node_pos, is_reply) {
                    (3, false) => *PEERS[4].0.public(),
                    (_, false) => *PEERS[node_pos + 1].0.public(),
                    (1, true) => *PEERS[0].0.public(),
                    (_, true) => *PEERS[node_pos - 1].0.public(),
                };

                let next_ticket = mock_ticket(&next_hop, path_len)?;
                Ok(forward(
                    packet.clone(),
                    &PEERS[node_pos].0,
                    next_ticket,
                    &Hash::default(),
                ))
            }
            HoprPacket::Outgoing(_) => bail!("invalid packet state"),
        }
    }

    #[test]
    fn relayed_packet_frame_should_reuse_the_received_buffer() -> anyhow::Result<()> {
        let (packet, _) = create_packet(2, SimplePseudonym::random(), vec![], b"relay me")?;
        let wire = packet.to_bytes();
        let relayed = HoprPacket::from_incoming(&wire, &PEERS[1].1, *PEERS[0].1.public(), &*MAPPER, |_| None)?
            .try_as_forwarded()
            .context("packet is not forwarded")?;

        let packet_ptr = relayed.outgoing.packet.as_ref().as_ptr();
        let packet_bytes = relayed.outgoing.packet.as_ref().to_vec();
        let ticket = relayed.outgoing.ticket;
        let frame = HoprOutgoingPacket::frame(relayed.outgoing.packet, ticket);

        assert_eq!(HoprPacket::SIZE, frame.len());
        assert_eq!(packet_ptr, frame.as_ptr(), "the packet must not be copied");
        assert_eq!(packet_bytes, frame[..packet_bytes.len()]);
        assert_eq!(ticket.into_encoded().as_ref(), &frame[packet_bytes.len()..]);
        Ok(())
    }

    #[test]
    fn meta_packet_from_vec_should_keep_the_buffer_and_check_its_size() -> anyhow::Result<()> {
        type Packet = MetaPacket<HoprSphinxSuite, HoprSphinxHeaderSpec, PAYLOAD_SIZE_INT>;

        let mut buffer = Vec::with_capacity(HoprPacket::SIZE);
        buffer.resize(Packet::SIZE, 7);
        let buffer_ptr = buffer.as_ptr();

        let buffer = Packet::try_from(buffer)?.into_vec();
        assert_eq!(buffer_ptr, buffer.as_ptr());
        assert!(buffer.capacity() >= HoprPacket::SIZE);

        assert_eq!(Packet::try_from(buffer.as_slice())?.as_ref(), buffer.as_slice());
        assert!(Packet::try_from(&buffer[..Packet::SIZE - 1]).is_err());

        assert!(Packet::try_from(vec![0u8; Packet::SIZE - 1]).is_err());
        assert!(Packet::try_from(vec![0u8; Packet::SIZE + 1]).is_err());
        Ok(())
    }

    #[test]
    fn relaying_should_fail_when_the_next_hop_key_cannot_be_resolved() -> anyhow::Result<()> {
        let (packet, _) = create_packet(2, SimplePseudonym::random(), vec![], b"relay me")?;

        // The mapper of the first relayer does not know the next hop (node 2)
        let mapper: SimpleBiMapper<HoprSphinxSuite, HoprSphinxHeaderSpec> = PEERS
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != 2)
            .map(|(i, (_, k))| (KeyIdent::from(i as u32), *k.public()))
            .collect::<BiHashMap<_, _>>()
            .into();

        let error = HoprPacket::from_incoming(&packet.to_bytes(), &PEERS[1].1, *PEERS[0].1.public(), &mapper, |_| None)
            .err()
            .context("the packet must not decode")?;
        assert!(
            error.to_string().contains("map id to public key"),
            "unexpected: {error}"
        );

        Ok(())
    }

    #[parameterized(hops = { 0,1,2,3 })]
    fn test_packet_forward_message_no_surb(hops: usize) -> anyhow::Result<()> {
        let msg = b"some testing forward message";
        let pseudonym = SimplePseudonym::random();
        let (mut packet, opener) = create_packet(hops, pseudonym, vec![], msg)?;

        assert!(opener.is_empty());
        match &packet {
            HoprPacket::Outgoing { .. } => {}
            _ => bail!("invalid packet initial state"),
        }

        let mut actual_plain_text = Bytes::new();
        for hop in 1..=hops + 1 {
            packet = process_packet_at_node(hops + 1, hop, false, packet, |_| None)
                .context(format!("packet decoding failed at hop {hop}"))?;

            match &packet {
                HoprPacket::Final(packet) => {
                    assert_eq!(hop - 1, hops, "final packet must be at the last hop");
                    assert!(packet.ack_key.is_some(), "must not be a no-ack packet");
                    assert_eq!(PacketSignals::from(FLAGS), packet.signals);
                    actual_plain_text = packet.plain_text.clone();
                }
                HoprPacket::Forwarded(fwd) => {
                    assert_eq!(PEERS[hop - 1].1.public(), &fwd.previous_hop, "invalid previous hop");
                    assert_eq!(PEERS[hop + 1].1.public(), &fwd.outgoing.next_hop, "invalid next hop");
                    assert_eq!(hops + 1 - hop, fwd.path_pos as usize, "invalid path position");
                }
                HoprPacket::Outgoing(_) => bail!("invalid packet state at hop {hop}"),
            }
        }

        assert_eq!(actual_plain_text.as_ref(), msg, "invalid plaintext");
        Ok(())
    }

    #[parameterized(forward_hops = { 0,1,2,3 }, return_hops = { 0, 1, 2, 3})]
    fn test_packet_forward_message_with_surb(forward_hops: usize, return_hops: usize) -> anyhow::Result<()> {
        let msg = b"some testing forward message";
        let pseudonym = SimplePseudonym::random();
        let (mut packet, openers) = create_packet(forward_hops, pseudonym, vec![return_hops], msg)?;

        assert_eq!(1, openers.len(), "invalid number of openers");
        match &packet {
            HoprPacket::Outgoing { .. } => {}
            _ => bail!("invalid packet initial state"),
        }

        let mut received_plain_text = Bytes::new();
        let mut received_surbs = vec![];
        for hop in 1..=forward_hops + 1 {
            packet = process_packet_at_node(forward_hops + 1, hop, false, packet, |_| None)
                .context(format!("packet decoding failed at hop {hop}"))?;

            match &packet {
                HoprPacket::Final(packet) => {
                    assert_eq!(hop - 1, forward_hops, "final packet must be at the last hop");
                    assert_eq!(pseudonym, packet.sender, "invalid sender");
                    assert!(packet.ack_key.is_some(), "must not be a no-ack packet");
                    assert_eq!(PacketSignals::from(FLAGS), packet.signals);
                    received_plain_text = packet.plain_text.clone();
                    received_surbs.extend(packet.surbs.clone());
                }
                HoprPacket::Forwarded(fwd) => {
                    assert_eq!(PEERS[hop - 1].1.public(), &fwd.previous_hop, "invalid previous hop");
                    assert_eq!(PEERS[hop + 1].1.public(), &fwd.outgoing.next_hop, "invalid next hop");
                    assert_eq!(forward_hops + 1 - hop, fwd.path_pos as usize, "invalid path position");
                }
                HoprPacket::Outgoing(_) => bail!("invalid packet state at hop {hop}"),
            }
        }

        assert_eq!(received_plain_text.as_ref(), msg, "invalid plaintext");
        assert_eq!(1, received_surbs.len(), "invalid number of surbs");
        assert_eq!(
            return_hops as u8 + 1,
            received_surbs[0]
                .1
                .additional_data_receiver
                .proof_of_relay_values()
                .chain_length(),
            "surb has invalid por chain length"
        );

        Ok(())
    }

    #[parameterized(
        forward_hops = { 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3 },
        return_hops  = { 0, 1, 2, 3, 0, 1, 2, 3, 0, 1, 2, 3, 0, 1, 2, 3 }
    )]
    fn test_packet_forward_and_reply_message(forward_hops: usize, return_hops: usize) -> anyhow::Result<()> {
        let pseudonym = SimplePseudonym::random();

        // Forward packet
        let fwd_msg = b"some testing forward message";
        let (mut fwd_packet, mut openers) = create_packet(forward_hops, pseudonym, vec![return_hops], fwd_msg)?;

        assert_eq!(1, openers.len(), "invalid number of openers");
        match &fwd_packet {
            HoprPacket::Outgoing { .. } => {}
            _ => bail!("invalid packet initial state"),
        }

        let mut received_fwd_plain_text = Bytes::new();
        let mut received_surbs = vec![];
        for hop in 1..=forward_hops + 1 {
            fwd_packet = process_packet_at_node(forward_hops + 1, hop, false, fwd_packet, |_| None)
                .context(format!("packet decoding failed at hop {hop}"))?;

            match &fwd_packet {
                HoprPacket::Final(incoming) => {
                    assert_eq!(hop - 1, forward_hops, "final packet must be at the last hop");
                    assert_eq!(pseudonym, incoming.sender, "invalid sender");
                    assert!(incoming.ack_key.is_some(), "must not be a no-ack packet");
                    assert_eq!(PacketSignals::from(FLAGS), incoming.signals);
                    received_fwd_plain_text = incoming.plain_text.clone();
                    received_surbs.extend(incoming.surbs.clone());
                }
                HoprPacket::Forwarded(fwd) => {
                    assert_eq!(PEERS[hop - 1].1.public(), &fwd.previous_hop, "invalid previous hop");
                    assert_eq!(PEERS[hop + 1].1.public(), &fwd.outgoing.next_hop, "invalid next hop");
                    assert_eq!(forward_hops + 1 - hop, fwd.path_pos as usize, "invalid path position");
                }
                HoprPacket::Outgoing { .. } => bail!("invalid packet state at hop {hop}"),
            }
        }

        assert_eq!(received_fwd_plain_text.as_ref(), fwd_msg, "invalid plaintext");
        assert_eq!(1, received_surbs.len(), "invalid number of surbs");
        assert_eq!(
            return_hops as u8 + 1,
            received_surbs[0]
                .1
                .additional_data_receiver
                .proof_of_relay_values()
                .chain_length(),
            "surb has invalid por chain length"
        );

        // The reply packet
        let re_msg = b"some testing reply message";
        let mut re_packet = create_packet_from_surb(
            forward_hops + 1,
            received_surbs[0].0,
            received_surbs[0].1.clone(),
            &pseudonym,
            re_msg,
        )?;

        let mut openers_fn = |p: &HoprSenderId| {
            assert_eq!(p.pseudonym(), pseudonym);
            let opener = openers.pop();
            assert!(opener.as_ref().is_none_or(|(id, _)| id == &p.surb_id()));
            opener.map(|(_, opener)| opener)
        };

        match &re_packet {
            HoprPacket::Outgoing { .. } => {}
            _ => bail!("invalid packet initial state"),
        }

        let mut received_re_plain_text = Bytes::new();
        for hop in (0..=return_hops).rev() {
            re_packet = process_packet_at_node(return_hops + 1, hop, true, re_packet, &mut openers_fn)
                .context(format!("packet decoding failed at hop {hop}"))?;

            match &re_packet {
                HoprPacket::Final(incoming) => {
                    assert_eq!(hop, 0, "final packet must be at the last hop");
                    assert_eq!(pseudonym, incoming.sender, "invalid sender");
                    assert!(incoming.ack_key.is_some(), "must not be a no-ack packet");
                    assert!(incoming.surbs.is_empty(), "must not receive surbs on reply");
                    assert_eq!(PacketSignals::from(FLAGS), incoming.signals);
                    received_re_plain_text = incoming.plain_text.clone();
                }
                HoprPacket::Forwarded(fwd) => {
                    assert_eq!(PEERS[hop + 1].1.public(), &fwd.previous_hop, "invalid previous hop");
                    assert_eq!(PEERS[hop - 1].1.public(), &fwd.outgoing.next_hop, "invalid next hop");
                    assert_eq!(hop, fwd.path_pos as usize, "invalid path position");
                }
                HoprPacket::Outgoing(_) => bail!("invalid packet state at hop {hop}"),
            }
        }

        assert_eq!(received_re_plain_text.as_ref(), re_msg, "invalid plaintext");
        Ok(())
    }

    /// A reply arrives at the SURB's creator with the Alpha recorded in the opener, and the opener's last secret
    /// opens it exactly as the derived one does.
    #[parameterized(return_hops = { 0, 1, 2, 3 })]
    fn a_reply_should_open_with_the_secret_recorded_in_its_opener(return_hops: usize) -> anyhow::Result<()> {
        let pseudonym = SimplePseudonym::random();
        let (mut fwd_packet, mut openers) = create_packet(0, pseudonym, vec![return_hops], b"forward")?;
        fwd_packet = process_packet_at_node(1, 1, false, fwd_packet, |_| None)?;
        let HoprPacket::Final(incoming) = &fwd_packet else {
            bail!("the forward packet must be final at its first hop");
        };
        let (surb_id, surb) = incoming.surbs[0].clone();
        let (opener_id, opener) = openers.pop().context("one opener")?;
        assert_eq!(surb_id, opener_id);

        let re_msg = b"some testing reply message";
        let mut re_packet = create_packet_from_surb(1, surb_id, surb, &pseudonym, re_msg)?;
        for hop in (1..=return_hops).rev() {
            re_packet = process_packet_at_node(return_hops + 1, hop, true, re_packet, |_| None)?;
        }
        let wire = re_packet.to_bytes();
        let prev_hop = *PEERS[1].1.public();

        assert_eq!(
            opener.recipient_alpha.as_ref(),
            &wire[..opener.recipient_alpha.len()],
            "the reply must arrive with the alpha recorded at SURB creation"
        );
        assert!(!opener.recipient_alpha.is_empty());

        let derived = HoprPacket::from_incoming(&wire, &PEERS[0].1, prev_hop, &*MAPPER, |_| Some(opener.clone()))?;
        let known = HoprPacket::from_incoming_checked_with_known_secret(
            &wire,
            &PEERS[0].1,
            prev_hop,
            &*MAPPER,
            |alpha| {
                assert_eq!(alpha, opener.recipient_alpha.as_ref());
                opener.shared_secrets.last().cloned()
            },
            |_| Some(opener.clone()),
            |_| false,
            |_| false,
        )?;
        let (HoprPacket::Final(derived), HoprPacket::Final(known)) = (derived, known) else {
            bail!("the reply must be final at the SURB's creator");
        };
        assert_eq!(known.plain_text.as_ref(), re_msg);
        assert_eq!(known.plain_text, derived.plain_text);
        assert_eq!(known.packet_tag, derived.packet_tag);
        assert_eq!(known.sender, derived.sender);
        assert_eq!(known.ack_key.is_some(), derived.ack_key.is_some());

        // A secret that does not belong to the alpha fails the header MAC, like a packet for another key.
        let wrong = HoprPacket::from_incoming_checked_with_known_secret(
            &wire,
            &PEERS[0].1,
            prev_hop,
            &*MAPPER,
            |_| Some(SharedSecret::default()),
            |_| Some(opener.clone()),
            |_| false,
            |_| false,
        );
        assert!(wrong.is_err(), "a wrong known secret must not open the packet");
        Ok(())
    }

    #[parameterized(
        forward_hops = { 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3 },
        return_hops  = { 0, 1, 2, 3, 0, 1, 2, 3, 0, 1, 2, 3, 0, 1, 2, 3 }
    )]
    fn test_packet_surbs_only_and_reply_message(forward_hops: usize, return_hops: usize) -> anyhow::Result<()> {
        let pseudonym = SimplePseudonym::random();

        // Forward packet
        let (mut fwd_packet, mut openers) = create_packet(forward_hops, pseudonym, vec![return_hops; 2], &[])?;

        assert_eq!(2, openers.len(), "invalid number of openers");
        match &fwd_packet {
            HoprPacket::Outgoing { .. } => {}
            _ => bail!("invalid packet initial state"),
        }

        let mut received_surbs = vec![];
        for hop in 1..=forward_hops + 1 {
            fwd_packet = process_packet_at_node(forward_hops + 1, hop, false, fwd_packet, |_| None)
                .context(format!("packet decoding failed at hop {hop}"))?;

            match &fwd_packet {
                HoprPacket::Final(incoming) => {
                    assert_eq!(hop - 1, forward_hops, "final packet must be at the last hop");
                    assert!(
                        incoming.plain_text.is_empty(),
                        "must not receive plaintext on surbs only packet"
                    );
                    assert!(incoming.ack_key.is_some(), "must not be a no-ack packet");
                    assert_eq!(2, incoming.surbs.len(), "invalid number of received surbs per packet");
                    assert_eq!(pseudonym, incoming.sender, "invalid sender");
                    assert_eq!(PacketSignals::from(FLAGS), incoming.signals);
                    received_surbs.extend(incoming.surbs.clone());
                }
                HoprPacket::Forwarded(fwd) => {
                    assert_eq!(PEERS[hop - 1].1.public(), &fwd.previous_hop, "invalid previous hop");
                    assert_eq!(PEERS[hop + 1].1.public(), &fwd.outgoing.next_hop, "invalid next hop");
                    assert_eq!(forward_hops + 1 - hop, fwd.path_pos as usize, "invalid path position");
                }
                HoprPacket::Outgoing { .. } => bail!("invalid packet state at hop {hop}"),
            }
        }

        assert_eq!(2, received_surbs.len(), "invalid number of surbs");
        for recv_surb in &received_surbs {
            assert_eq!(
                return_hops as u8 + 1,
                recv_surb
                    .1
                    .additional_data_receiver
                    .proof_of_relay_values()
                    .chain_length(),
                "surb has invalid por chain length"
            );
        }

        let mut openers_fn = |p: &HoprSenderId| {
            assert_eq!(p.pseudonym(), pseudonym);
            let (id, opener) = openers.remove(0);
            assert_eq!(id, p.surb_id());
            Some(opener)
        };

        // The reply packet
        for (i, recv_surb) in received_surbs.into_iter().enumerate() {
            let re_msg = format!("some testing reply message {i}");
            let mut re_packet = create_packet_from_surb(
                forward_hops + 1,
                recv_surb.0,
                recv_surb.1,
                &pseudonym,
                re_msg.as_bytes(),
            )?;

            match &re_packet {
                HoprPacket::Outgoing { .. } => {}
                _ => bail!("invalid packet initial state in reply {i}"),
            }

            let mut received_re_plain_text = Bytes::new();
            for hop in (0..=return_hops).rev() {
                re_packet = process_packet_at_node(return_hops + 1, hop, true, re_packet, &mut openers_fn)
                    .context(format!("packet decoding failed at hop {hop} in reply {i}"))?;

                match &re_packet {
                    HoprPacket::Final(incoming) => {
                        assert_eq!(hop, 0, "final packet must be at the last hop for reply {i}");
                        assert!(incoming.ack_key.is_some(), "must not be a no-ack packet");
                        assert!(
                            incoming.surbs.is_empty(),
                            "must not receive surbs on reply for reply {i}"
                        );
                        assert_eq!(PacketSignals::from(FLAGS), incoming.signals);
                        received_re_plain_text = incoming.plain_text.clone();
                    }
                    HoprPacket::Forwarded(fwd) => {
                        assert_eq!(
                            PEERS[hop + 1].1.public(),
                            &fwd.previous_hop,
                            "invalid previous hop in reply {i}"
                        );
                        assert_eq!(
                            PEERS[hop - 1].1.public(),
                            &fwd.outgoing.next_hop,
                            "invalid next hop in reply {i}"
                        );
                        assert_eq!(hop, fwd.path_pos as usize, "invalid path position in reply {i}");
                    }
                    HoprPacket::Outgoing(_) => bail!("invalid packet state at hop {hop} in reply {i}"),
                }
            }

            assert_eq!(
                received_re_plain_text.as_ref(),
                re_msg.as_bytes(),
                "invalid plaintext in reply {i}"
            );
        }
        Ok(())
    }

    /// The checked constructor must report a replay through its own error, after having called the check exactly
    /// once, and before returning a packet.
    #[test]
    fn a_rejected_tag_should_stop_the_decode() -> anyhow::Result<()> {
        let (packet, _) = create_packet(1, SimplePseudonym::random(), vec![], b"replay checked")?;
        let wire = packet.to_bytes();
        let mut calls = 0;
        let mut commits = 0;

        let result = HoprPacket::from_incoming_checked(
            &wire,
            &PEERS[1].1,
            *PEERS[0].1.public(),
            &*MAPPER,
            |_| None,
            |_| {
                calls += 1;
                true
            },
            |_| {
                commits += 1;
                false
            },
        );

        assert!(
            matches!(result, Err(crate::errors::PacketError::PacketReplay)),
            "must report a replay"
        );
        assert_eq!(1, calls, "the check must be asked exactly once");
        assert_eq!(0, commits, "a packet rejected by the check must not be committed");
        Ok(())
    }

    /// A tag that the check accepts must let the packet through unchanged, and both callbacks must have seen the
    /// tag the decoded packet carries - the invariant the decoder's replay filter relies on.
    #[test]
    fn an_accepted_tag_should_decode_to_the_same_packet() -> anyhow::Result<()> {
        let (packet, _) = create_packet(2, SimplePseudonym::random(), vec![], b"replay checked")?;
        let wire = packet.to_bytes();
        let mut seen = None;
        let mut committed = None;

        let checked = HoprPacket::from_incoming_checked(
            &wire,
            &PEERS[1].1,
            *PEERS[0].1.public(),
            &*MAPPER,
            |_| None,
            |tag| {
                seen = Some(*tag);
                false
            },
            |tag| {
                committed = Some(*tag);
                false
            },
        )?;
        let unchecked = HoprPacket::from_incoming(&wire, &PEERS[1].1, *PEERS[0].1.public(), &*MAPPER, |_| None)?;

        assert_eq!(
            seen.as_ref(),
            checked.packet_tag(),
            "the check must see the tag the packet carries"
        );
        assert_eq!(
            committed.as_ref(),
            checked.packet_tag(),
            "the commit must see the tag the packet carries"
        );
        assert_eq!(
            checked.packet_tag(),
            unchecked.packet_tag(),
            "the checked and unchecked constructors must derive the same tag"
        );
        Ok(())
    }

    /// A packet whose header MAC does not verify must not be committed, even though its tag was derivable and the
    /// check let it through. This is what makes a committed token cost a well-formed packet rather than the node's
    /// public key.
    #[test]
    fn a_packet_failing_the_header_mac_should_not_be_committed() -> anyhow::Result<()> {
        let (packet, _) = create_packet(1, SimplePseudonym::random(), vec![], b"replay checked")?;
        let mut wire = packet.to_bytes().to_vec();

        // Keep the alpha, so the secret - and hence the tag - is derivable, but corrupt the header after it.
        const ALPHA_LEN: usize = 32;
        wire[ALPHA_LEN..ALPHA_LEN + 64].fill(0xff);

        let mut checked = 0;
        let mut committed = 0;
        let result = HoprPacket::from_incoming_checked(
            &wire,
            &PEERS[1].1,
            *PEERS[0].1.public(),
            &*MAPPER,
            |_| None,
            |_| {
                checked += 1;
                false
            },
            |_| {
                committed += 1;
                false
            },
        );

        assert!(result.is_err(), "a corrupted header must not decode");
        assert_eq!(1, checked, "the tag is derivable, so the check runs");
        assert_eq!(0, committed, "a packet failing the header MAC must not be committed");
        Ok(())
    }

    /// Every hop re-blinds the secret, so the tag a node sees differs from its predecessor's - otherwise the second
    /// hop would reject a legitimate packet.
    #[test]
    fn the_tag_should_differ_between_hops_of_the_same_packet() -> anyhow::Result<()> {
        let (packet, _) = create_packet(2, SimplePseudonym::random(), vec![], b"replay checked")?;

        let first_tag = {
            let mut seen = None;
            HoprPacket::from_incoming_checked(
                &packet.to_bytes(),
                &PEERS[1].1,
                *PEERS[0].1.public(),
                &*MAPPER,
                |_| None,
                |tag| {
                    seen = Some(*tag);
                    false
                },
                |_| false,
            )?;
            seen.context("the check must have been called")?
        };

        let forwarded = process_packet_at_node(3, 1, false, packet, |_| None)?;
        let second_tag = {
            let mut seen = None;
            HoprPacket::from_incoming_checked(
                &forwarded.to_bytes(),
                &PEERS[2].1,
                *PEERS[1].1.public(),
                &*MAPPER,
                |_| None,
                |tag| {
                    seen = Some(*tag);
                    false
                },
                |_| false,
            )?;
            seen.context("the check must have been called")?
        };

        assert_ne!(first_tag, second_tag, "the shared secret must change at every hop");
        Ok(())
    }

    fn outgoing_tag(packet: &HoprPacket) -> anyhow::Result<Option<PacketTag>> {
        match packet {
            HoprPacket::Outgoing(out) => Ok(out.final_packet_tag),
            _ => bail!("not an outgoing packet"),
        }
    }

    /// The sender knows the tag the recipient will derive, for any path length, and it differs per packet.
    #[parameterized(hops = { 0, 1, 2, 3 })]
    fn the_final_packet_tag_should_be_known_to_the_sender(hops: usize) -> anyhow::Result<()> {
        let (packet, _) = create_packet(hops, SimplePseudonym::random(), vec![], b"tagged")?;
        let (other, _) = create_packet(hops, SimplePseudonym::random(), vec![], b"tagged")?;
        let sent = outgoing_tag(&packet)?.context("forward packet must carry the tag")?;
        assert_ne!(Some(sent), outgoing_tag(&other)?, "tags must differ per packet");
        let size = packet.to_bytes().len();

        let mut packet = packet;
        for hop in 1..=hops + 1 {
            packet = process_packet_at_node(hops + 1, hop, false, packet, |_| None)?;
        }
        match packet {
            HoprPacket::Final(incoming) => assert_eq!(sent, incoming.packet_tag),
            _ => bail!("expected the final packet"),
        }
        assert_eq!(HoprPacket::SIZE, size, "the packet size must not change");
        Ok(())
    }

    #[test]
    fn surb_and_no_ack_packets_should_carry_no_final_packet_tag() -> anyhow::Result<()> {
        let pseudonym = SimplePseudonym::random();
        let (packet, _) = create_packet(0, pseudonym, vec![0], b"with a surb")?;
        let received = process_packet_at_node(1, 1, false, packet, |_| None)?;
        let HoprPacket::Final(incoming) = received else {
            bail!("expected the final packet");
        };
        let (surb_id, surb) = incoming.surbs[0].clone();
        let reply = create_packet_from_surb(1, surb_id, surb, &pseudonym, b"reply")?;
        assert_eq!(None, outgoing_tag(&reply)?);

        let ticket = mock_ticket(PEERS[1].0.public(), 1)?;
        let ssa_gen = hopr_protocol_pix::SsaShareGenerator::new(SsaGeneratorConfig::default());
        let (no_ack, _) = HoprPacket::into_outgoing(
            b"probe",
            &pseudonym,
            PacketRouting::<TransportPath>::NoAck(*PEERS[1].1.public()),
            &PEERS[0].0,
            ticket,
            &*MAPPER,
            &DirectKeyExpander,
            &Hash::default(),
            &ssa_gen,
            FLAGS,
        )?;
        assert_eq!(None, outgoing_tag(&no_ack)?);
        Ok(())
    }

    /// A SURB over a direct return path has no relay to acknowledge it, so a share it carries is not surfaced;
    /// one over a relayed path still surfaces it.
    #[parameterized(return_hops = { 0, 1 }, surfaced = { false, true })]
    fn a_direct_surb_should_not_surface_its_pix_share(return_hops: usize, surfaced: bool) -> anyhow::Result<()> {
        let pseudonym = SimplePseudonym::random();
        let (packet, _) = create_packet(0, pseudonym, vec![return_hops], b"with a surb")?;
        let HoprPacket::Final(incoming) = process_packet_at_node(1, 1, false, packet, |_| None)? else {
            bail!("expected the final packet");
        };
        let (surb_id, mut surb) = incoming.surbs[0].clone();

        // Whatever an honest creator attached, a hostile one may attach a share to any SURB.
        let share = HoprEncryptedPartialSsaShare::try_from([1u8; HoprEncryptedPartialSsaShare::SIZE].as_slice())
            .context("share")?;
        anyhow::ensure!(!share.is_empty(), "the test share must be non-empty");
        let info = &surb.additional_data_receiver;
        surb.additional_data_receiver = SurbReceiverInfo::new(info.proof_of_relay_values(), share, 0);

        let reply = create_packet_from_surb(1, surb_id, surb, &pseudonym, b"reply")?;
        let HoprPacket::Outgoing(out) = reply else {
            bail!("expected an outgoing packet");
        };
        assert_eq!(surfaced, out.encrypted_pix_share.is_some());
        Ok(())
    }

    /// A packet whose size is wrong must be rejected before either callback runs, so a caller whose filter is keyed
    /// on the tag is never asked about a buffer that has none.
    #[test]
    fn a_wrong_size_packet_should_not_reach_the_replay_predicate() {
        let checked = std::cell::Cell::new(0);
        let committed = std::cell::Cell::new(0);
        let result = HoprPacket::from_incoming_checked(
            &[0u8; 100],
            &PEERS[1].1,
            *PEERS[0].1.public(),
            &*MAPPER,
            |_| None,
            |_| {
                checked.set(checked.get() + 1);
                false
            },
            |_| {
                committed.set(committed.get() + 1);
                false
            },
        );

        assert!(result.is_err(), "a short buffer must not decode");
        assert_eq!(0, checked.get(), "the check must not be called for a wrong-size buffer");
        assert_eq!(
            0,
            committed.get(),
            "the commit must not be called for a wrong-size buffer"
        );
    }
}
