use std::time::{Duration, Instant};

use rustmote_core::session::{
    DisplayError, HANDSHAKE_TIMEOUT, HEARTBEAT_INTERVAL, HEARTBEAT_TIMEOUT, MAX_PAIRING_ATTEMPTS,
    MAX_VIRTUAL_DISPLAYS_HOST_WIDE, MAX_VIRTUAL_DISPLAYS_PER_PEER, PAIRING_LOCKOUT,
    VIRTUAL_DISPLAY_MIN_UPDATE_INTERVAL,
};
use rustmote_core::{
    PairingRateLimiter, PeerPermissions, SessionAction, SessionError, SessionEvent, SessionPhase,
    SessionRole, SessionState, VirtualDisplayGovernor,
};

fn host_active(t0: Instant) -> SessionState {
    let mut state = SessionState::new(SessionRole::Host, t0);
    state.step(SessionEvent::HelloSent, t0 + Duration::from_millis(1)).unwrap();
    state
        .step(
            SessionEvent::HelloReceived {
                proto_version: 1,
                device_name_len: 10,
            },
            t0 + Duration::from_millis(2),
        )
        .unwrap();
    state
        .step(
            SessionEvent::Authorized {
                permissions: PeerPermissions::VIEW_SCREEN | PeerPermissions::CONTROL_INPUT,
            },
            t0 + Duration::from_millis(3),
        )
        .unwrap();
    state
}

#[test]
fn host_handshake_requires_hello_and_authorization_before_activity() {
    let t0 = Instant::now();
    let mut state = SessionState::new(SessionRole::Host, t0);
    assert_eq!(state.phase(), SessionPhase::Handshake);

    // No pre-auth application traffic.
    assert!(matches!(
        state.step(SessionEvent::ControlReceived, t0),
        Err(SessionError::WrongPhase(_))
    ));
    assert!(matches!(
        state.step(SessionEvent::HeartbeatReceived { ts_us: 1 }, t0),
        Err(SessionError::WrongPhase(_))
    ));
    assert!(matches!(
        state.step(
            SessionEvent::Authorized {
                permissions: PeerPermissions::ALL
            },
            t0
        ),
        Err(SessionError::WrongPhase("handshake incomplete"))
    ));

    state.step(SessionEvent::HelloSent, t0).unwrap();
    state
        .step(
            SessionEvent::HelloReceived {
                proto_version: 1,
                device_name_len: 5,
            },
            t0,
        )
        .unwrap();
    assert_eq!(state.phase(), SessionPhase::Handshake);
    assert_eq!(state.permissions(), PeerPermissions::NONE);

    state
        .step(
            SessionEvent::Authorized {
                permissions: PeerPermissions::VIEW_SCREEN,
            },
            t0,
        )
        .unwrap();
    assert_eq!(state.phase(), SessionPhase::Active);
    assert_eq!(state.permissions(), PeerPermissions::VIEW_SCREEN);
    assert!(state.require_permission(PeerPermissions::VIEW_SCREEN).is_ok());
    assert!(matches!(
        state.require_permission(PeerPermissions::EXTENDED_DISPLAY),
        Err(SessionError::PermissionDenied(_))
    ));
    assert!(state.step(SessionEvent::ControlReceived, t0).is_ok());
}

#[test]
fn viewer_activates_only_after_both_hellos() {
    let t0 = Instant::now();
    let mut state = SessionState::new(SessionRole::Viewer, t0);
    state.step(SessionEvent::HelloSent, t0).unwrap();
    assert_eq!(state.phase(), SessionPhase::Handshake);
    state
        .step(
            SessionEvent::HelloReceived {
                proto_version: 1,
                device_name_len: 8,
            },
            t0,
        )
        .unwrap();
    assert_eq!(state.phase(), SessionPhase::Active);
    // Viewer may not authorize permissions.
    assert!(matches!(
        SessionState::new(SessionRole::Viewer, t0).step(
            SessionEvent::Authorized {
                permissions: PeerPermissions::ALL
            },
            t0
        ),
        Err(SessionError::WrongPhase(_))
    ));
}

