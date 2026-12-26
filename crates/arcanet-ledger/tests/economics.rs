use std::collections::BTreeMap;

use arcanet_ledger::{
    next_online_interval_secs, online_winners_count, percent_u64, plan_online_epoch,
    plan_storage_epoch, process_vesting_period, scale_by_daily_cap, settle_download_success,
    settle_download_timeout, verify_storage_weight, ArcParams, AuditState, BookDemandTracker,
    BuyerChunkAck, CatalogSnapshot, DownloadEscrow, ImportBatch, InventoryEntry, Ledger,
    LegalManifest, StorageRegistry, UNITS_PER_ARC,
};

#[test]
fn params_and_units_validate() {
    let p = ArcParams::testnet();
    p.validate().unwrap();
    assert_eq!(p.price_for_book(123), UNITS_PER_ARC);
    assert_eq!(p.download_burn_units(UNITS_PER_ARC), 30_000_000);
    assert!(ArcParams::target_3_arc().validate().is_ok());
    let mut bad = p.clone();
    bad.download_provider_percent = 90;
    assert!(bad.validate().is_err());
}

#[test]
fn online_interval_is_29_to_31_minutes_and_winners_are_20_percent_min_one() {
    let p = ArcParams::testnet();
    for seed in 0..500u64 {
        let secs = next_online_interval_secs(seed, &p);
        assert!((29 * 60..=31 * 60).contains(&secs), "seed {seed}: {secs}");
    }
    assert_eq!(online_winners_count(0, &p), 0);
    assert_eq!(online_winners_count(1, &p), 1);
    assert_eq!(online_winners_count(2, &p), 1);
    assert_eq!(online_winners_count(3, &p), 1);
    assert_eq!(online_winners_count(5, &p), 1);
    assert_eq!(online_winners_count(8, &p), 2);
    assert_eq!(online_winners_count(10, &p), 2);
    assert_eq!(online_winners_count(20, &p), 4);
    let plan = plan_online_epoch(10, &p, 7, 0, 300_000_000);
    assert_eq!(plan.winners, 2);
    assert_eq!(plan.winner_indices.len(), 2);
    assert_eq!(plan.paid_units + plan.carry_units, plan.epoch_pool_units);
}

#[test]
fn online_lottery_preserves_per_identity_expectation_and_carry() {
    let p = ArcParams::testnet();
    let n = 10usize;
    let mut per_identity = vec![0u64; n];
    let epochs = 4800u64; // 100 days if 48 epochs/day
    let mut total_paid = 0u64;
    for seed in 0..epochs {
        let plan = plan_online_epoch(n, &p, seed, 0, 300_000_000);
        total_paid += plan.paid_units;
        for idx in &plan.winner_indices {
            per_identity[*idx] += plan.prize_per_winner_units;
        }
        assert_eq!(plan.winner_indices.len(), 2);
    }
    // Without cap, each identity expects 0.3 ARC/day = 30 ARC over 100 days.
    let expected_total = epochs as u128 * 6_250_000;
    assert_eq!(total_paid as u128, expected_total);
    for amount in per_identity {
        let daily = amount as f64 / 100.0 / UNITS_PER_ARC as f64;
        assert!((daily - 0.3).abs() < 0.08, "daily={daily}");
    }
    let mut q = p.clone();
    q.online_daily_expected_units = 30_000_001;
    let plan = plan_online_epoch(13, &q, 1, 0, 10_000_000_000);
    assert_eq!(plan.winners, 3);
    assert!(plan.carry_units < 3);
    assert_eq!(plan.paid_units + plan.carry_units, plan.epoch_pool_units);
}

