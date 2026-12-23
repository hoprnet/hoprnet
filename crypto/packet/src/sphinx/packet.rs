use std::{
    fmt::{Debug, Formatter},
    marker::PhantomData,
    ops::Deref,
};

use bytes::{Buf, Bytes};
use hopr_types::{
    crypto::{crypto_traits::PRP, prelude::*},
    primitive::{
        hybrid_array::{Array, typenum::Unsigned},
        prelude::*,
    },
};

use super::{
    derivation::derive_packet_tag,
    errors::SphinxError,
    routing::{ForwardedHeader, RoutingInfo, SphinxHeaderSpec, forward_header},
    shared_keys::{Alpha, DeferredAlpha, GroupElement, SharedKeys, SharedSecret, SphinxSuite},
    surb::{ReplyOpener, SURB},
};

/// Holds data that are padded up to `P + 1`.
///
/// Data in this instance is guaranteed to be always `P + 1` bytes-long.
// TODO: make P a typenum argument
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaddedPayload<const P: usize>(Bytes);

impl<const P: usize> PaddedPayload<P> {
    /// Maximum length of the data that fits into the payload after the zero prefix.
    pub const MAX_DATA_LEN: usize = P - Self::ZERO_PREFIX_LEN;
    /// Byte used to pad the data.
    pub const PADDING: u8 = 0x00;
    /// Tag used to separate padding from data
    pub const PADDING_TAG: u8 = 0xaa;
    /// Size of the padded data.
    pub const SIZE: usize = P + size_of_val(&Self::PADDING_TAG);
    /// Number of zero bytes that always start the padded data.
    pub const ZERO_PREFIX_LEN: usize = 16;

    /// Creates a new instance from the given message `msg` of at most [`PaddedPayload::MAX_DATA_LEN`] bytes and pads
    /// it.
    ///
    /// The padding consists of prepending a [`PaddedPayload::PADDING_TAG`], preceded by as many zero bytes
    /// to fill it up to [`PaddedPayload::SIZE`]. At least [`PaddedPayload::ZERO_PREFIX_LEN`] zero bytes are kept.
    ///
    /// If the argument is longer than [`PaddedPayload::MAX_DATA_LEN`], [`SphinxError::PaddingError`] is returned.
    pub fn new(msg: &[u8]) -> Result<Self, SphinxError> {
        if msg.len() <= Self::MAX_DATA_LEN {
            // Zeroes followed by the PADDING_TAG and then the message
            let mut ret = vec![Self::PADDING; Self::SIZE];
            ret[Self::SIZE - msg.len() - 1] = Self::PADDING_TAG;
            ret[Self::SIZE - msg.len()..].copy_from_slice(msg);

            Ok(Self(ret.into()))
        } else {
            Err(SphinxError::PaddingError)
        }
    }

    /// Similar like [`PaddedPayload::new`], but creates a new instance from a vector,
    /// reallocating only if the given vector has insufficient capacity.
    pub fn new_from_vec(mut msg: Vec<u8>) -> Result<Self, SphinxError> {
        let len = msg.len();
        if len > Self::MAX_DATA_LEN {
            return Err(SphinxError::PaddingError);
        }

        msg.resize(Self::SIZE, Self::PADDING); // Reallocates only if capacity is not enough
        msg.copy_within(0..len, Self::SIZE - len);
        msg[0..Self::SIZE - len].fill(Self::PADDING);
        msg[Self::SIZE - len - 1] = Self::PADDING_TAG;

        Ok(Self(msg.into()))
    }

    /// Creates a new instance from an already padded message `msg` and takes its ownership.
    ///
    /// This method only checks the length of the argument, it does not verify
    /// the presence of the padding tag. If the padding tag is not present, an error
    /// is later returned when [`PaddedPayload::into_unpadded`] is called.
    ///
    /// If the argument's length is not equal to [`PaddedPayload::SIZE`], [`SphinxError::PaddingError`] is returned.
    pub fn from_padded_bytes(msg: Bytes) -> Result<Self, SphinxError> {
        if msg.len() == Self::SIZE {
            Ok(Self(msg))
        } else {
            Err(SphinxError::PaddingError)
        }
    }

    /// Consumes the instance by removing the padding and returning the unpadded data
    /// as a view into the same buffer. The original length of the data is restored.
    ///
    /// If the padding tag could not be found, [`SphinxError::PaddingError`] is returned.
    /// This means this instance was created using [`PaddedPayload::from_padded_bytes`] with invalid data.
    pub fn into_unpadded(self) -> Result<Bytes, SphinxError> {
        let tag_pos = self
            .0
            .iter()
            .position(|x| *x == Self::PADDING_TAG)
            .ok_or(SphinxError::PaddingError)?;
        let mut data = self.0;
        data.advance(tag_pos + 1);
        Ok(data)
    }
}

