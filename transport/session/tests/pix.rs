//! Integration tests for `SessionManager` PIX protocol support.

use std::{sync::Arc, time::Duration};

use anyhow::{Context as _, Result};
use futures::{AsyncWriteExt, StreamExt, pin_mut};
use hopr_api::{
    node::PixAddressId,
    types::{
        crypto::{keypairs::ChainKeypair, prelude::Keypair},
        crypto_random::Randomizable,
        internal::{
            prelude::HoprPseudonym,
            routing::{RoutingOptions, SurbMatcher},
        },
        primitive::prelude::Address,
    },
};
use hopr_crypto_packet::HoprPixSpec;
use hopr_protocol_app::v1::ApplicationData;
use hopr_protocol_pix::{
    SsaGeneratorConfig, SsaId, SsaIndex, SsaReconstructor, SsaReconstructorConfig, SsaShareGenerator,
};
use hopr_protocol_start::StartProtocolDiscriminants;
use hopr_transport_session::{
    ApplicationDataIn, Capability, DestinationRouting, HoprSessionInPixEvent, HoprSessionOutPixEvent,
    HoprStartProtocol, IncomingSessionPixConfig, MockMsgSender, PixParams, PixToolbox, SessionClientConfig,
    SessionManager, SessionManagerConfig, SessionTarget, SupervisorConfig, SurbBalancerConfig,
    testing::{answering_deposit_pool, answering_deposit_pool_after, mock_packet_planning, msg_type},
};
use hopr_utils::network_types::prelude::SealedHost;
use test_log::test;
use tokio::time as tokio_time;

/// What one SSA cycle at these dimensions costs, mirroring the Exit's own accounting:
/// `polys × (threshold + surplus) × PIX_QUOTA_BYTES_PER_SHARE`.
///
/// Derived per test rather than pinned to a round number, because `quota_range` has to satisfy two
/// bounds at once and a literal only ever satisfies one on purpose: wide enough to accept what the
/// Entry offers, and narrow enough that `SessionManager::start`'s cross-field check can still cover
/// one cycle at its top inside `max_recovery_time`. A range derived from the dimensions the test
/// actually runs is inside both by construction.
fn cycle_quota(params: &PixParams) -> u64 {
    params.polys_per_ssa() as u64
        * params.emitted_shares_per_poly() as u64
        * hopr_transport_session::PIX_QUOTA_BYTES_PER_SHARE
}

/// Verifies the complete session establishment and teardown when both peers use the PIX protocol.
///
/// Unlike the vanilla lifecycle test, Bob is configured to accept Alice's PIX quota and both peers
/// are given a `PixToolbox` so that the SSA (Secret Sharing Agreement) handshake runs as part of
/// session establishment.
///
/// ## Steps
/// 1. Alice's manager has no PIX config (initiator, no quota enforcement). Bob's manager accepts quotas up to exactly
///    what Alice's dimensions cost, via `IncomingSessionPixConfig`.
/// 2. Both managers receive a `PixToolbox` seeded with a `SsaShareGenerator` and `SsaReconstructor`.
/// 3. Alice calls `new_session` with `Capability::UsePIX` and a quota of `(64, 64)`. The mock intercepts the outbound
///    messages in sequence:
///    - `StartSession` → delivered to Bob
///    - `SessionEstablished` → delivered to Alice
///    - `SsaRequest` (from Bob) → delivered to Alice
///    - `SsaCommit` messages (from Alice, one per polynomial group) → each delivered to Bob
///    - terminating segment (from Alice) → delivered to Bob
/// 4. Both sessions are established and `UsePIX | Segmentation | NoRateControl | Resumable | LargeSsaBatches`
///    capabilities are confirmed on both sides. The session manager adds `Resumable` to every PIX Session, and
///    `LargeSsaBatches` because Alice's Entry cap is the default, which accepts one Curvy aggregation proof's worth.
/// 5. Alice receives a `HoprSessionOutPixEvent::ReadyToDeposit` on her PIX event stream, and Bob receives
///    `DepositNeeded`, confirming the SSA handshake produced events on both sides.
/// 6. Alice closes the session; `ping_session` on the closed session returns `NonExistingSession`.
#[test(tokio::test)]
async fn session_manager_should_follow_start_protocol_to_establish_new_session_and_close_it_with_pix() -> Result<()> {
    let alice_pseudonym = HoprPseudonym::random();
    let bob_peer: Address = (&ChainKeypair::random()).into();

    let ssa_gen_config = SsaGeneratorConfig {
        polynomials_per_ssa: 64,
        threshold: 64,
        surplus_shares: 16,
    };

    let alice_mgr = SessionManager::new(Default::default());
    let bob_mgr = SessionManager::new(SessionManagerConfig {
        pix_config: IncomingSessionPixConfig {
            quota_range: 0..=cycle_quota(&PixParams::try_from_config::<HoprPixSpec>(&ssa_gen_config)?),
            ..Default::default()
        },
        ..Default::default()
    });

    // One commitment per polynomial — the constant term — chunked into packet-sized messages.
    // Every message carries the proof of knowledge, so the per-message budget loses its size.
    //
    // Asked of the encoder rather than restated here: `SessionId` is an alias of `HoprPseudonym`
    // (fixed size, so its CBOR length does not depend on which pseudonym), which makes
    // `alice_pseudonym` a faithful stand-in for the session id the encoder will see.
    let expected_ssa_commits = (ssa_gen_config.polynomials_per_ssa as usize)
        .div_ceil(HoprStartProtocol::ssa_commit_chunking(&alice_pseudonym)?.max_constant_terms_per_message);

    let mut sequence = mockall::Sequence::new();
    let mut alice_transport = MockMsgSender::new();
    let mut bob_transport = MockMsgSender::new();

    // Alice sends the StartSession message
    let bob_mgr_clone = Arc::new(bob_mgr.clone());
    let alice_pseudonym_for_alice_start = alice_pseudonym;
    alice_transport
        .expect_send_message()
        .once()
        .in_sequence(&mut sequence)
        .withf(move |peer, data| {
            tracing::trace!("alice sends {}", data.data.application_tag);
            msg_type(data, StartProtocolDiscriminants::StartSession)
                && matches!(peer, DestinationRouting::Forward { destination, .. } if destination.as_ref() == &bob_peer.into())
        })
        .returning(move |_, data| {
            let bob_mgr_clone = bob_mgr_clone.clone();
            Box::pin(async move {
                bob_mgr_clone.dispatch_message(
                    alice_pseudonym_for_alice_start,
                    ApplicationDataIn {
                        data: data.data,
                        packet_info: Default::default(),
                    },
                )?;
                Ok(())
            })
        });

    // Bob sends the SessionEstablished message
    let alice_mgr_session_established = Arc::new(alice_mgr.clone());
    let alice_pseudonym_est = alice_pseudonym; // for .withf()
    let alice_pseudonym_ret_est = alice_pseudonym; // for .returning()
    bob_transport
        .expect_send_message()
        .once()
        .in_sequence(&mut sequence)
        .withf(move |peer, data| {
            tracing::trace!("bob sends {}", data.data.application_tag);
            msg_type(data, StartProtocolDiscriminants::SessionEstablished)
                && matches!(peer, DestinationRouting::Return(SurbMatcher::Pseudonym(p)) if p == &alice_pseudonym_est)
        })
        .returning(move |_, data| {
            let mgr = alice_mgr_session_established.clone();
            Box::pin(async move {
                mgr.dispatch_message(
                    alice_pseudonym_ret_est,
                    ApplicationDataIn {
                        data: data.data,
                        packet_info: Default::default(),
                    },
                )?;
                Ok(())
            })
        });

    // Bob also sends SsaRequest message
    let alice_mgr_ssa_request = Arc::new(alice_mgr.clone());
    let alice_pseudonym_ssa = alice_pseudonym; // for .withf()
    let alice_pseudonym_ret_ssa = alice_pseudonym; // for .returning()
    bob_transport
        .expect_send_message()
        .once()
        .in_sequence(&mut sequence)
        .withf(move |peer, data| {
            tracing::trace!("bob sends {}", data.data.application_tag);
            msg_type(data, StartProtocolDiscriminants::SsaRequest)
                && matches!(peer, DestinationRouting::Return(SurbMatcher::Pseudonym(p)) if p == &alice_pseudonym_ssa)
        })
        .returning(move |_, data| {
            let mgr = alice_mgr_ssa_request.clone();
            Box::pin(async move {
                mgr.dispatch_message(
                    alice_pseudonym_ret_ssa,
                    ApplicationDataIn {
                        data: data.data,
                        packet_info: Default::default(),
                    },
                )?;
                Ok(())
            })
        });

    // Alice sends the SsaCommit message
    let bob_mgr_ssa_commit = Arc::new(bob_mgr.clone());
    let alice_pseudonym_for_alice_ssa = alice_pseudonym;
    alice_transport
        .expect_send_message()
        .times(expected_ssa_commits)
        .in_sequence(&mut sequence)
        .withf(move |peer, data| {
            tracing::trace!("alice sends {}", data.data.application_tag);
            msg_type(data, StartProtocolDiscriminants::SsaCommit)
                && matches!(peer, DestinationRouting::Forward { destination, .. } if destination.as_ref() == &bob_peer.into())
        })
        .returning(move |_, data| {
            let bob_mgr_ssa_commit = bob_mgr_ssa_commit.clone();
            Box::pin(async move {
                bob_mgr_ssa_commit.dispatch_message(
                    alice_pseudonym_for_alice_ssa,
                    ApplicationDataIn {
                        data: data.data,
                        packet_info: Default::default(),
                    },
                )?;
                Ok(())
            })
        });

    // Alice sends the terminating segment to close the Session
    let bob_mgr_seg = Arc::new(bob_mgr.clone());
    let alice_pseudonym_for_alice_seg = alice_pseudonym;
    alice_transport
        .expect_send_message()
        .once()
        .in_sequence(&mut sequence)
        .withf(move |peer, data| {
            hopr_protocol_session::types::SessionMessage::<{ ApplicationData::PAYLOAD_SIZE }>::try_from(
                data.data.plain_text.as_ref(),
            )
            .expect("must be a session message")
            .try_as_segment()
            .expect("must be a segment")
            .is_terminating()
                && matches!(peer, DestinationRouting::Forward { destination, .. } if destination.as_ref() == &bob_peer.into())
        })
        .returning(move |_, data| {
            let bob_mgr_seg = bob_mgr_seg.clone();
            Box::pin(async move {
                bob_mgr_seg.dispatch_message(
                    alice_pseudonym_for_alice_seg,
                    ApplicationDataIn {
                        data: data.data,
                        packet_info: Default::default(),
                    },
                )?;
                Ok(())
            })
        });

    let mut ahs = Vec::new();

    let ssa_rec_config = SsaReconstructorConfig::default();

    let (pix_toolbox_alice, pix_alice_rx) = PixToolbox::new(
        SsaShareGenerator::new(ssa_gen_config).into(),
        SsaReconstructor::new(ssa_rec_config).into(),
    );
    let (pix_toolbox_bob, pix_bob_rx) = PixToolbox::new(
        SsaShareGenerator::new(ssa_gen_config).into(),
        SsaReconstructor::new(ssa_rec_config).into(),
    );
    // Bob is the Exit, and blocks his SSA request on the deposit pool — stand in for one so that
    // establishment does not wait out `DEPOSIT_DATA_REQUEST_TIMEOUT`.
    let pix_bob_rx = answering_deposit_pool(pix_bob_rx, |_| Vec::new());

    // Start Alice
    let (new_session_tx_alice, _) = futures::channel::mpsc::channel(1024);
    let (alice_sender, alice_handle) = mock_packet_planning(alice_transport);
    ahs.extend(alice_mgr.start(
        alice_sender.clone(),
        new_session_tx_alice,
        Some(pix_toolbox_alice),
        None,
    )?);
    assert!(alice_mgr.is_started());

    // Start Bob
    let (new_session_tx_bob, new_session_rx_bob) = futures::channel::mpsc::channel(1024);
    let (bob_sender, bob_handle) = mock_packet_planning(bob_transport);
    ahs.extend(bob_mgr.start(bob_sender.clone(), new_session_tx_bob, Some(pix_toolbox_bob), None)?);
    assert!(bob_mgr.is_started());

    let target = SealedHost::Plain("127.0.0.1:80".parse()?);

    pin_mut!(new_session_rx_bob);
    let (alice_session, bob_session) = tokio::time::timeout(
        Duration::from_secs(2),
        futures::future::join(
            alice_mgr.new_session(
                bob_peer,
                SessionTarget::TcpStream(target.clone()),
                SessionClientConfig {
                    pseudonym: alice_pseudonym.into(),
                    capabilities: Capability::NoRateControl | Capability::Segmentation | Capability::UsePIX,
                    surb_management: None,
                    return_path_options: RoutingOptions::Hops(1.try_into()?),
                    ..Default::default()
                },
            ),
            new_session_rx_bob.next(),
        ),
    )
    .await
    .map_err(|e| anyhow::anyhow!("timeout: {e}"))?;

    let mut alice_session = alice_session?;
    let bob_session = bob_session.ok_or(anyhow::anyhow!("bob must get an incoming session"))?;

    assert_eq!(
        alice_session.config().capabilities,
        Capability::Segmentation
            | Capability::NoRateControl
            | Capability::UsePIX
            | Capability::Resumable
            | Capability::LargeSsaBatches
    );
    assert_eq!(
        alice_session.config().capabilities,
        bob_session.session.config().capabilities
    );
    assert!(matches!(bob_session.target, SessionTarget::TcpStream(host) if host == target));

    assert_eq!(vec![*alice_session.id()], alice_mgr.active_sessions());
    assert_eq!(None, alice_mgr.get_surb_balancer_config(alice_session.id())?);
    assert!(
        alice_mgr
            .update_surb_balancer_config(alice_session.id(), SurbBalancerConfig::default())
            .is_err()
    );

    assert_eq!(vec![*bob_session.session.id()], bob_mgr.active_sessions());
    assert_eq!(None, bob_mgr.get_surb_balancer_config(bob_session.session.id())?);
    assert!(
        bob_mgr
            .update_surb_balancer_config(bob_session.session.id(), SurbBalancerConfig::default())
            .is_err()
    );

    pin_mut!(pix_alice_rx);
    pin_mut!(pix_bob_rx);

    let alice_session_event = tokio_time::timeout(Duration::from_secs(2), pix_alice_rx.next())
        .await
        .map_err(|e| anyhow::anyhow!("timeout: {e}"))?
        .ok_or(anyhow::anyhow!("alice must get a pix event"))?;

    let HoprSessionOutPixEvent::ReadyToDeposit(alice_quota) = &alice_session_event else {
        panic!("expected ReadyToDeposit, got {alice_session_event:?}");
    };

    let bob_session_event = tokio_time::timeout(Duration::from_secs(2), pix_bob_rx.next())
        .await
        .map_err(|e| anyhow::anyhow!("timeout: {e}"))?
        .ok_or(anyhow::anyhow!("bob must get a pix event"))?;

    let HoprSessionOutPixEvent::DepositNeeded(bob_quota, _) = &bob_session_event else {
        panic!("expected DepositNeeded, got {bob_session_event:?}");
    };

    // Both peers must agree on the same SSA parameters
    assert_eq!(
        alice_quota.ssa_id, bob_quota.ssa_id,
        "Entry and Exit must agree on SSA ID"
    );
    assert_eq!(
        alice_quota.quota_per_ssa, bob_quota.quota_per_ssa,
        "Entry and Exit must agree on SSA quota"
    );

    tokio::time::sleep(Duration::from_millis(100)).await;
    alice_session.close().await?;

    tokio::time::sleep(Duration::from_millis(100)).await;

    assert!(matches!(
        alice_mgr.ping_session(alice_session.id()).await,
        Err(hopr_transport_session::errors::TransportSessionError::Manager(
            hopr_transport_session::errors::SessionManagerError::NonExistingSession
        ))
    ));

    for ah in ahs {
        ah.abort();
    }

    // Cleanup: close senders and await handles
    alice_sender.close_channel();
    bob_sender.close_channel();
    alice_handle.await??;
    bob_handle.await??;

    Ok(())
}