#[test]
fn invalid_hello_and_duplicates_rejected() {
    let t0 = Instant::now();
    let mut state = SessionState::new(SessionRole::Host, t0);
    assert!(matches!(
        state.step(
            SessionEvent::HelloReceived {
                proto_version: 2,
                device_name_len: 4
            },
            t0
        ),
        Err(SessionError::UnsupportedVersion(2))
    ));
    assert!(matches!(
        state.step(
            SessionEvent::HelloReceived {
                proto_version: 1,
                device_name_len: 129
            },
            t0
        ),
        Err(SessionError::InvalidHello(_))
    ));
    state.step(SessionEvent::HelloSent, t0).unwrap();
    assert!(matches!(
        state.step(SessionEvent::HelloSent, t0),
        Err(SessionError::WrongPhase("duplicate hello sent"))
    ));
    state
        .step(
            SessionEvent::HelloReceived {
                proto_version: 1,
                device_name_len: 4,
            },
            t0,
        )
        .unwrap();
    assert!(matches!(
        state.step(
            SessionEvent::HelloReceived {
                proto_version: 1,
                device_name_len: 4
            },
            t0
        ),
        Err(SessionError::WrongPhase("duplicate hello received"))
    ));
}

#[test]
fn handshake_timeout_closes_session() {
    let t0 = Instant::now();
    let mut state = SessionState::new(SessionRole::Host, t0);
    assert!(state.step(SessionEvent::Tick, t0 + HANDSHAKE_TIMEOUT - Duration::from_millis(1)).unwrap().is_empty());
    assert!(matches!(
        state.step(SessionEvent::Tick, t0 + HANDSHAKE_TIMEOUT),
        Err(SessionError::HandshakeTimeout)
    ));
    assert_eq!(state.phase(), SessionPhase::Closed);
    assert!(matches!(
        state.step(SessionEvent::ControlReceived, t0 + HANDSHAKE_TIMEOUT),
        Err(SessionError::WrongPhase("session closed"))
    ));
    // Closed is absorbing for Tick/Close.
    assert!(state.step(SessionEvent::Tick, t0 + HANDSHAKE_TIMEOUT).unwrap().is_empty());
    assert!(state.step(SessionEvent::Close, t0 + HANDSHAKE_TIMEOUT).unwrap().is_empty());
}

#[test]
fn heartbeat_emission_ack_validation_and_timeout() {
    let t0 = Instant::now();
    let mut state = host_active(t0);
    // No heartbeat before the interval elapses.
    assert!(state
        .step(SessionEvent::Tick, t0 + Duration::from_millis(500))
        .unwrap()
        .is_empty());

    // Interval elapses -> SendHeartbeat emitted (last tx was HelloSent at t0+1ms).
    let sent_tick = t0 + Duration::from_millis(3) + HEARTBEAT_INTERVAL;
    let actions = state.step(SessionEvent::Tick, sent_tick).unwrap();
    assert_eq!(actions.len(), 1);
    let SessionAction::SendHeartbeat { ts_us } = actions[0] else {
        panic!("expected heartbeat action");
    };
    assert_eq!(state.last_heartbeat_ts_us(), Some(ts_us));

    // Peer heartbeat -> ack echo with monotonic timestamp.
    let actions = state
        .step(
            SessionEvent::HeartbeatReceived { ts_us: 10_000 },
            sent_tick + Duration::from_millis(10),
        )
        .unwrap();
    assert_eq!(
        actions,
        vec![SessionAction::SendHeartbeatAck {
            echo_ts_us: 10_000
        }]
    );
    // Backwards peer timestamp rejected.
    assert!(matches!(
        state.step(
            SessionEvent::HeartbeatReceived { ts_us: 9_999 },
            sent_tick + Duration::from_millis(20)
        ),
        Err(SessionError::NonMonotonicHeartbeat { .. })
    ));
    // Ack must echo the last sent heartbeat timestamp.
    assert!(matches!(
        state.step(
            SessionEvent::HeartbeatAckReceived { echo_ts_us: ts_us + 1 },
            sent_tick + Duration::from_millis(30)
        ),
        Err(SessionError::UnexpectedHeartbeatAck { .. })
    ));
    let ack_time = sent_tick + Duration::from_millis(40);
    assert!(state
        .step(
            SessionEvent::HeartbeatAckReceived { echo_ts_us: ts_us },
            ack_time
        )
        .unwrap()
        .is_empty());
    let last_rx = state.last_rx_at();
    assert_eq!(last_rx, ack_time);

    // Silence beyond timeout closes the session.
    assert!(matches!(
        state.step(SessionEvent::Tick, last_rx + HEARTBEAT_TIMEOUT),
        Err(SessionError::HeartbeatTimeout)
    ));
    assert_eq!(state.phase(), SessionPhase::Closed);
}

