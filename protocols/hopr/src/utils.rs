use std::sync::Arc;

use hex_literal::hex;
use hopr_api::types::{crypto::prelude::*, internal::prelude::*, primitive::prelude::*};
use hopr_chain_connector::{
    HoprBlockchainSafeConnector, create_trustful_hopr_blokli_connector,
    testing::{BlokliTestClient, BlokliTestStateBuilder, StaticState},
};
use hopr_crypto_packet::HoprPixSpec;
use hopr_protocol_pix::{SsaGeneratorConfig, SsaReconstructor, SsaReconstructorConfig, SsaShareGenerator};

use crate::MemorySurbStore;

lazy_static::lazy_static! {
    pub static ref PEERS: [(ChainKeypair, OffchainKeypair); 5] = [
        (hex!("a7c486ceccf5ab53bd428888ab1543dc2667abd2d5e80aae918da8d4b503a426"), hex!("5eb212d4d6aa5948c4f71574d45dad43afef6d330edb873fca69d0e1b197e906")),
        (hex!("9a82976f7182c05126313bead5617c623b93d11f9f9691c87b1a26f869d569ed"), hex!("e995db483ada5174666c46bafbf3628005aca449c94ebdc0c9239c3f65d61ae0")),
        (hex!("ca4bdfd54a8467b5283a0216288fdca7091122479ccf3cfb147dfa59d13f3486"), hex!("9dec751c00f49e50fceff7114823f726a0425a68a8dc6af0e4287badfea8f4a4")),
        (hex!("e306ebfb0d01d0da0952c9a567d758093a80622c6cb55052bf5f1a6ebd8d7b5c"), hex!("9a82976f7182c05126313bead5617c623b93d11f9f9691c87b1a26f869d569ed")),
        (hex!("492057cf93e99b31d2a85bc5e98a9c3aa0021feec52c227cc8170e8f7d047775"), hex!("e0bf93e9c916104da00b1850adc4608bd7e9087bbd3f805451f4556aa6b3fd6e")),
    ].map(|(p1,p2)| (ChainKeypair::from_secret(&p1).expect("lazy static keypair should be valid"), OffchainKeypair::from_secret(&p2).expect("lazy static keypair should be valid")));
}

#[derive(Clone)]
pub struct Node {
    pub chain_key: ChainKeypair,
    pub offchain_key: OffchainKeypair,
    pub chain_api: Arc<HoprBlockchainSafeConnector<BlokliTestClient<StaticState>>>,
    pub surb_store: Arc<MemorySurbStore>,
    pub ssa_gen: Arc<SsaShareGenerator<HoprPixSpec>>,
    pub ssa_rcn: Arc<SsaReconstructor<HoprPixSpec>>,
}

pub fn create_blokli_client() -> anyhow::Result<BlokliTestClient<StaticState>> {
    create_blokli_client_without_channel(None)
}

/// Same as [`create_blokli_client`], but without the channel `PEERS[source] -> PEERS[destination]`.
pub fn create_blokli_client_without_channel(
    missing: Option<(usize, usize)>,
) -> anyhow::Result<BlokliTestClient<StaticState>> {
    build_blokli_client(missing, None, None)
}

#[cfg(test)]
#[allow(dead_code)]
pub fn create_blokli_client_with_ticket_values(
    ticket_price: HoprBalance,
    minimum_win_prob: WinningProbability,
) -> anyhow::Result<BlokliTestClient<StaticState>> {
    build_blokli_client(None, Some(ticket_price), Some(minimum_win_prob))
}

fn build_blokli_client(
    missing: Option<(usize, usize)>,
    ticket_price: Option<HoprBalance>,
    minimum_win_prob: Option<WinningProbability>,
) -> anyhow::Result<BlokliTestClient<StaticState>> {
    let keep = |source: usize, destination: usize| missing != Some((source, destination));
    let mut builder = BlokliTestStateBuilder::default()
        .with_accounts(PEERS.iter().enumerate().map(|(i, (chain_key, offchain_key))| {
            (
                AccountEntry {
                    public_key: *offchain_key.public(),
                    chain_addr: chain_key.public().to_address(),
                    entry_type: AccountType::NotAnnounced,
                    safe_address: Some([(i + 10) as u8; 20].into()),
                    key_id: ((i + 1) as u32).into(),
                },
                HoprBalance::new_base(100),
                XDaiBalance::new_base(1),
            )
        }))
        .with_channels(
            PEERS
                .iter()
                .enumerate()
                .filter(|(i, _)| keep(*i, (i + 1) % PEERS.len()))
                .map(|(i, (chain_key, _))| {
                    ChannelEntry::builder()
                        .source(chain_key)
                        .destination(&PEERS[(i + 1) % PEERS.len()].0)
                        .balance(HoprBalance::new_base(100))
                        .ticket_index(0)
                        .status(ChannelStatus::Open)
                        .epoch(1)
                        .build()
                        .unwrap()
                })
                .chain(
                    PEERS
                        .iter()
                        .enumerate()
                        .rev()
                        .filter(|(i, _)| keep(*i, if *i > 0 { *i - 1 } else { PEERS.len() - 1 }))
                        .map(|(i, (chain_key, _))| {
                            ChannelEntry::builder()
                                .source(chain_key)
                                .destination(&PEERS[if i > 0 { i - 1 } else { PEERS.len() - 1 }].0)
                                .balance(HoprBalance::new_base(100))
                                .ticket_index(0)
                                .status(ChannelStatus::Open)
                                .epoch(1)
                                .build()
                                .unwrap()
                        }),
                ),
        );
    if let Some(ticket_price) = ticket_price {
        builder = builder.with_ticket_price(ticket_price);
    }
    if let Some(minimum_win_prob) = minimum_win_prob {
        builder = builder.with_minimum_win_prob(minimum_win_prob);
    }
    Ok(builder.build_static_client())
}

pub async fn create_node(index: usize, blokli_client: &BlokliTestClient<StaticState>) -> anyhow::Result<Node> {
    if index >= PEERS.len() {
        return Err(anyhow::anyhow!("invalid index"));
    }

    let mut chain_api = create_trustful_hopr_blokli_connector(
        &PEERS[index].0,
        Default::default(),
        blokli_client.clone(),
        [10u8; 20].into(),
    )
    .await?;
    chain_api.connect().await?;

    Ok(Node {
        chain_key: PEERS[index].0.clone(),
        offchain_key: PEERS[index].1.clone(),
        chain_api: Arc::new(chain_api),
        surb_store: Arc::new(Default::default()),
        ssa_gen: Arc::new(SsaShareGenerator::new(SsaGeneratorConfig {
            polynomials_per_ssa: 10,
            threshold: 10,
            surplus_shares: 3,
        })),
        ssa_rcn: Arc::new(SsaReconstructor::new(SsaReconstructorConfig {
            early_recovery_threshold: 1.0,
            ..Default::default()
        })),
    })
}