/// Verifies that a commitment burst which loses a message still completes, because the Exit asks for
/// the missing polynomials and the Entry re-sends exactly those.
///
/// This is the failure the retransmission exists for. A cycle's commitment ships as several
/// `SsaCommit` messages and the Exit can use none of it until every one lands, so before this a
/// single dropped packet stranded the cycle until `max_ssa_delivery_time` closed the Session — by
/// which point the Entry had already emitted `ReadyToDeposit` and been told to fund an address that
/// could never pay out.
///
/// ## Steps
/// 1. Alice and Bob are set up as in the lifecycle test above, but Bob's supervisor gets a 200 ms
///    `commitment_recommit_interval` so the repair happens inside the test's patience.
/// 2. Alice's mock transport **drops** her first `SsaCommit` instead of delivering it, and records the polynomial
///    indices it carried. Everything else is relayed.
/// 3. Bob's reconstructor is left one chunk short, so it derives no deposit address and reports no verifiable
///    commitment. Each message that *did* arrive re-armed his re-request timer.
/// 4. On the timer, Bob sends a second `SsaRequest` whose `missing` scope names the dropped run.
/// 5. Alice answers it from the bytes she sent the first time, and only for the indices asked for.
/// 6. Bob completes the commitment and emits `DepositNeeded`; Alice emits `ReadyToDeposit` exactly once, since the
///    repair must not invite a second deposit against one quota.
#[test(tokio::test)]
async fn a_dropped_ssa_commit_is_repaired_by_a_scoped_retransmission() -> Result<()> {
    use std::sync::Mutex;

    let alice_pseudonym = HoprPseudonym::random();
    let bob_peer: Address = (&ChainKeypair::random()).into();

    let ssa_gen_config = SsaGeneratorConfig {
        polynomials_per_ssa: 128,
        threshold: 64,
        surplus_shares: 16,
    };
    let params = PixParams::try_from_config::<HoprPixSpec>(&ssa_gen_config)?;

    // More than one message, or there is no "one of them" to drop.
    let expected_ssa_commits = (ssa_gen_config.polynomials_per_ssa as usize)
        .div_ceil(HoprStartProtocol::ssa_commit_chunking(&alice_pseudonym)?.max_constant_terms_per_message);
    assert!(
        expected_ssa_commits > 1,
        "the commitment must span several messages for this test to mean anything"
    );

    let alice_mgr = SessionManager::new(Default::default());
    let bob_mgr = SessionManager::new(SessionManagerConfig {
        pix_config: IncomingSessionPixConfig {
            quota_range: 0..=cycle_quota(&params),
            supervision: SupervisorConfig {
                // Short, so the stall is noticed and repaired within the test's timeouts. Everything
                // else is left at its shipping value, including the delivery deadline this races.
                commitment_recommit_interval: Duration::from_millis(200),
                ..Default::default()
            },
            ..Default::default()
        },
        ..Default::default()
    });

    /// Polynomial indices one `SsaCommit` carries, sorted, or `None` for any other message.
    fn committed_polynomials(data: &ApplicationData) -> Option<Vec<u16>> {
        match HoprStartProtocol::try_from(data.clone()) {
            Ok(HoprStartProtocol::SsaCommit(commit)) => {
                let mut indices: Vec<u16> = commit.coefficient_commitments.into_keys().collect();
                indices.sort_unstable();
                Some(indices)
            }
            _ => None,
        }
    }

    // Every `SsaCommit` Alice sends, in order, and the one the transport swallowed.
    let sent_commits: Arc<Mutex<Vec<Vec<u16>>>> = Arc::new(Mutex::new(Vec::new()));
    let dropped_commit: Arc<Mutex<Option<Vec<u16>>>> = Arc::new(Mutex::new(None));
    // The scope of every retransmission request Bob sends, flattened to plain polynomial indices.
    type RequestedScopes = Arc<Mutex<Vec<(SsaIndex, Vec<u16>)>>>;
    let requested_scopes: RequestedScopes = Arc::new(Mutex::new(Vec::new()));

    let mut alice_transport = MockMsgSender::new();
    let mut bob_transport = MockMsgSender::new();

    let bob_mgr_relay = Arc::new(bob_mgr.clone());
    let sent_commits_relay = sent_commits.clone();
    let dropped_commit_relay = dropped_commit.clone();
    // A single catch-all expectation rather than one per message kind: the repair is a *second*
    // exchange over the same channel, so the message counts are not known in advance — which is what
    // the assertions below establish instead.
    alice_transport
        .expect_send_message()
        .times(1..)
        .returning(move |_, data| {
            let bob_mgr = bob_mgr_relay.clone();
            let sent_commits = sent_commits_relay.clone();
            let dropped_commit = dropped_commit_relay.clone();
            Box::pin(async move {
                if let Some(indices) = committed_polynomials(&data.data) {
                    sent_commits.lock().unwrap().push(indices.clone());
                    let mut dropped = dropped_commit.lock().unwrap();
                    if dropped.is_none() {
                        // The loss this test is about: the first chunk never reaches Bob.
                        tracing::info!(?indices, "dropping alice's first SsaCommit");
                        *dropped = Some(indices);
                        return Ok(());
                    }
                }
                bob_mgr.dispatch_message(
                    alice_pseudonym,
                    ApplicationDataIn {
                        data: data.data,
                        packet_info: Default::default(),
                    },
                )?;
                Ok(())
            })
        });

    let alice_mgr_relay = Arc::new(alice_mgr.clone());
    let requested_scopes_relay = requested_scopes.clone();
    bob_transport
        .expect_send_message()
        .times(1..)
        .returning(move |_, data| {
            let alice_mgr = alice_mgr_relay.clone();
            let requested_scopes = requested_scopes_relay.clone();
            Box::pin(async move {
                if let Ok(HoprStartProtocol::SsaRequest(req)) = HoprStartProtocol::try_from(data.data.clone()) {
                    for (ssa_index, runs) in req.missing {
                        let indices = runs.into_iter().flat_map(|(first, last)| first..=last).collect();
                        tracing::info!(%ssa_index, ?indices, "bob asks for the missing commitment parts");
                        requested_scopes.lock().unwrap().push((ssa_index, indices));
                    }
                }
                alice_mgr.dispatch_message(
                    alice_pseudonym,
                    ApplicationDataIn {
                        data: data.data,
                        packet_info: Default::default(),
                    },
                )?;
                Ok(())
            })
        });

    let ssa_rec_config = SsaReconstructorConfig::default();
    let (pix_toolbox_alice, pix_alice_rx) = PixToolbox::new(
        SsaShareGenerator::new(ssa_gen_config).into(),
        SsaReconstructor::new(ssa_rec_config).into(),
    );
    let (pix_toolbox_bob, pix_bob_rx) = PixToolbox::new(
        SsaShareGenerator::new(ssa_gen_config).into(),
        SsaReconstructor::new(ssa_rec_config).into(),
    );
    let pix_bob_rx = answering_deposit_pool(pix_bob_rx, |_| Vec::new());

    let mut ahs = Vec::new();

    let (new_session_tx_alice, _) = futures::channel::mpsc::channel(1024);
    let (alice_sender, alice_handle) = mock_packet_planning(alice_transport);
    ahs.extend(alice_mgr.start(
        alice_sender.clone(),
        new_session_tx_alice,
        Some(pix_toolbox_alice),
        None,
    )?);

    let (new_session_tx_bob, new_session_rx_bob) = futures::channel::mpsc::channel(1024);
    let (bob_sender, bob_handle) = mock_packet_planning(bob_transport);
    ahs.extend(bob_mgr.start(bob_sender.clone(), new_session_tx_bob, Some(pix_toolbox_bob), None)?);

    let target = SealedHost::Plain("127.0.0.1:80".parse()?);
    pin_mut!(new_session_rx_bob);
    let (alice_session, bob_session) = tokio_time::timeout(
        Duration::from_secs(5),
        futures::future::join(
            alice_mgr.new_session(
                bob_peer,
                SessionTarget::TcpStream(target.clone()),
                SessionClientConfig {
                    pseudonym: alice_pseudonym.into(),
                    capabilities: Capability::NoRateControl | Capability::Segmentation | Capability::UsePIX,
                    surb_management: None,
                    return_path_options: RoutingOptions::Hops(1.try_into()?),
                    ..Default::default()
                },
            ),
            new_session_rx_bob.next(),
        ),
    )
    .await
    .map_err(|e| anyhow::anyhow!("timeout establishing the session: {e}"))?;

    let mut alice_session = alice_session?;
    let _bob_session = bob_session.ok_or(anyhow::anyhow!("bob must get an incoming session"))?;

    pin_mut!(pix_alice_rx);
    pin_mut!(pix_bob_rx);

    // Alice announces her deposit as soon as the burst is *sent*, so this does not wait on the repair
    // — it is what makes the loss expensive and the repair worth having.
    let alice_event = tokio_time::timeout(Duration::from_secs(5), pix_alice_rx.next())
        .await
        .map_err(|e| anyhow::anyhow!("timeout waiting for alice's ReadyToDeposit: {e}"))?
        .ok_or(anyhow::anyhow!("alice must get a pix event"))?;
    let HoprSessionOutPixEvent::ReadyToDeposit(alice_quota) = &alice_event else {
        panic!("expected ReadyToDeposit, got {alice_event:?}");
    };

    // Bob's, on the other hand, can only arrive once the missing chunk has been asked for and
    // answered. Before the retransmission this timed out and the Session died on the delivery
    // deadline.
    let bob_event = tokio_time::timeout(Duration::from_secs(5), pix_bob_rx.next())
        .await
        .map_err(|e| anyhow::anyhow!("timeout waiting for bob's DepositNeeded — the repair did not complete: {e}"))?
        .ok_or(anyhow::anyhow!("bob must get a pix event"))?;
    let HoprSessionOutPixEvent::DepositNeeded(bob_quota, _) = &bob_event else {
        panic!("expected DepositNeeded, got {bob_event:?}");
    };
    assert_eq!(
        alice_quota.ssa_id, bob_quota.ssa_id,
        "the repaired cycle must be the one Alice committed to"
    );
    assert_eq!(alice_quota.deposit_address, bob_quota.deposit_address);

    let dropped = dropped_commit
        .lock()
        .unwrap()
        .clone()
        .ok_or(anyhow::anyhow!("the test must have dropped an SsaCommit"))?;

    // Bob asked for exactly what went missing, and asked at all — the scope is derived from what his
    // reconstructor holds, so this pins the whole detection path.
    //
    // How *many* times he asked is deliberately not pinned. The idle timer re-arms before the repair
    // it triggered has been relayed, reconstructed and verified, so a slow enough round trip earns a
    // second ask — which is correct here rather than a defect, since re-delivery is idempotent and
    // the attempt cap bounds it. What must hold is that every ask names the gap and nothing else;
    // the cadence and the cap are the supervisor's contract and are pinned by its own tests.
    let scopes = requested_scopes.lock().unwrap().clone();
    assert!(!scopes.is_empty(), "bob must ask for the missing commitment parts");
    for scope in &scopes {
        assert_eq!(
            &(alice_quota.ssa_id.ssa_index(), dropped.clone()),
            scope,
            "every ask must name the dropped run and nothing else, got {scopes:?}"
        );
    }

    // And Alice answered with exactly those, rather than re-sending the whole burst. The burst is
    // recorded before the transport decides to swallow one of it, so it occupies the first
    // `expected_ssa_commits` slots and everything after them is a repair.
    let commits = sent_commits.lock().unwrap().clone();
    assert!(
        commits.len() > expected_ssa_commits,
        "the burst plus at least one repair message, got {commits:?}"
    );
    for repair in &commits[expected_ssa_commits..] {
        assert_eq!(
            &dropped, repair,
            "every repair must carry the dropped indices and no others, got {commits:?}"
        );
    }

    // Exactly one deposit for the cycle: the address is fixed when it is first committed, so a repair
    // that announced it again would invite a second deposit against one quota.
    assert!(
        tokio_time::timeout(Duration::from_millis(300), pix_alice_rx.next())
            .await
            .is_err(),
        "the repair must not make Alice announce a second deposit"
    );

    alice_session.close().await?;
    tokio_time::sleep(Duration::from_millis(100)).await;

    for ah in ahs {
        ah.abort();
    }
    alice_sender.close_channel();
    bob_sender.close_channel();
    alice_handle.await??;
    bob_handle.await??;

    Ok(())
}

/// Verifies that dispatching a PIX event to a session that does not exist returns a
/// `NonExistingSession` error.
///
/// ## Steps
/// 1. A `SessionManager` is started without a `PixToolbox`.
/// 2. An `UnverifiableShare` event is constructed with a random (unknown) `SsaId`.
/// 3. `dispatch_pix_event` is called on the manager with this unknown session ID.
/// 4. The call returns an error matching `TransportSessionError::Manager(SessionManagerError::NonExistingSession)`,
///    confirming the manager correctly rejects PIX events for sessions it does not hold.
#[test(tokio::test)]
async fn dispatch_pix_event_returns_error_for_unknown_session() -> Result<()> {
    let mgr = SessionManager::new(Default::default());

    let transport = MockMsgSender::new();
    let (new_session_tx, new_session_rx) = futures::channel::mpsc::channel(1);
    let _notifications = tokio::spawn(async move {
        pin_mut!(new_session_rx);
        while let Some(_session) = new_session_rx.next().await {}
    });
    let (sender, handle) = mock_packet_planning(transport);
    mgr.start(sender.clone(), new_session_tx, None, None)?;
    assert!(mgr.is_started());

    let unknown_pseudonym = HoprPseudonym::random();
    let ssa_id = SsaId::new(unknown_pseudonym, SsaIndex::new(1).expect("ssa index must be non-zero"));
    let event = HoprSessionInPixEvent::UnverifiableShares {
        ssa_id,
        observed_total: 1,
        peer: *hopr_api::OffchainKeypair::random().public(),
    };

    let result = mgr.dispatch_pix_event(event).await;
    assert!(result.is_err());
    assert!(matches!(
        result.unwrap_err(),
        hopr_transport_session::errors::TransportSessionError::Manager(
            hopr_transport_session::errors::SessionManagerError::NonExistingSession
        )
    ));

    sender.close_channel();
    handle.await??;

    Ok(())
}