impl<const P: usize> AsRef<[u8]> for PaddedPayload<P> {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl<const P: usize> Deref for PaddedPayload<P> {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Protocol instantiation specific implementation of the [`KeyIdMapping`]
pub trait ProtocolKeyIdMapper<S: SphinxSuite, H: SphinxHeaderSpec>:
    KeyIdMapping<H::KeyId, <S::P as Keypair>::Public>
{
}

impl<S, H, T> ProtocolKeyIdMapper<S, H> for T
where
    S: SphinxSuite,
    H: SphinxHeaderSpec,
    T: KeyIdMapping<H::KeyId, <S::P as Keypair>::Public>,
{
}

/// Basic implementation of the [`KeyIdMapping`] trait for a simple bi-map.
///
/// Useful for testing or simple protocol implementations.
pub struct SimpleBiMapper<S: SphinxSuite, H: SphinxHeaderSpec>(
    pub(crate) bimap::BiHashMap<H::KeyId, <S::P as Keypair>::Public>,
);

impl<S: SphinxSuite, H: SphinxHeaderSpec> From<bimap::BiHashMap<H::KeyId, <S::P as Keypair>::Public>>
    for SimpleBiMapper<S, H>
{
    fn from(value: bimap::BiHashMap<H::KeyId, <S::P as Keypair>::Public>) -> Self {
        Self(value)
    }
}

impl<S, H> KeyIdMapping<H::KeyId, <S::P as Keypair>::Public> for SimpleBiMapper<S, H>
where
    S: SphinxSuite,
    H: SphinxHeaderSpec,
    <S::P as Keypair>::Public: Eq + std::hash::Hash,
    H::KeyId: Eq + std::hash::Hash,
{
    fn map_key_to_id(&self, key: &<S::P as Keypair>::Public) -> Option<H::KeyId> {
        self.0.get_by_right(key).cloned()
    }

    fn map_id_to_public(&self, id: &H::KeyId) -> Option<<S::P as Keypair>::Public> {
        self.0.get_by_left(id).cloned()
    }
}

/// Describes how a [`MetaPacket`] should be routed to the destination.
pub enum MetaPacketRouting<'a, S: SphinxSuite, H: SphinxHeaderSpec> {
    /// Uses an explicitly given path to deliver the packet.
    ForwardPath {
        /// Shared keys with individual hops
        shared_keys: SharedKeys<S::E, S::G>,
        /// Public keys on the path corresponding to the shared keys
        forward_path: &'a [<S::P as Keypair>::Public],
        /// Additional data for individual relayers
        additional_data_relayer: &'a [H::RelayerData],
        /// Additional data delivered to the packet's final recipient.
        receiver_data: &'a H::PacketReceiverData,
        /// Special flag used for acknowledgement signaling to the recipient
        no_ack: bool,
    },
    /// Uses a SURB to deliver the packet and some additional data to the SURB's creator.
    Surb(SURB<S, H>, &'a H::PacketReceiverData),
}

/// Represents a packet that is only partially instantiated,
/// that is - it contains only the routing information and the Alpha value.
///
/// This object can be used to pre-compute a packet without a payload
/// and possibly serialize it, and later to be
/// deserialized and used to construct the final [`MetaPacket`] via
/// a call to [`PartialPacket::into_meta_packet`].
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PartialPacket<S: SphinxSuite, H: SphinxHeaderSpec> {
    alpha: Alpha<<S::G as GroupElement<S::E>>::AlphaLen>,
    routing_info: RoutingInfo<H>,
    prp_inits: Vec<IvKey<S::PRP>>,
}

impl<S: SphinxSuite, H: SphinxHeaderSpec> PartialPacket<S, H> {
    /// Creates a new partial packet using the given routing information and
    /// public key identifier mapper.
    pub fn new<M: ProtocolKeyIdMapper<S, H>>(
        routing: MetaPacketRouting<S, H>,
        key_mapper: &M,
    ) -> Result<Self, SphinxError> {
        match routing {
            MetaPacketRouting::ForwardPath {
                shared_keys,
                forward_path,
                additional_data_relayer,
                receiver_data,
                no_ack,
            } => {
                let routing_info = RoutingInfo::<H>::new(
                    &forward_path
                        .iter()
                        .map(|key| {
                            key_mapper.map_key_to_id(key).ok_or_else(|| {
                                SphinxError::PacketConstructionError(format!("key id not found for {}", key.to_hex()))
                            })
                        })
                        .collect::<Result<Vec<_>, SphinxError>>()?,
                    &shared_keys.secrets,
                    additional_data_relayer,
                    receiver_data,
                    false,
                    no_ack,
                )?;

                Ok(Self {
                    alpha: shared_keys.alpha,
                    routing_info,
                    prp_inits: shared_keys
                        .secrets
                        .into_iter()
                        .rev()
                        .map(|key| S::new_prp_init(&key))
                        .collect::<Result<Vec<_>, _>>()?,
                })
            }
            MetaPacketRouting::Surb(surb, receiver_data) => Ok(Self {
                alpha: surb.alpha,
                routing_info: surb.header,
                prp_inits: vec![S::new_reply_prp_init(&surb.sender_key, receiver_data.as_ref())?],
            }),
        }
    }

    /// Transform this partial packet into an actual [`MetaPacket`] using the given payload.
    pub fn into_meta_packet<const P: usize>(self, payload: PaddedPayload<P>) -> MetaPacket<S, H, P> {
        let mut packet = MetaPacket::new_from_parts(self.alpha, self.routing_info, &payload);
        for iv_key in self.prp_inits {
            let prp = iv_key.into_init::<S::PRP>();
            // The following won't panic, because PaddedPayload<P> is guaranteed to be S::PRP::BlockSize bytes-long
            // However, it would be nicer to make PaddedPayload take P as a typenum parameter
            // and enforce this invariant at compile time.
            let block =
                <&mut crypto_traits::Block<S::PRP>>::try_from(packet.payload_mut()).expect("block size mismatch");
            prp.forward(block);
        }

        packet
    }
}

impl<S: SphinxSuite, H: SphinxHeaderSpec> Debug for PartialPacket<S, H> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PartialPacket")
            .field("alpha", &self.alpha)
            .field("routing_info", &self.routing_info)
            .field("prp_inits", &self.prp_inits)
            .finish()
    }
}

impl<S: SphinxSuite, H: SphinxHeaderSpec> Clone for PartialPacket<S, H> {
    fn clone(&self) -> Self {
        Self {
            alpha: self.alpha.clone(),
            routing_info: self.routing_info.clone(),
            prp_inits: self.prp_inits.clone(),
        }
    }
}

impl<S: SphinxSuite, H: SphinxHeaderSpec> PartialEq for PartialPacket<S, H> {
    fn eq(&self, other: &Self) -> bool {
        self.alpha == other.alpha && self.routing_info == other.routing_info && self.prp_inits == other.prp_inits
    }
}

impl<S: SphinxSuite, H: SphinxHeaderSpec> Eq for PartialPacket<S, H> {}

/// An encrypted packet with a payload of size `P`.
/// The final packet size is given by [`MetaPacket::SIZE`].
///
/// A sender can create a new packet via [`MetaPacket::new`] and send it.
/// Once received by the recipient, it is parsed first by calling [`MetaPacket::try_from`]
/// and then it can be transformed into [`ForwardedMetaPacket`] by calling
/// the [`MetaPacket::into_forwarded`] method. The [`ForwardedMetaPacket`] then contains the information
/// about the next recipient of this packet or the payload for the final destination.
///
/// The packet format is directly dependent on the used [`SphinxSuite`].
pub struct MetaPacket<S, H, const P: usize> {
    packet: Vec<u8>,
    _d: PhantomData<(S, H)>,
}

impl<S: SphinxSuite, H: SphinxHeaderSpec, const P: usize> Debug for MetaPacket<S, H, P> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.to_hex())
    }
}

// Needs manual Clone implementation to not impose Clone restriction on `S` and `H`
impl<S, H, const P: usize> Clone for MetaPacket<S, H, P> {
    fn clone(&self) -> Self {
        Self {
            packet: self.packet.clone(),
            _d: PhantomData,
        }
    }
}