#[test]
fn bounded_state_exploration_holds_invariants() {
    // BloodDesk-style bounded model check: enumerate every event sequence up to
    // length 3 for both roles and verify safety invariants hold on every path.
    let t0 = Instant::now();
    let events: Vec<SessionEvent> = vec![
        SessionEvent::HelloSent,
        SessionEvent::HelloReceived {
            proto_version: 1,
            device_name_len: 6,
        },
        SessionEvent::Authorized {
            permissions: PeerPermissions::VIEW_SCREEN,
        },
        SessionEvent::ControlReceived,
        SessionEvent::HeartbeatReceived { ts_us: 5 },
        SessionEvent::HeartbeatAckReceived { echo_ts_us: 0 },
        SessionEvent::Tick,
        SessionEvent::Close,
    ];

    let mut explored = 0usize;
    for role in [SessionRole::Host, SessionRole::Viewer] {
        let mut sequences: Vec<Vec<&SessionEvent>> = vec![vec![]];
        let mut frontier: Vec<Vec<&SessionEvent>> = vec![vec![]];
        for _ in 0..3 {
            let mut next = Vec::new();
            for seq in &frontier {
                for ev in &events {
                    let mut ext = seq.clone();
                    ext.push(ev);
                    next.push(ext);
                }
            }
            sequences.extend(next.clone());
            frontier = next;
        }
        for seq in sequences {
            let mut state = SessionState::new(role, t0);
            let mut now = t0;
            for ev in seq {
                now += Duration::from_millis(400);
                let result = state.step(ev.clone(), now);
                match state.phase() {
                    SessionPhase::Handshake => {
                        // No permissions or app traffic can succeed before auth.
                        assert_eq!(state.permissions(), PeerPermissions::NONE);
                        if matches!(
                            ev,
                            SessionEvent::ControlReceived
                                | SessionEvent::HeartbeatReceived { .. }
                                | SessionEvent::HeartbeatAckReceived { .. }
                        ) {
                            assert!(result.is_err(), "pre-auth traffic must be rejected");
                        }
                    }
                    SessionPhase::Active => {
                        if role == SessionRole::Host {
                            // Host only becomes active via Authorized with non-empty session.
                            assert_ne!(state.permissions(), PeerPermissions::NONE);
                        }
                    }
                    SessionPhase::Closed => {
                        // Closed is absorbing: Tick/Close keep it closed, other events error.
                        if !matches!(ev, SessionEvent::Tick | SessionEvent::Close) {
                            assert!(result.is_err());
                        }
                    }
                }
            }
            explored += 1;
        }
    }
    assert!(explored == 2 * (1 + 8 + 64 + 512));
}