/// Verifies that a session which does not ask for PIX establishes in exactly two messages, with no
/// SSA exchange anywhere in between.
///
/// ## Steps
/// 1. Both managers are started without a `PixToolbox`.
/// 2. Alice initiates with `Capability::Segmentation` only — without `Capability::UsePIX`, PIX is never negotiated.
/// 3. The mock captures and delivers `StartSession` → Bob and `SessionEstablished` → Alice, and the `.times(1)` on
///    *both* transports is what pins the absence of a third message.
/// 4. Both sessions are established and both sides receive a session handle.
///
/// Note what this does *not* show: the absent `PixToolbox` is not the operative cause here, because
/// no `SsaRequest` would be sent for an un-negotiated session in any case. Refusal on a missing
/// toolbox is covered by `incoming_usepix_session_is_rejected_when_no_pix_toolbox_is_installed` in
/// `transport/session/src/manager.rs`.
#[test(tokio::test)]
async fn session_without_pix_establishes_without_an_ssa_exchange() -> Result<()> {
    let alice_pseudonym = HoprPseudonym::random();
    let bob_peer: Address = (&ChainKeypair::random()).into();

    let alice_mgr = SessionManager::new(Default::default());
    // Bob's `pix_config` is left at its default: nothing here offers PIX, so a widened `quota_range`
    // would only be a claim about a path this test never takes.
    let bob_mgr = SessionManager::new(Default::default());

    let mut alice_transport = MockMsgSender::new();
    let mut bob_transport = MockMsgSender::new();

    let bob_mgr_clone = Arc::new(bob_mgr.clone());
    let alice_pseudonym_for_alice_start = alice_pseudonym;
    // `.times(1)`: Alice must send `StartSession` and nothing else. Bob's own `.times(1)` bounds
    // this only indirectly — an `SsaCommit` can just about be argued impossible because it must
    // follow an `SsaRequest` from Bob — and an unexpected `SsaCommit` is the regression this test
    // exists to catch, so the bound belongs on the side that would emit it.
    alice_transport
        .expect_send_message()
        .times(1)
        .returning(move |_, data| {
            let bob_mgr_clone = bob_mgr_clone.clone();
            Box::pin(async move {
                bob_mgr_clone.dispatch_message(
                    alice_pseudonym_for_alice_start,
                    ApplicationDataIn {
                        data: data.data,
                        packet_info: Default::default(),
                    },
                )?;
                Ok(())
            })
        });

    let alice_mgr_session_established = Arc::new(alice_mgr.clone());
    let alice_pseudonym_ret_est = alice_pseudonym;
    bob_transport.expect_send_message().times(1).returning(move |_, data| {
        let mgr = alice_mgr_session_established.clone();
        Box::pin(async move {
            mgr.dispatch_message(
                alice_pseudonym_ret_est,
                ApplicationDataIn {
                    data: data.data,
                    packet_info: Default::default(),
                },
            )?;
            Ok(())
        })
    });

    let (alice_sender, alice_handle) = mock_packet_planning(alice_transport);
    let (bob_sender, bob_handle) = mock_packet_planning(bob_transport);

    let (new_session_tx_alice, _) = futures::channel::mpsc::channel(1);
    alice_mgr.start(alice_sender.clone(), new_session_tx_alice, None, None)?;

    let (new_session_tx_bob, new_session_rx_bob) = futures::channel::mpsc::channel(1);
    bob_mgr.start(bob_sender.clone(), new_session_tx_bob, None, None)?;

    let target = SealedHost::Plain("127.0.0.1:80".parse()?);

    pin_mut!(new_session_rx_bob);
    let (alice_session, bob_session_option) = tokio::time::timeout(
        Duration::from_secs(2),
        futures::future::join(
            alice_mgr.new_session(
                bob_peer,
                SessionTarget::TcpStream(target),
                SessionClientConfig {
                    pseudonym: alice_pseudonym.into(),
                    capabilities: Capability::Segmentation.into(),
                    surb_management: None,
                    ..Default::default()
                },
            ),
            new_session_rx_bob.next(),
        ),
    )
    .await
    .map_err(|e| anyhow::anyhow!("timeout: {e}"))?;
    let _alice_session = alice_session?;
    let _bob_session = bob_session_option.ok_or(anyhow::anyhow!("bob must get an incoming session"))?;

    alice_sender.close_channel();
    bob_sender.close_channel();
    alice_handle.await??;
    bob_handle.await??;

    Ok(())
}

/// End-to-end check of a batched SSA exchange: one `SsaRequest` carrying several commitments must
/// produce that many independent deposit cycles on both sides.
///
/// This is the whole point of the batching knobs, and it is only observable across the full exchange:
/// the Exit packs `ssas_per_request` commitments into a single message, the Entry loops over them
/// generating one client commitment and one deposit address each, and both sides then emit one event
/// per cycle.
///
/// ## Steps
/// 1. Bob (Exit) accepts only three times the Entry's per-SSA quota and allows a dynamic batch up to 3; Alice (Entry)
///    has a matching `max_ssas_per_ssa_request: 3`, without which the derived request would be rejected wholesale.
/// 2. Both transports relay every Start protocol message to the peer manager, counting how many of them are
///    `SsaRequest`s.
/// 3. Exactly one `SsaRequest` goes out — the batch is one message, not three.
/// 4. Alice emits 3 `ReadyToDeposit` and Bob 3 `DepositNeeded`, at contiguous SSA indices 1..=3, with pairwise distinct
///    deposit addresses. Distinctness is what shows the batch produced genuinely separate cycles rather than the same
///    cycle reported repeatedly.
#[test(tokio::test)]
async fn batched_ssa_request_produces_one_deposit_cycle_per_requested_ssa() -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    const BATCH: usize = 3;

    let alice_pseudonym = HoprPseudonym::random();
    let bob_peer: Address = (&ChainKeypair::random()).into();

    // Small dimensions keep the commitment exchange to a handful of messages.
    let ssa_gen_config = SsaGeneratorConfig {
        polynomials_per_ssa: 8,
        threshold: 2,
        surplus_shares: 2,
    };
    let params = PixParams::try_from_config::<HoprPixSpec>(&ssa_gen_config)?;
    let quota_per_ssa = cycle_quota(&params);
    let accepted_batch_quota = quota_per_ssa * BATCH as u64;

    let alice_mgr = SessionManager::new(SessionManagerConfig {
        max_ssas_per_ssa_request: BATCH,
        ..Default::default()
    });
    let bob_mgr = SessionManager::new(SessionManagerConfig {
        pix_config: IncomingSessionPixConfig {
            quota_range: accepted_batch_quota..=accepted_batch_quota,
            supervision: SupervisorConfig {
                ssas_per_request: BATCH,
                ..Default::default()
            },
            ..Default::default()
        },
        ..Default::default()
    });

    // Plain relays in both directions — the message *ordering* is not what this test is about, so no
    // mockall sequence; only the number of SsaRequests is pinned.
    let mut alice_transport = MockMsgSender::new();
    let mut bob_transport = MockMsgSender::new();

    // `.times(1..)` rather than the default of exactly one: a batch of 3 puts an unbounded number of
    // SsaCommit messages on the wire and the count is not what this test pins.
    let bob_mgr_relay = Arc::new(bob_mgr.clone());
    alice_transport
        .expect_send_message()
        .times(1..)
        .returning(move |_, data| {
            let bob_mgr_relay = bob_mgr_relay.clone();
            Box::pin(async move {
                // Session data segments are unrelated here and are simply dropped by the dispatcher.
                let _ = bob_mgr_relay.dispatch_message(
                    alice_pseudonym,
                    ApplicationDataIn {
                        data: data.data,
                        packet_info: Default::default(),
                    },
                );
                Ok(())
            })
        });

    let ssa_requests = Arc::new(AtomicUsize::new(0));
    let ssa_requests_relay = ssa_requests.clone();
    let alice_mgr_relay = Arc::new(alice_mgr.clone());
    bob_transport
        .expect_send_message()
        .times(1..)
        .returning(move |_, data| {
            if msg_type(&data, StartProtocolDiscriminants::SsaRequest) {
                ssa_requests_relay.fetch_add(1, Ordering::Relaxed);
            }
            let alice_mgr_relay = alice_mgr_relay.clone();
            Box::pin(async move {
                let _ = alice_mgr_relay.dispatch_message(
                    alice_pseudonym,
                    ApplicationDataIn {
                        data: data.data,
                        packet_info: Default::default(),
                    },
                );
                Ok(())
            })
        });

    let ssa_rec_config = SsaReconstructorConfig::default();
    let (pix_toolbox_alice, pix_alice_rx) = PixToolbox::new(
        SsaShareGenerator::new(ssa_gen_config).into(),
        SsaReconstructor::new(ssa_rec_config).into(),
    );
    let (pix_toolbox_bob, pix_bob_rx) = PixToolbox::new(
        SsaShareGenerator::new(ssa_gen_config).into(),
        SsaReconstructor::new(ssa_rec_config).into(),
    );

    // Bob is the Exit, so his SSA requests block on the deposit pool: stand in for one, answering
    // each SSA with bytes derived from its own index so that what comes back on either side can only
    // match if it stayed with the SSA it was produced for.
    //
    // Installed before the managers start, and it has to be: Bob's first request goes out during
    // establishment, and `new_session` can return before it is answered because `SessionEstablished`
    // precedes the PIX setup. Attaching the pool afterwards leaves that first request unanswered for
    // however long the test takes to get here — under load, long enough to hit
    // `DEPOSIT_DATA_REQUEST_TIMEOUT` and lose the Session.
    let pix_bob_rx = answering_deposit_pool(pix_bob_rx, |id| vec![id.ssa_index().get() as u8; 4]);

    let mut ahs = Vec::new();
    let (new_session_tx_alice, _) = futures::channel::mpsc::channel(1024);
    let (alice_sender, alice_handle) = mock_packet_planning(alice_transport);
    ahs.extend(alice_mgr.start(
        alice_sender.clone(),
        new_session_tx_alice,
        Some(pix_toolbox_alice),
        None,
    )?);

    let (new_session_tx_bob, new_session_rx_bob) = futures::channel::mpsc::channel(1024);
    let (bob_sender, bob_handle) = mock_packet_planning(bob_transport);
    ahs.extend(bob_mgr.start(bob_sender.clone(), new_session_tx_bob, Some(pix_toolbox_bob), None)?);

    let target = SealedHost::Plain("127.0.0.1:80".parse()?);

    pin_mut!(new_session_rx_bob);
    let (alice_session, bob_session) = tokio::time::timeout(
        Duration::from_secs(5),
        futures::future::join(
            alice_mgr.new_session(
                bob_peer,
                SessionTarget::TcpStream(target.clone()),
                SessionClientConfig {
                    pseudonym: alice_pseudonym.into(),
                    capabilities: Capability::NoRateControl | Capability::Segmentation | Capability::UsePIX,
                    surb_management: None,
                    return_path_options: RoutingOptions::Hops(1.try_into()?),
                    ..Default::default()
                },
            ),
            new_session_rx_bob.next(),
        ),
    )
    .await
    .map_err(|e| anyhow::anyhow!("timeout: {e}"))?;

    let mut alice_session = alice_session?;
    let _bob_session = bob_session.ok_or(anyhow::anyhow!("bob must get an incoming session"))?;

    pin_mut!(pix_alice_rx);
    pin_mut!(pix_bob_rx);

    // One cycle per requested SSA on the Entry side.
    let mut entry_cycles = Vec::new();
    for i in 0..BATCH {
        let event = tokio_time::timeout(Duration::from_secs(5), pix_alice_rx.next())
            .await
            .map_err(|e| anyhow::anyhow!("timeout awaiting entry cycle {i}: {e}"))?
            .ok_or(anyhow::anyhow!("entry must emit cycle {i}"))?;
        let HoprSessionOutPixEvent::ReadyToDeposit(quota) = event else {
            panic!("expected ReadyToDeposit, got {event:?}");
        };
        entry_cycles.push(quota);
    }

    // And one per requested SSA on the Exit side.
    //
    // Every `DepositNeeded` observer is *held* for the rest of the test rather than dropped with
    // `_`. Dropping that sender is not neutral: it tells the manager no deposit is ever coming for
    // the cycle, which reports `DepositObserverClosed` and makes the supervisor write the cycle off
    // as lost. At the default `max_failed_cycles: 1` the second write-off closes the Session, and a
    // closed Session emits no third `DepositNeeded` — so the loop below would wait out its timeout
    // on a cycle that can no longer arrive.
    //
    // Whether that happened was a race, not a certainty: it is lost only if the supervisor acts on
    // the first two closures before the Exit has emitted the third cycle. The forwarding stream is
    // unbounded, so on a fast machine all three events are already queued before the first observer
    // is even dropped and the close is harmless. Under the coverage runner's instrumentation the
    // emission side is slow enough for the supervisor to get there first. Holding the observers
    // removes the close entirely rather than racing it. This is the only test here with a batch
    // above one, and a batch above one is exactly the precondition `max_failed_cycles` documents
    // for being reachable at all — with a single cycle the failing one is always the last one
    // standing, so the siblings above never expose it.
    let mut exit_cycles = Vec::new();
    let mut deposit_observers = Vec::new();
    for i in 0..BATCH {
        let event = tokio_time::timeout(Duration::from_secs(5), pix_bob_rx.next())
            .await
            .map_err(|e| anyhow::anyhow!("timeout awaiting exit cycle {i}: {e}"))?
            .ok_or(anyhow::anyhow!("exit must emit cycle {i}"))?;
        let HoprSessionOutPixEvent::DepositNeeded(quota, deposit_observer) = event else {
            panic!("expected DepositNeeded, got {event:?}");
        };
        deposit_observers.push(deposit_observer);
        exit_cycles.push(quota);
    }

    // The Exit notices the batch in its own order, and nothing says it should be the Entry's. The
    // Entry walks the request's `BTreeMap` of commitments in one sequential pass, so it emits
    // ascending; the Exit's `DepositNeeded` follows its `SsaCommit`s, which the manager processes
    // with `for_each_concurrent` and which therefore complete in whatever order they finish. Sorted
    // so that everything below pairs the two sides by SSA rather than by arrival — which is what all
    // of it means, and what the relays above already say by not pinning message order.
    exit_cycles.sort_by_key(|q| q.ssa_id.ssa_index());

    assert_eq!(
        1,
        ssa_requests.load(Ordering::Relaxed),
        "the whole batch must travel in a single SsaRequest"
    );

    // The Entry publishes a batch in index order, and that *is* pinned: it is the same ordering the
    // emission window depends on, and the Entry alone decides it.
    let entry_indices: Vec<_> = entry_cycles.iter().map(|q| q.ssa_id.ssa_index().get()).collect();
    assert_eq!(
        entry_indices,
        (1..=BATCH as u32).collect::<Vec<_>>(),
        "the batch must cover contiguous SSA indices, in order"
    );

    // The Exit's ordering is *not* pinned, and must not be. `SsaCommit` messages are processed under
    // `for_each_concurrent`, so a batch arriving as one burst can finish its cycles in any order —
    // nothing downstream cares, since every consumer keys by `ssa_id` rather than by arrival
    // position. It looked ordered only while the Entry generated and sent one cycle at a time, which
    // paced the burst; making the batch atomic removed that incidental pacing.
    let mut exit_indices: Vec<_> = exit_cycles.iter().map(|q| q.ssa_id.ssa_index().get()).collect();
    exit_indices.sort_unstable();
    assert_eq!(
        entry_indices, exit_indices,
        "Entry and Exit must agree on which SSAs the batch covered"
    );

    // The deposit data the Exit's pool produced reaches both sides, still attached to the SSA it was
    // produced for: the Entry rebuilt it from the `SsaRequest`, the Exit recalled what it sent.
    for quota in entry_cycles.iter().chain(exit_cycles.iter()) {
        let ssa_index = quota.ssa_id.ssa_index();
        assert_eq!(
            PixAddressId::new(quota.ssa_id.pseudonym(), ssa_index),
            quota.deposit_data.id,
            "deposit data must identify the SSA it belongs to"
        );
        assert_eq!(
            vec![ssa_index.get() as u8; 4].into_boxed_slice(),
            quota.deposit_data.data,
            "deposit data of SSA {ssa_index} must be the payload its own index was answered with"
        );
    }

    // So the two sides are matched by index, not by position. Distinct deposit addresses too: each
    // entry of the batch is its own cycle, hence its own deposit.
    for (i, entry) in entry_cycles.iter().enumerate() {
        let exit = exit_cycles
            .iter()
            .find(|e| e.ssa_id == entry.ssa_id)
            .unwrap_or_else(|| panic!("the Exit must have a cycle for {}", entry.ssa_id));
        assert_eq!(
            entry.deposit_address, exit.deposit_address,
            "Entry and Exit must derive the same deposit address for {}",
            entry.ssa_id
        );
        assert_eq!(
            entry.quota_per_ssa, exit.quota_per_ssa,
            "Entry and Exit must agree on the quota for {}",
            entry.ssa_id
        );
        for (j, other) in entry_cycles.iter().enumerate().skip(i + 1) {
            assert_ne!(
                entry.deposit_address, other.deposit_address,
                "cycles {i} and {j} of the batch must have distinct deposit addresses"
            );
        }
    }

    // Explicit, and after the last assertion on purpose: every cycle above had to stay funded-looking
    // for the whole batch to be observable, so this is the earliest the observers may go. Dropping
    // them implicitly at end of scope would work identically today and give no hint why the binding
    // has to outlive the assertions.
    drop(deposit_observers);

    alice_session.close().await?;
    for ah in ahs {
        ah.abort();
    }
    alice_sender.close_channel();
    bob_sender.close_channel();
    alice_handle.await??;
    bob_handle.await??;

    Ok(())
}