/// What [`MetaPacket::forward_secret`] derives for this hop, and what
/// [`MetaPacket::into_forwarded_with_secret`] consumes.
///
/// The fields are private and the tag is derived only here, so a caller cannot pair a tag with a secret it does not
/// belong to - the invariant is carried by the type rather than by a doc comment.
///
/// It does not bind the state to its packet: a caller must pass each `ForwardSecret` back to the packet
/// that produced it, or the header MAC is checked against a secret for different bytes.
pub struct ForwardSecret<S: SphinxSuite> {
    /// The blinded alpha, not yet computed: only a relayed packet consumes it.
    alpha: DeferredAlpha<S::E, S::G>,
    secret: SharedSecret,
    tag: PacketTag,
}

/// The three fields of a [`ForwardSecret`], for the transform's internal destructuring.
///
/// The tag is here as well as in `ForwardSecret` so the pairing is decided in `forward_secret`, not by a
/// caller.
type ForwardSecretParts<S> = (
    DeferredAlpha<<S as SphinxSuite>::E, <S as SphinxSuite>::G>,
    SharedSecret,
    PacketTag,
);

impl<S: SphinxSuite> ForwardSecret<S> {
    /// The packet's [`PacketTag`], derived from the secret above.
    ///
    /// This is what a replay filter keys on: a value only a party that derived this hop's secret can produce, and
    /// which is stable across replays of the same packet.
    pub fn tag(&self) -> &PacketTag {
        &self.tag
    }

    /// Splits the value into the parts the transform needs.
    fn into_parts(self) -> ForwardSecretParts<S> {
        (self.alpha, self.secret, self.tag)
    }

    /// Lets a test make only the finalization fail, keeping a real secret and tag.
    #[cfg(test)]
    pub(crate) fn with_alpha_for_test(mut self, alpha: DeferredAlpha<S::E, S::G>) -> Self {
        self.alpha = alpha;
        self
    }
}

impl<S: SphinxSuite> std::fmt::Debug for ForwardSecret<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The secret is redacted, as everywhere else it appears.
        f.debug_struct("ForwardSecret")
            .field("tag", &self.tag)
            .finish_non_exhaustive()
    }
}

/// Represent a [`MetaPacket`] with one layer of encryption removed, exposing the details
/// about the next hop.
///
/// There are two possible states - either the packet is intended for the recipient,
/// and is thus [`ForwardedMetaPacket::Final`], or it is meant to be sent (relayed)
/// to the next hop - thus it is [`ForwardedMetaPacket::Relayed`].
#[allow(dead_code)]
pub enum ForwardedMetaPacket<S: SphinxSuite, H: SphinxHeaderSpec, const P: usize> {
    /// The content is another [`MetaPacket`] meant to be sent to the next hop.
    Relayed {
        /// Packet for the next hop.
        packet: MetaPacket<S, H, P>,
        /// Public key of the next hop.
        next_node: <S::P as Keypair>::Public,
        /// Position in the channel path of this packet.
        path_pos: u8,
        /// Additional data for the relayer.
        ///
        /// In HOPR protocol, this contains the PoR challenge that will be solved when we receive
        /// the acknowledgement after we forward the inner packet to the next hop.
        additional_info: H::RelayerData,
        /// Shared secret that was used to encrypt the removed layer.
        derived_secret: SharedSecret,
        /// Packet checksum.
        packet_tag: PacketTag,
    },
    /// The content is the actual payload for the packet's destination.
    Final {
        /// Decrypted payload
        plain_text: PaddedPayload<P>,
        /// Data for the packet receiver (containing the sender's pseudonym).
        receiver_data: H::PacketReceiverData,
        /// Shared secret that was used to encrypt the removed layer.
        derived_secret: SharedSecret,
        /// Packet checksum.
        packet_tag: PacketTag,
        /// Special flag used for acknowledgement signaling to the recipient
        no_ack: bool,
    },
}

impl<S: SphinxSuite, H: SphinxHeaderSpec, const P: usize> MetaPacket<S, H, P> {
    /// The fixed length of the padded packet.
    pub const PACKET_LEN: usize = <S::P as Keypair>::Public::SIZE + RoutingInfo::<H>::SIZE + PaddedPayload::<P>::SIZE;

    /// Creates a new outgoing packet with the given payload `msg` and `routing`.
    ///
    /// The size of the `msg` must be less or equal `P`, otherwise the
    /// constructor will return an error.
    pub fn new<M: ProtocolKeyIdMapper<S, H>>(
        payload: PaddedPayload<P>,
        routing: MetaPacketRouting<S, H>,
        key_mapper: &M,
    ) -> Result<Self, SphinxError> {
        Ok(PartialPacket::new(routing, key_mapper)?.into_meta_packet(payload))
    }

    fn new_from_parts(
        alpha: Alpha<<S::G as GroupElement<S::E>>::AlphaLen>,
        routing_info: RoutingInfo<H>,
        payload: &[u8],
    ) -> Self {
        let mut packet = Vec::with_capacity(Self::SIZE);
        packet.extend_from_slice(&alpha);
        packet.extend_from_slice(routing_info.as_ref());
        packet.extend_from_slice(&payload[0..PaddedPayload::<P>::SIZE]);

        Self {
            packet,
            _d: PhantomData,
        }
    }

    /// Consumes the packet and returns its buffer, including any spare capacity.
    pub fn into_vec(self) -> Vec<u8> {
        self.packet
    }

    /// Returns the Alpha value subslice from the packet data.
    fn alpha(&self) -> &[u8] {
        let len = <S::G as GroupElement<S::E>>::AlphaLen::USIZE;
        &self.packet[..len]
    }

    /// Returns the Alpha value from the packet data as a mutable slice.
    fn alpha_mut(&mut self) -> &mut [u8] {
        let len = <S::G as GroupElement<S::E>>::AlphaLen::USIZE;
        &mut self.packet[..len]
    }

    /// Returns the routing information from the packet data as a mutable slice.
    fn routing_info_mut(&mut self) -> &mut [u8] {
        let base = <S::G as GroupElement<S::E>>::AlphaLen::USIZE;
        &mut self.packet[base..base + RoutingInfo::<H>::SIZE]
    }