#[test]
fn extended_display_governor_enforces_permission_caps_and_rate_limit() {
    let t0 = Instant::now();
    let mut gov = VirtualDisplayGovernor::new();
    let peer_a = [1u8; 32];
    let peer_b = [2u8; 32];
    let peer_c = [3u8; 32];

    // VIEW_SCREEN-only peer is rejected.
    assert_eq!(
        gov.authorize_request(peer_a, PeerPermissions::VIEW_SCREEN, t0),
        Err(DisplayError::PermissionDenied)
    );
    let with_ext = PeerPermissions::VIEW_SCREEN | PeerPermissions::EXTENDED_DISPLAY;

    // First request creates the single per-peer display.
    assert!(gov.authorize_request(peer_a, with_ext, t0).is_ok());
    assert_eq!(gov.active_for(&peer_a), MAX_VIRTUAL_DISPLAYS_PER_PEER);
    assert_eq!(gov.active_host_wide(), 1);

    // Mode update within 500 ms is rate limited with remaining time.
    assert_eq!(
        gov.authorize_request(peer_a, with_ext, t0 + Duration::from_millis(200)),
        Err(DisplayError::RateLimited {
            retry_after_ms: 300
        })
    );
    // After 500 ms the update is allowed and does not consume a second slot.
    assert!(gov
        .authorize_request(peer_a, with_ext, t0 + VIRTUAL_DISPLAY_MIN_UPDATE_INTERVAL)
        .is_ok());
    assert_eq!(gov.active_for(&peer_a), 1);
    assert_eq!(gov.active_host_wide(), 1);

    // Second peer consumes the second host-wide slot.
    assert!(gov
        .authorize_request(peer_b, with_ext, t0 + Duration::from_millis(600))
        .is_ok());
    assert_eq!(gov.active_host_wide(), MAX_VIRTUAL_DISPLAYS_HOST_WIDE);

    // Third peer is rejected by the host-wide cap.
    assert_eq!(
        gov.authorize_request(peer_c, with_ext, t0 + Duration::from_millis(700)),
        Err(DisplayError::HostCapExceeded)
    );

    // Releasing peer A frees a host-wide slot; its release keeps the 500 ms
    // rate-limit timestamp (no mode-flap via disconnect/reconnect).
    gov.release_peer(&peer_a);
    assert_eq!(gov.active_for(&peer_a), 0);
    assert_eq!(gov.active_host_wide(), 1);
    assert_eq!(
        gov.authorize_request(peer_a, with_ext, t0 + Duration::from_millis(600)),
        Err(DisplayError::RateLimited {
            retry_after_ms: 400
        })
    );
    // Peer C takes the freed slot.
    assert!(gov
        .authorize_request(peer_c, with_ext, t0 + Duration::from_millis(700))
        .is_ok());
    assert_eq!(gov.active_host_wide(), 2);
    // After the rate-limit window passes, peer A is rejected by the host cap.
    assert_eq!(
        gov.authorize_request(peer_a, with_ext, t0 + Duration::from_millis(1200)),
        Err(DisplayError::HostCapExceeded)
    );
}