/// How long [`eventually`] waits for a condition the test is certain to reach, however slowly.
///
/// Generous on purpose. These waits end the moment their condition holds, so the figure costs nothing
/// when things are fast, and it is what keeps a coverage-instrumented build, several times slower, green.
const DEADLINE: Duration = Duration::from_secs(30);

/// How often [`eventually`] looks at its condition.
const POLL: Duration = Duration::from_millis(25);

/// How often Bob re-sends an unanswered successor request in the re-send test.
const RESEND_INTERVAL: Duration = Duration::from_millis(200);

/// Waits until `condition` holds, or fails once [`DEADLINE`] has gone by.
///
/// For the conditions a test needs *to become true*. The ones it needs to stay false are asserted
/// after the wait that makes them meaningful, because no length of waiting proves an absence.
async fn eventually(what: &str, mut condition: impl FnMut() -> bool) -> Result<()> {
    let deadline = std::time::Instant::now() + DEADLINE;
    while !condition() {
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "timed out after {DEADLINE:?} waiting for {what}"
        );
        tokio_time::sleep(POLL).await;
    }
    Ok(())
}

/// A successor `SsaRequest` that the Entry's gate refuses is sent again by the Exit until the Entry
/// admits it, and the Session survives the wait. The acceptance test of #8523.
///
/// The Entry drops an early or under-served successor request without replying, and the Exit sent
/// it once: it sat in `AwaitingCommitment` for the batch's `max_ssa_delivery_time` and closed the
/// Session on `CommitmentTimeout`, although the very same request would have been admitted as soon
/// as the Entry had seen enough of the predecessor's returned packets — on a lossy multi-hop return
/// path, a good deal later in the cycle than the Exit asks. Everything here is the full exchange
/// across both managers: the supervisor's timers, the action driver's re-send and the Entry's
/// idempotency are only observable together.
///
/// ## Steps
/// 1. Alice (Entry) and Bob (Exit) establish a PIX Session at 64 × (16 + 4): a cycle of 1280 packets, a successor
///    boundary at 1015 emitted shares and a returned-packet bar of 967. Bob's supervisor re-sends every 200 ms and
///    gives a batch 1.5 s to deliver. The first cycle is committed and Bob's `DepositNeeded` observer is kept and
///    funded, so the cycle is recovering at the front.
/// 2. Alice's generator emits up to the boundary, so the Entry's *emission* gate is open and only its *service* gate —
///    the packets that came back — can refuse.
/// 3. Bob is told the first cycle is almost recovered and asks for the successor. Alice refuses it as under-served.
/// 4. The test waits until Bob has re-sent the request at least twice more than 1.5 s after the first one, which is the
///    delivery deadline he gave the batch. That alone shows he outlived it. Every re-send is byte-identical; Alice
///    committed nothing, announced nothing and sent no `SsaCommit` for it; nobody sent a `SessionError`, with both
///    Sessions alive; and Bob's reconstructor still holds the successor's registration, pending and incomplete. Before
///    the re-send the successor's deadline expired at 1.5 s and it was retired, which dropped that registration. With
///    the first cycle still live that is a tolerated lost cycle, so the Session stayed open, but without a next cycle:
///    the registration is what tells the two apart.
/// 5. 1280 keep-alives are dispatched into Alice. They stand in for Bob's service, and the bar is below the boundary
///    they cover.
/// 6. The next re-send is admitted: exactly one `ReadyToDeposit` for the successor on Alice and one `DepositNeeded` on
///    Bob, naming one deposit address, the pool asked about the successor once, and one `SsaCommit` burst for it.
/// 7. Two repeats of the successor request and one stale request for the first cycle are replayed into Alice. The test
///    then waits until Bob's last re-send is a good many intervals old. Nothing is announced and nothing is sent, the
///    Session lives, and Bob has stopped re-sending.
///
/// Every wait is on a condition with a generous deadline, never a fixed sleep followed by an assertion: this runs
/// under a coverage-instrumented build that is several times slower, and a duration that is long enough on a laptop
/// is not long enough there. The assertions that something did *not* happen cannot be made to wait on one, so they
/// are made after the positive condition they depend on, and a slow machine can only make them pass vacuously.
#[test(tokio::test)]
async fn a_refused_successor_request_is_resent_until_the_entry_admits_it() -> Result<()> {
    use std::{
        collections::HashMap,
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Instant,
    };

    use anyhow::Context;
    use futures::{FutureExt, SinkExt};
    use hopr_api::HoprBalance;
    use hopr_protocol_pix::EntryShareGenerator;
    use hopr_protocol_start::{KeepAliveFlag, KeepAliveMessage};

    let alice_pseudonym = HoprPseudonym::random();
    let bob_peer: Address = (&ChainKeypair::random()).into();

    let ssa_gen_config = SsaGeneratorConfig {
        polynomials_per_ssa: 64,
        threshold: 16,
        surplus_shares: 4,
    };
    let params = PixParams::try_from_config::<HoprPixSpec>(&ssa_gen_config)?;
    let cycle_packets = params.polys_per_ssa() as u64 * params.emitted_shares_per_poly() as u64;
    let boundary =
        hopr_protocol_pix::min_emission_for_early_recovery(&params, hopr_protocol_pix::MIN_EARLY_RECOVERY_THRESHOLD);
    assert_eq!(
        1280, cycle_packets,
        "the fixture is sized around a cycle of 1280 packets"
    );
    assert_eq!(1015, boundary, "and a successor boundary at 1015 of them");

    // One burst is this many messages, and a second one would be visibly more.
    let commits_per_burst = (ssa_gen_config.polynomials_per_ssa as usize)
        .div_ceil(HoprStartProtocol::ssa_commit_chunking(&alice_pseudonym)?.max_constant_terms_per_message);

    let alice_mgr = SessionManager::new(Default::default());
    let bob_mgr = SessionManager::new(SessionManagerConfig {
        pix_config: IncomingSessionPixConfig {
            quota_range: 0..=cycle_quota(&params),
            supervision: SupervisorConfig {
                // Short enough that the test does not take long to see Bob keep asking, and long
                // enough apart that the loop cannot spin. Both are below the delivery time, which is
                // what the validator requires of them.
                ssa_request_resend_interval: RESEND_INTERVAL,
                max_ssa_delivery_time: Duration::from_millis(1500),
                commitment_recommit_interval: Duration::from_millis(500),
                ..Default::default()
            },
            ..Default::default()
        },
        ..Default::default()
    });

    // What each side's transport saw. Alice: the `SsaCommit` messages per SSA index. Bob: every
    // request for new SSAs, with the bytes it went out as. Both: the `SessionError`s.
    let commit_counts: Arc<Mutex<HashMap<u32, usize>>> = Arc::new(Mutex::new(HashMap::new()));
    let bob_requests: Arc<Mutex<Vec<(u32, Instant, ApplicationData)>>> = Arc::new(Mutex::new(Vec::new()));
    let session_errors = Arc::new(AtomicUsize::new(0));

    let mut alice_transport = MockMsgSender::new();
    let mut bob_transport = MockMsgSender::new();

    let bob_mgr_relay = Arc::new(bob_mgr.clone());
    let commit_counts_relay = commit_counts.clone();
    let session_errors_alice = session_errors.clone();
    alice_transport
        .expect_send_message()
        .times(1..)
        .returning(move |_, data| {
            match HoprStartProtocol::try_from(data.data.clone()) {
                Ok(HoprStartProtocol::SsaCommit(commit)) => {
                    *commit_counts_relay
                        .lock()
                        .unwrap()
                        .entry(commit.ssa_index.get())
                        .or_default() += 1;
                }
                Ok(HoprStartProtocol::SessionError(_)) => {
                    session_errors_alice.fetch_add(1, Ordering::Relaxed);
                }
                _ => {}
            }
            let bob_mgr = bob_mgr_relay.clone();
            Box::pin(async move {
                // Session data segments are unrelated here and are simply dropped by the dispatcher.
                // Alice's packets carry SURBs, as they do on the wire: Bob re-sends only over a SURB he holds.
                let saved = hopr_crypto_packet::prelude::HoprPacket::max_surbs_with_message(data.data.total_len());
                let mut incoming = ApplicationDataIn {
                    data: data.data,
                    packet_info: Default::default(),
                };
                incoming.packet_info.num_saved_surbs = saved;
                let _ = bob_mgr.dispatch_message(alice_pseudonym, incoming);
                Ok(())
            })
        });

    let alice_mgr_relay = Arc::new(alice_mgr.clone());
    let bob_requests_relay = bob_requests.clone();
    let session_errors_bob = session_errors.clone();
    bob_transport
        .expect_send_message()
        .times(1..)
        .returning(move |_, data| {
            match HoprStartProtocol::try_from(data.data.clone()) {
                // A request for new SSAs, which is what the Exit sends and re-sends. A scoped
                // retransmission request carries a `missing` map instead and is not one.
                Ok(HoprStartProtocol::SsaRequest(request)) if request.missing.is_empty() => {
                    if let Some(first) = request.commitments.keys().next() {
                        bob_requests_relay
                            .lock()
                            .unwrap()
                            .push((first.get(), Instant::now(), data.data.clone()));
                    }
                }
                Ok(HoprStartProtocol::SessionError(_)) => {
                    session_errors_bob.fetch_add(1, Ordering::Relaxed);
                }
                _ => {}
            }
            let alice_mgr = alice_mgr_relay.clone();
            Box::pin(async move {
                let _ = alice_mgr.dispatch_message(
                    alice_pseudonym,
                    ApplicationDataIn {
                        data: data.data,
                        packet_info: Default::default(),
                    },
                );
                Ok(())
            })
        });

    // Alice's generator is kept, because step 2 emits shares from it directly.
    let alice_generator = Arc::new(SsaShareGenerator::new(ssa_gen_config));
    let ssa_rec_config = SsaReconstructorConfig::default();
    let (pix_toolbox_alice, pix_alice_rx) =
        PixToolbox::new(alice_generator.clone(), SsaReconstructor::new(ssa_rec_config).into());
    // Bob's reconstructor is kept: whether it still holds the successor's registration after the
    // delivery deadline is what tells a batch that was kept alive from one that was retired.
    let bob_reconstructor = Arc::new(SsaReconstructor::new(ssa_rec_config));
    let (pix_toolbox_bob, pix_bob_rx) =
        PixToolbox::new(SsaShareGenerator::new(ssa_gen_config).into(), bob_reconstructor.clone());
    // Bob's pool, recording which SSAs it was asked about. Each batch is asked once — a re-send
    // carries the stored message and must not ask again.
    let asked_of_the_pool: Arc<Mutex<Vec<u32>>> = Arc::new(Mutex::new(Vec::new()));
    let asked_of_the_pool_recorder = asked_of_the_pool.clone();
    let pix_bob_rx = answering_deposit_pool(pix_bob_rx, move |id| {
        asked_of_the_pool_recorder.lock().unwrap().push(id.ssa_index().get());
        Vec::new()
    });

    let mut ahs = Vec::new();
    let (new_session_tx_alice, _) = futures::channel::mpsc::channel(1024);
    let (alice_sender, alice_handle) = mock_packet_planning(alice_transport);
    ahs.extend(alice_mgr.start(
        alice_sender.clone(),
        new_session_tx_alice,
        Some(pix_toolbox_alice),
        None,
    )?);

    let (new_session_tx_bob, new_session_rx_bob) = futures::channel::mpsc::channel(1024);
    let (bob_sender, bob_handle) = mock_packet_planning(bob_transport);
    ahs.extend(bob_mgr.start(bob_sender.clone(), new_session_tx_bob, Some(pix_toolbox_bob), None)?);

    let target = SealedHost::Plain("127.0.0.1:80".parse()?);
    pin_mut!(new_session_rx_bob);
    let (alice_session, bob_session) = tokio_time::timeout(
        DEADLINE,
        futures::future::join(
            alice_mgr.new_session(
                bob_peer,
                SessionTarget::TcpStream(target),
                SessionClientConfig {
                    pseudonym: alice_pseudonym.into(),
                    capabilities: Capability::NoRateControl | Capability::Segmentation | Capability::UsePIX,
                    surb_management: None,
                    return_path_options: RoutingOptions::Hops(1.try_into()?),
                    ..Default::default()
                },
            ),
            new_session_rx_bob.next(),
        ),
    )
    .await
    .map_err(|e| anyhow::anyhow!("timeout establishing the session: {e}"))?;
    let mut alice_session = alice_session?;
    let _bob_session = bob_session.ok_or(anyhow::anyhow!("bob must get an incoming session"))?;

    // Every re-send takes a SURB, which Bob counts and skips the re-send without, and Alice sends few
    // packets here. Keep-alives carrying SURBs, as hers do on the wire, keep him supplied for the wait.
    for _ in 0..64 {
        let keep_alive: ApplicationData = HoprStartProtocol::KeepAlive(KeepAliveMessage {
            session_id: alice_pseudonym,
            flags: KeepAliveFlag::BalancerState.into(),
            additional_data: 0,
        })
        .try_into()?;
        let saved = hopr_crypto_packet::prelude::HoprPacket::max_surbs_with_message(keep_alive.total_len());
        let mut incoming = ApplicationDataIn {
            data: keep_alive,
            packet_info: Default::default(),
        };
        incoming.packet_info.num_saved_surbs = saved;
        bob_mgr.dispatch_message(alice_pseudonym, incoming)?;
    }

    pin_mut!(pix_alice_rx);
    pin_mut!(pix_bob_rx);

    // Step 1 — the first cycle, committed and funded. Every `DepositNeeded` observer is *held* until
    // the end: dropping one reports `DepositObserverClosed`, which the supervisor counts as a lost
    // cycle, and that is not what this test is about.
    let HoprSessionOutPixEvent::ReadyToDeposit(alice_first) = tokio_time::timeout(DEADLINE, pix_alice_rx.next())
        .await
        .map_err(|e| anyhow::anyhow!("timeout waiting for alice's first ReadyToDeposit: {e}"))?
        .ok_or(anyhow::anyhow!("alice must get a pix event"))?
    else {
        anyhow::bail!("expected ReadyToDeposit for the first cycle");
    };
    let HoprSessionOutPixEvent::DepositNeeded(bob_first, mut first_observer) =
        tokio_time::timeout(DEADLINE, pix_bob_rx.next())
            .await
            .map_err(|e| anyhow::anyhow!("timeout waiting for bob's first DepositNeeded: {e}"))?
            .ok_or(anyhow::anyhow!("bob must get a pix event"))?
    else {
        anyhow::bail!("expected DepositNeeded for the first cycle");
    };
    assert_eq!(1, alice_first.ssa_id.ssa_index().get());
    assert_eq!(alice_first.deposit_address, bob_first.deposit_address);
    first_observer
        .send((
            PixAddressId::new(bob_first.ssa_id.pseudonym(), bob_first.ssa_id.ssa_index()),
            HoprBalance::new_base(1),
        ))
        .await
        .context("bob's observer for the first cycle must accept a deposit")?;
    let mut observers = vec![first_observer];

    // Step 2 — Alice's emission reaches the successor boundary, so the only gate left to refuse is
    // the one that counts what came back.
    for n in 1..=boundary as u32 {
        alice_generator.next_share(&alice_pseudonym, &n.to_be_bytes())?;
    }
    let progress = alice_generator
        .emission_progress(&alice_pseudonym)
        .context("alice must have committed the first cycle")?;
    assert!(
        progress.is_serving_last_committed() && progress.front_emitted >= boundary,
        "the fixture must satisfy the emission gate outright, got {progress:?}"
    );

    // Step 3 — Bob's reconstructor says the first cycle is almost recovered, so he asks for the next.
    let first_cycle = SsaId::new(alice_pseudonym, SsaIndex::new(1).context("non-zero")?);
    bob_mgr
        .dispatch_pix_event(HoprSessionInPixEvent::SsaAlmostRecovered(first_cycle))
        .await
        .context("bob must accept the early recovery signal")?;

    let requests_for = |index: u32| -> Vec<(Instant, ApplicationData)> {
        bob_requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(first, ..)| *first == index)
            .map(|(_, sent_at, data)| (*sent_at, data.clone()))
            .collect()
    };
    let commits_for = |index: u32| commit_counts.lock().unwrap().get(&index).copied().unwrap_or_default();

    // Step 4 — wait for Bob to have asked again after the delivery deadline he gave the batch, which is
    // the whole point. Before the re-send the successor's deadline expired 1.5 s in and it was retired;
    // with the first cycle still live that was a tolerated lost cycle, so the Session survived it, and
    // nothing here but the successor's registration shows the difference.
    //
    // Counted by when the requests arrived rather than as a rate, and polled for: the number that fit
    // into a fixed window is not a figure to lean on under instrumentation, but whether asking went on
    // past the delivery time is.
    let delivery_time = Duration::from_millis(1500);
    let late_resends = |resent: &[(Instant, ApplicationData)]| {
        resent.first().map_or(0, |(first_sent_at, _)| {
            resent
                .iter()
                .filter(|(sent_at, _)| *sent_at > *first_sent_at + delivery_time)
                .count()
        })
    };
    eventually(
        "bob to re-send the successor request twice after the delivery time has passed",
        || late_resends(&requests_for(2)) >= 2,
    )
    .await?;
    let resent = requests_for(2);
    for (_, request) in &resent {
        assert_eq!(
            (&resent[0].1.application_tag, &resent[0].1.plain_text),
            (&request.application_tag, &request.plain_text),
            "a re-send is the first request again, byte for byte"
        );
    }
    let second_cycle = SsaId::new(alice_pseudonym, SsaIndex::new(2).context("non-zero")?);
    assert!(
        bob_reconstructor
            .missing_commitment_runs(&second_cycle, 1)
            .is_some_and(|runs| !runs.is_empty()),
        "bob's registration for the successor must be alive and still waiting for its commitment: retired at the \
         delivery deadline it would be gone"
    );
    assert_eq!(
        0,
        commits_for(2),
        "alice refused the successor, so she committed nothing to it"
    );
    assert!(
        pix_alice_rx.next().now_or_never().is_none(),
        "and announced no deposit for it"
    );
    assert_eq!(
        0,
        session_errors.load(Ordering::Relaxed),
        "a refused successor must not cost either side the Session"
    );
    assert!(alice_mgr.active_sessions().contains(&alice_pseudonym));
    assert!(
        bob_mgr.active_sessions().contains(&alice_pseudonym),
        "bob's Session is still active"
    );

    // Step 5 — the service the gate was waiting for. Keep-alives stand in for Bob's returned data:
    // each one is a Start-protocol message arriving on an outgoing Session, which the Entry credits
    // as one returned packet.
    for level in 0..cycle_packets {
        let keep_alive: ApplicationData = HoprStartProtocol::KeepAlive(KeepAliveMessage {
            session_id: alice_pseudonym,
            flags: KeepAliveFlag::BalancerState.into(),
            additional_data: level,
        })
        .try_into()?;
        alice_mgr.dispatch_message(
            alice_pseudonym,
            ApplicationDataIn {
                data: keep_alive,
                packet_info: Default::default(),
            },
        )?;
    }

    // Step 6 — the next re-send is admitted.
    let HoprSessionOutPixEvent::ReadyToDeposit(alice_second) = tokio_time::timeout(DEADLINE, pix_alice_rx.next())
        .await
        .map_err(|e| anyhow::anyhow!("timeout waiting for alice's successor ReadyToDeposit: {e}"))?
        .ok_or(anyhow::anyhow!("alice must get a pix event"))?
    else {
        anyhow::bail!("expected ReadyToDeposit for the successor");
    };
    let HoprSessionOutPixEvent::DepositNeeded(bob_second, second_observer) =
        tokio_time::timeout(DEADLINE, pix_bob_rx.next())
            .await
            .map_err(|e| anyhow::anyhow!("timeout waiting for bob's successor DepositNeeded: {e}"))?
            .ok_or(anyhow::anyhow!("bob must get a pix event"))?
    else {
        anyhow::bail!("expected DepositNeeded for the successor");
    };
    observers.push(second_observer);
    assert_eq!(2, alice_second.ssa_id.ssa_index().get());
    assert_eq!(alice_second.ssa_id, bob_second.ssa_id);
    assert_eq!(
        alice_second.deposit_address, bob_second.deposit_address,
        "both sides must derive the one deposit address of the successor"
    );
    assert_eq!(
        vec![1, 2],
        *asked_of_the_pool.lock().unwrap(),
        "the pool is asked once per batch: the re-sends carried the stored deposit data"
    );

    eventually("the whole burst for the successor to have gone out", || {
        commits_for(2) >= commits_per_burst
    })
    .await?;
    assert_eq!(
        commits_per_burst,
        commits_for(2),
        "the admitted request is answered with exactly one burst of commitments"
    );
    assert_eq!(commits_per_burst, commits_for(1));

    // Step 7 — the same request again, and a stale one. Alice gets them as a late copy would arrive.
    let recorded = bob_requests.lock().unwrap().clone();
    let request_for_two = recorded
        .iter()
        .find(|(first, ..)| *first == 2)
        .map(|(.., data)| data.clone())
        .context("bob must have sent the successor request")?;
    let request_for_one = recorded
        .iter()
        .find(|(first, ..)| *first == 1)
        .map(|(.., data)| data.clone())
        .context("bob must have sent the opening request")?;
    // Read before the replays, so that what is compared below is a count taken before they could have
    // had any effect on Bob rather than one taken a moment before the comparison.
    let resends_before_replays = requests_for(2).len();
    for data in [request_for_two.clone(), request_for_two, request_for_one] {
        alice_mgr.dispatch_message(
            alice_pseudonym,
            ApplicationDataIn {
                data,
                packet_info: Default::default(),
            },
        )?;
    }

    // Bob stops asking once the Entry has answered. A re-send that was already on its way when the
    // answer landed may still turn up, so what is waited for is quiet: his last re-send, measured from
    // when it arrived, is many intervals old. If he never stopped there would always be a recent one
    // and this would run out its deadline instead. The wait is also what gives Alice time to handle
    // the three replayed requests before the negative assertions below.
    eventually("bob to stop re-sending the successor request", || {
        requests_for(2)
            .last()
            .is_some_and(|(sent_at, _)| sent_at.elapsed() > RESEND_INTERVAL * 10)
    })
    .await?;
    assert!(
        pix_alice_rx.next().now_or_never().is_none(),
        "neither a repeat nor a stale request may announce a deposit"
    );
    assert_eq!(
        commits_per_burst,
        commits_for(2),
        "nor burst the successor's commitment again"
    );
    assert_eq!(commits_per_burst, commits_for(1), "nor the first cycle's");
    // At most one: a re-send that was already in flight when the answer landed can still arrive, and
    // nothing in the exchange can rule that out. Anything past it would mean Bob kept asking.
    assert!(
        requests_for(2).len() <= resends_before_replays + 1,
        "once the Entry has answered, Bob stops asking: {} requests before the replays, {} after the quiet",
        resends_before_replays,
        requests_for(2).len()
    );
    assert_eq!(0, session_errors.load(Ordering::Relaxed));
    assert!(alice_mgr.active_sessions().contains(&alice_pseudonym));
    assert!(bob_mgr.active_sessions().contains(&alice_pseudonym));

    // Explicit, and after the last assertion on purpose — see the batched test above.
    drop(observers);

    alice_session.close().await?;
    for ah in ahs {
        ah.abort();
    }
    alice_sender.close_channel();
    bob_sender.close_channel();
    alice_handle.await??;
    bob_handle.await??;

    Ok(())
}