    /// Returns the payload subslice from the packet data.
    ///
    /// This data is guaranteed to be `PaddedPayload::<P>::SIZE` bytes-long, which currently
    /// is `P + 1` bytes.
    fn payload_mut(&mut self) -> &mut [u8] {
        let base = <S::G as GroupElement<S::E>>::AlphaLen::USIZE + RoutingInfo::<H>::SIZE;
        &mut self.packet[base..base + PaddedPayload::<P>::SIZE]
    }

    /// Derives the shared secret this packet was built for `node_keypair`.
    ///
    /// The blinded alpha is deferred: [`MetaPacket::into_forwarded_with_secret`]'s relaying branch
    /// computes it, so a final hop never pays for one.
    ///
    /// This is the first and most expensive step of [`MetaPacket::into_forwarded`] - an elliptic-curve scalar
    /// multiplication - and it is also the only step needed to derive the packet's [`PacketTag`]. Splitting it out
    /// lets a caller that wants to look at the tag before paying for the rest of the decode (a replay filter, for
    /// one) do so without repeating the multiplication: pass the secret to
    /// [`MetaPacket::into_forwarded_with_secret`].
    pub fn forward_secret<'a>(&self, node_keypair: &'a S::P) -> Result<ForwardSecret<S>, SphinxError>
    where
        &'a Alpha<<S::G as GroupElement<S::E>>::AlphaLen>: From<&'a <S::P as Keypair>::Public>,
    {
        let alpha_arr = Array::<u8, <S::G as GroupElement<S::E>>::AlphaLen>::try_from(self.alpha())
            .map_err(|_| SphinxError::PacketDecodingError("invalid alpha".into()))?;
        let (alpha, secret) = SharedKeys::<S::E, S::G>::forward_transform_deferred(
            &alpha_arr,
            &(node_keypair.into()),
            node_keypair.public().into(),
        )
        .map_err(SphinxError::from)?;

        let tag = derive_packet_tag(&secret)?;
        Ok(ForwardSecret { alpha, secret, tag })
    }

    /// Attempts to remove the layer of encryption in this packet by using the given `node_keypair`.
    /// This will transform this packet into the [`ForwardedMetaPacket`].
    pub fn into_forwarded<'a, K, F>(
        self,
        node_keypair: &'a S::P,
        key_mapper: &K,
        reply_openers: F,
    ) -> Result<ForwardedMetaPacket<S, H, P>, SphinxError>
    where
        K: ProtocolKeyIdMapper<S, H>,
        F: FnMut(&H::PacketReceiverData) -> Option<ReplyOpener>,
        &'a Alpha<<S::G as GroupElement<S::E>>::AlphaLen>: From<&'a <S::P as Keypair>::Public>,
    {
        let state = self.forward_secret(node_keypair)?;
        self.into_forwarded_with_secret(state, key_mapper, reply_openers, || {})
    }

    /// As [`MetaPacket::into_forwarded`], but for a caller that has already derived the shared secret with
    /// [`MetaPacket::forward_secret`].
    /// `state` is what [`MetaPacket::forward_secret`] returned, so the tag is the one belonging to this secret.
    ///
    /// `on_authenticated` runs once the header MAC has verified, i.e. once the sender has proven knowledge of the
    /// shared secret, and before anything on this hop's side is consumed. A caller that records the tag can use it
    /// to distinguish "this packet was well-formed and then failed on our side" from "this packet never
    /// authenticated".
    pub fn into_forwarded_with_secret<K, F, A>(
        mut self,
        state: ForwardSecret<S>,
        key_mapper: &K,
        mut reply_openers: F,
        on_authenticated: A,
    ) -> Result<ForwardedMetaPacket<S, H, P>, SphinxError>
    where
        K: ProtocolKeyIdMapper<S, H>,
        F: FnMut(&H::PacketReceiverData) -> Option<ReplyOpener>,
        A: FnOnce(),
    {
        let (alpha, secret, packet_tag) = state.into_parts();
        // Forward the packet header
        let fwd_header = forward_header::<H>(&secret, self.routing_info_mut())?;

        // Blind only when forwarding, and *before* `on_authenticated`: that callback commits the tag
        // to the caller's replay filter, so finalizing after it would let a packet then rejected for
        // a local reason still occupy a slot.
        let alpha = match &fwd_header {
            ForwardedHeader::Relayed { .. } => Some(alpha.finalize()?),
            ForwardedHeader::Final { .. } => None,
        };
        on_authenticated();

        // Perform initial decryption over the payload
        let decrypted = self.payload_mut();
        let prp = S::new_prp_init(&secret)?.into_init::<S::PRP>();
        prp.inverse(<&mut crypto_traits::Block<S::PRP>>::try_from(&mut *decrypted).expect("block size mismatch"));

        Ok(match fwd_header {
            ForwardedHeader::Relayed {
                next_header,
                path_pos,
                next_node,
                additional_info,
            } => {
                // The payload is already decrypted in place; write back the blinded alpha and the next header.
                self.alpha_mut()
                    .copy_from_slice(&alpha.expect("the relaying branch finalized the alpha above"));
                self.routing_info_mut().copy_from_slice(next_header.as_ref());

                ForwardedMetaPacket::Relayed {
                    packet: self,
                    packet_tag,
                    derived_secret: secret,
                    next_node: key_mapper.map_id_to_public(&next_node).ok_or_else(|| {
                        SphinxError::PacketDecodingError(format!(
                            "couldn't map id to public key: {}",
                            next_node.to_hex()
                        ))
                    })?,
                    path_pos,
                    additional_info,
                }
            }
            ForwardedHeader::Final {
                receiver_data,
                is_reply,
                no_ack,
            } => {
                // If the received packet contains a reply message for a pseudonym,
                // we must perform additional steps to decrypt it
                if is_reply {
                    let local_surb = reply_openers(&receiver_data)
                        .ok_or_else(|| SphinxError::MissingReplyOpener(receiver_data.to_hex()))?;

                    // Encrypt the packet payload using the derived shared secrets
                    // to reverse the decryption done by individual hops
                    for secret in local_surb.shared_secrets.into_iter().rev() {
                        let prp = S::new_prp_init(&secret)?.into_init::<S::PRP>();
                        prp.forward(
                            <&mut crypto_traits::Block<S::PRP>>::try_from(&mut *decrypted)
                                .expect("block size mismatch"),
                        );
                    }

                    // Invert the initial encryption using the sender key
                    let prp =
                        S::new_reply_prp_init(&local_surb.sender_key, receiver_data.as_ref())?.into_init::<S::PRP>();
                    prp.inverse(
                        <&mut crypto_traits::Block<S::PRP>>::try_from(&mut *decrypted).expect("block size mismatch"),
                    );
                }

                // Any modification of the LIONESS ciphertext randomizes the zero prefix.
                if decrypted[..PaddedPayload::<P>::ZERO_PREFIX_LEN].iter().any(|b| *b != 0) {
                    return Err(SphinxError::PayloadIntegrityError);
                }

                // The decrypted payload is a view into the packet buffer.
                let mut payload = Bytes::from(self.packet);
                payload.advance(<S::G as GroupElement<S::E>>::AlphaLen::USIZE + RoutingInfo::<H>::SIZE);

                ForwardedMetaPacket::Final {
                    packet_tag,
                    derived_secret: secret,
                    plain_text: PaddedPayload::from_padded_bytes(payload)?,
                    receiver_data,
                    no_ack,
                }
            }
        })
    }
}

