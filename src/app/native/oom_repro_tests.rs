// Regression coverage for the OOM reported in Jagalite/superseedr#402.
//
// Before the fix, peer admission was bounded only by RLIMIT_NOFILE: system
// memory was measured but never consulted, the configured ceiling was ignored,
// and the one steady-state throttle keyed on UI wake lag, so a headless run had
// no backpressure at all. On a 2 GB host the client climbed until the kernel
// killed it.
//
//   cargo test --lib oom_repro -- --nocapture

use super::{
    calculate_adaptive_limits, host_memory_headroom_percent, memory_derived_peer_limit,
    WakeLagPeerThrottle,
};
use crate::config::Settings;
use sysinfo::System;

/// The reported failure: a headless client draws no frames, so there is no
/// wake-lag EMA. Memory pressure alone has to be able to pull peers back.
#[test]
fn memory_pressure_reduces_peer_limit_without_a_wake_lag_sample() {
    let mut throttle = WakeLagPeerThrottle::default();

    let change = throttle
        .update(
            None,
            None,
            Some(super::PEER_THROTTLE_MEMORY_CRITICAL_PERCENT),
            400,
            super::WAKE_LAG_PEER_THROTTLE_MIN_PEERS,
            400,
        )
        .expect("low memory headroom should reduce the peer limit on its own");

    assert_eq!(change.previous_peer_limit, 400);
    // Memory steps down by a quarter, not by half: overshooting costs throughput
    // that takes minutes of additive recovery to win back.
    assert_eq!(change.current_peer_limit, 300);
    assert_eq!(change.action, "reduce_memory_pressure");
}

/// Shedding peers frees memory only once they go away. Cutting again on the next
/// tick measures the pre-cut world and over-corrects, which collapsed the peer set
/// to the floor in seconds and showed up as a sawtooth in RSS.
#[test]
fn memory_cut_waits_for_its_effect_before_cutting_again() {
    let mut throttle = WakeLagPeerThrottle::default();
    let base = 400;
    let floor = super::WAKE_LAG_PEER_THROTTLE_MIN_PEERS;

    let first = throttle
        .update(
            None,
            None,
            Some(super::PEER_THROTTLE_MEMORY_CRITICAL_PERCENT),
            base,
            floor,
            base,
        )
        .expect("first tick under pressure should cut");
    assert_eq!(first.current_peer_limit, 300);

    // Still critical, but the previous cut has not had time to land.
    for tick in 0..(super::PEER_THROTTLE_CUT_COOLDOWN_TICKS - 1) {
        let change = throttle.update(
            None,
            None,
            Some(super::PEER_THROTTLE_MEMORY_CRITICAL_PERCENT),
            base,
            floor,
            300,
        );
        assert!(
            change.is_none(),
            "cut again during cooldown at tick {tick}: {change:?}"
        );
        assert_eq!(throttle.effective_peer_limit(base, floor), 300);
    }
}

/// Degrading beats dying: sustained pressure keeps cutting back to the floor
/// rather than settling after a single halving.
#[test]
fn sustained_memory_pressure_reduces_peer_limit_to_the_floor() {
    let mut throttle = WakeLagPeerThrottle::default();
    let base_peer_limit: usize = 400;
    let floor = super::WAKE_LAG_PEER_THROTTLE_MIN_PEERS;

    // Cooldown-paced quarter steps, so reaching the floor takes many ticks.
    for _ in 0..200 {
        throttle.update(
            None,
            None,
            Some(super::PEER_THROTTLE_MEMORY_CRITICAL_PERCENT),
            base_peer_limit,
            floor,
            base_peer_limit,
        );
    }

    assert_eq!(throttle.effective_peer_limit(base_peer_limit, floor), floor);
}

/// A host with memory to spare must not be throttled, or this lands as a
/// throughput regression everywhere.
#[test]
fn healthy_memory_headroom_leaves_the_peer_limit_alone() {
    let mut throttle = WakeLagPeerThrottle::default();

    let change = throttle.update(
        Some(0.0),
        Some(0.0),
        Some(super::PEER_THROTTLE_MEMORY_RECOVER_PERCENT),
        400,
        super::WAKE_LAG_PEER_THROTTLE_MIN_PEERS,
        120,
    );

    assert_eq!(change, None);
    assert_eq!(
        throttle.effective_peer_limit(400, super::WAKE_LAG_PEER_THROTTLE_MIN_PEERS),
        400
    );
}

/// Recovery must depend on the memory signal too: a quiet UI alone must not
/// walk the limit back up while the host is still nearly out of memory. It also
/// has to release once headroom returns, or this becomes a one-way ratchet.
#[test]
fn peer_limit_recovers_only_after_memory_headroom_returns() {
    let mut throttle = WakeLagPeerThrottle::default();
    let base_peer_limit: usize = 400;
    let floor = super::WAKE_LAG_PEER_THROTTLE_MIN_PEERS;

    throttle
        .update(
            None,
            None,
            Some(super::PEER_THROTTLE_MEMORY_CRITICAL_PERCENT),
            base_peer_limit,
            floor,
            base_peer_limit,
        )
        .expect("low memory headroom should reduce the peer limit");
    let reduced = throttle.effective_peer_limit(base_peer_limit, floor);
    assert_eq!(reduced, 300);

    // Calm UI, memory still critical: must not climb back.
    for _ in 0..(super::WAKE_LAG_PEER_THROTTLE_GOOD_TICKS as usize + 12) {
        throttle.update(
            Some(0.0),
            Some(0.0),
            Some(super::PEER_THROTTLE_MEMORY_CRITICAL_PERCENT),
            base_peer_limit,
            floor,
            10,
        );
    }
    let still_pressed = throttle.effective_peer_limit(base_peer_limit, floor);
    assert!(
        still_pressed <= reduced,
        "limit recovered while memory was still critical: {still_pressed}"
    );

    // Headroom returns: recovery resumes.
    let mut recovered = None;
    for _ in 0..(super::WAKE_LAG_PEER_THROTTLE_GOOD_TICKS as usize
        + super::PEER_THROTTLE_CUT_COOLDOWN_TICKS as usize
        + 4)
    {
        recovered = throttle
            .update(
                Some(0.0),
                Some(0.0),
                Some(super::PEER_THROTTLE_MEMORY_RECOVER_PERCENT),
                base_peer_limit,
                floor,
                10,
            )
            .or(recovered);
    }

    let recovered = recovered.expect("peer limit should recover once headroom returns");
    assert!(
        recovered.current_peer_limit > recovered.previous_peer_limit,
        "expected recovery, got {} -> {}",
        recovered.previous_peer_limit,
        recovered.current_peer_limit
    );
}