/// The Exit's first `SsaRequest` is lost on the way to the Entry, and the Session still commits. The acceptance test
/// of #8709.
///
/// The Exit sent the opening request once, over a SURB. A packet lost on that return path — through an announced
/// relayer that is offline, say — left the Entry with nothing to answer, and the Exit closed the Session on
/// `CommitmentTimeout` after `max_ssa_delivery_time`. The opening request is now sent again, with doubling gaps, until
/// the Entry has answered it.
///
/// ## Steps
/// 1. Bob's transport drops the first opening request, and every later one reaches Alice. Bob's resend interval is 200
///    ms and his delivery time 1.5 s, which the first re-send at 200 ms is well inside and the unrepaired Session would
///    not survive. The re-send cap is the shipping default of 2, so the gaps are 200 and 400 ms (re-sends at 200 and
///    600 ms).
/// 2. Alice receives the re-send, commits and announces one deposit: exactly one burst of commitments and one
///    `ReadyToDeposit`, and Bob verifies it and gets `DepositNeeded` with the same deposit address.
/// 3. The re-send is the dropped request byte for byte, and once Alice has answered, Bob stops asking.
/// 4. Nobody sent a `SessionError`, and both Sessions are alive past the delivery time the unrepaired Session would
///    have closed at.
///
/// Waits are on conditions with a generous deadline, like the successor test above; the assertions that something did
/// *not* happen come after the positive condition they depend on.
#[test(tokio::test)]
async fn a_lost_opening_request_is_resent_and_the_session_commits() -> Result<()> {
    lost_opening_request_scenario(2, true).await
}

/// The same loss, but the `StartSession` brought exactly the two SURBs that `SessionEstablished` and the first
/// `SsaRequest` then used, and nothing since has brought any: Bob counts his own control sends as consumed, so he sees
/// no SURB left. A re-send would hold up everything else his node originates while the return packet looks for
/// one, so it is skipped, and the Session ends on the deadline it was given.
#[test(tokio::test)]
async fn a_lost_opening_request_is_not_resent_once_the_handshake_spent_its_surbs() -> Result<()> {
    lost_opening_request_scenario(2, false).await
}