impl<S: SphinxSuite, H: SphinxHeaderSpec, const P: usize> AsRef<[u8]> for MetaPacket<S, H, P> {
    fn as_ref(&self) -> &[u8] {
        &self.packet
    }
}

impl<S: SphinxSuite, H: SphinxHeaderSpec, const P: usize> TryFrom<&[u8]> for MetaPacket<S, H, P> {
    type Error = GeneralError;

    fn try_from(value: &[u8]) -> Result<Self, Self::Error> {
        if value.len() == Self::SIZE {
            Ok(Self {
                packet: value.to_vec(),
                _d: PhantomData,
            })
        } else {
            Err(GeneralError::ParseError("MetaPacket".into()))
        }
    }
}

/// Takes ownership of the buffer without copying it, keeping any spare capacity.
impl<S: SphinxSuite, H: SphinxHeaderSpec, const P: usize> TryFrom<Vec<u8>> for MetaPacket<S, H, P> {
    type Error = GeneralError;

    fn try_from(value: Vec<u8>) -> Result<Self, Self::Error> {
        if value.len() == Self::SIZE {
            Ok(Self {
                packet: value,
                _d: PhantomData,
            })
        } else {
            Err(GeneralError::ParseError("MetaPacket".into()))
        }
    }
}

impl<S: SphinxSuite, H: SphinxHeaderSpec, const P: usize> BytesRepresentable for MetaPacket<S, H, P> {
    const SIZE: usize =
        <S::G as GroupElement<S::E>>::AlphaLen::USIZE + RoutingInfo::<H>::SIZE + PaddedPayload::<P>::SIZE;
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{hash::Hash, num::NonZeroUsize};

    use anyhow::anyhow;
    use bimap::BiHashMap;
    use hopr_types::{
        crypto::keypairs::{Keypair, OffchainKeypair},
        crypto_random::Randomizable,
    };
    use parameterized::parameterized;

    use super::{
        super::{prelude::DefaultSphinxPacketSize, surb::create_surb, tests::WrappedBytes},
        *,
    };
    use crate::Ed25519Suite;

    #[derive(Debug, Clone, Copy)]
    #[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
    struct TestHeader<S: SphinxSuite>(PhantomData<S>);

    impl<S: SphinxSuite> SphinxHeaderSpec for TestHeader<S> {
        type KeyId = KeyIdent<4>;
        type PRG = hopr_types::crypto::primitives::ChaCha20;
        type PacketReceiverData = SimplePseudonym;
        type Pseudonym = SimplePseudonym;
        type RelayerData = WrappedBytes<53>;
        type SurbReceiverData = WrappedBytes<54>;
        type UH = hopr_types::crypto::primitives::Poly1305;

        const MAX_HOPS: NonZeroUsize = NonZeroUsize::new(4).unwrap();
    }

    const PAYLOAD_SIZE: usize = DefaultSphinxPacketSize::USIZE - 1;

    #[test]
    fn test_padding() -> anyhow::Result<()> {
        let data = b"some testing forward message";
        let padded = PaddedPayload::<PAYLOAD_SIZE>::new(data)?;

        let mut expected = vec![0u8; PAYLOAD_SIZE - data.len()];
        expected.push(PaddedPayload::<PAYLOAD_SIZE>::PADDING_TAG);
        expected.extend_from_slice(data);
        assert_eq!(expected.len(), padded.len());
        assert_eq!(&expected, padded.as_ref());

        let padded_from_vec = PaddedPayload::<PAYLOAD_SIZE>::new_from_vec(data.to_vec())?;
        assert_eq!(padded, padded_from_vec);

        let unpadded = padded.into_unpadded()?;
        assert!(!unpadded.is_empty());
        assert_eq!(data, unpadded.as_ref());

        Ok(())
    }

    #[test]
    fn test_padding_zero_length() -> anyhow::Result<()> {
        type Padded = PaddedPayload<{ 9 + PaddedPayload::<0>::ZERO_PREFIX_LEN }>;

        let padded = Padded::new(&[])?;
        assert_eq!(padded.len(), Padded::SIZE);
        assert_eq!(padded.as_ref()[Padded::SIZE - 1], Padded::PADDING_TAG);
        assert_eq!(&padded.as_ref()[..Padded::SIZE - 1], &[0u8; Padded::SIZE - 1]);

        Ok(())
    }

    #[test]
    fn test_padding_full_length() -> anyhow::Result<()> {
        type Padded = PaddedPayload<{ 9 + PaddedPayload::<0>::ZERO_PREFIX_LEN }>;

        let data = [1u8; Padded::MAX_DATA_LEN];
        let padded = Padded::new(&data)?;
        assert_eq!(padded.len(), Padded::SIZE);
        assert_eq!(
            &padded.as_ref()[..Padded::ZERO_PREFIX_LEN],
            &[0u8; Padded::ZERO_PREFIX_LEN]
        );
        assert_eq!(padded.as_ref()[Padded::ZERO_PREFIX_LEN], Padded::PADDING_TAG);
        assert_eq!(padded.as_ref()[Padded::ZERO_PREFIX_LEN + 1..], data);

        Ok(())
    }

    #[test]
    fn padding_of_max_data_len_keeps_the_zero_prefix() -> anyhow::Result<()> {
        type Padded = PaddedPayload<PAYLOAD_SIZE>;

        let data = vec![0x42u8; Padded::MAX_DATA_LEN];
        let mut expected = vec![0u8; Padded::ZERO_PREFIX_LEN];
        expected.push(Padded::PADDING_TAG);
        expected.extend_from_slice(&data);

        assert_eq!(expected, Padded::new(&data)?.as_ref());
        assert_eq!(expected, Padded::new_from_vec(data)?.as_ref());

        Ok(())
    }