/// An unparseable or absent reading must not be treated as pressure.
#[test]
fn absent_memory_reading_does_not_throttle() {
    let mut throttle = WakeLagPeerThrottle::default();

    let change = throttle.update(None, None, Some(f64::NAN), 400, 8, 400);

    assert_eq!(change, None);
    assert_eq!(throttle.effective_peer_limit(400, 8), 400);
}

/// At 1 fps the wake-lag ratio divides by a one second frame budget, so the
/// 0.25 ratio threshold is a quarter second of lag. Stock paired that with a
/// 20ms absolute floor, which routine scheduling jitter clears, and shed three
/// quarters of the swarm for it. A quarter second stall must not cut.
#[test]
fn quarter_second_lag_at_one_fps_does_not_shed_peers() {
    let mut throttle = WakeLagPeerThrottle::default();
    let base = 563;
    let floor = 140;

    // Sustained, not a one-off: still must not cut.
    for _ in 0..10 {
        let change = throttle.update(Some(0.25), Some(0.25), None, base, floor, 400);
        assert!(
            change.is_none(),
            "cut on a quarter second of lag: {change:?}"
        );
    }
    assert_eq!(throttle.effective_peer_limit(base, floor), base);
}

/// One late frame is a hiccup. Observed in the field: an isolated spike took
/// 563 peers to the 140 floor, then nine seconds of additive recovery, on repeat.
#[test]
fn a_single_lag_spike_does_not_shed_the_swarm() {
    let mut throttle = WakeLagPeerThrottle::default();
    let base = 563;
    let floor = 140;

    let change = throttle.update(Some(2.9), Some(2.9), None, base, floor, 449);

    assert!(change.is_none(), "one spike cut the swarm: {change:?}");
    assert_eq!(throttle.effective_peer_limit(base, floor), base);

    // Persistently behind, though, is worth acting on.
    let change = throttle
        .update(Some(2.9), Some(2.9), None, base, floor, 449)
        .expect("a sustained stall should cut");
    assert!(change.current_peer_limit < base);
}

/// Stock halved twice 3ms apart off one wake-lag reading: 563 -> 179 -> 140.
#[test]
fn one_stale_sample_cannot_drive_two_cuts() {
    let mut throttle = WakeLagPeerThrottle::default();
    let base = 563;
    let floor = 140;

    throttle.update(Some(2.9), Some(2.9), None, base, floor, 449);
    let first = throttle
        .update(Some(2.9), Some(2.9), None, base, floor, 449)
        .expect("sustained stall cuts once");
    let after_first = first.current_peer_limit;

    // Same reading again, immediately.
    let second = throttle.update(Some(2.9), Some(2.9), None, base, floor, 449);

    assert!(
        second.is_none(),
        "second cut from the same stall: {second:?}"
    );
    assert_eq!(throttle.effective_peer_limit(base, floor), after_first);
}

/// The configured ceiling has to mean something. This failed on every host
/// before the fix, regardless of `ulimit -n`.
#[test]
fn adaptive_limits_respect_configured_max_connected_peers() {
    let settings = Settings {
        max_connected_peers: 150,
        ..Settings::default()
    };

    let (limits, _warning) = calculate_adaptive_limits(&settings);

    assert!(
        limits.max_connected_peers <= 150,
        "configured ceiling of 150 ignored: client admits up to {} peers",
        limits.max_connected_peers
    );
}

/// The ceiling is no longer a pure function of the file-handle budget: a host
/// with a huge `ulimit -n` and little RAM must still be bounded by its RAM.
#[test]
fn adaptive_limits_stay_within_the_memory_budget() {
    let (limits, _warning) = calculate_adaptive_limits(&Settings::default());
    let memory_bound = memory_derived_peer_limit();

    println!(
        "peer ceiling = {}, memory-derived bound = {memory_bound}",
        limits.max_connected_peers
    );
    assert!(
        limits.max_connected_peers <= memory_bound,
        "ceiling {} exceeds the memory-derived bound {memory_bound}",
        limits.max_connected_peers
    );
}

/// The signal the throttle runs on must be real on this platform. Before the
/// fix nothing read it, and on Linux the only footprint helper returned None.
#[test]
fn host_memory_headroom_is_reported() {
    let mut sys = System::new();
    let headroom = host_memory_headroom_percent(&mut sys).expect("host reports total memory");

    println!("host memory headroom = {headroom:.1}%");
    assert!(
        (0.0..=100.0).contains(&headroom),
        "implausible headroom: {headroom}"
    );
}