/// The body of the two tests above. `start_surbs` is the number of SURBs Alice's `StartSession` carries, and
/// `keep_alive` whether a keep-alive carrying more reaches Bob after establishment, as Alice's do on the wire; the
/// mock relays otherwise carry none.
async fn lost_opening_request_scenario(start_surbs: usize, keep_alive: bool) -> Result<()> {
    use std::{
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Instant,
    };

    use futures::FutureExt;

    let alice_pseudonym = HoprPseudonym::random();
    let bob_peer: Address = (&ChainKeypair::random()).into();

    let ssa_gen_config = SsaGeneratorConfig {
        polynomials_per_ssa: 64,
        threshold: 16,
        surplus_shares: 4,
    };
    let params = PixParams::try_from_config::<HoprPixSpec>(&ssa_gen_config)?;
    let commits_per_burst = (ssa_gen_config.polynomials_per_ssa as usize)
        .div_ceil(HoprStartProtocol::ssa_commit_chunking(&alice_pseudonym)?.max_constant_terms_per_message);

    let delivery_time = Duration::from_millis(1500);
    let alice_mgr = SessionManager::new(Default::default());
    let bob_mgr = SessionManager::new(SessionManagerConfig {
        pix_config: IncomingSessionPixConfig {
            quota_range: 0..=cycle_quota(&params),
            supervision: SupervisorConfig {
                ssa_request_resend_interval: RESEND_INTERVAL,
                max_ssa_delivery_time: delivery_time,
                commitment_recommit_interval: Duration::from_millis(500),
                // The cap is left at its shipping default: that default is what the test is about.
                ..Default::default()
            },
            ..Default::default()
        },
        ..Default::default()
    });

    // Every opening request Bob's transport was asked to send, dropped or not, and how many of them Alice got.
    let opening_requests: Arc<Mutex<Vec<(Instant, ApplicationData)>>> = Arc::new(Mutex::new(Vec::new()));
    let commit_count = Arc::new(AtomicUsize::new(0));
    let session_errors = Arc::new(AtomicUsize::new(0));

    let mut alice_transport = MockMsgSender::new();
    let mut bob_transport = MockMsgSender::new();

    let bob_mgr_relay = Arc::new(bob_mgr.clone());
    let commit_count_relay = commit_count.clone();
    let session_errors_alice = session_errors.clone();
    alice_transport
        .expect_send_message()
        .times(1..)
        .returning(move |_, data| {
            match HoprStartProtocol::try_from(data.data.clone()) {
                Ok(HoprStartProtocol::SsaCommit(commit)) if commit.ssa_index.get() == 1 => {
                    commit_count_relay.fetch_add(1, Ordering::Relaxed);
                }
                Ok(HoprStartProtocol::SessionError(_)) => {
                    session_errors_alice.fetch_add(1, Ordering::Relaxed);
                }
                _ => {}
            }
            let bob_mgr = bob_mgr_relay.clone();
            let saved = if matches!(
                HoprStartProtocol::try_from(data.data.clone()),
                Ok(HoprStartProtocol::StartSession(_))
            ) {
                start_surbs
            } else {
                0
            };
            Box::pin(async move {
                let mut incoming = ApplicationDataIn {
                    data: data.data,
                    packet_info: Default::default(),
                };
                incoming.packet_info.num_saved_surbs = saved;
                let _ = bob_mgr.dispatch_message(alice_pseudonym, incoming);
                Ok(())
            })
        });

    let alice_mgr_relay = Arc::new(alice_mgr.clone());
    let opening_requests_relay = opening_requests.clone();
    let session_errors_bob = session_errors.clone();
    bob_transport
        .expect_send_message()
        .times(1..)
        .returning(move |_, data| {
            let mut dropped = false;
            match HoprStartProtocol::try_from(data.data.clone()) {
                // The request for new SSAs, which the Exit sends and re-sends; a scoped retransmission
                // request carries a `missing` map instead and is not one. The first of them is lost.
                Ok(HoprStartProtocol::SsaRequest(request))
                    if request.missing.is_empty()
                        && request.commitments.keys().next().is_some_and(|i| i.get() == 1) =>
                {
                    let mut requests = opening_requests_relay.lock().unwrap();
                    dropped = requests.is_empty();
                    requests.push((Instant::now(), data.data.clone()));
                }
                Ok(HoprStartProtocol::SessionError(_)) => {
                    session_errors_bob.fetch_add(1, Ordering::Relaxed);
                }
                _ => {}
            }
            let alice_mgr = alice_mgr_relay.clone();
            Box::pin(async move {
                if !dropped {
                    let _ = alice_mgr.dispatch_message(
                        alice_pseudonym,
                        ApplicationDataIn {
                            data: data.data,
                            packet_info: Default::default(),
                        },
                    );
                }
                Ok(())
            })
        });

    let ssa_rec_config = SsaReconstructorConfig::default();
    let (pix_toolbox_alice, pix_alice_rx) = PixToolbox::new(
        SsaShareGenerator::new(ssa_gen_config).into(),
        SsaReconstructor::new(ssa_rec_config).into(),
    );
    let (pix_toolbox_bob, pix_bob_rx) = PixToolbox::new(
        SsaShareGenerator::new(ssa_gen_config).into(),
        SsaReconstructor::new(ssa_rec_config).into(),
    );
    let pix_bob_rx = answering_deposit_pool(pix_bob_rx, |_| Vec::new());

    let mut ahs = Vec::new();
    let (new_session_tx_alice, _) = futures::channel::mpsc::channel(1024);
    let (alice_sender, alice_handle) = mock_packet_planning(alice_transport);
    ahs.extend(alice_mgr.start(
        alice_sender.clone(),
        new_session_tx_alice,
        Some(pix_toolbox_alice),
        None,
    )?);

    let (new_session_tx_bob, new_session_rx_bob) = futures::channel::mpsc::channel(1024);
    let (bob_sender, bob_handle) = mock_packet_planning(bob_transport);
    ahs.extend(bob_mgr.start(bob_sender.clone(), new_session_tx_bob, Some(pix_toolbox_bob), None)?);

    let target = SealedHost::Plain("127.0.0.1:80".parse()?);
    pin_mut!(new_session_rx_bob);
    let (alice_session, bob_session) = tokio_time::timeout(
        DEADLINE,
        futures::future::join(
            alice_mgr.new_session(
                bob_peer,
                SessionTarget::TcpStream(target),
                SessionClientConfig {
                    pseudonym: alice_pseudonym.into(),
                    capabilities: Capability::NoRateControl | Capability::Segmentation | Capability::UsePIX,
                    surb_management: None,
                    return_path_options: RoutingOptions::Hops(1.try_into()?),
                    ..Default::default()
                },
            ),
            new_session_rx_bob.next(),
        ),
    )
    .await
    .map_err(|e| anyhow::anyhow!("timeout establishing the session: {e}"))?;
    let mut alice_session = alice_session?;
    let _bob_session = bob_session.ok_or(anyhow::anyhow!("bob must get an incoming session"))?;

    pin_mut!(pix_alice_rx);
    pin_mut!(pix_bob_rx);

    // Bob re-sends only over a SURB he holds. The handshake used the two the `StartSession` brought, so a
    // keep-alive carrying more, as Alice's do on the wire, is what leaves him a positive estimate.
    if keep_alive {
        let keep_alive: ApplicationData = HoprStartProtocol::KeepAlive(hopr_protocol_start::KeepAliveMessage {
            session_id: alice_pseudonym,
            flags: hopr_protocol_start::KeepAliveFlag::BalancerState.into(),
            additional_data: 0,
        })
        .try_into()?;
        let saved = hopr_crypto_packet::prelude::HoprPacket::max_surbs_with_message(keep_alive.total_len());
        let mut incoming = ApplicationDataIn {
            data: keep_alive,
            packet_info: Default::default(),
        };
        incoming.packet_info.num_saved_surbs = saved;
        bob_mgr.dispatch_message(alice_pseudonym, incoming)?;
    }

    // Without a SURB Bob skips the re-sends, so the dropped request is the only one and the Session ends
    // on the commitment deadline it was given.
    if !keep_alive {
        eventually("bob to close the Session on its commitment deadline", || {
            !bob_mgr.active_sessions().contains(&alice_pseudonym)
        })
        .await?;
        assert_eq!(
            1,
            opening_requests.lock().unwrap().len(),
            "bob holds no SURB, so the opening request is not re-sent"
        );
        assert!(
            pix_alice_rx.next().now_or_never().is_none(),
            "alice was never asked, so announced nothing"
        );
        for ah in ahs {
            ah.abort();
        }
        alice_sender.close_channel();
        bob_sender.close_channel();
        return Ok(());
    }

    // Step 2 — the re-send is admitted: one announcement on each side, naming one deposit address.
    let HoprSessionOutPixEvent::ReadyToDeposit(alice_ready) = tokio_time::timeout(DEADLINE, pix_alice_rx.next())
        .await
        .map_err(|e| anyhow::anyhow!("timeout waiting for alice's ReadyToDeposit: {e}"))?
        .ok_or(anyhow::anyhow!("alice must get a pix event"))?
    else {
        anyhow::bail!("expected ReadyToDeposit for the opening cycle");
    };
    // The observer is held to the end: dropping it reports `DepositObserverClosed`, which the supervisor
    // counts as a lost cycle, and that is not what this test is about.
    let HoprSessionOutPixEvent::DepositNeeded(bob_needs, _observer) = tokio_time::timeout(DEADLINE, pix_bob_rx.next())
        .await
        .map_err(|e| anyhow::anyhow!("timeout waiting for bob's DepositNeeded: {e}"))?
        .ok_or(anyhow::anyhow!("bob must get a pix event"))?
    else {
        anyhow::bail!("expected DepositNeeded for the opening cycle");
    };
    // Re-sends stop on the first `CommitmentProgress`, which precedes the verification that produced
    // `DepositNeeded`, so at most one re-send already handed to the driver can still turn up after this.
    let answered_at_count = opening_requests.lock().unwrap().len();
    assert_eq!(1, alice_ready.ssa_id.ssa_index().get());
    assert_eq!(alice_ready.ssa_id, bob_needs.ssa_id);
    assert_eq!(
        alice_ready.deposit_address, bob_needs.deposit_address,
        "both sides must derive the one deposit address"
    );

    eventually("the whole burst of commitments to have gone out", || {
        commit_count.load(Ordering::Relaxed) >= commits_per_burst
    })
    .await?;

    // Step 3 — the re-send is the dropped request again, and Bob stops once Alice has answered. A re-send
    // that was already on its way when the answer landed may still turn up, so what is waited for is
    // quiet: the last request is many intervals old.
    eventually("bob to stop re-sending the opening request", || {
        let requests = opening_requests.lock().unwrap();
        requests.len() >= 2
            && requests
                .last()
                .is_some_and(|(at, _)| at.elapsed() > RESEND_INTERVAL * 10)
    })
    .await?;
    let requests = opening_requests.lock().unwrap().clone();
    for (_, request) in &requests {
        assert_eq!(
            (&requests[0].1.application_tag, &requests[0].1.plain_text),
            (&request.application_tag, &request.plain_text),
            "every re-send is the dropped request again, byte for byte"
        );
    }
    // The dropped one and at least one re-send; no more than one past what Bob had sent when the Entry's
    // answer reached him; and never more than the cap allows. No assumption is made about how fast the
    // answer arrives.
    assert!(requests.len() >= 2, "bob must have re-sent the dropped request");
    assert!(
        requests.len() <= answered_at_count + 1,
        "bob kept asking after the Entry answered: {answered_at_count} requests when it did, {} after the quiet",
        requests.len()
    );
    assert!(
        requests.len() <= 1 + SupervisorConfig::default().max_opening_ssa_request_resends as usize,
        "bob sent more requests than the cap allows: {}",
        requests.len()
    );

    // Step 4 — nothing more was announced or sent, and the Session outlived the delivery time at which the
    // unrepaired one closes.
    assert!(
        requests[0].0.elapsed() > delivery_time,
        "the quiet above outlasts the delivery time the first request was given"
    );
    assert!(
        pix_alice_rx.next().now_or_never().is_none(),
        "a repeat of the request must not announce a second deposit"
    );
    assert_eq!(
        commits_per_burst,
        commit_count.load(Ordering::Relaxed),
        "the opening cycle is committed exactly once"
    );
    assert_eq!(0, session_errors.load(Ordering::Relaxed));
    assert!(alice_mgr.active_sessions().contains(&alice_pseudonym));
    assert!(
        bob_mgr.active_sessions().contains(&alice_pseudonym),
        "bob's Session is still active"
    );

    alice_session.close().await?;
    for ah in ahs {
        ah.abort();
    }
    alice_sender.close_channel();
    bob_sender.close_channel();
    alice_handle.await??;
    bob_handle.await??;

    Ok(())
}