#[test]
fn online_interval_configuration_preserves_daily_expectation() {
    let mut p = ArcParams::testnet();
    p.online_interval_min_secs = 60;
    p.online_interval_max_secs = 60;
    for seed in 0..50u64 {
        assert_eq!(next_online_interval_secs(seed, &p), 60);
    }
    // 1440 epochs/day: a minute-long interval must not increase per-peer
    // daily expectation by 30x.
    let plan = plan_online_epoch(10, &p, 7, 0, 300_000_000);
    assert_eq!(plan.winners, 2);
    let expected_pool =
        (10u128 * ArcParams::testnet().online_daily_expected_units as u128 / 1440) as u64;
    assert_eq!(plan.epoch_pool_units, expected_pool);
    assert_eq!(plan.paid_units + plan.carry_units, plan.epoch_pool_units);
}

#[test]
fn daily_cap_scales_and_storage_atoms_conserve() {
    assert_eq!(scale_by_daily_cap(1000, 2000, 1000), 500);
    assert_eq!(scale_by_daily_cap(1000, 500, 1000), 1000);

    let mut p = ArcParams::target_3_arc();
    p.storage_daily_expected_per_1000mb_units = 3 * UNITS_PER_ARC;
    let weights = vec![1_000_000_000u64]; // 1000 MB
    let mut carry = 0u64;
    let mut paid = 0u64;
    for hour in 0..24u64 {
        let plan = plan_storage_epoch(&weights, &p, hour, carry, 72 * UNITS_PER_ARC as u128);
        paid += plan.payouts.values().sum::<u64>();
        carry = plan.carry_units;
        assert_eq!(plan.pool_units, 12_500_000);
    }
    assert_eq!(paid, 3 * UNITS_PER_ARC);
    assert_eq!(carry, 0);
}

#[test]
fn storage_whitelist_rejects_self_created_chunks_and_ignores_self_reported_bytes() {
    let mut registry = StorageRegistry::default();
    let mut manifest = LegalManifest::default();
    manifest.chunks.insert("chunk-a".into(), 1000);
    manifest.chunks.insert("chunk-b".into(), 2000);
    manifest
        .allowed_holders
        .insert("chunk-a".into(), vec!["peer-a".into()]);
    manifest
        .allowed_holders
        .insert("chunk-b".into(), vec!["peer-b".into()]);
    registry.register_manifest("m1", manifest);
    let inventory = vec![
        InventoryEntry {
            manifest_id: "m1".into(),
            chunk_id: "chunk-a".into(),
            bytes: 999_999_999,
        },
        InventoryEntry {
            manifest_id: "m1".into(),
            chunk_id: "chunk-a".into(),
            bytes: 1,
        },
        InventoryEntry {
            manifest_id: "m1".into(),
            chunk_id: "chunk-b".into(),
            bytes: 2000,
        },
        InventoryEntry {
            manifest_id: "m1".into(),
            chunk_id: "self-made".into(),
            bytes: 1_000_000,
        },
        InventoryEntry {
            manifest_id: "unknown".into(),
            chunk_id: "chunk-a".into(),
            bytes: 1000,
        },
    ];
    assert_eq!(verify_storage_weight("peer-a", &inventory, &registry), 1000);
    assert_eq!(verify_storage_weight("peer-b", &inventory, &registry), 2000);
    assert_eq!(verify_storage_weight("attacker", &inventory, &registry), 0);
}