#[test]
fn heartbeat_acks_on_wan_rtt_over_one_second_and_inbound_does_not_starve_outbound() {
    let t0 = Instant::now();
    let mut state = host_active(t0);
    let first_tx_tick = t0 + Duration::from_millis(3) + HEARTBEAT_INTERVAL;

    // Two heartbeats may be in flight when RTT > HEARTBEAT_INTERVAL.
    let SessionAction::SendHeartbeat { ts_us: h1 } =
        state.step(SessionEvent::Tick, first_tx_tick).unwrap()[0]
    else {
        panic!("expected first heartbeat");
    };
    let second_tx_tick = first_tx_tick + HEARTBEAT_INTERVAL;
    let SessionAction::SendHeartbeat { ts_us: h2 } =
        state.step(SessionEvent::Tick, second_tx_tick).unwrap()[0]
    else {
        panic!("expected second heartbeat");
    };
    assert_ne!(h1, h2);

    // 1.2 s RTT: ack for H1 arrives after H2 was already sent.
    let ack_time = first_tx_tick + Duration::from_millis(1_200);
    state
        .step(SessionEvent::HeartbeatAckReceived { echo_ts_us: h1 }, ack_time)
        .unwrap();
    // Ack for H2 still accepted afterwards.
    state
        .step(
            SessionEvent::HeartbeatAckReceived { echo_ts_us: h2 },
            ack_time + Duration::from_millis(100),
        )
        .unwrap();
    // Duplicate/unknown ack is still rejected.
    assert!(matches!(
        state.step(
            SessionEvent::HeartbeatAckReceived { echo_ts_us: h1 },
            ack_time + Duration::from_millis(200)
        ),
        Err(SessionError::UnexpectedHeartbeatAck { .. })
    ));

    // Inbound heartbeats arriving faster than HEARTBEAT_INTERVAL must not
    // suppress our own outbound heartbeat emission.
    let mut state = host_active(t0);
    state
        .step(SessionEvent::HeartbeatReceived { ts_us: 1 }, t0 + Duration::from_millis(500))
        .unwrap();
    let actions = state.step(SessionEvent::Tick, first_tx_tick).unwrap();
    assert!(
        matches!(actions.as_slice(), [SessionAction::SendHeartbeat { .. }]),
        "inbound heartbeat suppressed outbound heartbeat: {actions:?}"
    );
    state
        .step(
            SessionEvent::HeartbeatReceived { ts_us: 2 },
            first_tx_tick + Duration::from_millis(100),
        )
        .unwrap();
    let actions = state
        .step(SessionEvent::Tick, first_tx_tick + Duration::from_millis(900))
        .unwrap();
    assert!(actions.is_empty(), "heartbeat emitted too early");
    let actions = state
        .step(SessionEvent::Tick, second_tx_tick + Duration::from_millis(50))
        .unwrap();
    assert!(
        matches!(actions.as_slice(), [SessionAction::SendHeartbeat { .. }]),
        "expected second outbound heartbeat: {actions:?}"
    );
}

#[test]
fn pairing_rate_limiter_locks_out_after_three_failures_for_sixty_seconds() {
    let t0 = Instant::now();
    let peer = [7u8; 32];
    let mut limiter = PairingRateLimiter::new();
    assert!(limiter.check(&peer, t0).is_ok());

    let f1 = limiter.record_failure(&peer, t0);
    assert_eq!(f1.attempts_remaining, MAX_PAIRING_ATTEMPTS - 1);
    assert!(!f1.locked_out);
    assert!(!f1.rotate_credentials);
    let f2 = limiter.record_failure(&peer, t0 + Duration::from_secs(1));
    assert_eq!(f2.attempts_remaining, 1);
    assert!(!f2.locked_out);

    let f3 = limiter.record_failure(&peer, t0 + Duration::from_secs(2));
    assert!(f3.locked_out);
    assert_eq!(f3.attempts_remaining, 0);
    assert!(f3.rotate_credentials);

    // Locked out for the full 60 s window.
    let locked_at = t0 + Duration::from_secs(2);
    assert_eq!(
        limiter.check(&peer, locked_at + Duration::from_secs(59)),
        Err(1_000)
    );
    // Failures during lockout keep it locked and rotate.
    let during = limiter.record_failure(&peer, locked_at + Duration::from_secs(10));
    assert!(during.locked_out && during.rotate_credentials);
    assert_eq!(limiter.check(&peer, locked_at + PAIRING_LOCKOUT - Duration::from_millis(1)), Err(1));

    // After 60 s the peer gets a fresh budget.
    assert!(limiter.check(&peer, locked_at + PAIRING_LOCKOUT).is_ok());
    let f1_again = limiter.record_failure(&peer, locked_at + PAIRING_LOCKOUT);
    assert_eq!(f1_again.attempts_remaining, MAX_PAIRING_ATTEMPTS - 1);
    assert!(!f1_again.locked_out);

    // Success resets the counter.
    limiter.record_success(&peer);
    assert!(limiter.check(&peer, locked_at + PAIRING_LOCKOUT + Duration::from_secs(5)).is_ok());
    let fresh = limiter.record_failure(&peer, locked_at + PAIRING_LOCKOUT + Duration::from_secs(5));
    assert_eq!(fresh.attempts_remaining, MAX_PAIRING_ATTEMPTS - 1);
}