/// The Exit's first `SessionEstablished` is lost on the way back, and the Entry's repeated `StartSession` recovers the
/// Session instead of a new attempt under a new pseudonym (#8728).
///
/// ## Steps
/// 1. Bob's transport drops the first `SessionEstablished`. Alice repeats her `StartSession` every 200 ms or so, and
///    waits far longer than that.
/// 2. `new_session` succeeds under the first pseudonym. Bob answered the repeat with `SessionEstablished` alone: he
///    holds exactly one Session, Alice got one `ReadyToDeposit` and Bob one `DepositNeeded`, and no `SessionError` was
///    sent.
#[test(tokio::test)]
async fn a_lost_session_established_is_recovered_by_repeating_the_start_session() -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let alice_pseudonym = HoprPseudonym::random();
    let bob_peer: Address = (&ChainKeypair::random()).into();

    let ssa_gen_config = SsaGeneratorConfig {
        polynomials_per_ssa: 64,
        threshold: 16,
        surplus_shares: 4,
    };
    let params = PixParams::try_from_config::<HoprPixSpec>(&ssa_gen_config)?;

    let alice_mgr = SessionManager::new(SessionManagerConfig {
        initiation_timeout_base: Duration::from_secs(5),
        initiation_resend_interval: Duration::from_millis(200),
        ..Default::default()
    });
    let bob_mgr = SessionManager::new(SessionManagerConfig {
        pix_config: IncomingSessionPixConfig {
            quota_range: 0..=cycle_quota(&params),
            ..Default::default()
        },
        ..Default::default()
    });

    let established_sent = Arc::new(AtomicUsize::new(0));
    let session_errors = Arc::new(AtomicUsize::new(0));

    let mut alice_transport = MockMsgSender::new();
    let mut bob_transport = MockMsgSender::new();

    let bob_mgr_relay = Arc::new(bob_mgr.clone());
    let session_errors_alice = session_errors.clone();
    alice_transport
        .expect_send_message()
        .times(1..)
        .returning(move |_, data| {
            let msg = HoprStartProtocol::try_from(data.data.clone());
            if matches!(msg, Ok(HoprStartProtocol::SessionError(_))) {
                session_errors_alice.fetch_add(1, Ordering::Relaxed);
            }
            // Each StartSession, repeats included, brings the SURBs the Exit answers over.
            let saved = if matches!(msg, Ok(HoprStartProtocol::StartSession(_))) {
                2
            } else {
                0
            };
            let bob_mgr = bob_mgr_relay.clone();
            Box::pin(async move {
                let mut incoming = ApplicationDataIn {
                    data: data.data,
                    packet_info: Default::default(),
                };
                incoming.packet_info.num_saved_surbs = saved;
                let _ = bob_mgr.dispatch_message(alice_pseudonym, incoming);
                Ok(())
            })
        });

    let alice_mgr_relay = Arc::new(alice_mgr.clone());
    let established_relay = established_sent.clone();
    let session_errors_bob = session_errors.clone();
    bob_transport
        .expect_send_message()
        .times(1..)
        .returning(move |_, data| {
            let mut dropped = false;
            match HoprStartProtocol::try_from(data.data.clone()) {
                // Only the first one is lost.
                Ok(HoprStartProtocol::SessionEstablished(_)) => {
                    dropped = established_relay.fetch_add(1, Ordering::Relaxed) == 0;
                }
                Ok(HoprStartProtocol::SessionError(_)) => {
                    session_errors_bob.fetch_add(1, Ordering::Relaxed);
                }
                _ => {}
            }
            let alice_mgr = alice_mgr_relay.clone();
            Box::pin(async move {
                if !dropped {
                    let _ = alice_mgr.dispatch_message(
                        alice_pseudonym,
                        ApplicationDataIn {
                            data: data.data,
                            packet_info: Default::default(),
                        },
                    );
                }
                Ok(())
            })
        });

    let ssa_rec_config = SsaReconstructorConfig::default();
    let (pix_toolbox_alice, pix_alice_rx) = PixToolbox::new(
        SsaShareGenerator::new(ssa_gen_config).into(),
        SsaReconstructor::new(ssa_rec_config).into(),
    );
    let (pix_toolbox_bob, pix_bob_rx) = PixToolbox::new(
        SsaShareGenerator::new(ssa_gen_config).into(),
        SsaReconstructor::new(ssa_rec_config).into(),
    );
    let pix_bob_rx = answering_deposit_pool(pix_bob_rx, |_| Vec::new());

    let mut ahs = Vec::new();
    let (new_session_tx_alice, _) = futures::channel::mpsc::channel(1024);
    let (alice_sender, alice_handle) = mock_packet_planning(alice_transport);
    ahs.extend(alice_mgr.start(
        alice_sender.clone(),
        new_session_tx_alice,
        Some(pix_toolbox_alice),
        None,
    )?);
    let (new_session_tx_bob, new_session_rx_bob) = futures::channel::mpsc::channel(1024);
    let (bob_sender, bob_handle) = mock_packet_planning(bob_transport);
    ahs.extend(bob_mgr.start(bob_sender.clone(), new_session_tx_bob, Some(pix_toolbox_bob), None)?);

    let target = SealedHost::Plain("127.0.0.1:80".parse()?);
    pin_mut!(new_session_rx_bob);
    let (alice_session, bob_session) = tokio_time::timeout(
        DEADLINE,
        futures::future::join(
            alice_mgr.new_session(
                bob_peer,
                SessionTarget::TcpStream(target),
                SessionClientConfig {
                    pseudonym: alice_pseudonym.into(),
                    capabilities: Capability::NoRateControl | Capability::Segmentation | Capability::UsePIX,
                    surb_management: None,
                    return_path_options: RoutingOptions::Hops(1.try_into()?),
                    ..Default::default()
                },
            ),
            new_session_rx_bob.next(),
        ),
    )
    .await
    .map_err(|e| anyhow::anyhow!("timeout establishing the session: {e}"))?;
    let alice_session = alice_session.context("the repeated StartSession must recover the Session")?;
    let _bob_session = bob_session.ok_or(anyhow::anyhow!("bob must get an incoming session"))?;

    pin_mut!(pix_alice_rx);
    pin_mut!(pix_bob_rx);
    let HoprSessionOutPixEvent::ReadyToDeposit(_) = tokio_time::timeout(DEADLINE, pix_alice_rx.next())
        .await
        .context("timeout waiting for alice's ReadyToDeposit")?
        .ok_or(anyhow::anyhow!("alice must get a pix event"))?
    else {
        anyhow::bail!("expected ReadyToDeposit for the opening cycle");
    };
    let HoprSessionOutPixEvent::DepositNeeded(_, _observer) = tokio_time::timeout(DEADLINE, pix_bob_rx.next())
        .await
        .context("timeout waiting for bob's DepositNeeded")?
        .ok_or(anyhow::anyhow!("bob must get a pix event"))?
    else {
        anyhow::bail!("expected DepositNeeded for the opening cycle");
    };

    assert!(
        established_sent.load(Ordering::Relaxed) >= 2,
        "the first answer was lost and one more sent"
    );
    assert_eq!(
        vec![alice_pseudonym],
        bob_mgr.active_sessions(),
        "bob holds the one Session"
    );
    assert!(alice_mgr.active_sessions().contains(&alice_pseudonym));
    assert_eq!(0, session_errors.load(Ordering::Relaxed));

    for ah in ahs {
        ah.abort();
    }
    drop(alice_session);
    alice_sender.close_channel();
    bob_sender.close_channel();
    alice_handle.await??;
    bob_handle.await??;
    Ok(())
}

/// A deposit pool that answers late must not eat into the registration the Entry's answer is matched against.
///
/// The Exit registers its commitments, then waits for the pool, and only then sends the request and starts the
/// commitment deadline. With a registration lifetime of 1.8 s, a delivery time of 1.5 s and a pool answering after 1.7
/// s, the registration was nearly gone when the request went out; the Entry's commitment, 350 ms later and well inside
/// the deadline, found nothing to match and the Exit closed the Session after the Entry was told to deposit. The Exit
/// now refreshes the registration just before the send, so the answer has the whole lifetime. With a pool slower than
/// the lifetime itself the registration is gone and nothing is sent at all.
///
/// `commit_delay` is how long Alice's commitments take to reach Bob. Returns whether Bob received `DepositNeeded`, how
/// many requests went on the wire and whether any `SessionError` was sent.
async fn slow_pool_scenario(pool_delay: Duration, commit_delay: Duration) -> Result<(bool, usize, usize)> {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    let alice_pseudonym = HoprPseudonym::random();
    let bob_peer: Address = (&ChainKeypair::random()).into();
    let ssa_gen_config = SsaGeneratorConfig {
        polynomials_per_ssa: 64,
        threshold: 16,
        surplus_shares: 4,
    };
    let params = PixParams::try_from_config::<HoprPixSpec>(&ssa_gen_config)?;

    let alice_mgr = SessionManager::new(Default::default());
    let bob_mgr = SessionManager::new(SessionManagerConfig {
        pix_config: IncomingSessionPixConfig {
            quota_range: 0..=cycle_quota(&params),
            supervision: SupervisorConfig {
                ssa_request_resend_interval: RESEND_INTERVAL,
                max_ssa_delivery_time: Duration::from_millis(1500),
                commitment_recommit_interval: Duration::from_millis(500),
                ..Default::default()
            },
            ..Default::default()
        },
        ..Default::default()
    });

    let requests = Arc::new(Mutex::new(0usize));
    let session_errors = Arc::new(AtomicUsize::new(0));
    let mut alice_transport = MockMsgSender::new();
    let mut bob_transport = MockMsgSender::new();

    let bob_mgr_relay = Arc::new(bob_mgr.clone());
    let session_errors_alice = session_errors.clone();
    alice_transport
        .expect_send_message()
        .times(1..)
        .returning(move |_, data| {
            let decoded = HoprStartProtocol::try_from(data.data.clone());
            let delay = match &decoded {
                Ok(HoprStartProtocol::SsaCommit(_)) => commit_delay,
                _ => Duration::ZERO,
            };
            if matches!(decoded, Ok(HoprStartProtocol::SessionError(_))) {
                session_errors_alice.fetch_add(1, Ordering::Relaxed);
            }
            // The SURBs Bob needs for his control sends, which the mock relays do not bring.
            let saved = hopr_crypto_packet::prelude::HoprPacket::max_surbs_with_message(data.data.total_len());
            let bob_mgr = bob_mgr_relay.clone();
            Box::pin(async move {
                if !delay.is_zero() {
                    tokio_time::sleep(delay).await;
                }
                let mut incoming = ApplicationDataIn {
                    data: data.data,
                    packet_info: Default::default(),
                };
                incoming.packet_info.num_saved_surbs = saved;
                let _ = bob_mgr.dispatch_message(alice_pseudonym, incoming);
                Ok(())
            })
        });

    let alice_mgr_relay = Arc::new(alice_mgr.clone());
    let requests_relay = requests.clone();
    let session_errors_bob = session_errors.clone();
    bob_transport
        .expect_send_message()
        .times(0..)
        .returning(move |_, data| {
            match HoprStartProtocol::try_from(data.data.clone()) {
                Ok(HoprStartProtocol::SsaRequest(request)) if request.missing.is_empty() => {
                    *requests_relay.lock().unwrap() += 1;
                }
                Ok(HoprStartProtocol::SessionError(_)) => {
                    session_errors_bob.fetch_add(1, Ordering::Relaxed);
                }
                _ => {}
            }
            let alice_mgr = alice_mgr_relay.clone();
            Box::pin(async move {
                let _ = alice_mgr.dispatch_message(
                    alice_pseudonym,
                    ApplicationDataIn {
                        data: data.data,
                        packet_info: Default::default(),
                    },
                );
                Ok(())
            })
        });

    // Bob's registrations idle out after 1.8 s, which his 1.5 s delivery window fits inside.
    let bob_rec_config = SsaReconstructorConfig {
        incomplete_commitment_lifetime: Duration::from_millis(1800),
        ..Default::default()
    };
    let (pix_toolbox_alice, _pix_alice_rx) = PixToolbox::new(
        SsaShareGenerator::new(ssa_gen_config).into(),
        SsaReconstructor::new(SsaReconstructorConfig::default()).into(),
    );
    let (pix_toolbox_bob, pix_bob_rx) = PixToolbox::new(
        SsaShareGenerator::new(ssa_gen_config).into(),
        SsaReconstructor::new(bob_rec_config).into(),
    );
    let pix_bob_rx = answering_deposit_pool_after(pix_bob_rx, pool_delay, |_| Vec::new());

    let mut ahs = Vec::new();
    let (new_session_tx_alice, _) = futures::channel::mpsc::channel(1024);
    let (alice_sender, alice_handle) = mock_packet_planning(alice_transport);
    ahs.extend(alice_mgr.start(
        alice_sender.clone(),
        new_session_tx_alice,
        Some(pix_toolbox_alice),
        None,
    )?);
    let (new_session_tx_bob, new_session_rx_bob) = futures::channel::mpsc::channel(1024);
    let (bob_sender, bob_handle) = mock_packet_planning(bob_transport);
    ahs.extend(bob_mgr.start(bob_sender.clone(), new_session_tx_bob, Some(pix_toolbox_bob), None)?);

    let target = SealedHost::Plain("127.0.0.1:80".parse()?);
    pin_mut!(new_session_rx_bob);
    let (alice_session, bob_session) = tokio_time::timeout(
        DEADLINE,
        futures::future::join(
            alice_mgr.new_session(
                bob_peer,
                SessionTarget::TcpStream(target),
                SessionClientConfig {
                    pseudonym: alice_pseudonym.into(),
                    capabilities: Capability::NoRateControl | Capability::Segmentation | Capability::UsePIX,
                    surb_management: None,
                    return_path_options: RoutingOptions::Hops(1.try_into()?),
                    ..Default::default()
                },
            ),
            new_session_rx_bob.next(),
        ),
    )
    .await
    .map_err(|e| anyhow::anyhow!("timeout establishing the session: {e}"))?;
    let mut alice_session = alice_session?;
    let _bob_session = bob_session.ok_or(anyhow::anyhow!("bob must get an incoming session"))?;
    pin_mut!(pix_bob_rx);

    // Either Bob is told to deposit, or his Session ends: both are well inside the deadline.
    let needed = {
        use futures::FutureExt;
        let mut got = false;
        let end = std::time::Instant::now() + Duration::from_secs(8);
        while std::time::Instant::now() < end {
            if let Some(Some(HoprSessionOutPixEvent::DepositNeeded(..))) = pix_bob_rx.next().now_or_never() {
                got = true;
                break;
            }
            if !bob_mgr.active_sessions().contains(&alice_pseudonym) {
                break;
            }
            tokio_time::sleep(POLL).await;
        }
        got
    };
    let result = (
        needed,
        *requests.lock().unwrap(),
        session_errors.load(Ordering::Relaxed),
    );

    let _ = alice_session.close().await;
    for ah in ahs {
        ah.abort();
    }
    alice_sender.close_channel();
    bob_sender.close_channel();
    let _ = alice_handle.await;
    let _ = bob_handle.await;
    Ok(result)
}

/// A pool answering at 1.7 s against a registration lifetime of 1.8 s, with the Entry's commitment arriving 350 ms
/// after the request: the Session commits and nobody sends a `SessionError`.
#[test(tokio::test)]
async fn a_slow_deposit_pool_does_not_cost_the_request_its_registration() -> Result<()> {
    let (needed, requests, session_errors) =
        slow_pool_scenario(Duration::from_millis(1700), Duration::from_millis(350)).await?;
    assert!(
        needed,
        "bob must be told to deposit once the Entry's commitment arrived"
    );
    assert!(requests >= 1, "the request went out");
    assert_eq!(0, session_errors, "the Session is not lost to a lapsed registration");
    Ok(())
}

/// A pool slower than the registration's lifetime itself: the registration lapsed while it answered, so nothing is
/// sent, and the Session ends rather than inviting an answer it cannot match.
#[test(tokio::test)]
async fn a_deposit_pool_slower_than_the_registration_lifetime_sends_nothing() -> Result<()> {
    let (needed, requests, session_errors) = slow_pool_scenario(Duration::from_millis(2500), Duration::ZERO).await?;
    assert!(!needed, "no request went out, so there is nothing to deposit");
    assert_eq!(
        0, requests,
        "no SsaRequest may go on the wire for a registration that lapsed"
    );
    assert_eq!(
        1, session_errors,
        "the Entry is told, as for any other failure of the Exit's own pool"
    );
    Ok(())
}