    #[test]
    fn padding_rejects_data_longer_than_max_data_len() {
        type Padded = PaddedPayload<PAYLOAD_SIZE>;

        let data = vec![0x42u8; Padded::MAX_DATA_LEN + 1];
        assert!(matches!(Padded::new(&data), Err(SphinxError::PaddingError)));
        assert!(matches!(Padded::new_from_vec(data), Err(SphinxError::PaddingError)));
    }

    #[cfg(feature = "serde")]
    fn generic_test_partial_packet_serialization<S>(keypairs: Vec<S::P>) -> anyhow::Result<()>
    where
        S: SphinxSuite + PartialEq,
        <S::P as Keypair>::Public: Eq + Hash,
        for<'a> &'a Alpha<<<S as SphinxSuite>::G as GroupElement<<S as SphinxSuite>::E>>::AlphaLen>:
            From<&'a <<S as SphinxSuite>::P as Keypair>::Public>,
    {
        let pubkeys = keypairs.iter().map(|kp| kp.public().clone()).collect::<Vec<_>>();
        let mapper = SimpleBiMapper::<S, TestHeader<S>>(
            keypairs
                .iter()
                .enumerate()
                .map(|(i, k)| (KeyIdent::from(i as u32), k.public().clone()))
                .collect::<BiHashMap<_, _>>(),
        );

        let shared_keys = S::new_shared_keys(&pubkeys)?;
        let por_strings = vec![WrappedBytes::<53>::default(); shared_keys.secrets.len() - 1];
        let pseudonym = SimplePseudonym::random();

        let packet_1 = PartialPacket::<S, TestHeader<S>>::new(
            MetaPacketRouting::ForwardPath {
                shared_keys,
                forward_path: &pubkeys,
                additional_data_relayer: &por_strings,
                receiver_data: &pseudonym,
                no_ack: false,
            },
            &mapper,
        )?;

        let encoded_1 = postcard::to_allocvec(&packet_1)?;
        let packet_2: PartialPacket<S, TestHeader<S>> = postcard::from_bytes(&encoded_1)?;

        assert_eq!(packet_1, packet_2);
        Ok(())
    }

    fn generic_test_meta_packet<S>(keypairs: Vec<S::P>) -> anyhow::Result<()>
    where
        S: SphinxSuite,
        <S::P as Keypair>::Public: Eq + Hash,
        for<'a> &'a Alpha<<S::G as GroupElement<S::E>>::AlphaLen>: From<&'a <S::P as Keypair>::Public>,
    {
        let pubkeys = keypairs.iter().map(|kp| kp.public().clone()).collect::<Vec<_>>();
        let mapper = SimpleBiMapper::<S, TestHeader<S>>(
            keypairs
                .iter()
                .enumerate()
                .map(|(i, k)| (KeyIdent::from(i as u32), k.public().clone()))
                .collect::<BiHashMap<_, _>>(),
        );

        let shared_keys = S::new_shared_keys(&pubkeys)?;
        let por_strings = vec![WrappedBytes::<53>::default(); shared_keys.secrets.len() - 1];
        let pseudonym = SimplePseudonym::random();

        assert_eq!(shared_keys.secrets.len() - 1, por_strings.len());

        let msg = b"some random test message";

        let mut mp = MetaPacket::<S, TestHeader<S>, PAYLOAD_SIZE>::new(
            PaddedPayload::new(msg)?,
            MetaPacketRouting::ForwardPath {
                shared_keys,
                forward_path: &pubkeys,
                additional_data_relayer: &por_strings,
                receiver_data: &pseudonym,
                no_ack: false,
            },
            &mapper,
        )?;

        assert!(mp.as_ref().len() < 3600, "metapacket too long {}", mp.as_ref().len());

        let mut received_plaintext = Bytes::new();
        for (i, pair) in keypairs.iter().enumerate() {
            let fwd = mp
                .clone()
                .into_forwarded(pair, &mapper, |_| None)
                .unwrap_or_else(|_| panic!("failed to unwrap at {i}"));

            match fwd {
                ForwardedMetaPacket::Relayed { packet, .. } => {
                    assert!(i < keypairs.len() - 1);
                    mp = packet;
                }
                ForwardedMetaPacket::Final { plain_text, .. } => {
                    assert_eq!(keypairs.len() - 1, i);
                    received_plaintext = plain_text.into_unpadded()?;
                }
            }
        }

        assert_eq!(msg, received_plaintext.as_ref());

        Ok(())
    }

    fn generic_meta_packet_reply_test<S>(keypairs: Vec<S::P>) -> anyhow::Result<()>
    where
        S: SphinxSuite,
        <S::P as Keypair>::Public: Eq + Hash,
        for<'a> &'a Alpha<<<S as SphinxSuite>::G as GroupElement<<S as SphinxSuite>::E>>::AlphaLen>:
            From<&'a <<S as SphinxSuite>::P as Keypair>::Public>,
    {
        let pubkeys = keypairs.iter().map(|kp| kp.public().clone()).collect::<Vec<_>>();
        let mapper = SimpleBiMapper::<S, TestHeader<S>>(
            keypairs
                .iter()
                .enumerate()
                .map(|(i, k)| (KeyIdent::from(i as u32), k.public().clone()))
                .collect::<BiHashMap<_, _>>(),
        );

        let shared_keys = S::new_shared_keys(&pubkeys)?;
        let por_strings = vec![WrappedBytes::default(); shared_keys.secrets.len() - 1];
        let por_values = WrappedBytes::default();
        let pseudonym = SimplePseudonym::random();

        let ids = mapper
            .map_keys_to_ids(&pubkeys)
            .into_iter()
            .map(|v| v.ok_or_else(|| anyhow!("failed to map keys to ids")))
            .collect::<anyhow::Result<Vec<KeyIdent>>>()?;

        let (surb, opener) = create_surb::<S, TestHeader<S>>(shared_keys, &ids, &por_strings, pseudonym, por_values)?;

        let msg = b"some random reply test message";

        let mut mp = MetaPacket::<S, TestHeader<S>, PAYLOAD_SIZE>::new(
            PaddedPayload::new(msg)?,
            MetaPacketRouting::Surb(surb, &pseudonym),
            &mapper,
        )?;

        let surb_retriever = |p: &SimplePseudonym| {
            assert_eq!(pseudonym, *p);
            Some(opener.clone())
        };

        let mut received_plaintext = Bytes::new();
        for (i, pair) in keypairs.iter().enumerate() {
            let fwd = mp
                .clone()
                .into_forwarded(pair, &mapper, surb_retriever)
                .unwrap_or_else(|_| panic!("failed to unwrap at {i}"));

            match fwd {
                ForwardedMetaPacket::Relayed { packet, .. } => {
                    assert!(i < keypairs.len() - 1);
                    mp = packet;
                }
                ForwardedMetaPacket::Final { plain_text, .. } => {
                    assert_eq!(keypairs.len() - 1, i);
                    received_plaintext = plain_text.into_unpadded()?;
                }
            }
        }

        assert_eq!(msg, received_plaintext.as_ref());

        Ok(())
    }

