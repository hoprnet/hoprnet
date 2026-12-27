//! Integration tests for `SessionManager` session establishment and lifecycle.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result};
use futures::{AsyncReadExt, AsyncWriteExt, StreamExt, pin_mut};
use hopr_api::types::{
    crypto::{keypairs::ChainKeypair, prelude::Keypair},
    crypto_random::Randomizable,
    internal::{prelude::HoprPseudonym, routing::SurbMatcher},
    primitive::prelude::Address,
};
use hopr_protocol_app::v1::{ApplicationData, IncomingPacketInfo};
use hopr_protocol_start::StartProtocolDiscriminants;
use hopr_transport_session::{
    ApplicationDataIn, ApplicationDataOut, Capabilities, Capability, DestinationRouting, HoprSession,
    HoprStartProtocol, MockMsgSender, SessionClientConfig, SessionManager, SessionManagerConfig, SessionTarget,
    SurbBalancerConfig,
    testing::{mock_packet_planning, msg_type, start_msg_match},
};
use hopr_utils::network_types::prelude::SealedHost;
use test_log::test;

/// Verifies the full session lifecycle end-to-end using the StartProtocol.
///
/// ## Steps
/// 1. Alice and Bob's `SessionManager`s are started with mock transports, both with no `PixToolbox`.
/// 2. Alice calls `new_session` toward Bob. The mock transport intercepts her outbound `StartSession` message and
///    delivers it to Bob's manager.
/// 3. Bob's manager auto-responds with `SessionEstablished`. The mock delivers it back to Alice.
/// 4. The resulting `alice_session` handle and the `bob_session` notification are received within a 2-second timeout.
/// 5. Both sessions expose the expected `Segmentation | NoRateControl` capabilities and the correct `TcpStream` target.
/// 6. Both managers report exactly one active session, and neither has a SURB balancer config (config is not set for
///    this session).
/// 7. After a short sleep, Alice closes her session by sending a terminating segment; the mock delivers it to Bob, who
///    processes the close.
/// 8. After another short sleep, `ping_session` on Alice's now-closed session returns `NonExistingSession`, confirming
///    the session was removed.
#[test(tokio::test)]
async fn session_manager_should_follow_start_protocol_to_establish_new_session_and_close_it() -> Result<()> {
    let alice_pseudonym = HoprPseudonym::random();
    let bob_peer: Address = (&ChainKeypair::random()).into();

    let alice_mgr = SessionManager::new(Default::default());
    let bob_mgr = SessionManager::new(Default::default());

    let mut sequence = mockall::Sequence::new();
    let mut alice_transport = MockMsgSender::new();
    let mut bob_transport = MockMsgSender::new();

    // Alice sends the StartSession message
    let bob_mgr_for_alice = Arc::new(bob_mgr.clone());
    alice_transport
        .expect_send_message()
        .once()
        .in_sequence(&mut sequence)
        .withf(move |peer, data| {
            tracing::info!("alice sends {}", data.data.application_tag);
            msg_type(data, StartProtocolDiscriminants::StartSession)
                && matches!(peer, DestinationRouting::Forward { destination, .. } if destination.as_ref() == &bob_peer.into())
        })
        .returning(move |_, data| {
            let bob_mgr = bob_mgr_for_alice.clone();
            Box::pin(async move {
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

    // Bob sends the SessionEstablished message
    let alice_mgr_for_bob = Arc::new(alice_mgr.clone());
    bob_transport
        .expect_send_message()
        .once()
        .in_sequence(&mut sequence)
        .withf(move |peer, data| {
            tracing::info!("bob sends {}", data.data.application_tag);
            msg_type(data, StartProtocolDiscriminants::SessionEstablished)
                && matches!(peer, DestinationRouting::Return(SurbMatcher::Pseudonym(p)) if *p == alice_pseudonym)
        })
        .returning(move |_, data| {
            let alice_mgr = alice_mgr_for_bob.clone();
            Box::pin(async move {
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

    // Alice sends the terminating segment to close the Session
    let bob_mgr_for_alice_seg = Arc::new(bob_mgr.clone());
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
            let bob_mgr = bob_mgr_for_alice_seg.clone();
            Box::pin(async move {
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

    let mut ahs = Vec::new();

    // Start Alice
    let (new_session_tx_alice, _) = futures::channel::mpsc::channel(1024);
    let (alice_sender, alice_handle) = mock_packet_planning(alice_transport);
    ahs.extend(alice_mgr.start(alice_sender.clone(), new_session_tx_alice, None, None)?);
    assert!(alice_mgr.is_started());

    // Start Bob
    let (new_session_tx_bob, new_session_rx_bob) = futures::channel::mpsc::channel(1024);
    let (bob_sender, bob_handle) = mock_packet_planning(bob_transport);
    ahs.extend(bob_mgr.start(bob_sender.clone(), new_session_tx_bob, None, None)?);
    assert!(bob_mgr.is_started());

    let target = SealedHost::Plain("127.0.0.1:80".parse()?);

    pin_mut!(new_session_rx_bob);
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        futures::future::join(
            alice_mgr.new_session(
                bob_peer,
                SessionTarget::TcpStream(target.clone()),
                SessionClientConfig {
                    pseudonym: alice_pseudonym.into(),
                    capabilities: Capability::NoRateControl | Capability::Segmentation,
                    surb_management: None,
                    ..Default::default()
                },
            ),
            new_session_rx_bob.next(),
        ),
    )
    .await
    .map_err(|e| anyhow::anyhow!("timeout: {e}"))?;
    let (alice_session, bob_session) = {
        let (r, o) = result;
        (r?, o.expect("bob must get an incoming session"))
    };

    let mut alice_session = alice_session;

    assert_eq!(
        alice_session.config().capabilities,
        Capability::Segmentation | Capability::NoRateControl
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

    tokio::time::sleep(Duration::from_millis(100)).await;
    alice_session.close().await?;

    tokio::time::sleep(Duration::from_millis(100)).await;

    assert!(matches!(
        alice_mgr.ping_session(alice_session.id()).await,
        Err(hopr_transport_session::errors::TransportSessionError::Manager(
            hopr_transport_session::errors::SessionManagerError::NonExistingSession
        ))
    ));

    futures::stream::iter(ahs)
        .for_each(|ah| async move { ah.abort() })
        .await;

    // Cleanup: close senders and await handles
    alice_sender.close_channel();
    bob_sender.close_channel();
    alice_handle.await??;
    bob_handle.await??;

    Ok(())
}

/// Verifies that a session is automatically evicted when it remains idle past the configured `idle_timeout`.
///
/// ## Steps
/// 1. Alice's manager is configured with `idle_timeout: 200ms`; Bob's has the default (long) timeout.
/// 2. Both managers are started with mock transports and no `PixToolbox`.
/// 3. Alice calls `new_session` toward Bob; the session is established via `StartSession` / `SessionEstablished`.
/// 4. **No interaction occurs after establishment.** After a 300ms sleep (well past the 200ms timeout), Alice's session
///    is gone.
/// 5. `ping_session` on Alice's former session ID returns `NonExistingSession`, confirming the automatic eviction
///    cleaned up the slot.
#[test(tokio::test)]
async fn session_manager_should_close_idle_session_automatically() -> Result<()> {
    let alice_pseudonym = HoprPseudonym::random();
    let bob_peer: Address = (&ChainKeypair::random()).into();

    let cfg = SessionManagerConfig {
        idle_timeout: Duration::from_millis(200),
        ..Default::default()
    };

    let alice_mgr = SessionManager::new(cfg);
    let bob_mgr = SessionManager::new(Default::default());

    let mut sequence = mockall::Sequence::new();
    let mut alice_transport = MockMsgSender::new();
    let mut bob_transport = MockMsgSender::new();

    // Alice sends the StartSession message
    let bob_mgr_for_alice = Arc::new(bob_mgr.clone());
    alice_transport
        .expect_send_message()
        .once()
        .in_sequence(&mut sequence)
        .withf(move |peer, data| {
            msg_type(data, StartProtocolDiscriminants::StartSession)
                && matches!(peer, DestinationRouting::Forward { destination, .. } if destination.as_ref() == &bob_peer.into())
        })
        .returning(move |_, data| {
            let bob_mgr = bob_mgr_for_alice.clone();
            Box::pin(async move {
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

    // Bob sends the SessionEstablished message
    let alice_mgr_for_bob = Arc::new(alice_mgr.clone());
    bob_transport
        .expect_send_message()
        .once()
        .in_sequence(&mut sequence)
        .withf(move |peer, data| {
            msg_type(data, StartProtocolDiscriminants::SessionEstablished)
                && matches!(peer, DestinationRouting::Return(SurbMatcher::Pseudonym(p)) if *p == alice_pseudonym)
        })
        .returning(move |_, data| {
            let alice_mgr = alice_mgr_for_bob.clone();
            Box::pin(async move {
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

    let mut ahs = Vec::new();

    // Start Alice
    let (new_session_tx_alice, _) = futures::channel::mpsc::channel(1024);
    let (alice_sender, alice_handle) = mock_packet_planning(alice_transport);
    ahs.extend(alice_mgr.start(alice_sender.clone(), new_session_tx_alice, None, None)?);

    // Start Bob
    let (new_session_tx_bob, new_session_rx_bob) = futures::channel::mpsc::channel(1024);
    let (bob_sender, bob_handle) = mock_packet_planning(bob_transport);
    ahs.extend(bob_mgr.start(bob_sender.clone(), new_session_tx_bob, None, None)?);
    assert!(bob_mgr.is_started());

    let target = SealedHost::Plain("127.0.0.1:80".parse()?);

    pin_mut!(new_session_rx_bob);
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        futures::future::join(
            alice_mgr.new_session(
                bob_peer,
                SessionTarget::TcpStream(target.clone()),
                SessionClientConfig {
                    pseudonym: alice_pseudonym.into(),
                    capabilities: Capability::NoRateControl | Capability::Segmentation,
                    surb_management: None,
                    ..Default::default()
                },
            ),
            new_session_rx_bob.next(),
        ),
    )
    .await
    .map_err(|e| anyhow::anyhow!("timeout: {e}"))?;
    let (alice_session, bob_session) = {
        let (r, o) = result;
        (r?, o.ok_or(anyhow::anyhow!("bob must get an incoming session"))?)
    };

    assert_eq!(
        alice_session.config().capabilities,
        Capability::Segmentation | Capability::NoRateControl,
    );
    assert_eq!(
        alice_session.config().capabilities,
        bob_session.session.config().capabilities
    );
    assert!(matches!(bob_session.target, SessionTarget::TcpStream(host) if host == target));

    // Let the session time out at Alice.
    //
    // Polled to a deadline rather than slept once: expiry is driven by the manager's background
    // task, whose period is jittered and works out at 100–150 ms here, so a single 300 ms sleep
    // leaves one or two ticks of slack on a loaded runner. `active_sessions` is the probe rather
    // than `ping_session`, which would send a keep-alive on a session that has not expired yet and
    // trip the mock. The deadline is generous because it is only reached when the test has failed.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !alice_mgr.active_sessions().is_empty() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        alice_mgr.active_sessions().is_empty(),
        "the idle session must be evicted past its idle_timeout"
    );

    assert!(matches!(
        alice_mgr.ping_session(alice_session.id()).await,
        Err(hopr_transport_session::errors::TransportSessionError::Manager(
            hopr_transport_session::errors::SessionManagerError::NonExistingSession
        ))
    ));

    futures::stream::iter(ahs)
        .for_each(|ah| async move { ah.abort() })
        .await;

    // Cleanup: close senders and await handles
    alice_sender.close_channel();
    bob_sender.close_channel();
    alice_handle.await??;
    bob_handle.await??;

    Ok(())
}

/// Verifies that a session whose initiator and responder are the same `SessionManager` is rejected
/// with a `Loopback` error.
///
/// ## Steps
/// 1. Alice's manager is started with a mock transport that loops messages back to itself.
/// 2. Alice calls `new_session` toward `bob_peer`. The mock intercepts her `StartSession` message and re-dispatches it
///    to Alice's own manager (simulating a network loopback).
/// 3. Alice's manager processes `StartSession` as an incoming initiation and internally responds with
///    `SessionEstablished`. The mock delivers it back, completing the self-initiated handshake.
/// 4. `new_session` returns `Err(TransportSessionError::Manager(SessionManagerError::Loopback))`.
/// 5. Critically, one session slot IS present in Alice's manager (the incoming slot accepted from the self-delivered
///    `StartSession`), confirming the rejection happened after slot insertion rather than before.
#[test(tokio::test)]
async fn session_manager_should_not_allow_loopback_sessions() -> Result<()> {
    let alice_pseudonym = HoprPseudonym::random();
    let bob_peer: Address = (&ChainKeypair::random()).into();

    let alice_mgr = SessionManager::new(Default::default());

    let mut sequence = mockall::Sequence::new();
    let mut alice_transport = MockMsgSender::new();

    // Alice sends the StartSession message
    let alice_mgr_for_start = Arc::new(alice_mgr.clone());
    alice_transport
        .expect_send_message()
        .once()
        .in_sequence(&mut sequence)
        .withf(move |peer, data| {
            msg_type(data, StartProtocolDiscriminants::StartSession)
                && matches!(peer, DestinationRouting::Forward { destination, .. } if destination.as_ref() == &bob_peer.into())
        })
        .returning(move |_, data| {
            let alice_mgr = alice_mgr_for_start.clone();
            Box::pin(async move {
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

    // Alice sends the SessionEstablished message (as Bob)
    let alice_mgr_for_est = Arc::new(alice_mgr.clone());
    alice_transport
        .expect_send_message()
        .once()
        .in_sequence(&mut sequence)
        .withf(move |peer, data| {
            msg_type(data, StartProtocolDiscriminants::SessionEstablished)
                && matches!(peer, DestinationRouting::Return(SurbMatcher::Pseudonym(p)) if *p == alice_pseudonym)
        })
        .returning(move |_, data| {
            let alice_mgr = alice_mgr_for_est.clone();
            Box::pin(async move {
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

    // Start Alice
    let (new_session_tx_alice, new_session_rx_alice) = futures::channel::mpsc::channel(1024);
    let (alice_sender, alice_handle) = mock_packet_planning(alice_transport);
    alice_mgr.start(alice_sender.clone(), new_session_tx_alice, None, None)?;
    assert!(alice_mgr.is_started());

    let alice_session = alice_mgr
        .new_session(
            bob_peer,
            SessionTarget::TcpStream(SealedHost::Plain("127.0.0.1:80".parse()?)),
            SessionClientConfig {
                capabilities: None.into(),
                pseudonym: alice_pseudonym.into(),
                surb_management: None,
                ..Default::default()
            },
        )
        .await;

    tracing::info!("{alice_session:?}");
    assert!(matches!(
        alice_session,
        Err(hopr_transport_session::errors::TransportSessionError::Manager(
            hopr_transport_session::errors::SessionManagerError::Loopback
        ))
    ));

    // Assert one session slot IS present (the incoming slot from the self-delivered StartSession),
    // confirming the rejection happened after slot insertion rather than before (doc claim at line 379-381).
    assert_eq!(alice_mgr.active_sessions().len(), 1);

    drop(new_session_rx_alice);

    // Cleanup: close sender and await handle. Checked rather than discarded — `mock_packet_planning`
    // returns a `Result` precisely so a dispatch failure inside the mock cannot pass silently.
    alice_sender.close_channel();
    alice_handle.await??;

    Ok(())
}

/// Verifies that initiating a session times out and returns `TransportSessionError::Timeout`
/// when the peer never responds.
///
/// ## Steps
/// 1. Alice's manager is configured with `initiation_timeout_base: 100ms`. Bob's manager has the default timeout and is
///    started but does not process any messages.
/// 2. Alice's mock transport is set up to capture her `StartSession` message and silently discard it (Bob's manager is
///    never invoked).
/// 3. Alice calls `new_session`. The `StartSession` is sent but no response arrives within 100ms, so the initiation is
///    aborted.
/// 4. `new_session` returns `Err(TransportSessionError::Timeout)`.
/// 5. Alice's manager shows zero active sessions, confirming no orphaned slot was left behind.
#[test(tokio::test)]
async fn session_manager_should_timeout_new_session_attempt_when_no_response() -> Result<()> {
    let bob_peer: Address = (&ChainKeypair::random()).into();

    let cfg = SessionManagerConfig {
        initiation_timeout_base: Duration::from_millis(100),
        ..Default::default()
    };

    let alice_mgr = SessionManager::new(cfg);
    let bob_mgr = SessionManager::new(Default::default());

    let mut sequence = mockall::Sequence::new();
    let mut alice_transport = MockMsgSender::new();
    let bob_transport = MockMsgSender::new();

    // Alice sends the StartSession message, but Bob does not handle it
    alice_transport
        .expect_send_message()
        .once()
        .in_sequence(&mut sequence)
        .withf(move |peer, data| {
            msg_type(data, StartProtocolDiscriminants::StartSession)
                && matches!(peer, DestinationRouting::Forward { destination, .. } if destination.as_ref() == &bob_peer.into())
        })
        .returning(|_, _| Box::pin(async { Ok(()) }));

    // Start Alice
    let (new_session_tx_alice, _) = futures::channel::mpsc::channel(1024);
    let (alice_sender, _alice_handle) = mock_packet_planning(alice_transport);
    alice_mgr.start(alice_sender.clone(), new_session_tx_alice, None, None)?;
    assert!(alice_mgr.is_started());

    // Start Bob
    let (new_session_tx_bob, _) = futures::channel::mpsc::channel(1024);
    let (bob_sender, _bob_handle) = mock_packet_planning(bob_transport);
    bob_mgr.start(bob_sender.clone(), new_session_tx_bob, None, None)?;
    assert!(bob_mgr.is_started());

    let result = alice_mgr
        .new_session(
            bob_peer,
            SessionTarget::TcpStream(SealedHost::Plain("127.0.0.1:80".parse()?)),
            SessionClientConfig {
                capabilities: None.into(),
                pseudonym: None,
                surb_management: None,
                ..Default::default()
            },
        )
        .await;

    assert!(matches!(
        result,
        Err(hopr_transport_session::errors::TransportSessionError::Timeout)
    ));

    // Assert no orphaned slot was left behind (doc claim at line 487)
    assert_eq!(alice_mgr.num_active_sessions(), 0);

    Ok(())
}

/// Verifies that calling `ping_session` on an established session sends a `KeepAlive` message
/// to the peer and that the session can still be closed afterwards.
///
/// ## Steps
/// 1. Alice and Bob's managers are started with mock transports. No `PixToolbox` is provided.
/// 2. Alice initiates a session toward Bob; `StartSession` / `SessionEstablished` completes normally.
/// 3. The session is confirmed active on both sides with expected capabilities.
/// 4. **Immediately** after establishment (before any background SURB balancer timer fires), Alice's manager is asked
///    to `ping_session`. The call must succeed and send exactly one `KeepAlive` message back to Bob via the mock
///    transport.
/// 5. The mock delivers the `KeepAlive` to Bob's manager, which processes it without error.
/// 6. Alice then closes the session with a terminating segment; Bob receives and processes it.
/// 7. Both cleanup paths run without panic.
#[test(tokio::test)]
async fn session_manager_should_send_keep_alive_when_ping_session_is_called() -> Result<()> {
    let alice_pseudonym = HoprPseudonym::random();
    let bob_peer: Address = (&ChainKeypair::random()).into();

    let alice_mgr = SessionManager::new(Default::default());
    let bob_mgr = SessionManager::new(Default::default());

    let mut alice_transport = MockMsgSender::new();
    let mut bob_transport = MockMsgSender::new();

    // Alice sends the StartSession message
    let bob_mgr_for_alice = Arc::new(bob_mgr.clone());
    alice_transport
        .expect_send_message()
        .once()
        .withf(move |peer, data| {
            msg_type(data, StartProtocolDiscriminants::StartSession)
                && matches!(peer, DestinationRouting::Forward { destination, .. } if destination.as_ref() == &bob_peer.into())
        })
        .returning(move |_, data| {
            let bob_mgr = bob_mgr_for_alice.clone();
            Box::pin(async move {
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

    // Bob sends the SessionEstablished message
    let alice_mgr_for_bob = Arc::new(alice_mgr.clone());
    bob_transport
        .expect_send_message()
        .once()
        .withf(move |peer, data| {
            msg_type(data, StartProtocolDiscriminants::SessionEstablished)
                && matches!(peer, DestinationRouting::Return(SurbMatcher::Pseudonym(p)) if *p == alice_pseudonym)
        })
        .returning(move |_, data| {
            let alice_mgr = alice_mgr_for_bob.clone();
            Box::pin(async move {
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

    // Alice sends a KeepAlive ping to Bob (via ping_session)
    let bob_mgr_for_keepalive = Arc::new(bob_mgr.clone());
    alice_transport
        .expect_send_message()
        .once()
        .withf(move |peer, data| {
            start_msg_match(
                data,
                |msg| matches!(msg, HoprStartProtocol::KeepAlive(ka) if ka.session_id == alice_pseudonym),
            ) && matches!(peer, DestinationRouting::Forward { destination, .. } if destination.as_ref() == &bob_peer.into())
        })
        .returning(move |_, data| {
            let bob_mgr = bob_mgr_for_keepalive.clone();
            Box::pin(async move {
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

    // Alice sends the terminating segment (via alice_session.close())
    let bob_mgr_for_alice_seg = Arc::new(bob_mgr.clone());
    alice_transport
        .expect_send_message()
        .once()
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
            let bob_mgr = bob_mgr_for_alice_seg.clone();
            Box::pin(async move {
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

    let mut ahs = Vec::new();

    // Start Alice
    let (new_session_tx_alice, _) = futures::channel::mpsc::channel(1024);
    let (alice_sender, alice_handle) = mock_packet_planning(alice_transport);
    ahs.extend(alice_mgr.start(alice_sender.clone(), new_session_tx_alice, None, None)?);
    assert!(alice_mgr.is_started());

    // Start Bob
    let (new_session_tx_bob, new_session_rx_bob) = futures::channel::mpsc::channel(1024);
    let (bob_sender, bob_handle) = mock_packet_planning(bob_transport);
    ahs.extend(bob_mgr.start(bob_sender.clone(), new_session_tx_bob, None, None)?);
    assert!(bob_mgr.is_started());

    let target = SealedHost::Plain("127.0.0.1:80".parse()?);

    pin_mut!(new_session_rx_bob);
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        futures::future::join(
            alice_mgr.new_session(
                bob_peer,
                SessionTarget::TcpStream(target),
                SessionClientConfig {
                    pseudonym: alice_pseudonym.into(),
                    capabilities: Capability::NoRateControl | Capability::Segmentation,
                    surb_management: None,
                    ..Default::default()
                },
            ),
            new_session_rx_bob.next(),
        ),
    )
    .await
    .map_err(|e| anyhow::anyhow!("timeout: {e}"))?;
    let (mut alice_session, bob_session) = {
        let (r, o) = result;
        (r?, o.expect("bob must get an incoming session"))
    };

    assert_eq!(
        alice_session.config().capabilities,
        Capability::Segmentation | Capability::NoRateControl,
    );
    assert_eq!(
        alice_session.config().capabilities,
        bob_session.session.config().capabilities
    );

    // Ping the established session immediately — before any SURB balancer timer fires —
    // and verify it succeeds.
    alice_mgr.ping_session(alice_session.id()).await?;

    tokio::time::sleep(Duration::from_millis(100)).await;
    alice_session.close().await?;

    futures::stream::iter(ahs)
        .for_each(|ah| async move { ah.abort() })
        .await;

    // Cleanup: close senders and await handles
    alice_sender.close_channel();
    bob_sender.close_channel();
    alice_handle.await??;
    bob_handle.await??;

    Ok(())
}

/// Verifies that an Entry without a SURB balancer gets replies once the Exit's stock lets them out.
///
/// hoprd opens such an Entry for a `responseBuffer` below two packets. Its Session is rate-controlled:
/// it announces no SURB target, so the Exit's egress balancer runs at the Exit's own fallback (50), and
/// lets data out only above a tenth of it (5 SURBs, at 10 SURBs per second), as before. The Exit's
/// keep-alive reserve (12) must not raise that bar: the Entry attaches one SURB to each data packet and
/// sends no keep-alives, so the Exit applies the reserve only once a keep-alive shows the Entry refills.
///
/// ## Steps
/// 1. Alice opens a Session to Bob with `Segmentation` only, which leaves it rate-controlled, and without a SURB
///    balancer.
/// 2. Each message the mock carries from Alice to Bob brings one SURB, as on the network.
/// 3. Alice sends ten requests, which leaves Bob's stock above the egress balancer's bar and at most at the reserve.
/// 4. Bob answers, and Alice reads the answer within 5 seconds.
#[test(tokio::test)]
async fn an_entry_without_a_surb_balancer_should_get_the_reply_to_its_requests() -> Result<()> {
    let alice_pseudonym = HoprPseudonym::random();
    let bob_peer: Address = (&ChainKeypair::random()).into();

    let alice_mgr = SessionManager::new(Default::default());
    let bob_mgr = SessionManager::new(Default::default());

    let mut alice_transport = MockMsgSender::new();
    let mut bob_transport = MockMsgSender::new();

    // Everything Alice sends reaches Bob, with the one SURB a packet of an Entry without a balancer carries
    let bob_mgr_for_alice = Arc::new(bob_mgr.clone());
    alice_transport
        .expect_send_message()
        .times(1..)
        .returning(move |_, data| {
            let bob_mgr = bob_mgr_for_alice.clone();
            Box::pin(async move {
                bob_mgr.dispatch_message(
                    alice_pseudonym,
                    ApplicationDataIn {
                        data: data.data,
                        packet_info: IncomingPacketInfo {
                            num_saved_surbs: 1,
                            ..Default::default()
                        },
                    },
                )?;
                Ok(())
            })
        });

    // Everything Bob sends goes back to Alice
    let alice_mgr_for_bob = Arc::new(alice_mgr.clone());
    bob_transport
        .expect_send_message()
        .times(1..)
        .returning(move |_, data| {
            let alice_mgr = alice_mgr_for_bob.clone();
            Box::pin(async move {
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

    let mut ahs = Vec::new();

    let (new_session_tx_alice, _) = futures::channel::mpsc::channel(1024);
    let (alice_sender, alice_handle) = mock_packet_planning(alice_transport);
    ahs.extend(alice_mgr.start(alice_sender.clone(), new_session_tx_alice, None, None)?);

    let (new_session_tx_bob, new_session_rx_bob) = futures::channel::mpsc::channel(1024);
    let (bob_sender, bob_handle) = mock_packet_planning(bob_transport);
    ahs.extend(bob_mgr.start(bob_sender.clone(), new_session_tx_bob, None, None)?);

    pin_mut!(new_session_rx_bob);
    let (alice_session, bob_session) = tokio::time::timeout(
        Duration::from_secs(2),
        futures::future::join(
            alice_mgr.new_session(
                bob_peer,
                SessionTarget::TcpStream(SealedHost::Plain("127.0.0.1:80".parse()?)),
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
    let mut alice_session = alice_session?;
    let mut bob_session = bob_session.context("bob must get an incoming session")?.session;
    assert!(
        !alice_session.config().capabilities.contains(Capability::NoRateControl),
        "the Session must be rate-controlled at the Exit"
    );

    const REQUEST: &[u8] = b"ping";
    const REQUESTS: usize = 10;
    const REPLY: &[u8] = b"pong";

    // One packet each, so one SURB each
    for _ in 0..REQUESTS {
        alice_session.write_all(REQUEST).await?;
        alice_session.flush().await?;
    }
    let mut requests = [0u8; REQUESTS * REQUEST.len()];
    tokio::time::timeout(Duration::from_secs(2), bob_session.read_exact(&mut requests))
        .await
        .map_err(|e| anyhow::anyhow!("bob got no requests: {e}"))??;
    assert_eq!(REQUEST.repeat(REQUESTS), requests);

    tokio::time::timeout(Duration::from_secs(5), async {
        bob_session.write_all(REPLY).await?;
        bob_session.flush().await
    })
    .await
    .map_err(|e| anyhow::anyhow!("bob could not send the reply: {e}"))??;
    let mut reply = [0u8; REPLY.len()];
    tokio::time::timeout(Duration::from_secs(5), alice_session.read_exact(&mut reply))
        .await
        .map_err(|e| anyhow::anyhow!("alice got no reply: {e}"))??;
    assert_eq!(REPLY, reply);

    futures::stream::iter(ahs)
        .for_each(|ah| async move { ah.abort() })
        .await;

    alice_sender.close_channel();
    bob_sender.close_channel();
    alice_handle.await??;
    bob_handle.await??;

    Ok(())
}

/// Alice's and Bob's managers with an established Session between them.
///
/// What Bob sends reaches Alice, and what Alice sends reaches Bob while `alice_reaches_bob` is set. Alice's
/// packets carry one SURB each, as those of an Entry without a SURB balancer do.
struct SessionPair {
    alice: HoprSession,
    bob: HoprSession,
    alice_reaches_bob: Arc<AtomicBool>,
    abort_handles: Vec<futures::future::AbortHandle>,
    senders: [futures::channel::mpsc::UnboundedSender<(DestinationRouting, ApplicationDataOut)>; 2],
    planners: [tokio::task::JoinHandle<Result<()>>; 2],
}

impl SessionPair {
    async fn open(bob_cfg: SessionManagerConfig, capabilities: Capabilities) -> Result<Self> {
        let alice_pseudonym = HoprPseudonym::random();
        let bob_peer: Address = (&ChainKeypair::random()).into();

        let alice_mgr = SessionManager::new(Default::default());
        let bob_mgr = SessionManager::new(bob_cfg);

        let mut alice_transport = MockMsgSender::new();
        let mut bob_transport = MockMsgSender::new();

        let alice_reaches_bob = Arc::new(AtomicBool::new(true));
        let delivers = alice_reaches_bob.clone();
        let bob_mgr_for_alice = Arc::new(bob_mgr.clone());
        alice_transport
            .expect_send_message()
            .times(1..)
            .returning(move |_, data| {
                let bob_mgr = bob_mgr_for_alice.clone();
                let delivers = delivers.load(Ordering::SeqCst);
                Box::pin(async move {
                    if delivers {
                        // Packets that reach Bob after his slot is gone are refused, which is fine here.
                        let _ = bob_mgr.dispatch_message(
                            alice_pseudonym,
                            ApplicationDataIn {
                                data: data.data,
                                packet_info: IncomingPacketInfo {
                                    num_saved_surbs: 1,
                                    ..Default::default()
                                },
                            },
                        );
                    }
                    Ok(())
                })
            });

        let alice_mgr_for_bob = Arc::new(alice_mgr.clone());
        bob_transport
            .expect_send_message()
            .times(1..)
            .returning(move |_, data| {
                let alice_mgr = alice_mgr_for_bob.clone();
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

        let mut abort_handles = Vec::new();

        let (new_session_tx_alice, _) = futures::channel::mpsc::channel(1024);
        let (alice_sender, alice_planner) = mock_packet_planning(alice_transport);
        abort_handles.extend(alice_mgr.start(alice_sender.clone(), new_session_tx_alice, None, None)?);

        let (new_session_tx_bob, new_session_rx_bob) = futures::channel::mpsc::channel(1024);
        let (bob_sender, bob_planner) = mock_packet_planning(bob_transport);
        abort_handles.extend(bob_mgr.start(bob_sender.clone(), new_session_tx_bob, None, None)?);

        pin_mut!(new_session_rx_bob);
        let (alice, bob) = tokio::time::timeout(
            Duration::from_secs(2),
            futures::future::join(
                alice_mgr.new_session(
                    bob_peer,
                    SessionTarget::TcpStream(SealedHost::Plain("127.0.0.1:80".parse()?)),
                    SessionClientConfig {
                        pseudonym: alice_pseudonym.into(),
                        capabilities,
                        surb_management: None,
                        ..Default::default()
                    },
                ),
                new_session_rx_bob.next(),
            ),
        )
        .await
        .map_err(|e| anyhow::anyhow!("timeout: {e}"))?;

        Ok(Self {
            alice: alice?,
            bob: bob.context("bob must get an incoming session")?.session,
            alice_reaches_bob,
            abort_handles,
            senders: [alice_sender, bob_sender],
            planners: [alice_planner, bob_planner],
        })
    }

    async fn shut_down(self) -> Result<()> {
        self.abort_handles.iter().for_each(|ah| ah.abort());
        self.senders.iter().for_each(|sender| sender.close_channel());
        for planner in self.planners {
            planner.await??;
        }
        Ok(())
    }
}

/// An Exit that writes a large answer and closes its retransmitting Session at once delivers all of it.
///
/// The manager releases the slot of a Session as soon as its write side is closed, and every later write of the
/// Session fails. So the close must not return before the queued segments, the terminating one included, were sent.
///
/// ## Steps
/// 1. Alice opens a Session with retransmission to Bob.
/// 2. Bob writes 1 MB and closes his Session right away, as the Exit does when its TCP target closes.
/// 3. Alice reads every byte and then the end of the stream.
#[test(tokio::test)]
async fn a_retransmitting_exit_that_closes_right_after_a_large_answer_should_deliver_all_of_it() -> Result<()> {
    // Without a SURB balancer at Alice, a rate-controlled Exit would hold the answer for SURBs.
    let mut pair = SessionPair::open(
        Default::default(),
        Capability::RetransmissionAck | Capability::RetransmissionNack | Capability::NoRateControl,
    )
    .await?;

    let answer = (0..1_000_000).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    tokio::time::timeout(Duration::from_secs(10), async {
        pair.bob.write_all(&answer).await?;
        pair.bob.flush().await?;
        pair.bob.close().await
    })
    .await
    .map_err(|e| anyhow::anyhow!("bob could not send the answer and close: {e}"))??;

    let mut received = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), pair.alice.read_to_end(&mut received))
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "alice got no end of the stream within 10 s, after {} of {} bytes",
                received.len(),
                answer.len()
            )
        })??;
    anyhow::ensure!(
        received == answer,
        "alice got {} of {} bytes",
        received.len(),
        answer.len()
    );

    pair.shut_down().await
}

/// A rate-controlled Exit whose answer waits for SURBs ends its close once its slot is evicted.
///
/// The close waits until the queued segments were written, and the egress rate limiter would hold them for good:
/// the Entry sends no more SURBs.
///
/// ## Steps
/// 1. Alice opens a Session with retransmission to Bob, whose slots idle out after 1 s, and then goes silent.
/// 2. Bob writes an answer that waits for SURBs, and closes his Session.
/// 3. Bob's close returns soon after his idle slot is evicted.
#[test(tokio::test)]
async fn a_rate_controlled_exit_waiting_for_surbs_should_end_its_close_once_its_slot_is_evicted() -> Result<()> {
    let mut pair = SessionPair::open(
        SessionManagerConfig {
            idle_timeout: Duration::from_secs(1),
            ..Default::default()
        },
        Capability::RetransmissionAck | Capability::RetransmissionNack,
    )
    .await?;
    pair.alice_reaches_bob.store(false, Ordering::SeqCst);

    tokio::time::timeout(Duration::from_secs(5), async {
        pair.bob.write_all(&[7u8; 200_000]).await?;
        pair.bob.flush().await?;
        pair.bob.close().await
    })
    .await
    .map_err(|_| anyhow::anyhow!("bob's close still waits 4 s after his slot was evicted"))??;

    pair.shut_down().await
}

/// The Exit's first `SessionEstablished` is lost, and the Entry's repeated `StartSession` recovers the Session (#8728).
///
/// ## Steps
/// 1. Bob's transport drops the first `SessionEstablished`; Alice repeats her `StartSession` every 100 ms or so and
///    waits far longer than that.
/// 2. `new_session` succeeds, Bob holds exactly one Session, and nobody sent a `SessionError`.
#[test(tokio::test)]
async fn a_lost_session_established_is_recovered_by_repeating_the_start_session() -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let alice_pseudonym = HoprPseudonym::random();
    let bob_peer: Address = (&ChainKeypair::random()).into();

    let alice_mgr = SessionManager::new(SessionManagerConfig {
        initiation_timeout_base: Duration::from_secs(2),
        initiation_resend_interval: Duration::from_millis(100),
        ..Default::default()
    });
    let bob_mgr = SessionManager::new(Default::default());

    let established_sent = Arc::new(AtomicUsize::new(0));
    let session_errors = Arc::new(AtomicUsize::new(0));
    let mut alice_transport = MockMsgSender::new();
    let mut bob_transport = MockMsgSender::new();

    let bob_mgr_for_alice = Arc::new(bob_mgr.clone());
    alice_transport
        .expect_send_message()
        .times(1..)
        .returning(move |_, data| {
            let bob_mgr = bob_mgr_for_alice.clone();
            // Each StartSession, repeats included, brings the SURBs the Exit answers over.
            let saved = if msg_type(&data, StartProtocolDiscriminants::StartSession) {
                2
            } else {
                0
            };
            Box::pin(async move {
                let packet_info = IncomingPacketInfo {
                    num_saved_surbs: saved,
                    ..Default::default()
                };
                bob_mgr.dispatch_message(
                    alice_pseudonym,
                    ApplicationDataIn {
                        data: data.data,
                        packet_info,
                    },
                )?;
                Ok(())
            })
        });

    let alice_mgr_for_bob = Arc::new(alice_mgr.clone());
    let established_counter = established_sent.clone();
    let errors_counter = session_errors.clone();
    bob_transport
        .expect_send_message()
        .times(1..)
        .returning(move |_, data| {
            let mut dropped = false;
            if msg_type(&data, StartProtocolDiscriminants::SessionEstablished) {
                // Only the first one is lost.
                dropped = established_counter.fetch_add(1, Ordering::Relaxed) == 0;
            } else if msg_type(&data, StartProtocolDiscriminants::SessionError) {
                errors_counter.fetch_add(1, Ordering::Relaxed);
            }
            let alice_mgr = alice_mgr_for_bob.clone();
            Box::pin(async move {
                if !dropped {
                    alice_mgr.dispatch_message(
                        alice_pseudonym,
                        ApplicationDataIn {
                            data: data.data,
                            packet_info: Default::default(),
                        },
                    )?;
                }
                Ok(())
            })
        });

    let mut ahs = Vec::new();
    let (new_session_tx_alice, _) = futures::channel::mpsc::channel(1024);
    let (alice_sender, alice_handle) = mock_packet_planning(alice_transport);
    ahs.extend(alice_mgr.start(alice_sender.clone(), new_session_tx_alice, None, None)?);
    let (new_session_tx_bob, new_session_rx_bob) = futures::channel::mpsc::channel(1024);
    let (bob_sender, bob_handle) = mock_packet_planning(bob_transport);
    ahs.extend(bob_mgr.start(bob_sender.clone(), new_session_tx_bob, None, None)?);

    pin_mut!(new_session_rx_bob);
    let (alice_session, bob_session) = tokio::time::timeout(
        Duration::from_secs(10),
        futures::future::join(
            alice_mgr.new_session(
                bob_peer,
                SessionTarget::TcpStream(SealedHost::Plain("127.0.0.1:80".parse()?)),
                SessionClientConfig {
                    pseudonym: alice_pseudonym.into(),
                    capabilities: Capability::NoRateControl | Capability::Segmentation,
                    surb_management: None,
                    ..Default::default()
                },
            ),
            new_session_rx_bob.next(),
        ),
    )
    .await
    .context("timeout establishing the session")?;
    let alice_session = alice_session.context("the repeated StartSession must recover the Session")?;
    let bob_session = bob_session.context("bob must get an incoming session")?;

    assert!(
        established_sent.load(Ordering::Relaxed) >= 2,
        "the first answer was lost and one more sent"
    );
    assert_eq!(vec![*alice_session.id()], alice_mgr.active_sessions());
    assert_eq!(vec![*bob_session.session.id()], bob_mgr.active_sessions());
    assert_eq!(alice_session.id(), bob_session.session.id());
    assert_eq!(0, session_errors.load(Ordering::Relaxed));

    for ah in ahs {
        ah.abort();
    }
    drop((alice_session, bob_session));
    alice_sender.close_channel();
    bob_sender.close_channel();
    alice_handle.await??;
    bob_handle.await??;
    Ok(())
}

/// Every WireGuard datagram size crosses a `Segmentation | NoDelay` Session whole, in both directions (#8716).
///
/// A WireGuard data message is the tunnel MTU + 32 B, so tunnel MTUs 940, 1280 and 1420 give 972, 1312 and
/// `SESSION_MTU` (1452) B datagrams; one byte either side of `SESSION_MTU` covers the segment boundary.
///
/// ## Steps
/// 1. Alice opens a Session to Bob as gnosis_vpn-client does: `Segmentation | NoDelay`, 1 hop, a SURB balancer and as
///    many SURBs per data packet as fit. The mock reports the SURBs each packet would carry on the network.
/// 2. For each size, Alice writes N datagrams with distinct payloads; Bob reads with a buffer larger than a datagram,
///    and every read is exactly one whole datagram, in order.
/// 3. The same from Bob to Alice over SURBs.
#[test(tokio::test)]
async fn a_no_delay_session_should_deliver_every_wireguard_datagram_size_whole() -> Result<()> {
    use hopr_api::types::{internal::routing::RoutingOptions, primitive::bounded::BoundedSize};
    use hopr_crypto_packet::prelude::HoprPacket;
    use hopr_transport_session::{HoprSession, SESSION_MTU};

    const DATAGRAM_SIZES: [usize; 5] = [972, 1312, SESSION_MTU - 1, SESSION_MTU, SESSION_MTU + 1];
    const DATAGRAMS_PER_SIZE: usize = 16;

    let alice_pseudonym = HoprPseudonym::random();
    let bob_peer: Address = (&ChainKeypair::random()).into();

    let alice_mgr = SessionManager::new(Default::default());
    let bob_mgr = SessionManager::new(Default::default());

    let mut alice_transport = MockMsgSender::new();
    let mut bob_transport = MockMsgSender::new();

    let bob_mgr_for_alice = Arc::new(bob_mgr.clone());
    alice_transport
        .expect_send_message()
        .times(1..)
        .returning(move |_, data| {
            let num_saved_surbs = data
                .packet_info
                .unwrap_or_default()
                .max_surbs_in_packet
                .min(HoprPacket::max_surbs_with_message(data.data.total_len()));
            let bob_mgr = bob_mgr_for_alice.clone();
            Box::pin(async move {
                bob_mgr.dispatch_message(
                    alice_pseudonym,
                    ApplicationDataIn {
                        data: data.data,
                        packet_info: IncomingPacketInfo {
                            num_saved_surbs,
                            ..Default::default()
                        },
                    },
                )?;
                Ok(())
            })
        });

    let alice_mgr_for_bob = Arc::new(alice_mgr.clone());
    bob_transport
        .expect_send_message()
        .times(1..)
        .returning(move |_, data| {
            let alice_mgr = alice_mgr_for_bob.clone();
            Box::pin(async move {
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

    let mut ahs = Vec::new();
    let (new_session_tx_alice, _) = futures::channel::mpsc::channel(1024);
    let (alice_sender, alice_handle) = mock_packet_planning(alice_transport);
    ahs.extend(alice_mgr.start(alice_sender.clone(), new_session_tx_alice, None, None)?);
    let (new_session_tx_bob, new_session_rx_bob) = futures::channel::mpsc::channel(1024);
    let (bob_sender, bob_handle) = mock_packet_planning(bob_transport);
    ahs.extend(bob_mgr.start(bob_sender.clone(), new_session_tx_bob, None, None)?);

    let one_hop = RoutingOptions::Hops(BoundedSize::try_from(1)?);
    pin_mut!(new_session_rx_bob);
    let (alice_session, bob_session) = tokio::time::timeout(
        Duration::from_secs(2),
        futures::future::join(
            alice_mgr.new_session(
                bob_peer,
                SessionTarget::UdpStream(SealedHost::Plain("127.0.0.1:51820".parse()?)),
                SessionClientConfig {
                    forward_path_options: one_hop.clone(),
                    return_path_options: one_hop,
                    pseudonym: alice_pseudonym.into(),
                    capabilities: Capability::Segmentation | Capability::NoDelay,
                    surb_management: Some(SurbBalancerConfig::default()),
                    max_surbs_per_data_packet: usize::MAX,
                    ..Default::default()
                },
            ),
            new_session_rx_bob.next(),
        ),
    )
    .await
    .map_err(|e| anyhow::anyhow!("timeout: {e}"))?;
    let mut alice_session = alice_session?;
    let mut bob_session = bob_session.context("bob must get an incoming session")?.session;
    assert_eq!(
        Capability::Segmentation | Capability::NoDelay,
        bob_session.config().capabilities
    );

    async fn send_and_read_datagrams(
        sender: &mut HoprSession,
        receiver: &mut HoprSession,
        size: usize,
        count: usize,
    ) -> Result<()> {
        let datagrams: Vec<Vec<u8>> = (0..count)
            .map(|i| (0..size).map(|j| (i * 31 + j) as u8).collect())
            .collect();

        let send = async {
            for datagram in &datagrams {
                sender.write_all(datagram).await?;
                sender.flush().await?;
            }
            anyhow::Ok(())
        };
        let read = async {
            let mut buf = vec![0u8; 2 * size];
            for (i, expected) in datagrams.iter().enumerate() {
                let n = receiver.read(&mut buf).await?;
                assert_eq!(size, n, "datagram {i} of {size} B must arrive in one read");
                assert!(
                    buf[..n] == expected[..],
                    "datagram {i} of {size} B arrived corrupted or out of order"
                );
            }
            anyhow::Ok(())
        };
        let (sent, read) = tokio::time::timeout(Duration::from_secs(10), futures::future::join(send, read))
            .await
            .with_context(|| format!("datagrams of {size} B did not all arrive"))?;
        sent?;
        read
    }

    for size in DATAGRAM_SIZES {
        send_and_read_datagrams(&mut alice_session, &mut bob_session, size, DATAGRAMS_PER_SIZE)
            .await
            .with_context(|| format!("alice to bob, {size} B"))?;
        send_and_read_datagrams(&mut bob_session, &mut alice_session, size, DATAGRAMS_PER_SIZE)
            .await
            .with_context(|| format!("bob to alice, {size} B"))?;
    }

    for ah in ahs {
        ah.abort();
    }
    drop((alice_session, bob_session));
    alice_sender.close_channel();
    bob_sender.close_channel();
    alice_handle.await??;
    bob_handle.await??;
    Ok(())
}