/// An Exit batching above the Entry's cap must fail fast on a `SessionError`, not linger until its own
/// deposit kill switch fires.
///
/// The batch size is not negotiated — the Entry does not advertise its cap in
/// `StartSession.additional_data` — so this misconfiguration is reachable and, without the `SessionError`, silent: the
/// Exit has armed its kill switches, will never receive an `SsaCommit`, and has no event that could
/// make it re-request. It would serve the Session unincentivized for
/// `ssas_per_request × (max_deposit_wait + max_ssa_delivery_time)` — 240 s at the defaults used here —
/// and then blame the deposit.
///
/// ## Steps
/// 1. Bob (Exit) derives a batch of 3 SSAs from its accepted quota range; Alice (Entry) accepts at most 1, so the very
///    first request is refused.
/// 2. Both transports relay Start protocol messages to the peer manager, counting `SessionError`s.
/// 3. Alice sends exactly one `SessionError` and drops her half of the Session.
/// 4. Bob's `handle_session_error` closes his half too. The 2 s bound is the whole point: Bob's kill-switch window is
///    240 s, so closing this quickly can only be the `SessionError` doing it.
#[test(tokio::test)]
async fn entry_refusing_an_oversized_batch_tears_down_both_halves_promptly() -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let alice_pseudonym = HoprPseudonym::random();
    let bob_peer: Address = (&ChainKeypair::random()).into();

    let ssa_gen_config = SsaGeneratorConfig {
        polynomials_per_ssa: 8,
        threshold: 2,
        surplus_shares: 2,
    };
    let params = PixParams::try_from_config::<HoprPixSpec>(&ssa_gen_config)?;
    let quota_per_ssa = cycle_quota(&params);
    let accepted_batch_quota = 3 * quota_per_ssa;

    // Alice accepts 1, Bob asks for 3 — the mismatch this test is about.
    let alice_mgr = SessionManager::new(SessionManagerConfig {
        max_ssas_per_ssa_request: 1,
        ..Default::default()
    });
    let bob_mgr = SessionManager::new(SessionManagerConfig {
        pix_config: IncomingSessionPixConfig {
            quota_range: accepted_batch_quota..=accepted_batch_quota,
            supervision: SupervisorConfig {
                ssas_per_request: 3,
                // Deadlines left at their defaults, so the scaled commitment window is 3 × 20 s and the
                // scaled deposit window 3 × 60 s — neither can be what closes the Session inside the
                // assertions below.
                ..Default::default()
            },
            ..Default::default()
        },
        ..Default::default()
    });

    let alice_session_errors = Arc::new(AtomicUsize::new(0));
    let alice_session_errors_tx = alice_session_errors.clone();
    let bob_mgr_relay = Arc::new(bob_mgr.clone());
    let mut alice_transport = MockMsgSender::new();
    alice_transport
        .expect_send_message()
        .times(1..)
        .returning(move |_, data| {
            if msg_type(&data, StartProtocolDiscriminants::SessionError) {
                alice_session_errors_tx.fetch_add(1, Ordering::Relaxed);
            }
            let bob_mgr_relay = bob_mgr_relay.clone();
            Box::pin(async move {
                let _ = bob_mgr_relay.dispatch_message(
                    alice_pseudonym,
                    ApplicationDataIn {
                        data: data.data,
                        packet_info: Default::default(),
                    },
                );
                Ok(())
            })
        });

    let alice_mgr_relay = Arc::new(alice_mgr.clone());
    let mut bob_transport = MockMsgSender::new();
    bob_transport
        .expect_send_message()
        .times(1..)
        .returning(move |_, data| {
            let alice_mgr_relay = alice_mgr_relay.clone();
            Box::pin(async move {
                let _ = alice_mgr_relay.dispatch_message(
                    alice_pseudonym,
                    ApplicationDataIn {
                        data: data.data,
                        packet_info: Default::default(),
                    },
                );
                Ok(())
            })
        });

    let ssa_rec_config = SsaReconstructorConfig::default();
    let (pix_toolbox_alice, _pix_alice_rx) = PixToolbox::new(
        SsaShareGenerator::new(ssa_gen_config).into(),
        SsaReconstructor::new(ssa_rec_config).into(),
    );
    let (pix_toolbox_bob, pix_bob_rx) = PixToolbox::new(
        SsaShareGenerator::new(ssa_gen_config).into(),
        SsaReconstructor::new(ssa_rec_config).into(),
    );
    // Bob is the Exit: without a pool answering his deposit-data request, his SSA request waits out
    // `DEPOSIT_DATA_REQUEST_TIMEOUT` and the refusal this test times would land after the deadline it
    // asserts. The events themselves are not read here — only the answering is needed.
    let _pix_bob_rx = answering_deposit_pool(pix_bob_rx, |_| Vec::new());

    let mut ahs = Vec::new();
    let (new_session_tx_alice, _) = futures::channel::mpsc::channel(1024);
    let (alice_sender, alice_handle) = mock_packet_planning(alice_transport);
    ahs.extend(alice_mgr.start(
        alice_sender.clone(),
        new_session_tx_alice,
        Some(pix_toolbox_alice),
        None,
    )?);

    let (new_session_tx_bob, new_session_rx_bob) = futures::channel::mpsc::channel(1024);
    let (bob_sender, bob_handle) = mock_packet_planning(bob_transport);
    ahs.extend(bob_mgr.start(bob_sender.clone(), new_session_tx_bob, Some(pix_toolbox_bob), None)?);

    let _notifications = tokio::spawn(async move {
        pin_mut!(new_session_rx_bob);
        while let Some(_session) = new_session_rx_bob.next().await {}
    });

    // Establishment itself may or may not complete before the refusal lands — the refusal is racing
    // `new_session`'s return, and either interleaving is fine. The end state is what matters.
    let established = tokio::time::timeout(
        Duration::from_secs(5),
        alice_mgr.new_session(
            bob_peer,
            SessionTarget::TcpStream(SealedHost::Plain("127.0.0.1:80".parse()?)),
            SessionClientConfig {
                pseudonym: alice_pseudonym.into(),
                capabilities: Capability::NoRateControl | Capability::Segmentation | Capability::UsePIX,
                surb_management: None,
                return_path_options: RoutingOptions::Hops(1.try_into()?),
                ..Default::default()
            },
        ),
    )
    .await
    .map_err(|e| anyhow::anyhow!("timeout: {e}"))?;
    tracing::info!(?established, "new_session returned");

    // Both halves must be gone well inside Bob's 240 s kill-switch window.
    let closed = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if alice_mgr.active_sessions().is_empty() && bob_mgr.active_sessions().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        closed.is_ok(),
        "both halves must close on the refusal, not on the deposit timeout — entry: {:?}, exit: {:?}",
        alice_mgr.active_sessions(),
        bob_mgr.active_sessions()
    );

    assert_eq!(
        1,
        alice_session_errors.load(Ordering::Relaxed),
        "the Entry must tell the Exit exactly once why the batch was refused"
    );

    for ah in ahs {
        ah.abort();
    }
    alice_sender.close_channel();
    bob_sender.close_channel();
    alice_handle.await??;
    bob_handle.await??;

    Ok(())
}

/// End-to-end proof of the feature in #8376: one Exit, one Entry, the same offer both times, and
/// the **Session target** deciding whether the Session is served.
///
/// The unit tests around `handle_incoming_session_initiation` fix the decision and vary the offer.
/// This runs the whole Start exchange between two managers instead, so it also covers the parts
/// those cannot reach: that the Exit asks before it replies, that a waived target establishes with
/// no SSA exchange at all, and that a refused one reaches the *Entry* as a `Rejected` error rather
/// than as a timeout.
///
/// ## Steps
/// 1. Bob (Exit) enforces PIX node-wide, and installs an admission handler that waives it for one target and leaves the
///    node's terms in place for every other.
/// 2. Alice (Entry) opens a Session to the waived target offering no PIX. It establishes, and Bob emits no `SsaRequest`
///    — a waived Session must cost the Entry no deposit round trip.
/// 3. Alice opens a second Session, byte-for-byte the same offer, to a different target. Bob refuses it and Alice's
///    `new_session` returns `Rejected(UnacceptablePixParams)`.
/// 4. Alice is asked nothing throughout: admission is an Exit-side question, and Alice runs the same handler to prove
///    her own outgoing Sessions never reach it.
#[test(tokio::test)]
async fn the_session_target_decides_whether_the_exit_serves_a_session() -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use hopr_api::node::{SessionAdmissionDecision, SessionAdmissionRequest};
    use hopr_transport_session::SessionAdmissionReply;

    let free_target = SessionTarget::TcpStream(SealedHost::Plain("10.0.0.1:80".parse()?));
    let paid_target = SessionTarget::TcpStream(SealedHost::Plain("10.0.0.2:80".parse()?));

    // Alice enforces nothing and admits nothing — she is the Entry.
    let alice_mgr = SessionManager::new(SessionManagerConfig::default());
    let bob_mgr = SessionManager::new(SessionManagerConfig {
        pix_config: IncomingSessionPixConfig {
            enforce_pix: true,
            ..Default::default()
        },
        ..Default::default()
    });

    // One handler, driven by the target alone.
    let free_for_handler = free_target.clone();
    let bob_admissions = Arc::new(AtomicUsize::new(0));
    let bob_admissions_in_handler = bob_admissions.clone();
    let (bob_admission_tx, mut bob_admission_rx) =
        futures::channel::mpsc::channel::<(SessionAdmissionRequest, SessionAdmissionReply)>(4);
    let bob_admission_task = tokio::task::spawn(async move {
        while let Some((request, reply)) = bob_admission_rx.next().await {
            bob_admissions_in_handler.fetch_add(1, Ordering::Relaxed);
            let decision = if request.target == free_for_handler {
                SessionAdmissionDecision::default().with_enforce_pix(false)
            } else {
                SessionAdmissionDecision::default()
            };
            let _: Result<_, _> = reply.send(Ok(decision));
        }
    });

    // Installed on Alice too, purely to assert it is never consulted for an outgoing Session.
    let alice_admissions = Arc::new(AtomicUsize::new(0));
    let alice_admissions_in_handler = alice_admissions.clone();
    let (alice_admission_tx, mut alice_admission_rx) =
        futures::channel::mpsc::channel::<(SessionAdmissionRequest, SessionAdmissionReply)>(4);
    let alice_admission_task = tokio::task::spawn(async move {
        while let Some((_request, reply)) = alice_admission_rx.next().await {
            alice_admissions_in_handler.fetch_add(1, Ordering::Relaxed);
            let _: Result<_, _> = reply.send(Ok(SessionAdmissionDecision::default()));
        }
    });

    let ssa_requests = Arc::new(AtomicUsize::new(0));

    // `dispatch_message` needs the pseudonym of the Session a message belongs to, and the relay
    // closures outlive both Sessions, so the current one is shared rather than captured.
    //
    // Read *synchronously, as the message is produced*, not inside the future that delivers it. The
    // two phases below swap this cell between them, and reading it at delivery time would tag a
    // first-Session message still in flight with the second Session's pseudonym. Reading at
    // production time pins each message to the phase that created it, whatever order they arrive
    // in — a sync mutex, held for the read alone and never across an await.
    let live_pseudonym = Arc::new(std::sync::Mutex::new(HoprPseudonym::random()));

    let bob_mgr_relay = Arc::new(bob_mgr.clone());
    let alice_relay_pseudonym = live_pseudonym.clone();
    let mut alice_transport = MockMsgSender::new();
    alice_transport
        .expect_send_message()
        .times(1..)
        .returning(move |_, data| {
            let bob_mgr_relay = bob_mgr_relay.clone();
            let pseudonym = *alice_relay_pseudonym.lock().expect("relay pseudonym lock");
            Box::pin(async move {
                let _ = bob_mgr_relay.dispatch_message(
                    pseudonym,
                    ApplicationDataIn {
                        data: data.data,
                        packet_info: Default::default(),
                    },
                );
                Ok(())
            })
        });

    let alice_mgr_relay = Arc::new(alice_mgr.clone());
    let ssa_requests_seen = ssa_requests.clone();
    let bob_relay_pseudonym = live_pseudonym.clone();
    let mut bob_transport = MockMsgSender::new();
    bob_transport
        .expect_send_message()
        .times(1..)
        .returning(move |_, data| {
            if msg_type(&data, StartProtocolDiscriminants::SsaRequest) {
                ssa_requests_seen.fetch_add(1, Ordering::Relaxed);
            }
            let alice_mgr_relay = alice_mgr_relay.clone();
            let pseudonym = *bob_relay_pseudonym.lock().expect("relay pseudonym lock");
            Box::pin(async move {
                let _ = alice_mgr_relay.dispatch_message(
                    pseudonym,
                    ApplicationDataIn {
                        data: data.data,
                        packet_info: Default::default(),
                    },
                );
                Ok(())
            })
        });

    let (alice_sender, alice_handle) = mock_packet_planning(alice_transport);
    let (bob_sender, bob_handle) = mock_packet_planning(bob_transport);

    let (new_session_tx_alice, _alice_incoming) = futures::channel::mpsc::channel(1);
    alice_mgr.start(
        alice_sender.clone(),
        new_session_tx_alice,
        None,
        Some(alice_admission_tx),
    )?;

    let (new_session_tx_bob, new_session_rx_bob) = futures::channel::mpsc::channel(1);
    bob_mgr.start(bob_sender.clone(), new_session_tx_bob, None, Some(bob_admission_tx))?;

    let bob_peer: Address = (&ChainKeypair::random()).into();
    pin_mut!(new_session_rx_bob);

    // ── 1. The waived target establishes, on an offer carrying no PIX at all ──────────────────
    let free_pseudonym = HoprPseudonym::random();
    *live_pseudonym.lock().expect("relay pseudonym lock") = free_pseudonym;

    let (alice_session, bob_incoming) = tokio_time::timeout(
        Duration::from_secs(2),
        futures::future::join(
            alice_mgr.new_session(
                bob_peer,
                free_target.clone(),
                SessionClientConfig {
                    pseudonym: free_pseudonym.into(),
                    capabilities: Capability::Segmentation.into(),
                    surb_management: None,
                    ..Default::default()
                },
            ),
            new_session_rx_bob.next(),
        ),
    )
    .await
    .map_err(|e| anyhow::anyhow!("the waived target should have established: {e}"))?;

    let mut alice_session = alice_session?;
    let bob_incoming = bob_incoming.ok_or_else(|| anyhow::anyhow!("bob must get an incoming session"))?;
    assert_eq!(
        bob_incoming.target, free_target,
        "bob must be handed the target he admitted"
    );
    assert_eq!(
        ssa_requests.load(Ordering::Relaxed),
        0,
        "a waived session must cost the entry no deposit round trip"
    );
    let bob_sessions_after_admission = bob_mgr.num_active_sessions();
    assert_eq!(bob_sessions_after_admission, 1, "the waived target must hold one slot");

    // Closed rather than dropped, as the tests above do, so the first phase leaves nothing sending.
    // Bob's slot survives its Entry's close and is reclaimed on idle, which is why the refusal below
    // is judged against the count taken here rather than against zero.
    alice_session.close().await?;
    drop(bob_incoming);

    // ── 2. The same offer to another target is refused ────────────────────────────────────────
    let paid_pseudonym = HoprPseudonym::random();
    *live_pseudonym.lock().expect("relay pseudonym lock") = paid_pseudonym;

    let refusal = tokio_time::timeout(
        Duration::from_secs(2),
        alice_mgr.new_session(
            bob_peer,
            paid_target,
            SessionClientConfig {
                pseudonym: paid_pseudonym.into(),
                capabilities: Capability::Segmentation.into(),
                surb_management: None,
                ..Default::default()
            },
        ),
    )
    .await
    .map_err(|e| anyhow::anyhow!("a refusal must reach the entry rather than time out: {e}"))?;

    assert!(
        matches!(
            refusal,
            Err(hopr_transport_session::errors::TransportSessionError::Rejected(
                hopr_protocol_start::StartErrorReason::UnacceptablePixParams
            ))
        ),
        "the entry must be told its offer was unacceptable for that target, got {refusal:?}"
    );

    // The Entry's error alone would also be produced by an Exit that allocated the Session and only
    // then refused it, which leaks a slot. Both halves of that are checked here.
    assert!(
        tokio_time::timeout(Duration::from_millis(200), new_session_rx_bob.next())
            .await
            .is_err(),
        "a refused target must not reach the exit as an incoming session"
    );
    assert_eq!(
        bob_mgr.num_active_sessions(),
        bob_sessions_after_admission,
        "the refusal must allocate no slot of its own"
    );

    // ── 3. Only the Exit was ever asked ───────────────────────────────────────────────────────
    assert_eq!(
        bob_admissions.load(Ordering::Relaxed),
        2,
        "the exit must be asked once per incoming session"
    );
    assert_eq!(
        alice_admissions.load(Ordering::Relaxed),
        0,
        "an entry must never put its own outgoing session to the hook"
    );

    alice_sender.close_channel();
    bob_sender.close_channel();
    alice_handle.await??;
    bob_handle.await??;
    bob_admission_task.abort();
    alice_admission_task.abort();

    Ok(())
}