    /// How a payload is damaged before it enters the first hop.
    enum Damage {
        None,
        FlippedByte,
    }

    /// Sends `payload` along `keypairs`, expecting every relay to forward it, and returns the error of the final hop.
    fn final_hop_error<S>(
        keypairs: Vec<S::P>,
        reply: bool,
        payload: PaddedPayload<PAYLOAD_SIZE>,
        damage: Damage,
    ) -> anyhow::Result<SphinxError>
    where
        S: SphinxSuite,
        <S::P as Keypair>::Public: Eq + Hash,
        for<'a> &'a Alpha<<S::G as GroupElement<S::E>>::AlphaLen>: From<&'a <S::P as Keypair>::Public>,
    {
        let pubkeys = keypairs.iter().map(|kp| kp.public().clone()).collect::<Vec<_>>();
        let mapper = SimpleBiMapper::<S, TestHeader<S>>(
            keypairs
                .iter()
                .enumerate()
                .map(|(i, k)| (KeyIdent::from(i as u32), k.public().clone()))
                .collect::<BiHashMap<_, _>>(),
        );

        let shared_keys = S::new_shared_keys(&pubkeys)?;
        let por_strings = vec![WrappedBytes::<53>::default(); shared_keys.secrets.len() - 1];
        let pseudonym = SimplePseudonym::random();

        let (mut mp, opener) = if reply {
            let ids = mapper
                .map_keys_to_ids(&pubkeys)
                .into_iter()
                .map(|v| v.ok_or_else(|| anyhow!("failed to map keys to ids")))
                .collect::<anyhow::Result<Vec<KeyIdent>>>()?;
            let (surb, opener) =
                create_surb::<S, TestHeader<S>>(shared_keys, &ids, &por_strings, pseudonym, WrappedBytes::default())?;
            let mp = MetaPacket::<S, TestHeader<S>, PAYLOAD_SIZE>::new(
                payload,
                MetaPacketRouting::Surb(surb, &pseudonym),
                &mapper,
            )?;
            (mp, Some(opener))
        } else {
            let mp = MetaPacket::<S, TestHeader<S>, PAYLOAD_SIZE>::new(
                payload,
                MetaPacketRouting::ForwardPath {
                    shared_keys,
                    forward_path: &pubkeys,
                    additional_data_relayer: &por_strings,
                    receiver_data: &pseudonym,
                    no_ack: false,
                },
                &mapper,
            )?;
            (mp, None)
        };

        if matches!(damage, Damage::FlippedByte) {
            mp.payload_mut()[PAYLOAD_SIZE / 2] ^= 0x01;
        }

        let last = keypairs.len() - 1;
        for (i, pair) in keypairs.iter().enumerate() {
            let fwd = mp.clone().into_forwarded(pair, &mapper, |_| opener.clone());
            if i < last {
                match fwd.map_err(|e| anyhow!("relay {i} must forward the packet: {e}"))? {
                    ForwardedMetaPacket::Relayed { packet, .. } => mp = packet,
                    ForwardedMetaPacket::Final { .. } => anyhow::bail!("relay {i} must not be the final hop"),
                }
            } else {
                return match fwd {
                    Ok(_) => Err(anyhow!("the final hop must reject the payload")),
                    Err(e) => Ok(e),
                };
            }
        }

        anyhow::bail!("the path must not be empty")
    }

    fn generic_payload_integrity_test<S>(keypairs: impl Fn() -> Vec<S::P>) -> anyhow::Result<()>
    where
        S: SphinxSuite,
        <S::P as Keypair>::Public: Eq + Hash,
        for<'a> &'a Alpha<<S::G as GroupElement<S::E>>::AlphaLen>: From<&'a <S::P as Keypair>::Public>,
    {
        for reply in [false, true] {
            let payload = PaddedPayload::new(b"some random test message")?;
            let error = final_hop_error::<S>(keypairs(), reply, payload, Damage::FlippedByte)?;
            assert!(matches!(error, SphinxError::PayloadIntegrityError), "{error}");

            // An old-style payload has no room for the zero prefix
            let mut old_style = vec![0x42u8; PAYLOAD_SIZE + 1];
            old_style[0] = PaddedPayload::<PAYLOAD_SIZE>::PADDING_TAG;
            let payload = PaddedPayload::from_padded_bytes(Bytes::from(old_style))?;
            let error = final_hop_error::<S>(keypairs(), reply, payload, Damage::None)?;
            assert!(matches!(error, SphinxError::PayloadIntegrityError), "{error}");
        }

        Ok(())
    }

    #[cfg(feature = "ed25519")]
    #[parameterized(amount = { 4, 3, 2, 1 })]
    fn ed25519_final_hop_should_reject_payloads_without_the_zero_prefix(amount: usize) -> anyhow::Result<()> {
        generic_payload_integrity_test::<crate::sphinx::ec_groups::Ed25519Suite>(|| {
            (0..amount).map(|_| OffchainKeypair::random()).collect()
        })
    }

    #[cfg(feature = "x25519")]
    #[parameterized(amount = { 4, 3, 2, 1 })]
    fn x25519_final_hop_should_reject_payloads_without_the_zero_prefix(amount: usize) -> anyhow::Result<()> {
        generic_payload_integrity_test::<crate::sphinx::ec_groups::X25519Suite>(|| {
            (0..amount).map(|_| OffchainKeypair::random()).collect()
        })
    }

    #[cfg(feature = "secp256k1")]
    #[parameterized(amount = { 4, 3, 2, 1 })]
    fn secp256k1_final_hop_should_reject_payloads_without_the_zero_prefix(amount: usize) -> anyhow::Result<()> {
        generic_payload_integrity_test::<crate::sphinx::ec_groups::Secp256k1Suite>(|| {
            (0..amount)
                .map(|_| hopr_types::crypto::keypairs::ChainKeypair::random())
                .collect()
        })
    }