#[test]
fn catalog_snapshot_membership_and_root_are_deterministic() {
    let md5s = [
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        "not-an-md5",
    ];
    let a = CatalogSnapshot::from_md5s(1, md5s);
    let b = CatalogSnapshot::from_md5s(1, md5s.iter().rev());
    assert_eq!(a.root, b.root);
    assert_eq!(a.len(), 2);
    assert!(a.contains_md5("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
    assert!(a.contains_md5("BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB"));
    assert!(!a.contains_md5("cccccccccccccccccccccccccccccccc"));
    assert!(!a.contains_md5("not-an-md5"));
}

#[test]
fn non_catalog_import_requires_distinct_non_associated_buyers() {
    let p = ArcParams::testnet();
    let mut tracker = BookDemandTracker::new("book-1", "importer");
    assert!(!tracker.record_paid_download("importer", false, &p));
    assert!(!tracker.record_paid_download("buyer-1", false, &p));
    assert!(!tracker.record_paid_download("buyer-1", false, &p));
    assert!(!tracker.record_paid_download("related-buyer", true, &p));
    assert!(tracker.record_paid_download("buyer-2", false, &p));
    assert!(tracker.unlocked);
    assert_eq!(tracker.buyers, vec!["buyer-1", "buyer-2"]);

    let grant = ImportBatch::grant("batch-1", "importer", 1, false, 0, &p);
    assert_eq!(grant.immediate_units, 200_000);
    assert_eq!(grant.batch.remaining_units, 9_800_000);
    let total = grant.immediate_units + grant.batch.remaining_units;
    assert_eq!(total, 10_000_000);
    assert!(p.download_burn_units(p.download_price_units) * 2 > total);
}

#[test]
fn vesting_full_schedule_and_audit_state_transitions() {
    let p = ArcParams::testnet();
    let mut grant = ImportBatch::grant("batch-1", "alice", 10, true, 0, &p);
    assert_eq!(grant.immediate_units, 2_000_000);
    assert_eq!(grant.batch.remaining_units, 98_000_000);
    for _ in 0..150 {
        let outcome = process_vesting_period(&mut grant.batch, &p, 99, true);
        assert!(!outcome.terminated);
    }
    assert!(grant.batch.completed);
    assert_eq!(grant.batch.remaining_units, 0);
    assert_eq!(
        grant.batch.paid_units + grant.batch.burned_units,
        100_000_000
    );
    assert_eq!(grant.batch.periods_paid, 150);

    let mut g = ImportBatch::grant("batch-2", "bob", 1, true, 0, &p);
    // roll 0 triggers the 10% initial audit; pass moves to Grace(3).
    let o = process_vesting_period(&mut g.batch, &p, 0, true);
    assert!(o.audit_checked && o.audit_passed == Some(true));
    assert_eq!(g.batch.audit_state, AuditState::Grace { remaining: 3 });
    for expected in [
        AuditState::Grace { remaining: 2 },
        AuditState::Grace { remaining: 1 },
        AuditState::Normal,
    ] {
        process_vesting_period(&mut g.batch, &p, 0, true);
        assert_eq!(g.batch.audit_state, expected);
    }
}

#[test]
fn vesting_failed_audit_slashes_and_fuse_burns_remaining() {
    let p = ArcParams::testnet();
    let mut grant = ImportBatch::grant("batch-3", "alice", 1, true, 0, &p);
    let immediate = grant.immediate_units;
    let scheduled = percent_u64(grant.batch.remaining_units, p.import_period_percent);
    let outcome = process_vesting_period(&mut grant.batch, &p, 0, false);
    assert_eq!(outcome.paid_units, 0);
    assert_eq!(outcome.burned_units, scheduled);
    assert_eq!(grant.batch.remaining_units, 9_800_000 - scheduled);
    assert_eq!(grant.batch.audit_state, AuditState::Watch);
    assert_eq!(grant.batch.consecutive_audit_failures, 1);

    // Four more consecutive failures reach the configurable fuse (5).
    for _ in 0..3 {
        process_vesting_period(&mut grant.batch, &p, 0, false);
    }
    assert!(!grant.batch.completed);
    let final_outcome = process_vesting_period(&mut grant.batch, &p, 0, false);
    assert!(final_outcome.terminated);
    assert!(final_outcome.completed);
    assert_eq!(grant.batch.remaining_units, 0);
    assert_eq!(grant.batch.audit_state, AuditState::Terminated);
    assert_eq!(immediate + grant.batch.burned_units, 10_000_000);
    assert_eq!(grant.batch.paid_units, immediate);
}

#[test]
fn vesting_tail_failure_holds_tail_until_a_100_percent_recheck_passes() {
    let p = ArcParams::testnet();
    let mut grant = ImportBatch::grant("batch-4", "alice", 1, true, 0, &p);
    grant.batch.periods_paid = 149;
    grant.batch.audit_state = AuditState::Normal;
    let tail = grant.batch.remaining_units;
    let failed = process_vesting_period(&mut grant.batch, &p, 0, false);
    assert_eq!(failed.paid_units, 0);
    assert_eq!(failed.burned_units, 0);
    assert_eq!(grant.batch.remaining_units, tail);
    assert!(grant.batch.periods_paid >= 150);
    assert_eq!(grant.batch.audit_state, AuditState::Watch);
    let passed = process_vesting_period(&mut grant.batch, &p, 0, true);
    assert_eq!(passed.paid_units, tail);
    assert!(grant.batch.completed);
    assert_eq!(grant.batch.remaining_units, 0);
}

fn ack(id: &str, buyer: &str, chunk: &str, provider: &str, bytes: u64) -> BuyerChunkAck {
    BuyerChunkAck {
        download_id: id.into(),
        buyer: buyer.into(),
        chunk_id: chunk.into(),
        provider_id: provider.into(),
        bytes,
        buyer_signature: vec![1, 2, 3],
    }
}

#[test]
fn download_success_split_and_buyer_signed_acks() {
    let p = ArcParams::testnet();
    let escrow = DownloadEscrow {
        download_id: "dl-1".into(),
        buyer: "buyer".into(),
        book_size: 1000,
        price_units: UNITS_PER_ARC,
        book_id: None,
    };
    let acks = vec![
        ack("dl-1", "buyer", "c1", "provider-a", 100),
        ack("dl-1", "buyer", "c1", "provider-a", 100), // duplicate must be ignored
        ack("dl-1", "buyer", "c2", "provider-b", 300),
    ];
    let peers = vec!["peer-1".to_string(), "buyer".to_string()];
    let relays = vec!["relay-1".to_string()];
    let out = settle_download_success(&escrow, &acks, &peers, &relays, &p, 42).unwrap();
    assert_eq!(out.total_units(), UNITS_PER_ARC);
    assert_eq!(out.provider_payouts.get("provider-a"), Some(&12_500_000));
    assert_eq!(out.provider_payouts.get("provider-b"), Some(&37_500_000));
    assert_eq!(out.random_peer.as_ref().unwrap().0, "peer-1");
    assert_eq!(out.random_peer.as_ref().unwrap().1, 15_000_000);
    assert_eq!(out.random_relay, Some(("relay-1".into(), 5_000_000)));
    assert_eq!(out.burned_units, 30_000_000);

    let bad = vec![ack("dl-1", "other", "c1", "provider-a", 100)];
    assert!(settle_download_success(&escrow, &bad, &peers, &relays, &p, 42).is_err());
    let unsigned = vec![BuyerChunkAck {
        buyer_signature: Vec::new(),
        ..ack("dl-1", "buyer", "c1", "provider-a", 100)
    }];
    assert!(settle_download_success(&escrow, &unsigned, &peers, &relays, &p, 42).is_err());
}

#[test]
fn download_timeout_refunds_incomplete_delivery_and_burns_unsettled_full_delivery() {
    let p = ArcParams::testnet();
    let escrow = DownloadEscrow {
        download_id: "dl-2".into(),
        buyer: "buyer".into(),
        book_size: 1000,
        price_units: UNITS_PER_ARC,
        book_id: None,
    };
    let none = settle_download_timeout(&escrow, &[], &p).unwrap();
    assert_eq!(none.refund_units, UNITS_PER_ARC);
    assert_eq!(none.burned_units, 0);
    assert_eq!(none.provider_payouts.len(), 0);

    // Partial delivery (< book_size) could not reconstruct the book, so buyer gets a full refund.
    let partial_acks = vec![
        ack("dl-2", "buyer", "c1", "provider-a", 100),
        ack("dl-2", "buyer", "c2", "provider-b", 300),
    ];
    let partial_out = settle_download_timeout(&escrow, &partial_acks, &p).unwrap();
    assert_eq!(partial_out.refund_units, UNITS_PER_ARC);
    assert_eq!(partial_out.burned_units, 0);
    assert!(partial_out.provider_payouts.is_empty());

    // Complete delivery (>= book_size) without settlement pays providers and burns the rest.
    let full_acks = vec![
        ack("dl-2", "buyer", "c1", "provider-a", 250),
        ack("dl-2", "buyer", "c2", "provider-b", 750),
    ];
    let out = settle_download_timeout(&escrow, &full_acks, &p).unwrap();
    assert_eq!(out.refund_units, 0);
    assert_eq!(out.provider_payouts.get("provider-a"), Some(&12_500_000));
    assert_eq!(out.provider_payouts.get("provider-b"), Some(&37_500_000));
    assert_eq!(out.burned_units, 50_000_000);
    assert_eq!(out.total_units(), UNITS_PER_ARC);
}

#[test]
fn ledger_conservation_and_escrow_settlement() {
    let p = ArcParams::testnet();
    let mut ledger = Ledger::default();
    ledger.mint("buyer", 2 * UNITS_PER_ARC).unwrap();
    let escrow = DownloadEscrow {
        download_id: "dl-3".into(),
        buyer: "buyer".into(),
        book_size: 1000,
        price_units: UNITS_PER_ARC,
        book_id: None,
    };
    ledger
        .open_escrow(&escrow.download_id, &escrow.buyer, escrow.price_units)
        .unwrap();
    assert_eq!(ledger.balance("buyer"), UNITS_PER_ARC);
    let out = settle_download_timeout(
        &escrow,
        &[ack("dl-3", "buyer", "c1", "provider-a", 1000)],
        &p,
    )
    .unwrap();
    ledger
        .apply_settlement(&escrow.download_id, &escrow.buyer, &out)
        .unwrap();
    assert_eq!(ledger.balance("provider-a"), 50_000_000);
    assert_eq!(ledger.balance("buyer"), UNITS_PER_ARC);
    assert_eq!(ledger.burned(), 50_000_000);
    assert!(ledger.is_conserved());

    let mut refunds = Ledger::default();
    refunds.mint("buyer", UNITS_PER_ARC).unwrap();
    let escrow2 = DownloadEscrow {
        download_id: "dl-4".into(),
        buyer: "buyer".into(),
        book_size: 1000,
        price_units: UNITS_PER_ARC,
        book_id: None,
    };
    refunds
        .open_escrow("dl-4", "buyer", escrow2.price_units)
        .unwrap();
    let out2 = settle_download_timeout(&escrow2, &[], &p).unwrap();
    refunds.apply_settlement("dl-4", "buyer", &out2).unwrap();
    assert_eq!(refunds.balance("buyer"), UNITS_PER_ARC);
    assert!(refunds.is_conserved());
}

#[test]
fn storage_weights_are_proportional_and_ignore_zero_or_fake() {
    let p = ArcParams::target_3_arc();
    let weights = [1_000_000_000u64, 2_000_000_000u64];
    let mut carry = 0u64;
    let mut totals = BTreeMap::new();
    for hour in 0..240u64 {
        let plan = plan_storage_epoch(&weights, &p, hour, carry, 9 * UNITS_PER_ARC as u128);
        for (idx, units) in plan.payouts {
            *totals.entry(idx).or_insert(0u64) += units;
        }
        carry = plan.carry_units;
    }
    let a = *totals.get(&0).unwrap_or(&0);
    let b = *totals.get(&1).unwrap_or(&0);
    // 1000MB -> 3 ARC/day; 2000MB -> 6 ARC/day; over 10 days: 30 / 60 ARC.
    assert!((a as f64 / (30.0 * UNITS_PER_ARC as f64) - 1.0).abs() < 0.02);
    assert!((b as f64 / (60.0 * UNITS_PER_ARC as f64) - 1.0).abs() < 0.02);
    assert!(b > a * 3 / 2);
}