    #[cfg(feature = "x25519")]
    #[parameterized(amount = { 4, 3, 2, 1 })]
    fn test_x25519_meta_packet(amount: usize) -> anyhow::Result<()> {
        generic_test_meta_packet::<crate::sphinx::ec_groups::X25519Suite>(
            (0..amount).map(|_| OffchainKeypair::random()).collect(),
        )
    }

    #[cfg(feature = "x25519")]
    #[parameterized(amount = { 4, 3, 2, 1 })]
    fn test_x25519_reply_meta_packet(amount: usize) -> anyhow::Result<()> {
        generic_meta_packet_reply_test::<crate::sphinx::ec_groups::X25519Suite>(
            (0..amount).map(|_| OffchainKeypair::random()).collect(),
        )
    }

    #[cfg(all(feature = "x25519", feature = "serde"))]
    #[parameterized(amount = { 4, 3, 2, 1 })]
    fn test_x25519_partial_packet_serialize(amount: usize) -> anyhow::Result<()> {
        generic_test_partial_packet_serialization::<crate::sphinx::ec_groups::X25519Suite>(
            (0..amount).map(|_| OffchainKeypair::random()).collect(),
        )
    }

    #[cfg(feature = "ed25519")]
    #[parameterized(amount = { 4, 3, 2, 1 })]
    fn test_ed25519_meta_packet(amount: usize) -> anyhow::Result<()> {
        generic_test_meta_packet::<crate::sphinx::ec_groups::Ed25519Suite>(
            (0..amount).map(|_| OffchainKeypair::random()).collect(),
        )
    }

    #[cfg(feature = "ed25519")]
    #[parameterized(amount = { 4, 3, 2, 1 })]
    fn test_ed25519_reply_meta_packet(amount: usize) -> anyhow::Result<()> {
        generic_meta_packet_reply_test::<crate::sphinx::ec_groups::Ed25519Suite>(
            (0..amount).map(|_| OffchainKeypair::random()).collect(),
        )
    }

    #[cfg(all(feature = "ed25519", feature = "serde"))]
    #[parameterized(amount = { 4, 3, 2, 1 })]
    fn test_ed25519_partial_packet_serialize(amount: usize) -> anyhow::Result<()> {
        generic_test_partial_packet_serialization::<crate::sphinx::ec_groups::Ed25519Suite>(
            (0..amount).map(|_| OffchainKeypair::random()).collect(),
        )
    }

    #[cfg(feature = "secp256k1")]
    #[parameterized(amount = { 4, 3, 2, 1 })]
    fn test_secp256k1_meta_packet(amount: usize) -> anyhow::Result<()> {
        generic_test_meta_packet::<crate::sphinx::ec_groups::Secp256k1Suite>(
            (0..amount)
                .map(|_| hopr_types::crypto::keypairs::ChainKeypair::random())
                .collect(),
        )
    }

    #[cfg(feature = "secp256k1")]
    #[parameterized(amount = { 4, 3, 2, 1 })]
    fn test_secp256k1_reply_meta_packet(amount: usize) -> anyhow::Result<()> {
        generic_meta_packet_reply_test::<crate::sphinx::ec_groups::Secp256k1Suite>(
            (0..amount)
                .map(|_| hopr_types::crypto::keypairs::ChainKeypair::random())
                .collect(),
        )
    }

    #[cfg(all(feature = "secp256k1", feature = "serde"))]
    #[parameterized(amount = { 4, 3, 2, 1 })]
    fn test_secp256k1_partial_packet_serialize(amount: usize) -> anyhow::Result<()> {
        generic_test_partial_packet_serialization::<crate::sphinx::ec_groups::Secp256k1Suite>(
            (0..amount)
                .map(|_| hopr_types::crypto::keypairs::ChainKeypair::random())
                .collect(),
        )
    }

    /// A relay whose finalization fails must not have reported authentication, or the tag would
    /// occupy a replay-filter slot.
    #[test]
    fn a_failed_relay_finalization_must_not_report_authentication() -> anyhow::Result<()> {
        let keypairs: Vec<hopr_types::crypto::keypairs::OffchainKeypair> = (0..3)
            .map(|_| hopr_types::crypto::keypairs::OffchainKeypair::random())
            .collect();
        let pubkeys = keypairs.iter().map(|kp| *kp.public()).collect::<Vec<_>>();
        let mapper = SimpleBiMapper::<crate::sphinx::ec_groups::Ed25519Suite, TestHeader<Ed25519Suite>>(
            keypairs
                .iter()
                .enumerate()
                .map(|(i, k)| (KeyIdent::from(i as u32), *k.public()))
                .collect::<BiHashMap<_, _>>(),
        );

        let shared_keys = Ed25519Suite::new_shared_keys(&pubkeys)?;
        let por_strings = vec![WrappedBytes::<53>::default(); shared_keys.secrets.len() - 1];
        let pseudonym = SimplePseudonym::random();

        let mp = MetaPacket::<Ed25519Suite, TestHeader<Ed25519Suite>, PAYLOAD_SIZE>::new(
            PaddedPayload::new(b"relay finalization")?,
            MetaPacketRouting::ForwardPath {
                shared_keys,
                forward_path: &pubkeys,
                additional_data_relayer: &por_strings,
                receiver_data: &pseudonym,
                no_ack: false,
            },
            &mapper,
        )?;

        // Real secret and tag, so the MAC verifies and the relay branch is reached; only the alpha is
        // replaced, with an identity point that `finalize` rejects.
        let mut identity_alpha = Alpha::<hopr_types::primitive::typenum::U32>::default();
        identity_alpha[0] = 1; // compressed Edwards identity: y = 1, sign bit 0
        let identity_point =
            <hopr_types::crypto::primitives::Curve25519Point as GroupElement<Curve25519Scalar>>::from_alpha(
                identity_alpha,
            )
            .expect("the Edwards identity must decode");
        let state = mp
            .forward_secret(&keypairs[0])?
            .with_alpha_for_test(DeferredAlpha::for_test(identity_point, SharedSecret::default()));

        let mut authenticated = 0;
        let result = mp.into_forwarded_with_secret(state, &mapper, |_| None, || authenticated += 1);

        assert!(
            result.is_err(),
            "an identity deferred alpha must fail relay finalization"
        );
        assert_eq!(
            0, authenticated,
            "authentication must not be reported when relay finalization fails"
        );
        Ok(())
    }
}
